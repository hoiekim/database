package database

import (
	"bytes"
	"context"
	"encoding/hex"
	"fmt"
	"regexp"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"
)

// A transaction of a sharded database, on its shards, against a server
// played as the database and its shards.

// begunAt is the time a played shard begins a transaction at when it is
// given none.
const begunAt int64 = 1_700_000_000_000_000

// ticketOf is the ticket a played shard seals its part with: 16 bytes,
// each its number.
func ticketOf(shard byte) []byte { return bytes.Repeat([]byte{shard}, 16) }

// acrossServer is a server played as the sharded database test, of
// docs/PROTOCOL.md's map, and its shards. Each request after the greeting
// is noted as "<database> <request>", with what a transaction's requests
// carry: "shard begin at <time>", "shard commit <shard>:<ticket's first
// byte>,...", the kind of a begin and a savepoint's name. A request named
// in errors as "<database> <request>" is answered with that error, while
// it is there.
type acrossServer struct {
	*played
	mu     sync.Mutex
	log    []string
	errors map[string]ErrorCode
	// closing is the requests whose connection is closed in place of an
	// answer, as a server that lets the database go closes it: once each.
	closing map[string]bool
}

func newAcrossServer(t *testing.T) *acrossServer {
	t.Helper()
	s := &acrossServer{errors: map[string]ErrorCode{}, closing: map[string]bool{}}
	base := shardedServer(t)
	plays := base.answer
	s.played = base
	base.answer = func(req []byte, before int) [][]byte {
		base.mu.Lock()
		database := base.on[before]
		base.mu.Unlock()
		r := &reader{buf: req[1:]}
		names := map[uint8]string{reqBegin: "begin", reqCommit: "commit", reqRollback: "rollback", reqSavepoint: "savepoint", reqRollbackTo: "rollback_to", reqRelease: "release", reqQuery: "query", reqInsert: "insert", reqUpdate: "update", reqDelete: "delete", reqDescribe: "describe", reqPrepared: "prepared", reqBeginWith: "begin_with", reqBatch: "batch"}
		asked := names[req[0]]
		if req[0] == reqShard {
			asked = map[uint8]string{shardReadMap: "shard map", shardBegin: "shard begin", shardSeal: "shard seal", shardCommit: "shard commit", shardBeginWith: "shard begin_with"}[r.u8()]
		}
		noted := database + " " + asked
		within := ""
		switch asked {
		case "shard begin", "shard begin_with":
			if r.flag() {
				noted += fmt.Sprintf(" at %d", r.zigzag())
			}
		case "shard commit":
			var parts []string
			for range r.count() {
				parts = append(parts, fmt.Sprintf("%d:%d", r.varint(), r.blob()[0]))
			}
			noted += " " + strings.Join(parts, ",")
		case "begin", "begin_with":
			noted += " " + []string{"read", "exclusive", "optimistic"}[r.u8()]
		case "savepoint", "rollback_to", "release":
			noted += " " + r.text()
		}
		// Begun with a statement: the statement, as it would be alone.
		var statement []byte
		if asked == "begin_with" || (asked == "shard begin_with" && r.flag()) {
			if asked == "begin_with" {
				r.varint()
			}
			statement = r.buf[r.pos:]
			within = names[statement[0]]
			noted += " " + within
		}
		s.mu.Lock()
		s.log = append(s.log, noted)
		code, refused := s.errors[database+" "+asked]
		if !refused && within != "" {
			code, refused = s.errors[database+" "+within]
		}
		closing := s.closing[database+" "+asked]
		delete(s.closing, database+" "+asked)
		s.mu.Unlock()
		switch {
		case closing:
			return nil
		case refused:
			return [][]byte{errorAnswer(code)}
		case asked == "shard begin":
			w := &writer{}
			w.u8(resTime)
			w.zigzag(begunAt)
			return [][]byte{w.buf}
		case asked == "shard seal":
			w := &writer{}
			w.u8(resChunk)
			w.blob(ticketOf(database[len(database)-1] - '0'))
			return [][]byte{w.buf}
		case asked == "shard commit" || asked == "begin" || asked == "savepoint" || asked == "rollback_to" || asked == "release":
			return [][]byte{okAnswer}
		case asked == "shard begin_with":
			// The time and the shard's ticket, then the statement's answer.
			var answer [][]byte
			if statement != nil {
				if answer = plays(statement, before); answer[0][0] == resError {
					return answer
				}
			}
			w, t := &writer{}, &writer{}
			w.u8(resTime)
			w.zigzag(begunAt)
			t.u8(resChunk)
			t.blob(ticketOf(database[len(database)-1] - '0'))
			return append([][]byte{w.buf, t.buf}, answer...)
		}
		return plays(req, before)
	}
	return s
}

