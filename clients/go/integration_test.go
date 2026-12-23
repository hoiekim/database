package database_test

import (
	"context"
	"crypto"
	"crypto/rand"
	"crypto/rsa"
	"crypto/x509"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	database "github.com/hoiekim/database/clients/go"
	"github.com/hoiekim/database/clients/go/databasetest"
)

// This client against a real server: the tests of databasetest, and
// those that look inside the client at what it sent and read.

var ctx = context.Background()

// server is a server of the test's own. With DATABASE_TEST_EMBEDDED set
// there is none: the tests of databasetest then run against the database
// held in the test's process, in the module of bindings/go.
func server(t *testing.T, tls string) *databasetest.Server {
	if os.Getenv("DATABASE_TEST_EMBEDDED") != "" {
		t.Skip("with DATABASE_TEST_EMBEDDED there is no server: the tests run against the database held in the process with `go test ./...` in bindings/go")
	}
	return databasetest.NewServer(t, tls)
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func code(t *testing.T, want database.ErrorCode, err error) {
	t.Helper()
	var e *database.DbError
	if !errors.As(err, &e) || e.Code != want {
		t.Fatalf("expected an error with the code %v, got %v", want, err)
	}
}

func TestIntegration(t *testing.T) {
	databasetest.Run(t, server(t, ""))
}

// The summary index the suite makes on a server is the one of the golden
// vector, which the Rust client builds to the same bytes.
func TestTheSuitesSummaryIndexIsTheGoldenVectors(t *testing.T) {
	database.CreateIndexIsVector(t, "ddl.create_index.summary", "orders", databasetest.OrdersByTag(), true)
}

// frames sends a query on a connection of its own and reads its answer
// frame by frame.
func frames(t *testing.T, config database.Config, q database.Query) []database.Frame {
	t.Helper()
	conn, err := database.OpenRawConn(ctx, config)
	must(t, err)
	defer conn.Close()
	must(t, conn.SendQuery(ctx, q))
	var read []database.Frame
	for len(read) == 0 || read[len(read)-1].More {
		frame, err := conn.Receive(ctx)
		must(t, err)
		read = append(read, frame)
	}
	conn.Settle()
	return read
}

func TestAResultLargerThanAFrameIsSentInSeveralFrames(t *testing.T) {
	s := server(t, "")
	db := s.Client(t, "big")
	must(t, db.CreateTable(ctx, database.NewTable("big").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText)).PrimaryKey("id")))
	body := strings.Repeat("0123456789abcdef", 8192) // 128 KiB
	for start := 0; start < 48; start += 8 {
		insert := database.InsertInto("big").Columns("id", "body")
		for n := start; n < start+8; n++ {
			insert = insert.Values(n, fmt.Sprintf("%d:%s", n, body))
		}
		_, err := db.Insert(ctx, insert)
		must(t, err)
	}
	rows, err := db.Query(ctx, database.QueryTable("big").Planned())
	must(t, err)
	if rows.Len() != 48 {
		t.Fatalf("%d rows came back", rows.Len())
	}

	// On the wire it was several frames, all but the last marked so.
	read := frames(t, s.Config("big"), database.QueryTable("big").Planned())
	if len(read) < 2 {
		t.Fatalf("the answer came in %d frame", len(read))
	}
	total := 0
	for _, frame := range read {
		if !frame.IsRows || frame.Affected != 48 {
			t.Fatalf("a frame of the answer is %#v", frame)
		}
		total += frame.Rows
	}
	if total != 48 {
		t.Fatalf("the frames carry %d rows", total)
	}
}

func TestAConnectionLeftMidAnswerIsNotUsedAgain(t *testing.T) {
	s := server(t, "")
	s.Client(t, "left").Close()
	conn, err := database.OpenRawConn(ctx, s.Config("left"))
	must(t, err)
	defer conn.Close()
	must(t, conn.SendPing(ctx))
	code(t, database.CodeConnection, conn.CallPing(ctx))
}

