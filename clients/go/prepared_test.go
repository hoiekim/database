package database

// Prepared statements, transactions that begin with their first
// statement, batches, explain, roles, the archive's moments and sharded
// databases: the bytes this client sends, set beside those of
// docs/PROTOCOL.md, and what it does with the server's answers, against
// a server played here.

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/hoiekim/database/clients/go/ast"
)

// spaced is hex written with spaces, as docs/PROTOCOL.md writes it.
func spaced(s string) []byte { return unhex(strings.Join(strings.Fields(s), "")) }

// The statement docs/PROTOCOL.md's requests of versions 3 and 4 share:
// the row of t whose key is the first value given.
const byKeyParam = "09 01 74 00 01 00 01 01 01 16 00 01 01 16 00 00 00 00 00 00 00 00 00 00 00 00 00"

func statement7() *Prepared {
	return &Prepared{id: 7, statement: QueryTable("t").Key(Param(0)).statement()}
}

// encoded is what req is with a timeout of a second, its statements in
// kept sent by their number alone.
func encoded(t *testing.T, req request, kept ...uint64) []byte {
	t.Helper()
	omit := map[uint64]bool{}
	for _, id := range kept {
		omit[id] = true
	}
	payload, err := encodeRequest(req, 1000, omit)
	if err != nil {
		t.Fatal(err)
	}
	return payload
}

func sameBytes(t *testing.T, what string, got, want []byte) {
	t.Helper()
	if !bytes.Equal(got, want) {
		t.Errorf("%s:\n%s\nnot\n%s", what, hex.EncodeToString(got), hex.EncodeToString(want))
	}
}

func TestTheRequestsOfVersions3And4AreTheDocumentsBytes(t *testing.T) {
	p := statement7()
	sameBytes(t, "the statement", encoded(t, p.statement), append([]byte{0xe8, 0x07}, spaced(byKeyParam)...))
	sameBytes(t, "sent whole", encoded(t, preparedRequest(p, []any{5})), spaced("e8 07 13 07 01"+byKeyParam+"01 03 0a"))
	sameBytes(t, "by its number", encoded(t, preparedRequest(p, []any{5}), 7), spaced("e8 07 13 07 00 01 03 0a"))
	sameBytes(t, "begun with", encoded(t, beginWithRequest(ast.TxnOptimistic, 5000, preparedRequest(p, []any{5})), 7), spaced("e8 07 14 02 88 27 13 07 00 01 03 0a"))
	batch := NewBatch().Add(UpdateTable("t").Key(1).Set("a", Col("a").Sub(1))).Expect(1).AddPrepared(p, 5)
	sameBytes(t, "a batch", encoded(t, batchRequest(batch.items), 7), spaced(`e8 07 15 02
		0b 01 74 00 01 00 01 01 01 01 03 02 01 01 01 03 02 00 00 00 00 00 00 00 00 00 00 00 00
		01 01 61 0e 01 02 00 01 61 01 03 02 00
		01 01
		13 07 00 01 03 0a 00`))
	sameBytes(t, "explained", encoded(t, explainRequest(preparedRequest(p, []any{5})), 7), spaced("e8 07 16 13 07 00 01 03 0a"))
	sameBytes(t, "the whole table explained", encoded(t, explainRequest(QueryTable("t").Whole().statement())), spaced("e8 07 16 09 01 74 00 05 00 00 00 00 00 00 00 00 00 00 00"))
	table := "orders"
	sameBytes(t, "a grant", encoded(t, rightsRequest(adminGrant, "reader", &table, RightsRead|RightsInsert)), spaced("e8 07 12 0f 06 72 65 61 64 65 72 01 06 6f 72 64 65 72 73 03"))

	// The numbers it is sent by are its own: two statements never share one.
	a, b := NewPrepared(QueryTable("t").Planned()), NewPrepared(QueryTable("t").Planned())
	if a.id == 0 || a.id == b.id {
		t.Errorf("prepared statements numbered %d and %d", a.id, b.id)
	}
}

// What the documents' answers to an explain read as, to a client of
// version 6 and of version 7.
func TestAnExplainedStatementReadsAsTheDocumentSays(t *testing.T) {
	answer := func(text string) response {
		t.Helper()
		res, err := decodeResponse(spaced(text))
		if err != nil {
			t.Fatal(err)
		}
		return res
	}
	four := answer(`03 00 04
		0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73 09 72 6f 77 73 5f 72 65 61 64
		0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64 06 6d 69 63 72 6f 73
		01 00 01 03 00 03 02 03 02 03 e0 03`)
	if _, err := explained(four, nil); err == nil {
		t.Error("an answer without the way was taken")
	}
	five := answer(`03 00 05
		0d 69 6e 64 65 78 5f 65 6e 74 72 69 65 73 09 72 6f 77 73 5f 72 65 61 64
		0d 72 6f 77 73 5f 72 65 74 75 72 6e 65 64 06 6d 69 63 72 6f 73 03 77 61 79
		01 00 01 03 00 03 64 03 64 03 e0 03
		06 16 22 74 22 20 62 79 20 74 68 65 20 77 68 6f 6c 65 20 74 61 62 6c 65`)
	got, err := explained(five, nil)
	if err != nil {
		t.Fatal(err)
	}
	if want := (Explained{IndexEntries: 0, RowsRead: 50, RowsReturned: 50, Took: 240 * time.Microsecond, Way: `"t" by the whole table`}); got != want {
		t.Errorf("read as %+v, not %+v", got, want)
	}
}