// noted is what was noted since it was last asked. What goes to every
// shard at once (a seal, an end, a savepoint) arrives in any order: each
// run of one such request is given in the order of the shards' numbers.
func (s *acrossServer) noted() []string {
	s.mu.Lock()
	defer s.mu.Unlock()
	log := s.log
	s.log = nil
	// The seals and the commit go at once too: the commit is put after
	// them.
	asked := func(line string) string {
		request := line[strings.Index(line, " ")+1:]
		if request == "shard seal" || strings.HasPrefix(request, "shard commit") {
			return "shard seal"
		}
		return request
	}
	for start := 0; start < len(log); {
		end := start + 1
		for end < len(log) && asked(log[end]) == asked(log[start]) {
			end++
		}
		slices.SortFunc(log[start:end], func(x, y string) int {
			if c := strings.Compare(asked(x), asked(y)); c != 0 {
				return c
			}
			if xc, yc := strings.Contains(x, "shard commit"), strings.Contains(y, "shard commit"); xc != yc {
				if xc {
					return 1
				}
				return -1
			}
			return strings.Compare(x, y)
		})
		start = end
	}
	return log
}

func (s *acrossServer) fail(key string, code ErrorCode) {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.errors[key] = code
}

func (s *acrossServer) clear() {
	s.mu.Lock()
	defer s.mu.Unlock()
	clear(s.errors)
}

func sameLog(t *testing.T, got []string, want ...string) {
	t.Helper()
	if !slices.Equal(got, want) {
		t.Errorf("sent\n%s\nnot\n%s", strings.Join(got, "\n"), strings.Join(want, "\n"))
	}
}

func refusedWith(t *testing.T, err error, code ErrorCode, pattern string) {
	t.Helper()
	if !isCode(err, code) {
		t.Fatalf("%v, not %v", err, code)
	}
	if pattern != "" && !regexp.MustCompile(pattern).MatchString(err.Error()) {
		t.Fatalf("%q says nothing of %q", err, pattern)
	}
}

// The shards of docs/PROTOCOL.md's map: inTwo's rows are in shard 2 and
// inOne's in shard 1, and those of inNone in neither.
var inNone = func() int64 {
	m, _ := parseShardMap(shopMap, nil)
	for c := int64(3); ; c++ {
		if k, _ := valueBytes(c); !slices.Contains([]uint32{1, 2}, func() uint32 { n, _ := m.shardOf(k); return n }()) {
			return c
		}
	}
}()