func TestAPooledConnectionFromBeforeARestartIsReplaced(t *testing.T) {
	s := server(t, "")
	db := s.Client(t, "kept")
	must(t, db.CreateTable(ctx, database.NewTable("t").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id")))
	_, err := db.Insert(ctx, database.InsertInto("t").Set("id", 1))
	must(t, err)
	ids := func() []any {
		t.Helper()
		rows, err := db.Query(ctx, database.QueryTable("t").Planned())
		must(t, err)
		return rows.ColumnAt(0)
	}
	s.Restart(t)
	// The pooled connection is dead, and a client cannot know before it
	// tries: that request fails, and the next has a new connection.
	code(t, database.CodeConnection, db.Ping(ctx))
	if got := ids(); len(got) != 1 || got[0] != int64(1) {
		t.Fatalf("read %v", got)
	}
	// A connection that has sat idle is tried with a ping first, so its
	// caller sees nothing of the restart.
	s.Restart(t)
	if database.Idle(db) != 1 {
		t.Fatalf("%d connections are idle", database.Idle(db))
	}
	database.AgeIdle(db, time.Minute)
	if got := ids(); len(got) != 1 || got[0] != int64(1) {
		t.Fatalf("read %v", got)
	}
}

// R-O12, rule 17(d): with tls=on, a certificate for any use
// (anyExtendedKeyUsage), or one whose list of uses names none, is not one
// for a server, an authority vouches only for the names it may, and is
// asked its key but not its version or signature, as the Rust client
// reads them. The system's authorities are read once in a process, so
// the client connects in a process of its own, whose SSL_CERT_FILE is
// the authority here.
func TestWithTheSystemsAuthoritiesCertificatesAreReadAsTheRustClientReadsThem(t *testing.T) {
	if url := os.Getenv("DATABASE_TEST_SYSTEM_TLS_URL"); url != "" {
		db, err := database.Connect(ctx, url)
		must(t, err)
		defer db.Close()
		must(t, db.Ping(ctx))
		return
	}
	if runtime.GOOS == "darwin" || runtime.GOOS == "ios" || runtime.GOOS == "windows" {
		t.Skip("Go reads SSL_CERT_FILE only where it reads the system's authorities from files")
	}
	if os.Getenv("DATABASE_TEST_EMBEDDED") != "" {
		t.Skip("with DATABASE_TEST_EMBEDDED there is no server")
	}
	// connect is whether a client of the system's authorities, which
	// are authority alone, takes a server whose certificate is leaf, and
	// what it said.
	connect := func(authority, leaf *databasetest.Issued) (*databasetest.Server, string, error) {
		t.Helper()
		s := databasetest.NewServerServing(t, leaf.File, leaf.KeyFile)
		s.Client(t, "test").Close()
		child := exec.Command(os.Args[0], "-test.run=^"+t.Name()+"$", "-test.count=1", "-test.v")
		child.Env = append(os.Environ(),
			"SSL_CERT_FILE="+authority.File,
			"SSL_CERT_DIR="+t.TempDir(),
			"DATABASE_TEST_SYSTEM_TLS_URL="+databasetest.TLSURL(s, "localhost", "tls=on"))
		output, err := child.CombinedOutput()
		return s, string(output), err
	}
	authority := databasetest.IssueCertificate(t, nil, true)
	if _, output, err := connect(authority, databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageServerAuth)); err != nil {
		t.Fatalf("the system's authority was not taken: %v\n%s", err, output)
	}
	// A certificate for any use, or one whose list of uses names none.
	for _, leaf := range []*databasetest.Issued{
		databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageAny),
		databasetest.IssueCertificateWith(t, authority, false, databasetest.NoUses),
	} {
		s, output, err := connect(authority, leaf)
		refused := fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .*serverAuth", s.Port)
		if err == nil || !regexp.MustCompile(refused).MatchString(output) {
			t.Fatalf("a certificate not for a server was taken: %v\n%s", err, output)
		}
	}
	// An authority that may vouch only for names under example.test
	// does not vouch for localhost.
	limitNames := func(template *x509.Certificate) {
		template.PermittedDNSDomains = []string{".example.test"}
		template.PermittedDNSDomainsCritical = true
	}
	constrained := databasetest.IssueCertificateWith(t, nil, true, limitNames)
	s, output, err := connect(constrained, databasetest.IssueCertificate(t, constrained, false))
	refused := fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .", s.Port)
	if err == nil || !regexp.MustCompile(refused).MatchString(output) {
		t.Fatalf("a name the authority may not vouch for was taken: %v\n%s", err, output)
	}
	// The authority is not asked its version, nor how it signed itself.
	ecdsaSHA256, ecdsaSHA1 := "300a06082a8648ce3d040302", "300906072a8648ce3d0401"
	for _, unasked := range []*databasetest.Issued{
		databasetest.Resigned(t, authority, authority, ecdsaSHA256, crypto.SHA256, true),
		databasetest.Resigned(t, authority, authority, ecdsaSHA1, crypto.SHA1, false),
	} {
		if _, output, err := connect(unasked, databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageServerAuth)); err != nil {
			t.Fatalf("the system's authority was asked what the Rust client does not ask: %v\n%s", err, output)
		}
	}
	// Among the system's authorities, the server's own certificate is
	// one only where it issued itself, also beside the authority that
	// issued it (Go looks no further than a certificate the authorities
	// hold), and then not where it limits the names it may vouch for;
	// and an authority's key of 1024 bits, or of an even exponent, signs
	// nothing the Rust client takes.
	issued := databasetest.IssueCertificate(t, authority, false, x509.ExtKeyUsageServerAuth)
	bundle := filepath.Join(t.TempDir(), "bundle.pem")
	own, err := os.ReadFile(issued.File)
	must(t, err)
	authorities, err := os.ReadFile(authority.File)
	must(t, err)
	must(t, os.WriteFile(bundle, append(own, authorities...), 0o600))
	selfConstrained := databasetest.IssueCertificateWith(t, nil, false, limitNames, x509.ExtKeyUsageServerAuth)
	small, err := rsa.GenerateKey(rand.Reader, 1024)
	must(t, err)
	smallAuthority := databasetest.IssueCertificateKeyed(t, nil, true, small, nil)
	evenAuthority := databasetest.IssueCertificateKeyed(t, nil, true, databasetest.RSAKeyOfExponent(t, 2*65537), nil)
	among := "among the system's authorities, and did not issue itself: remove it from them, or give its authority as tls_ca"
	for _, refusal := range []struct {
		authority, leaf *databasetest.Issued
		why             string
	}{
		{issued, issued, among},
		{&databasetest.Issued{File: bundle}, issued, among},
		{selfConstrained, selfConstrained, "nameConstraints"},
		{smallAuthority, databasetest.IssueCertificate(t, smallAuthority, false, x509.ExtKeyUsageServerAuth), "a key that is not taken"},
		{evenAuthority, databasetest.IssueCertificate(t, evenAuthority, false, x509.ExtKeyUsageServerAuth), "a key that is not taken"},
	} {
		s, output, err := connect(refusal.authority, refusal.leaf)
		refused := fmt.Sprintf("the TLS handshake with the database at localhost:%d failed: .*%s", s.Port, refusal.why)
		if err == nil || !regexp.MustCompile(refused).MatchString(output) {
			t.Fatalf("what the Rust client refuses was taken (%s): %v\n%s", refusal.why, err, output)
		}
	}
}