func TestTheAdminRequestsOfVersions6To9(t *testing.T) {
	cases := []struct {
		name string
		req  request
		want string
	}{
		{"create role", createRoleRequest("r", "p", true), "12 0c 01 72 01 70 01"},
		{"drop role", dropRoleRequest("r", false), "12 0d 01 72 00"},
		{"set role password", setRolePasswordRequest("r", "p"), "12 0e 01 72 01 70"},
		{"revoke everywhere", rightsRequest(adminRevoke, "r", nil, RightsAll), "12 10 01 72 00 1f"},
		{"list roles", adminRequest(adminListRoles, nil), "12 11"},
		{"base", baseRequest([]string{"a", "b"}), "12 12 02 01 61 01 62"},
		{"archive", archiveRequest("a", true), "12 13 01 61 01"},
		{"recover to the end", recoverRequest("a", MomentEnd(), "b", false, "p"), "12 14 01 61 00 01 62 00 01 70"},
		{"recover to the zero moment", recoverRequest("a", Moment{}, "b", false, "p"), "12 14 01 61 00 01 62 00 01 70"},
		{"recover to a time", recoverRequest("a", MomentTime(-1), "b", true, ""), "12 14 01 61 01 01 01 62 01 00"},
		{"recover to a position", recoverRequest("a", MomentPosition(2, 300), "b", true, ""), "12 14 01 61 02 02 ac 02 01 62 01 00"},
		{"hold", holdRequest("a"), "12 15 01 61"},
		{"attach", attachRequest("a", true), "12 16 01 61 01"},
		{"detach", detachRequest("a"), "12 17 01 61"},
	}
	for _, c := range cases {
		sameBytes(t, c.name, encoded(t, c.req), spaced("e8 07 "+c.want))
	}
	// A right the server has no name for is not sent: as every request
	// the server would not read, it is an error that is not a *DbError.
	_, err := encodeRequest(rightsRequest(adminGrant, "r", nil, RightsAll+1), 1000, nil)
	var refused *DbError
	if err == nil || errors.As(err, &refused) || !strings.Contains(err.Error(), "32 names a right that does not exist") {
		t.Errorf("rights of 32 were encoded as %v", err)
	}
}

// The tables of docs/PROTOCOL.md's requests of version 11: orders, of
// two int columns that are its primary key, and items, of one.
const (
	ordersTable = `06 6f 72 64 65 72 73 02
		08 63 75 73 74 6f 6d 65 72 02 00 00 00
		01 6e 02 00 00 00
		02 08 63 75 73 74 6f 6d 65 72 01 6e
		00 00 00 00`
	itemsTable = "05 69 74 65 6d 73 01 02 69 64 02 00 00 00 01 02 69 64 00 00 00 00"
)

// docs/PROTOCOL.md's database shop made sharded where it is, of four
// shards: accounts split by its column id, items a reference table.
const shardedWhereItIs = "e8 07 12 19 04 73 68 6f 70 04 02 08 61 63 63 6f 75 6e 74 73 01 02 69 64 05 69 74 65 6d 73 00"

func ordersAndItems() (TableDef, TableDef) {
	orders := NewTable("orders").Column(NewColumn("customer", TypeInt)).Column(NewColumn("n", TypeInt)).PrimaryKey("customer", "n")
	return orders, NewTable("items").Column(NewColumn("id", TypeInt)).PrimaryKey("id")
}

func TestTheRequestsOfVersion11AreTheDocumentsBytes(t *testing.T) {
	orders, items := ordersAndItems()
	sameBytes(t, "a sharded database", encoded(t, createShardedRequest("shop", "pw", 64, true)), spaced("e8 07 12 18 04 73 68 6f 70 02 70 77 40 01"))
	sameBytes(t, "a table split by the first column of its key", encoded(t, shardCreateTableRequest(orders.spec, 1, false)), spaced("e8 07 17 02 "+ordersTable+" 01 00"))
	sameBytes(t, "a reference table", encoded(t, shardCreateTableRequest(items.spec, 0, true)), spaced("e8 07 17 02 "+itemsTable+" 00 01"))
	sameBytes(t, "a database made sharded where it is", encoded(t, shardDatabaseRequest("shop", 4, []ShardKey{{"accounts", []string{"id"}}, {"items", nil}})), spaced(shardedWhereItIs))
	sameBytes(t, "a sharded database, its shards split", encoded(t, shardDatabaseRequest("shop", 8, nil)), spaced("e8 07 12 19 04 73 68 6f 70 08 00"))
	sameBytes(t, "the most shards a request counts", encoded(t, shardDatabaseRequest("shop", 1<<32-1, nil)), spaced("e8 07 12 19 04 73 68 6f 70 ff ff ff ff 0f 00"))
}