func TestATransactionBeginsOnEachShardItComesToAndCommitsOnOneThereAndOnSeveralThroughTheDatabase(t *testing.T) {
	ctx := context.Background()
	s := newAcrossServer(t)
	db := s.client(t)
	must := func(_ any, err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	at := fmt.Sprintf("at %d", begunAt)
	// Begun, it has been sent nowhere.
	tx, err := db.BeginOptimistic(ctx)
	must(nil, err)
	sameLog(t, s.noted())
	// Its first statement begins it on its shard, in the same round trip,
	// with no time: the one that shard answers is the transaction's clock.
	// Each further shard is begun at that time, and given the savepoints
	// that stand, oldest first, before anything else: then it is begun on
	// its own.
	must(tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
	must(nil, tx.Savepoint(ctx, "a"))
	must(nil, tx.Savepoint(ctx, "b"))
	must(nil, tx.Release(ctx, "b"))
	must(nil, tx.Savepoint(ctx, "c"))
	must(tx.Update(ctx, UpdateTable("orders").Key(inOne, 1).Set("n", 4)))
	// What any shard answers goes to one it is on already.
	must(tx.Query(ctx, QueryTable("items").Key(3)))
	must(nil, tx.RollbackTo(ctx, "a"))
	must(tx.Insert(ctx, InsertInto("orders").Set("customer", inTwo).Set("n", 2)))
	if !tx.spans() {
		t.Error("it does not span two shards")
	}
	// Each seals its part, and the database commits the parts by their tickets.
	must(nil, tx.Commit(ctx))
	sameLog(t, s.noted(),
		"test shard map", "test describe",
		"test--2 shard begin_with query", "test--2 savepoint a", "test--2 savepoint b", "test--2 release b", "test--2 savepoint c",
		"test--1 shard begin_with "+at, "test--1 savepoint a", "test--1 savepoint c", "test--1 update",
		"test--2 query", "test--1 rollback_to a", "test--2 rollback_to a", "test--2 insert",
		"test--1 shard seal", "test--2 shard seal", "test shard commit 2:2,1:1")
	// On one shard it is that shard's transaction, and commits there.
	must(nil, db.Transaction(ctx, func(tx *Transaction) error {
		_, err := tx.Query(ctx, QueryTable("orders").Key(inTwo, 1))
		return err
	}))
	sameLog(t, s.noted(), "test--2 shard begin_with query", "test--2 commit")
	// A transaction that sent nothing has nothing to end.
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	must(nil, tx.Commit(ctx))
	sameLog(t, s.noted())
	// Rolled back, on each shard; a later shard is begun with its first
	// statement at the first shard's time.
	both := func(tx *Transaction) {
		t.Helper()
		must(tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
		must(tx.Query(ctx, QueryTable("orders").Key(inOne, 1)))
	}
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	both(tx)
	must(nil, tx.Rollback(ctx))
	sameLog(t, s.noted(), "test--2 shard begin_with query", "test--1 shard begin_with "+at+" query", "test--1 rollback", "test--2 rollback")
	_, err = tx.Query(ctx, QueryTable("orders").Key(inTwo, 1))
	refusedWith(t, err, CodeTransactionAborted, "")
	// A reading transaction is begun with Begin on each shard, and
	// committed on each.
	tx, err = db.BeginRead(ctx)
	must(nil, err)
	both(tx)
	must(nil, tx.Commit(ctx))
	sameLog(t, s.noted(), "test--2 begin read", "test--2 query", "test--1 begin read", "test--1 query", "test--1 commit", "test--2 commit")

	// The database's answer to the commit is the transaction's.
	s.fail("test shard commit", CodeConflict)
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	both(tx)
	refusedWith(t, tx.Commit(ctx), CodeConflict, "")
	if !tx.Conflicted() {
		t.Error("the transaction is not taken to have conflicted")
	}
	s.clear()
	sameLog(t, s.noted()[2:], "test--1 shard seal", "test--2 shard seal", "test shard commit 2:2,1:1")
	// A shard that cannot seal its part: the seals and the commit go at
	// once, the one that could not seal is rolled back, and the seal's
	// error is the transaction's, whatever the database answered.
	s.fail("test--1 shard seal", CodeTransactionAborted)
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	both(tx)
	must(tx.Query(ctx, QueryTable("orders").Key(inNone, 1)))
	refusedWith(t, tx.Commit(ctx), CodeTransactionAborted, "")
	s.clear()
	log := s.noted()
	third := ""
	for _, line := range log[:3] {
		if on := strings.Fields(line)[0]; on != "test--1" && on != "test--2" {
			third = on
		}
	}
	// The rollback may come before another shard's seal: in any order.
	n := third[len(third)-1:]
	asked := []string{"test--1 shard seal", "test--2 shard seal", third + " shard seal", "test shard commit 2:2,1:1," + n + ":" + n, "test--1 rollback"}
	slices.Sort(asked)
	got := slices.Clone(log[3:])
	slices.Sort(got)
	sameLog(t, got, asked...)
}

func TestATransactionRefusesWhatItCannotRunOnItsShardsAndAfterAFailedStatementOnlyEnds(t *testing.T) {
	ctx := context.Background()
	s := newAcrossServer(t)
	db := s.client(t)
	must := func(_ any, err error) {
		t.Helper()
		if err != nil {
			t.Fatal(err)
		}
	}
	at := fmt.Sprintf("at %d", begunAt)
	// The only writer of one shard is not the only writer of two: the
	// second is refused before it is sent anything, and the transaction
	// can then only end, with nothing of it taking effect.
	tx, err := db.Begin(ctx)
	must(nil, err)
	must(tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
	_, err = tx.Query(ctx, QueryTable("orders").Key(inOne, 1))
	refusedWith(t, err, CodeSeveralShards, "one shard")
	_, err = tx.Query(ctx, QueryTable("orders").Key(inTwo, 1))
	refusedWith(t, err, CodeTransactionAborted, "")
	refusedWith(t, tx.Commit(ctx), CodeTransactionAborted, "")
	sameLog(t, s.noted(), "test shard map", "test describe", "test--2 begin_with exclusive query", "test--2 rollback")

	// A statement that names no one shard is refused before any shard
	// hears of it, and the transaction can then only be rolled back, or
	// back to a savepoint made before.
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	must(tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
	must(nil, tx.Savepoint(ctx, "s"))
	_, err = tx.Query(ctx, QueryTable("orders").Planned())
	refusedWith(t, err, CodeInvalidRequest, "names the shard key")
	_, err = tx.Query(ctx, QueryTable("orders").Key(inTwo, 1))
	refusedWith(t, err, CodeTransactionAborted, "")
	refusedWith(t, tx.Savepoint(ctx, "t"), CodeTransactionAborted, "")
	must(nil, tx.RollbackTo(ctx, "s"))
	must(tx.Query(ctx, QueryTable("orders").Key(inOne, 1)))
	refusedWith(t, tx.CreateTable(ctx, NewTable("t").Column(NewColumn("id", TypeInt)).PrimaryKey("id")), CodeInvalidRequest, "outside a transaction")
	refusedWith(t, tx.Commit(ctx), CodeTransactionAborted, "")
	sameLog(t, s.noted(), "test--2 shard begin_with query", "test--2 savepoint s", "test--2 rollback_to s",
		"test--1 shard begin_with "+at, "test--1 savepoint s", "test--1 query", "test--1 rollback", "test--2 rollback")
	// A statement a shard refuses does the same; in a transaction that
	// only reads, it leaves it reading.
	s.fail("test--2 update", CodeUniqueViolation)
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	_, err = tx.Update(ctx, UpdateTable("orders").Key(inTwo, 1).Set("n", 1))
	refusedWith(t, err, CodeUniqueViolation, "")
	refusedWith(t, tx.Commit(ctx), CodeTransactionAborted, "")
	tx, err = db.BeginRead(ctx)
	must(nil, err)
	_, err = tx.Update(ctx, UpdateTable("orders").Key(inTwo, 1).Set("n", 1))
	refusedWith(t, err, CodeUniqueViolation, "")
	must(tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
	must(nil, tx.Commit(ctx))
	s.clear()
	sameLog(t, s.noted(), "test--2 shard begin_with update", "test--2 rollback", "test--2 begin read", "test--2 update", "test--2 query", "test--2 commit")

	// A shard whose connection kept in the pool was closed by its server
	// (it was let go there, as a move does): the transaction is begun
	// there again on a new connection, and goes on.
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	must(tx.Query(ctx, QueryTable("orders").Key(inOne, 1)))
	must(nil, tx.Rollback(ctx))
	s.noted()
	s.mu.Lock()
	s.closing["test--1 shard begin_with"] = true
	s.mu.Unlock()
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	must(tx.Query(ctx, QueryTable("orders").Key(inOne, 1)))
	must(nil, tx.Commit(ctx))
	sameLog(t, s.noted(), "test--1 shard begin_with query", "test--1 shard begin_with query", "test--1 commit")
	// So does one begun on its own, where a savepoint stands.
	s.mu.Lock()
	s.closing["test--1 shard begin_with"] = true
	s.mu.Unlock()
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	must(nil, tx.Savepoint(ctx, "s"))
	must(tx.Query(ctx, QueryTable("orders").Key(inOne, 1)))
	must(nil, tx.Commit(ctx))
	sameLog(t, s.noted(), "test--1 shard begin_with", "test--1 shard begin_with", "test--1 savepoint s", "test--1 query", "test--1 commit")

	// A shard that says the map is old: the map is read again, and the
	// transaction conflicts, to be run again by the map as it is now.
	s.fail("test--1 query", CodeWrongShard)
	tx, err = db.BeginOptimistic(ctx)
	must(nil, err)
	must(tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)))
	_, err = tx.Query(ctx, QueryTable("orders").Key(inOne, 1))
	refusedWith(t, err, CodeConflict, "")
	if !tx.Conflicted() {
		t.Error("the transaction is not taken to have conflicted")
	}
	must(nil, tx.Rollback(ctx))
	s.clear()
	sameLog(t, s.noted(), "test--2 shard begin_with query", "test--1 shard begin_with "+at+" query", "test shard map", "test describe", "test--1 rollback", "test--2 rollback")
}

func TestTransactionRunsOneAcrossShardsAgainWhileItConflictsUpTo24RunsAndOneRefusedASecondShardBesideTheOthers(t *testing.T) {
	ctx := context.Background()
	s := newAcrossServer(t)
	s.fail("test shard commit", CodeConflict)
	db := s.client(t)
	runs := 0
	across := func(tx *Transaction) error {
		runs++
		if _, err := tx.Query(ctx, QueryTable("orders").Key(inTwo, 1)); err != nil {
			return err
		}
		_, err := tx.Query(ctx, QueryTable("orders").Key(inOne, 1))
		return err
	}
	count := func(log []string, f func(string) bool) int {
		n := 0
		for _, line := range log {
			if f(line) {
				n++
			}
		}
		return n
	}
	// Every run conflicts at its commit. One that came to two shards is
	// never run as the only writer: 24 runs, each beside the others.
	refusedWith(t, db.Transaction(ctx, across), CodeConflict, "")
	log := s.noted()
	exclusive := func(line string) bool { return strings.Contains(line, " exclusive") }
	if n, commits := count(log, exclusive), count(log, func(line string) bool { return line == "test shard commit 2:2,1:1" }); runs != 24 || n != 0 || commits != 24 {
		t.Errorf("%d runs, %d of them exclusive, %d commits", runs, n, commits)
	}
	// One that conflicts and stays on one shard goes on to the write lock.
	s.fail("test--2 commit", CodeConflict)
	runs = 0
	if err := db.Transaction(ctx, func(tx *Transaction) error {
		if runs++; runs == 3 {
			s.clear()
		}
		_, err := tx.Query(ctx, QueryTable("orders").Key(inTwo, 1))
		return err
	}); err != nil {
		t.Fatal(err)
	}
	if n := count(s.noted(), exclusive); runs != 3 || n != 1 {
		t.Errorf("%d runs, %d of them exclusive", runs, n)
	}
	// Begun as the only writer, it is refused the second shard and run
	// beside the others: then committed once the commits stop conflicting.
	s.fail("test shard commit", CodeConflict)
	writer := s.client(t, func(c *Config) { c.OptimisticRuns = 0 })
	runs = 0
	if err := writer.Transaction(ctx, func(tx *Transaction) error {
		if runs == 2 {
			s.clear()
		}
		return across(tx)
	}); err != nil {
		t.Fatal(err)
	}
	var ends []string
	for _, line := range s.noted() {
		if regexp.MustCompile("begin|commit|rollback|seal").MatchString(line) {
			ends = append(ends, line)
		}
	}
	at := fmt.Sprintf("at %d", begunAt)
	if runs != 3 {
		t.Errorf("%d runs", runs)
	}
	sameLog(t, ends,
		"test--2 begin_with exclusive query", "test--2 rollback",
		"test--2 shard begin_with query", "test--1 shard begin_with "+at+" query", "test--1 shard seal", "test--2 shard seal", "test shard commit 2:2,1:1",
		"test--2 shard begin_with query", "test--1 shard begin_with "+at+" query", "test--1 shard seal", "test--2 shard seal", "test shard commit 2:2,1:1")
}

// The requests of a transaction across shards are docs/PROTOCOL.md's
// bytes ("Requests of version 11, byte by byte").
func TestTheRequestsOfATransactionAcrossShardsAreTheDocumentsBytes(t *testing.T) {
	at := int64(1_700_000_000_000_000)
	tickets := []sealed{{0, []byte{1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16}}, {3, []byte{17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32}}}
	for _, c := range []struct {
		req  request
		want string
	}{
		{shardBeginRequest(nil), "17 06 00"},
		{shardBeginRequest(&at), "17 06 01 80 80 f2 81 83 89 85 06"},
		{shardSealRequest(), "17 07"},
		{shardCommitRequest(tickets), "17 08 02 00 10 01 02 03 04 05 06 07 08 09 0a 0b 0c 0d 0e 0f 10 03 10 11 12 13 14 15 16 17 18 19 1a 1b 1c 1d 1e 1f 20"},
	} {
		w := &writer{}
		putRequest(w, c.req)
		if got := hex.EncodeToString(w.buf); got != strings.ReplaceAll(c.want, " ", "") {
			t.Errorf("%s, not %s", got, c.want)
		}
	}
	// "Requests of version 12, byte by byte": a shard begun with its first
	// statement, prepared as 7 and sent by its number alone.
	statement := preparedRequest(&Prepared{id: 7, statement: plain(reqQuery)}, []any{1})
	for _, c := range []struct {
		req  request
		want string
	}{
		{shardBeginWithRequest(nil, &statement), "17 0d 00 01 13 07 00 01 03 02"},
		{shardBeginWithRequest(&at, &statement), "17 0d 01 80 80 f2 81 83 89 85 06 01 13 07 00 01 03 02"},
	} {
		w := &writer{omit: map[uint64]bool{7: true}}
		putRequest(w, c.req)
		if got := hex.EncodeToString(w.buf); got != strings.ReplaceAll(c.want, " ", "") {
			t.Errorf("%s, not %s", got, c.want)
		}
		if !slices.Equal(c.req.prepared, []uint64{7}) {
			t.Errorf("it holds the prepared statements %v", c.req.prepared)
		}
	}
	w := &writer{}
	putRequest(w, shardBeginWithRequest(nil, nil))
	if got := hex.EncodeToString(w.buf); got != "170d0000" {
		t.Errorf("begun with no statement: %s", got)
	}
}

// A transaction across shards whose database cannot be reached at its
// commit (here, its connections all taken until the wait is over) ends
// its part on each shard and gives their connections back: the next
// transaction has them.
func TestATransactionWhoseDatabaseCannotBeReachedAtItsCommitRollsBackOnEachShard(t *testing.T) {
	ctx := context.Background()
	s := newAcrossServer(t)
	// One connection to each shard: one not given back would be waited
	// for by the next transaction until its context is over.
	db := s.client(t, func(c *Config) { c.PoolSize = 1 })
	both := func(tx *Transaction) {
		t.Helper()
		for _, customer := range []int{inOne, inTwo} {
			if _, err := tx.Query(ctx, QueryTable("orders").Key(customer, 1)); err != nil {
				t.Fatal(err)
			}
		}
	}
	tx, err := db.BeginOptimistic(ctx)
	if err != nil {
		t.Fatal(err)
	}
	both(tx)
	s.noted()
	for range cap(db.pool.slots) {
		db.pool.slots <- struct{}{}
	}
	waiting, cancel := context.WithTimeout(ctx, 50*time.Millisecond)
	defer cancel()
	if err := tx.Commit(waiting); err == nil {
		t.Fatal("committed with no connection to the database")
	}
	for range cap(db.pool.slots) {
		<-db.pool.slots
	}
	// Its context over, each shard's part is ended by its connection
	// closing, which rolls it back there: nothing was sealed or committed.
	for _, line := range s.noted() {
		if strings.Contains(line, "seal") || strings.Contains(line, "commit") {
			t.Errorf("sent %q", line)
		}
	}
	next, cancelNext := context.WithTimeout(ctx, 2*time.Second)
	defer cancelNext()
	tx, err = db.BeginOptimistic(next)
	if err != nil {
		t.Fatal(err)
	}
	for _, customer := range []int{inOne, inTwo} {
		if _, err := tx.Query(next, QueryTable("orders").Key(customer, 1)); err != nil {
			t.Fatal(err)
		}
	}
	if err := tx.Commit(next); err != nil {
		t.Fatal(err)
	}
}