// R-O12: everything a connection does, it does under TLS.
func TestAClientThatVerifiesTheServerRunsItsStatementsUnderTLS(t *testing.T) {
	s := server(t, "required")
	s.Client(t, "test").Close()
	ca := "tls_ca=" + databasetest.Escaped(databasetest.Fixture("ca.pem"))
	connect := func(target any) *database.Client {
		t.Helper()
		var db *database.Client
		var err error
		if url, isURL := target.(string); isURL {
			db, err = database.Connect(ctx, url)
		} else {
			db, err = database.ConnectConfig(ctx, target.(database.Config))
		}
		must(t, err)
		t.Cleanup(func() { db.Close() })
		return db
	}
	db := connect(databasetest.TLSURL(s, "localhost", ca))
	must(t, db.CreateTable(ctx, database.NewTable("notes").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText)).PrimaryKey("id")))
	// A result of several frames, each far larger than a TLS record, and
	// requests as large.
	body := strings.Repeat("y", 500_000)
	for n := range 12 {
		_, err := db.Insert(ctx, database.InsertInto("notes").Set("id", n).Set("body", fmt.Sprintf("%d:%s", n, body)))
		must(t, err)
	}
	rows, err := db.Query(ctx, database.QueryTable("notes").Planned())
	must(t, err)
	if rows.Len() != 12 {
		t.Fatalf("%d rows came back", rows.Len())
	}
	for _, row := range rows.All() {
		if row.Get("body") != fmt.Sprintf("%d:%s", row.Get("id"), body) {
			t.Fatalf("row %v came back changed", row.Get("id"))
		}
	}
	must(t, db.Transaction(ctx, func(tx *database.Transaction) error {
		row, err := tx.QueryOne(ctx, database.QueryTable("notes").Key(3))
		if err != nil {
			return err
		}
		_, err = tx.Update(ctx, database.UpdateTable("notes").Key(3).Set("body", row.Get("body").(string)[:4]+"!"))
		return err
	}))
	row, err := db.QueryOne(ctx, database.QueryTable("notes").Key(3))
	must(t, err)
	if row.Get("body") != "3:yy!" {
		t.Fatalf("the body is %q", row.Get("body"))
	}

	conn, err := database.OpenRawConn(ctx, s.Config("test"))
	must(t, err)
	if !conn.Secured() {
		t.Fatal("the connection is not under TLS")
	}
	conn.Close()
	if read := frames(t, s.Config("test"), database.QueryTable("notes").Planned()); len(read) < 2 {
		t.Fatalf("the answer came in %d frame", len(read))
	}

	// The certificate carries the loopback address too, and a name the
	// host is not reached by can be given.
	for _, target := range []any{
		databasetest.TLSURL(s, "127.0.0.1", ca),
		databasetest.TLSURL(s, "127.0.0.1", ca+"&tls_name=database.test"),
		func() database.Config {
			config := s.Config("test")
			config.Host = "localhost"
			config.TLS = &database.TLS{CA: databasetest.Fixture("ca.pem"), Name: "::1"}
			return config
		}(),
	} {
		rows, err := connect(target).Query(ctx, database.QueryTable("notes").Key(3))
		must(t, err)
		if rows.Len() != 1 {
			t.Fatalf("%d rows came back", rows.Len())
		}
	}
}