func TestRightsAreNamedAsTheServerNamesThem(t *testing.T) {
	for name, want := range map[string]Rights{"read": RightsRead, "insert": RightsInsert, "update": RightsUpdate, "delete": RightsDelete, "schema": RightsSchema, "write": RightsWrite, "all": RightsAll} {
		got, err := ParseRights(name)
		if err != nil || got != want {
			t.Errorf("%s: %v, %v", name, got, err)
		}
	}
	for _, bad := range []string{"", "READ", "drop", "read,", "read;insert"} {
		if _, err := ParseRights(bad); !isCode(err, CodeInvalidRequest) {
			t.Errorf("%q: %v", bad, err)
		}
	}
	if got, err := ParseRights("schema, read,insert"); err != nil || got != RightsRead|RightsInsert|RightsSchema {
		t.Errorf("a list: %v, %v", got, err)
	}
	if got := (RightsRead | RightsDelete).String(); got != "read, delete" {
		t.Errorf("%q", got)
	}
	if !RightsWrite.Contains(RightsUpdate) || RightsRead.Contains(RightsWrite) {
		t.Error("contains")
	}
}

// ------------------------------------------------------------------ played

// played is a server played by the test, over a Unix domain socket:
// every request it is sent is kept, without its length and timeout, with
// the database its connection greeted, and answered by answer, which is
// given that and how many requests came before it. A greeting and a ping
// are answered by themselves, and not kept: a greeting with name as the
// server's name. It is also a Transport, as the database held in a
// process is (near): there each request is one Call, and calls counts
// them.
type played struct {
	mu     sync.Mutex
	sent   [][]byte
	on     []string
	calls  int
	name   string
	answer func(req []byte, before int) [][]byte
	// greetedNear is the database the Transport was last greeted with.
	greetedNear string
}

// reply is the answer to one frame of a connection that greeted the
// server with database, without its length: each answer after its own
// length.
func (p *played) reply(payload []byte, database *string) []byte {
	_, n := binary.Uvarint(payload)
	req := append([]byte(nil), payload[n:]...)
	var answers [][]byte
	switch req[0] {
	case reqHello:
		// The version, then the database's name after its length.
		length, n := binary.Uvarint(req[5:])
		p.mu.Lock()
		*database = string(req[5+n : 5+n+int(length)])
		p.mu.Unlock()
		answers = [][]byte{append([]byte{0x02, 0x0b, 0x00, 0x00, 0x00, byte(len(p.name))}, p.name...)}
	case reqPing:
		answers = [][]byte{okAnswer}
	default:
		p.mu.Lock()
		p.sent = append(p.sent, req)
		p.on = append(p.on, *database)
		before := len(p.sent) - 1
		p.mu.Unlock()
		answers = p.answer(req, before)
	}
	var out []byte
	for _, a := range answers {
		out = binary.LittleEndian.AppendUint32(out, uint32(len(a)))
		out = append(out, a...)
	}
	return out
}

func (p *played) Call(_ context.Context, frame []byte) ([]byte, error) {
	p.mu.Lock()
	p.calls++
	p.mu.Unlock()
	return p.reply(frame[4:], &p.greetedNear), nil
}

func (p *played) Close() error { return nil }

// requests is what was sent, in hex.
func (p *played) requests() []string {
	p.mu.Lock()
	defer p.mu.Unlock()
	var out []string
	for _, req := range p.sent {
		out = append(out, hex.EncodeToString(req))
	}
	return out
}

// client is a client of a pool of one connection to the played server,
// through its socket.
func (p *played) client(t *testing.T, set ...func(*Config)) *Client {
	t.Helper()
	dir, err := os.MkdirTemp("", "played")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	listener, err := net.Listen("unix", filepath.Join(dir, "s"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { listener.Close() })
	go func() {
		for {
			c, err := listener.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				var greeted string
				for {
					var length [4]byte
					if _, err := io.ReadFull(c, length[:]); err != nil {
						return
					}
					payload := make([]byte, binary.LittleEndian.Uint32(length[:]))
					if _, err := io.ReadFull(c, payload); err != nil {
						return
					}
					out := p.reply(payload, &greeted)
					if out == nil {
						// No answer: the connection is closed, as a
						// server that lets the database go closes it.
						return
					}
					if _, err := c.Write(out); err != nil {
						return
					}
				}
			}()
		}
	}()
	config := NewConfig("played", 0, "test", "test")
	config.PoolSize = 1
	config.Socket = listener.Addr().String()
	for _, f := range set {
		f(&config)
	}
	return p.connect(t, config)
}