// A statement of a sharded database for one shard is sent straight to
// that shard, on a connection of the client's own to it, and reads and
// writes there what it would through the database; what names no one
// shard, and a transaction, go through the server the client is
// connected to.
func TestAStatementForOneShardGoesStraightToIt(t *testing.T) {
	// A server built without its cluster feature does not start as one
	// of a cluster: one that is not says so first.
	_, err := server(t, "").Admin(t).Admin().Hold(ctx, "nothing_here")
	if c, _ := database.CodeOf(err); c == database.CodeInvalidRequest && strings.Contains(err.Error(), "without `cluster`") {
		t.Skip("the server was built without `cluster`: cargo build -p hoie-database --features tls,cluster")
	}
	dir, err := os.MkdirTemp("", "dbgo-")
	must(t, err)
	t.Cleanup(func() { os.RemoveAll(dir) })
	must(t, os.Mkdir(filepath.Join(dir, "archive"), 0o755))
	node := databasetest.NewServerWith(t, "",
		"DATABASE_ARCHIVE="+filepath.Join(dir, "archive"),
		"DATABASE_CLUSTER="+filepath.Join(dir, "cluster"),
		"DATABASE_NODE=127.0.0.1:{port}",
		"DATABASE_IDLE_SECONDS=0")
	must(t, node.Admin(t).Admin().CreateShardedDatabase(ctx, "shop", databasetest.Password, 4))
	connect := func(name string) *database.Client {
		t.Helper()
		db, err := database.ConnectConfig(ctx, node.Config(name))
		must(t, err)
		t.Cleanup(func() { db.Close() })
		return db
	}
	shop := connect("shop")
	orders := database.NewTable("orders").
		Column(database.NewColumn("customer", database.TypeInt)).
		Column(database.NewColumn("n", database.TypeInt)).
		Column(database.NewColumn("item", database.TypeInt)).
		PrimaryKey("customer", "n")
	items := database.NewTable("items").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("price", database.TypeInt)).PrimaryKey("id")
	must(t, shop.CreateShardedTable(ctx, orders, "customer"))
	must(t, shop.CreateReferenceTable(ctx, items))
	_, err = shop.Insert(ctx, database.InsertInto("items").Columns("id", "price").Values(1, 5).Values(2, 7))
	must(t, err)

	// Customer 1 is in shard 2 of the four, and customer 2 in shard 1. A
	// query whose filter gives the shard key one value goes to its shard.
	rows, err := shop.Query(ctx, database.QueryTable("orders").Planned().Filter(database.Col("customer").Eq(1)))
	must(t, err)
	if got := database.ShardsReached(shop); rows.Len() != 0 || !slices.Equal(got, []uint32{2}) {
		t.Fatalf("%d rows, from the shards %v", rows.Len(), got)
	}
	item := func(customer, n int) any {
		t.Helper()
		row, found, err := shop.Get(ctx, "orders", customer, n)
		must(t, err)
		if !found {
			return nil
		}
		return row.Get("item")
	}
	for _, customer := range []int{1, 2} {
		_, err := shop.Insert(ctx, database.InsertInto("orders").Set("customer", customer).Set("n", 1).Set("item", customer*10))
		must(t, err)
	}
	_, err = shop.Update(ctx, database.UpdateTable("orders").Key(1, 1).Set("item", 11))
	must(t, err)
	_, err = shop.Batch(ctx, database.NewBatch().
		Add(database.UpdateTable("orders").Key(2, 1).Set("item", 21)).Expect(1).
		Add(database.InsertInto("orders").Set("customer", 2).Set("n", 2).Set("item", 22)))
	must(t, err)
	byKey := database.NewPrepared(database.QueryTable("orders").Key(database.Param(0), database.Param(1)))
	rows, err = shop.Execute(ctx, byKey, 2, 2)
	must(t, err)
	if got := rows.Column("item"); len(got) != 1 || got[0] != int64(22) {
		t.Fatalf("read %v", got)
	}
	if got := []any{item(1, 1), item(2, 1)}; got[0] != int64(11) || got[1] != int64(21) {
		t.Fatalf("read %v", got)
	}
	if got := database.ShardsReached(shop); !slices.Equal(got, []uint32{1, 2}) {
		t.Fatalf("the client reached the shards %v, not 1 and 2", got)
	}
	// Each shard holds what was sent to it.
	for shard, customer := range map[int]int64{1: 2, 2: 1} {
		rows, err := connect(fmt.Sprintf("shop--%d", shard)).Query(ctx, database.QueryTable("orders").Planned())
		must(t, err)
		for _, held := range rows.Column("customer") {
			if held != customer {
				t.Fatalf("shard %d holds the orders of customer %v", shard, held)
			}
		}
	}

	// A reference table is read on a shard, and a query of every shard
	// through the database.
	row, err := shop.QueryOne(ctx, database.QueryTable("items").Key(2))
	must(t, err)
	if row.Get("price") != int64(7) {
		t.Fatalf("read %v", row.Map())
	}
	if got := database.ShardsReached(shop); !slices.Equal(got, []uint32{0, 1, 2}) {
		t.Fatalf("the client reached the shards %v", got)
	}
	rows, err = shop.Query(ctx, database.QueryTable("orders").Planned())
	must(t, err)
	if rows.Len() != 3 {
		t.Fatalf("%d orders", rows.Len())
	}
	rows, err = shop.Query(ctx, database.QueryTable("orders").Planned().Filter(database.Col("customer").Eq(2)).OrderBy(database.Col("n")))
	must(t, err)
	if got := rows.Column("item"); len(got) != 2 || got[0] != int64(21) || got[1] != int64(22) {
		t.Fatalf("read %v", got)
	}
	// A transaction across the two shards, and a delete of one.
	must(t, shop.Transaction(ctx, func(tx *database.Transaction) error {
		for _, customer := range []int{1, 2} {
			if _, err := tx.Update(ctx, database.UpdateTable("orders").Key(customer, 1).Set("item", 30+customer)); err != nil {
				return err
			}
		}
		return nil
	}))
	deleted, err := shop.Delete(ctx, database.DeleteFrom("orders").Key(2, 2))
	must(t, err)
	if got := []any{deleted.Affected, item(1, 1), item(2, 1), item(2, 2)}; got[0] != uint64(1) || got[1] != int64(31) || got[2] != int64(32) || got[3] != nil {
		t.Fatalf("read %v", got)
	}
}

// counting is a forwarder to the server on port, which counts the
// requests each database is sent after the greeting.
type counting struct {
	port  int
	mu    sync.Mutex
	asked map[string]int
}

func newCounting(t *testing.T, port int) *counting {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	must(t, err)
	t.Cleanup(func() { listener.Close() })
	c := &counting{port: listener.Addr().(*net.TCPAddr).Port, asked: map[string]int{}}
	go func() {
		for {
			client, err := listener.Accept()
			if err != nil {
				return
			}
			upstream, err := net.Dial("tcp", fmt.Sprintf("127.0.0.1:%d", port))
			if err != nil {
				client.Close()
				continue
			}
			go func() {
				defer upstream.Close()
				io.Copy(client, upstream)
				client.Close()
			}()
			go func() {
				defer client.Close()
				defer upstream.Close()
				database := ""
				for {
					var length [4]byte
					if _, err := io.ReadFull(client, length[:]); err != nil {
						return
					}
					payload := make([]byte, binary.LittleEndian.Uint32(length[:]))
					if _, err := io.ReadFull(client, payload); err != nil {
						return
					}
					if database == "" {
						// The greeting: its timeout_ms, its tag, the
						// version, then the database after its length.
						_, n := binary.Uvarint(payload)
						size, m := binary.Uvarint(payload[n+5:])
						database = string(payload[n+5+m : n+5+m+int(size)])
					} else {
						c.mu.Lock()
						c.asked[database]++
						c.mu.Unlock()
					}
					if _, err := upstream.Write(append(length[:], payload...)); err != nil {
						return
					}
				}
			}()
		}
	}()
	return c
}