// near is a client of a pool of one connection to the played server as
// a Transport, as the database held in a process is.
func (p *played) near(t *testing.T) *Client {
	t.Helper()
	config := NewConfig("played", 0, "test", "test")
	config.PoolSize = 1
	config.Connector = func() (Transport, error) { return p, nil }
	return p.connect(t, config)
}

func (p *played) connect(t *testing.T, config Config) *Client {
	t.Helper()
	client, err := ConnectConfig(context.Background(), config)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { client.Close() })
	return client
}

// Answers.
var (
	okAnswer   = []byte{0x01}
	noRows     = spaced("03 00 00 00 00 00")
	oneChanged = spaced("03 00 00 01 00 00")
)

func errorAnswer(code ErrorCode) []byte {
	return append([]byte{0x0a, byte(code), 0x01, 'x'}, 0, 0)
}

func always(answers ...[]byte) func([]byte, int) [][]byte {
	return func([]byte, int) [][]byte { return answers }
}

// The statement 7 with 5, whole and by its number, and a commit.
var (
	whole    = hex.EncodeToString(spaced("13 07 01" + byKeyParam + "01 03 0a"))
	byNumber = "130700" + "01030a"
	commit   = "04"
	rollback = "05"
)

func sameRequests(t *testing.T, p *played, want ...string) {
	t.Helper()
	got := p.requests()
	if strings.Join(got, " ") != strings.Join(want, " ") {
		t.Errorf("sent\n%s\nnot\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
}

func TestAPreparedStatementIsSentWholeOnceAndByItsNumberAfter(t *testing.T) {
	p := &played{answer: always(noRows)}
	db := p.client(t)
	ctx := context.Background()
	for range 3 {
		if _, err := db.Execute(ctx, statement7(), 5); err != nil {
			t.Fatal(err)
		}
	}
	sameRequests(t, p, whole, byNumber, byNumber)
}

func TestAStatementTheServerLetGoIsSentWholeAgain(t *testing.T) {
	ctx := context.Background()
	// Answered NotPrepared when sent by its number, it is sent again
	// whole, once, and the caller sees the answer to that.
	p := &played{answer: func(req []byte, before int) [][]byte {
		if before == 1 {
			return [][]byte{errorAnswer(CodeNotPrepared)}
		}
		return [][]byte{oneChanged}
	}}
	db := p.client(t)
	for range 3 {
		rows, err := db.Execute(ctx, statement7(), 5)
		if err != nil || rows.Affected != 1 {
			t.Fatal(rows, err)
		}
	}
	sameRequests(t, p, whole, byNumber, whole, byNumber)

	// Sent whole and still answered NotPrepared: that is the answer.
	p = &played{answer: always(errorAnswer(CodeNotPrepared))}
	db = p.client(t)
	_, err := db.Execute(ctx, statement7(), 5)
	if !isCode(err, CodeNotPrepared) {
		t.Fatal(err)
	}
	sameRequests(t, p, whole)
}

// The database held in the process keeps no prepared statements: each
// run hands it the statement whole, in one call, alone or in a batch or
// a transaction.
func TestTheDatabaseHeldInTheProcessIsHandedEveryStatementWhole(t *testing.T) {
	ctx := context.Background()
	// As that database does, it knows no statement by its number.
	p := &played{answer: func(req []byte, _ int) [][]byte {
		switch {
		case req[0] == reqCommit:
			return [][]byte{okAnswer}
		case strings.Contains(hex.EncodeToString(req), byNumber):
			return [][]byte{errorAnswer(CodeNotPrepared)}
		}
		return [][]byte{noRows}
	}}
	db := p.near(t)
	p.mu.Lock()
	p.calls = 0 // the greeting
	p.mu.Unlock()
	const n = 10
	want := make([]string, 0, n+4)
	for range n {
		if _, err := db.Execute(ctx, statement7(), 5); err != nil {
			t.Fatal(err)
		}
		want = append(want, whole)
	}
	p.mu.Lock()
	calls := p.calls
	p.mu.Unlock()
	if calls != n {
		t.Errorf("%d executes made %d calls", n, calls)
	}
	sameRequests(t, p, want...)

	if _, err := db.Batch(ctx, NewBatch().AddPrepared(statement7(), 5)); err != nil {
		t.Fatal(err)
	}
	if err := db.Exclusive(ctx, func(tx *Transaction) error {
		for range 2 {
			if _, err := tx.Execute(ctx, statement7(), 5); err != nil {
				return err
			}
		}
		return nil
	}); err != nil {
		t.Fatal(err)
	}
	want = append(want, "1501"+whole+"00", "1401b0ea01"+whole, whole, commit)
	sameRequests(t, p, want...)
}

func TestAStatementIsKeptOnlyWhereTheServerTookItsRequestIn(t *testing.T) {
	ctx := context.Background()
	for _, c := range []struct {
		answer ErrorCode
		kept   bool
	}{
		// Refused as it stood, before its statement was looked at.
		{CodeInvalidRequest, false},
		{CodeUnavailable, false},
		{CodeConnection, false},
		// Run, and refused for what it did.
		{CodeCheckViolation, true},
		{CodeNotFound, true},
		{CodeTimeout, true},
	} {
		p := &played{answer: func(req []byte, before int) [][]byte {
			if before == 0 {
				return [][]byte{errorAnswer(c.answer)}
			}
			return [][]byte{noRows}
		}}
		db := p.client(t)
		if _, err := db.Execute(ctx, statement7(), 5); !isCode(err, c.answer) {
			t.Fatalf("%v: %v", c.answer, err)
		}
		if _, err := db.Execute(ctx, statement7(), 5); err != nil {
			t.Fatal(err)
		}
		second := whole
		if c.kept {
			second = byNumber
		}
		t.Run(c.answer.String(), func(t *testing.T) { sameRequests(t, p, whole, second) })
	}

	// Nor is one whose request never left: here the caller was gone.
	p := &played{answer: always(noRows)}
	db := p.client(t)
	gone, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := db.Execute(gone, statement7(), 5); !isCode(err, CodeConnection) {
		t.Fatal(err)
	}
	if _, err := db.Execute(ctx, statement7(), 5); err != nil {
		t.Fatal(err)
	}
	sameRequests(t, p, whole)
}

func TestAConnectionRemembersAsManyStatementsAsFourServersKeep(t *testing.T) {
	ctx := context.Background()
	p := &played{answer: always(noRows)}
	db := p.client(t)
	statements := make([]*Prepared, rememberedStatements+1)
	for i := range statements {
		statements[i] = NewPrepared(QueryTable("t").Key(Param(0)))
	}
	run := func(s *Prepared) {
		t.Helper()
		if _, err := db.Execute(ctx, s, 1); err != nil {
			t.Fatal(err)
		}
	}
	// Whether the last was sent whole: after its tag and its number,
	// whether its statement is there.
	sentWhole := func() bool {
		t.Helper()
		p.mu.Lock()
		defer p.mu.Unlock()
		last := p.sent[len(p.sent)-1]
		_, n := binary.Uvarint(last[1:])
		return last[1+n] == 1
	}
	for _, s := range statements[:rememberedStatements] {
		run(s)
		if !sentWhole() {
			t.Fatal("a statement new to the connection was sent by its number")
		}
	}
	run(statements[rememberedStatements-1])
	if sentWhole() {
		t.Fatal("the last statement remembered was sent whole")
	}
	// One more, and the connection starts again from nothing: the oldest
	// is sent whole, and the newest by its number.
	run(statements[rememberedStatements])
	run(statements[0])
	if !sentWhole() {
		t.Fatal("a statement past what is remembered was sent by its number")
	}
	run(statements[rememberedStatements])
	if sentWhole() {
		t.Fatal("the newest statement was forgotten")
	}
}

func TestATransactionBeginsWithItsFirstStatement(t *testing.T) {
	ctx := context.Background()
	p := &played{answer: func(req []byte, _ int) [][]byte {
		if req[0] == reqCommit || req[0] == reqRollback {
			return [][]byte{okAnswer}
		}
		return [][]byte{noRows}
	}}
	db := p.client(t)
	run := func(kind string, work func(*Transaction) error) {
		t.Helper()
		var err error
		switch kind {
		case "exclusive":
			err = db.Exclusive(ctx, work)
		case "read":
			err = db.Read(ctx, work)
		}
		if err != nil {
			t.Fatal(err)
		}
	}
	twice := func(tx *Transaction) error {
		for range 2 {
			if _, err := tx.Execute(ctx, statement7(), 5); err != nil {
				return err
			}
		}
		return nil
	}
	run("exclusive", twice)
	// Exclusive (1), waiting 30 seconds, the default, for the lock.
	sameRequests(t, p, "1401b0ea01"+whole, byNumber, commit)

	// A transaction that sends no statement sends nothing at all.
	p.sent = nil
	run("read", func(*Transaction) error { return nil })
	sameRequests(t, p)

	// A first statement refused before it was sent leaves the next to
	// begin the transaction. A reading transaction is rolled back: it
	// changed nothing.
	p.sent = nil
	run("read", func(tx *Transaction) error {
		if _, err := tx.Query(ctx, QueryTable("t").Planned().Filter(Col("a").Eq("\xff"))); err == nil {
			t.Error("a text that is not UTF-8 was sent")
		}
		return twice(tx)
	})
	sameRequests(t, p, "1400b0ea01"+byNumber, byNumber, rollback)

	// Begun with a statement the server let go of: sent again whole,
	// still beginning the transaction.
	q := &played{answer: func(req []byte, before int) [][]byte {
		switch {
		case req[0] == reqCommit:
			return [][]byte{okAnswer}
		case before == 1:
			return [][]byte{errorAnswer(CodeNotPrepared)}
		}
		return [][]byte{noRows}
	}}
	db = q.client(t)
	if _, err := db.Execute(ctx, statement7(), 5); err != nil {
		t.Fatal(err)
	}
	if err := db.Exclusive(ctx, twice); err != nil {
		t.Fatal(err)
	}
	sameRequests(t, q, whole, "1401b0ea01"+byNumber, "1401b0ea01"+whole, byNumber, commit)
}

func TestABatchIsAnsweredStatementByStatementOrByOneError(t *testing.T) {
	ctx := context.Background()
	batch := NewBatch().Add(InsertInto("t").Set("a", 1)).Expect(1).AddPrepared(statement7(), 5)
	p := &played{answer: always(oneChanged, noRows)}
	db := p.client(t)
	answers, err := db.Batch(ctx, batch)
	if err != nil {
		t.Fatal(err)
	}
	if len(answers) != 2 || answers[0].Affected != 1 || answers[1].Affected != 0 {
		t.Fatalf("%+v", answers)
	}
	// The statement the server now keeps goes by its number next time.
	if _, err := db.Batch(ctx, batch); err != nil {
		t.Fatal(err)
	}
	got := p.requests()
	if len(got) != 2 || !strings.HasSuffix(got[0], whole+"00") || !strings.HasSuffix(got[1], byNumber+"00") {
		t.Errorf("sent %v", got)
	}

	p = &played{answer: always(errorAnswer(CodeUnmet))}
	db = p.client(t)
	if _, err := db.Batch(ctx, batch); !isCode(err, CodeUnmet) {
		t.Fatal(err)
	}
	// The connection is fit for what comes next.
	p.answer = always(noRows)
	if _, err := db.Execute(ctx, statement7(), 5); err != nil {
		t.Fatal(err)
	}

	// An empty batch sends nothing; a missing statement is refused before
	// anything is sent.
	p.sent = nil
	if answers, err := db.Batch(ctx, NewBatch()); err != nil || len(answers) != 0 {
		t.Fatal(answers, err)
	}
	if _, err := db.Batch(ctx, NewBatch().Add(nil)); err == nil {
		t.Fatal("a batch with a missing statement was sent")
	}
	if _, err := db.Execute(ctx, nil); err == nil {
		t.Fatal("no prepared statement was sent")
	}
	sameRequests(t, p)
	// A batch is a value: what is built from it leaves it as it was.
	one := NewBatch().Add(InsertInto("t").Set("a", 1))
	two := one.Add(InsertInto("t").Set("a", 2)).Expect(1)
	if one.Len() != 1 || two.Len() != 2 || one.items[0].expect != nil {
		t.Error("a batch was changed by what was built from it")
	}
}

// A commit that fails for any reason but a conflict ends Transaction
// with that error: work is not run again, under the write lock or
// otherwise, and nothing counts as a conflict.
func TestACommitThatFailsWithoutAConflictIsNotRunAgain(t *testing.T) {
	ctx := context.Background()
	p := &played{answer: func(req []byte, _ int) [][]byte {
		switch req[0] {
		case reqCommit:
			return [][]byte{errorAnswer(CodeUnavailable)}
		case reqRollback:
			return [][]byte{okAnswer}
		}
		return [][]byte{noRows}
	}}
	db := p.client(t)
	runs := 0
	err := db.Transaction(ctx, func(tx *Transaction) error {
		runs++
		_, err := tx.Execute(ctx, statement7(), 5)
		return err
	})
	if !isCode(err, CodeUnavailable) {
		t.Fatalf("the transaction ended with %v", err)
	}
	if runs != 1 {
		t.Errorf("work ran %d times", runs)
	}
	if got := db.pool.conflicts.Load(); got != 0 {
		t.Errorf("%d conflicts counted", got)
	}
	got := p.requests()
	if len(got) != 2 || got[1] != commit {
		t.Errorf("sent %v", got)
	}
}

// acrossShards is a server of a sharded database, played to work that
// writes on two shards. A transaction that is the only writer is refused
// the second: at its second statement, or, where atCommit, at its
// commit. One beside the other writers is answered commit at its commit.
func acrossShards(atCommit bool, commit []byte) *played {
	var exclusive atomic.Bool
	return &played{answer: func(req []byte, _ int) [][]byte {
		switch {
		case req[0] == reqBeginWith:
			exclusive.Store(req[1] == uint8(ast.TxnExclusive))
		case req[0] == reqRollback:
			return [][]byte{okAnswer}
		case exclusive.Load() && (req[0] == reqCommit) == atCommit:
			return [][]byte{errorAnswer(CodeSeveralShards)}
		case req[0] == reqCommit:
			return [][]byte{commit}
		}
		return [][]byte{noRows}
	}}
}

// begun is the kinds of the transactions the played server was asked to
// begin, in order: 01 for the only writer, 02 for one beside the others.
func (p *played) begun() string {
	var kinds []string
	for _, req := range p.requests() {
		if strings.HasPrefix(req, "14") {
			kinds = append(kinds, req[2:4])
		}
	}
	return strings.Join(kinds, " ")
}

// Work that Transaction ran as the only writer and that was refused a
// second shard is run beside the other writers from then on, whatever
// work made of the refusal: until it commits, or fails otherwise, or has
// been run 24 times in all, and then the last conflict is returned.
func TestWorkRefusedASecondShardAsTheOnlyWriterIsRunBesideTheOthersAgain(t *testing.T) {
	ctx := context.Background()
	runs := 0
	work := func(tx *Transaction) error {
		runs++
		for key := range 2 {
			if _, err := tx.Query(ctx, QueryTable("t").Key(key)); err != nil {
				return errors.New("the work's own error")
			}
		}
		return nil
	}

	// It conflicts every time: two runs beside the others, one as the
	// only writer, and 21 more beside the others.
	p := acrossShards(false, errorAnswer(CodeConflict))
	db := p.client(t)
	if err := db.Transaction(ctx, work); !isCode(err, CodeConflict) {
		t.Fatalf("the transaction ended with %v", err)
	}
	if want := "02 02 01" + strings.Repeat(" 02", 21); runs != 24 || p.begun() != want {
		t.Errorf("work ran %d times, in transactions of the kinds %s", runs, p.begun())
	}
	// Of those, the first run alone counts as a conflict.
	if got := db.pool.conflicts.Load(); got != 2 {
		t.Errorf("the conflicts count %d", got)
	}

	// Refused at once, it commits beside the others: the run that was
	// refused is undone first, and counts for nothing.
	runs = 0
	p = acrossShards(false, okAnswer)
	db = p.client(t)
	db.config.OptimisticRuns = 0
	if err := db.Transaction(ctx, work); err != nil {
		t.Fatal(err)
	}
	sent := p.requests()
	if runs != 2 || p.begun() != "01 02" || len(sent) != 6 || sent[2] != rollback || sent[5] != commit {
		t.Errorf("work ran %d times, and %v was sent", runs, sent)
	}
	if got := db.pool.conflicts.Load(); got != 0 {
		t.Errorf("the conflicts count %d", got)
	}

	// Refused at its commit, and failing beside the others for another
	// reason than a conflict: that is the end of it.
	runs = 0
	p = acrossShards(true, errorAnswer(CodeUnavailable))
	db = p.client(t)
	db.config.OptimisticRuns = 0
	if err := db.Transaction(ctx, work); !isCode(err, CodeUnavailable) {
		t.Fatalf("the transaction ended with %v", err)
	}
	if runs != 2 || p.begun() != "01 02" {
		t.Errorf("work ran %d times, in transactions of the kinds %s", runs, p.begun())
	}

	// Exclusive is refused, and runs its work once.
	runs = 0
	p = acrossShards(false, okAnswer)
	if err := p.client(t).Exclusive(ctx, func(tx *Transaction) error {
		runs++
		for key := range 2 {
			if _, err := tx.Query(ctx, QueryTable("t").Key(key)); err != nil {
				return err
			}
		}
		return nil
	}); !isCode(err, CodeSeveralShards) || runs != 1 {
		t.Errorf("exclusive ended with %v after %d runs", err, runs)
	}
}

// How a client counts the conflicts of its transactions' first runs, as
// the Rust client counts them.
func TestAClientCountsConflictsAsTheRustClientDoes(t *testing.T) {
	p := &pool{}
	first := func() (uint32, bool) { return p.firstRun() }
	for range 3 {
		p.noteFirstRun(true, 1)
	}
	if got := p.conflicts.Load(); got != 6 || p.contended() {
		t.Fatalf("three conflicts count %d", got)
	}
	// A conflict counts two and a commit one: the count rises while more
	// than a third conflict.
	p.noteFirstRun(false, 1)
	p.noteFirstRun(true, 1)
	if got := p.conflicts.Load(); got != 7 {
		t.Fatalf("%d", got)
	}
	p.noteFirstRun(true, 1)
	if !p.contended() {
		t.Fatal("nine is not contention")
	}
	// It rises no higher than sixteen, so that it comes down in time.
	for range 10 {
		p.noteFirstRun(true, 1)
	}
	if got := p.conflicts.Load(); got != 16 {
		t.Fatalf("it rose to %d", got)
	}
	// Contended, one in eight is run beside the others first, standing
	// for the eight; the others are not.
	var runs []bool
	for range 17 {
		standsFor, run := first()
		if run != (standsFor == 8) || (!run && standsFor != 0) {
			t.Fatalf("%d, %v", standsFor, run)
		}
		runs = append(runs, run)
	}
	for i, run := range runs {
		if run != (i%8 == 0) {
			t.Fatalf("runs %v", runs)
		}
	}
	// A probe that commits takes eight off; once below eight, each runs
	// beside the others, standing for itself.
	p.noteFirstRun(false, 8)
	if got := p.conflicts.Load(); got != 8 || !p.contended() {
		t.Fatalf("%d", got)
	}
	p.noteFirstRun(false, 8)
	if standsFor, run := first(); p.contended() || standsFor != 1 || !run {
		t.Fatalf("%d, %v", standsFor, run)
	}
	p.noteFirstRun(false, 8)
	if got := p.conflicts.Load(); got != 0 {
		t.Fatalf("it fell to %d", got)
	}
}

// What each method sends: a sharded database, made unless it exists
// where the method says so; a table with as many columns of shard key as
// it was given, and a reference table with none, neither of them made
// unless it exists; and a database made sharded where it is, with its
// tables in the order given, or with none when it is sharded already.
func TestAShardedDatabaseIsMadeAndItsTablesSayHowTheyAreSplit(t *testing.T) {
	p := &played{answer: always(okAnswer)}
	db := p.client(t)
	ctx := context.Background()
	orders, items := ordersAndItems()
	for _, err := range []error{
		db.Admin().CreateShardedDatabase(ctx, "shop", "pw", 64),
		db.Admin().CreateShardedDatabaseIfNotExists(ctx, "shop", "pw", 64),
		db.CreateShardedTable(ctx, orders, "customer"),
		db.CreateShardedTable(ctx, orders, "customer", "n"),
		db.CreateReferenceTable(ctx, items),
		db.Admin().ShardDatabase(ctx, "shop", 4, ShardKey{"accounts", []string{"id"}}, ShardKey{Table: "items"}),
		db.Admin().ShardDatabase(ctx, "shop", 8),
	} {
		if err != nil {
			t.Fatal(err)
		}
	}
	sharded := "12 18 04 73 68 6f 70 02 70 77 40"
	// Without the time limit the examples give.
	whereItIs := strings.TrimPrefix(shardedWhereItIs, "e8 07 ")
	var want []string
	for _, request := range []string{sharded + " 00", sharded + " 01", "17 02 " + ordersTable + " 01 00", "17 02 " + ordersTable + " 02 00", "17 02 " + itemsTable + " 00 00", whereItIs, "12 19 04 73 68 6f 70 08 00"} {
		want = append(want, hex.EncodeToString(spaced(request)))
	}
	sameRequests(t, p, want...)
}

// A shard key is the first columns of the primary key, and at least one
// of them: anything else is refused here, and nothing is sent.
func TestAShardKeyThatIsNotTheFirstColumnsOfThePrimaryKeyIsRefused(t *testing.T) {
	p := &played{answer: always(okAnswer)}
	db := p.client(t)
	ctx := context.Background()
	orders, _ := ordersAndItems()
	for _, c := range []struct {
		key  []string
		said string
	}{
		{nil, `[]`},
		{[]string{"n"}, `["n"]`},
		{[]string{"n", "customer"}, `["n", "customer"]`},
		{[]string{"customer", "item"}, `["customer", "item"]`},
		{[]string{"customer", "n", "item"}, `["customer", "n", "item"]`},
	} {
		err := db.CreateShardedTable(ctx, orders, c.key...)
		var refused *DbError
		want := `the shard key of table "orders" is the first columns of its primary key ["customer", "n"]: not ` + c.said
		if !errors.As(err, &refused) || refused.Code != CodeInvalidRequest || refused.Message != want {
			t.Errorf("%q was refused with %v, not %s", c.key, err, want)
		}
	}
	sameRequests(t, p)
}

// A query that reads the whole table and takes a parameter reads back as
// it was written, as the server's answers to Describe need.
func TestTheWholeTableAndAParameterDecodeToTheSame(t *testing.T) {
	q := QueryTable("t").Whole().Filter(Col("a").Eq(Param(3)))
	w := &writer{}
	putQuery(w, q.spec)
	decoded, err := decode(w.buf, func(r *reader) any { return getQuery(r) })
	if err != nil {
		t.Fatal(err)
	}
	spec := decoded.(ast.QuerySpec)
	if _, isWhole := spec.Access.(ast.Whole); !isWhole {
		t.Errorf("the access read back as %#v", spec.Access)
	}
	again := &writer{}
	putQuery(again, spec)
	sameBytes(t, "written again", again.buf, w.buf)
	if !bytes.Contains(w.buf, []byte{0x16, 0x03}) {
		t.Errorf("no parameter 3 in %x", w.buf)
	}
}