// of is how many requests each of the databases was sent.
func (c *counting) of(databases ...string) []int {
	c.mu.Lock()
	defer c.mu.Unlock()
	counts := make([]int, len(databases))
	for i, d := range databases {
		counts[i] = c.asked[d]
	}
	return counts
}

// A transaction of a sharded database is begun on each shard it comes to
// and its statements go straight to their shards; it commits on all of
// them or on none.
func TestATransactionsStatementsGoStraightToTheirShardsAndItCommitsOnAllOfThemOrOnNone(t *testing.T) {
	_, err := server(t, "").Admin(t).Admin().Hold(ctx, "nothing_here")
	if c, _ := database.CodeOf(err); c == database.CodeInvalidRequest && strings.Contains(err.Error(), "without `cluster`") {
		t.Skip("the server was built without `cluster`: cargo build -p hoie-database --features tls,cluster")
	}
	dir, err := os.MkdirTemp("", "dbgo-")
	must(t, err)
	t.Cleanup(func() { os.RemoveAll(dir) })
	must(t, os.Mkdir(filepath.Join(dir, "archive"), 0o755))
	node := databasetest.NewServerWith(t, "",
		"DATABASE_ARCHIVE="+filepath.Join(dir, "archive"),
		"DATABASE_CLUSTER="+filepath.Join(dir, "cluster"),
		"DATABASE_NODE=127.0.0.1:{port}",
		"DATABASE_IDLE_SECONDS=0")
	must(t, node.Admin(t).Admin().CreateShardedDatabase(ctx, "bank", databasetest.Password, 4))
	forwarder := newCounting(t, node.Port)
	config := node.Config("bank")
	config.Port = forwarder.port
	bank, err := database.ConnectConfig(ctx, config)
	must(t, err)
	t.Cleanup(func() { bank.Close() })
	must(t, bank.CreateShardedTable(ctx, database.NewTable("accounts").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("balance", database.TypeInt)).PrimaryKey("id"), "id"))
	must(t, bank.CreateReferenceTable(ctx, database.NewTable("items").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("price", database.TypeInt)).PrimaryKey("id")))
	_, err = bank.Insert(ctx, database.InsertInto("items").Set("id", 1).Set("price", 5))
	must(t, err)
	// Accounts 1, 2 and 9 are in shards 2, 1 and 0 of the four.
	const here, there, elsewhere = 1, 2, 9
	for _, id := range []int{here, there, elsewhere} {
		_, err := bank.Insert(ctx, database.InsertInto("accounts").Set("id", id).Set("balance", 100))
		must(t, err)
	}
	balance := func(db database.Db, id int) int64 {
		t.Helper()
		row, err := db.QueryOne(ctx, database.QueryTable("accounts").Key(id))
		must(t, err)
		return row.Get("balance").(int64)
	}
	balances := func() [2]int64 { return [2]int64{balance(bank, here), balance(bank, there)} }
	databases := []string{"bank", "bank--0", "bank--1", "bank--2"}
	since := func(before []int) []int {
		now := forwarder.of(databases...)
		for i := range now {
			now[i] -= before[i]
		}
		return now
	}
	update := func(db database.Db, id int, to any) error {
		_, err := db.Update(ctx, database.UpdateTable("accounts").Key(id).Set("balance", to))
		return err
	}
	same := func(got, want any) {
		t.Helper()
		if fmt.Sprint(got) != fmt.Sprint(want) {
			t.Fatalf("%v, not %v", got, want)
		}
	}

	// Read on two shards, written on two, committed on both. Each shard
	// is sent its statements alone, with the transaction's beginning and
	// its seal; the database, the commit of the two.
	before := forwarder.of(databases...)
	var moved int64
	must(t, bank.Transaction(ctx, func(tx *database.Transaction) error {
		from, to := balance(tx, here), balance(tx, there)
		item, err := tx.QueryOne(ctx, database.QueryTable("items").Key(1))
		if err != nil {
			return err
		}
		moved = item.Get("price").(int64)
		if err := update(tx, here, from-moved); err != nil {
			return err
		}
		if err := update(tx, there, to+moved); err != nil {
			return err
		}
		// It reads its own writes on each shard, and one clock on both.
		same([2]int64{balance(tx, here), balance(tx, there)}, [2]int64{95, 105})
		clock := func(id int) any {
			row, err := tx.QueryOne(ctx, database.QueryTable("accounts").Key(id).Select("at", database.Now()))
			must(t, err)
			return row.Get("at")
		}
		same(clock(here), clock(there))
		return nil
	}))
	// Shard 2: begin with a read, the item, an update, a read, the clock,
	// the seal. Shard 1: begin with a read, an update, a read, the clock,
	// the seal. The database: the commit.
	same(since(before), []int{1, 0, 5, 6})
	same([]any{moved, balances()}, []any{5, [2]int64{95, 105}})

	// What it read on one shard is changed by another's commit before it
	// commits: it conflicts as a whole, and its write on the other shard
	// is not made.
	tx, err := bank.BeginOptimistic(ctx)
	must(t, err)
	seen := balance(tx, there)
	must(t, update(tx, here, seen+1000))
	must(t, update(bank, there, 0))
	if c, _ := database.CodeOf(tx.Commit(ctx)); c != database.CodeConflict {
		t.Fatalf("the commit gave %v", c)
	}
	same(balances(), [2]int64{95, 0})
	// Rolled back, it leaves nothing on any shard, and the database
	// itself is asked nothing.
	before = forwarder.of(databases...)
	tx, err = bank.BeginOptimistic(ctx)
	must(t, err)
	must(t, update(tx, here, 1))
	must(t, update(tx, there, 1))
	must(t, tx.Rollback(ctx))
	same(since(before), []int{0, 0, 2, 2})
	same(balances(), [2]int64{95, 0})
	// A savepoint stands on every shard it comes to, before and after.
	tx, err = bank.BeginOptimistic(ctx)
	must(t, err)
	must(t, update(tx, here, 96))
	must(t, tx.Savepoint(ctx, "s"))
	must(t, update(tx, here, 1))
	must(t, update(tx, there, 1))
	must(t, tx.RollbackTo(ctx, "s"))
	must(t, update(tx, there, 2))
	must(t, tx.Commit(ctx))
	same(balances(), [2]int64{96, 2})

	// On one shard it is that shard's transaction, of any kind, and the
	// database itself hears nothing of it.
	before = forwarder.of(databases...)
	add := func(tx *database.Transaction) error { return update(tx, elsewhere, database.Col("balance").Add(1)) }
	must(t, bank.Transaction(ctx, add))
	must(t, bank.Exclusive(ctx, add))
	same(since(before), []int{0, 4, 0, 0})
	same(balance(bank, elsewhere), 102)
	code := func(err error, want database.ErrorCode, says string) {
		t.Helper()
		if c, _ := database.CodeOf(err); c != want || !strings.Contains(err.Error(), says) {
			t.Fatalf("%v, not %v saying %q", err, want, says)
		}
	}
	// The only writer of one shard is not the only writer of two.
	tx, err = bank.Begin(ctx)
	must(t, err)
	must(t, update(tx, here, 7))
	code(update(tx, there, 7), database.CodeSeveralShards, "one shard")
	// Committed regardless, nothing of it takes effect.
	code(tx.Commit(ctx), database.CodeTransactionAborted, "")
	same(balance(bank, here), 96)
	// A statement inside a transaction says which shard it is for.
	tx, err = bank.BeginOptimistic(ctx)
	must(t, err)
	_, err = tx.Update(ctx, database.UpdateTable("accounts").Planned().Filter(database.Col("balance").Gt(0)).Set("balance", 0))
	code(err, database.CodeInvalidRequest, "names the shard key")
	must(t, tx.Rollback(ctx))
	// After a statement that failed, only a rollback is left, and a
	// commit commits nothing.
	tx, err = bank.BeginOptimistic(ctx)
	must(t, err)
	must(t, update(tx, here, 1))
	must(t, update(tx, there, 1))
	_, err = tx.Insert(ctx, database.InsertInto("accounts").Set("id", there).Set("balance", 1))
	code(err, database.CodeUniqueViolation, "")
	code(update(tx, here, 2), database.CodeTransactionAborted, "")
	code(tx.Commit(ctx), database.CodeTransactionAborted, "")
	same([]any{balances(), balance(bank, elsewhere)}, []any{[2]int64{96, 2}, 102})
	// One that only reads reads each shard as it was when it came to it,
	// and a statement of it that is refused leaves it reading.
	tx, err = bank.BeginRead(ctx)
	must(t, err)
	same(balance(tx, here), 96)
	must(t, update(bank, here, 97))
	same(balance(tx, here), 96)
	if update(tx, here, 1) == nil {
		t.Fatal("a transaction that reads wrote")
	}
	same(balance(tx, there), 2)
	must(t, tx.Commit(ctx))
	// No shard was left holding the rows: the next transaction on them
	// commits at once.
	must(t, bank.Transaction(ctx, func(tx *database.Transaction) error {
		if err := update(tx, here, 90); err != nil {
			return err
		}
		return update(tx, there, 10)
	}))
	same(balances(), [2]int64{90, 10})
}
