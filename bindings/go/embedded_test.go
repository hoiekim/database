package embedded_test

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	embedded "github.com/hoiekim/database/bindings/go"
	database "github.com/hoiekim/database/clients/go"
	"github.com/hoiekim/database/clients/go/databasetest"
)

// What a directory held in this process does that a server does not: it
// is opened and closed by the application, one process at a time, and a
// client of it is the client of clients/go. That the client works on it,
// request by request, is the client's own suite, run here against it.

var ctx = context.Background()

// held is the tests of databasetest on a directory held in this process.
type held struct{ here *embedded.Embedded }

func (h held) Admin(t testing.TB) *database.Client {
	t.Helper()
	client, err := h.here.Admin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { client.Close() })
	return client
}

func (h held) Client(t testing.TB, name string, configure ...func(*database.Config)) *database.Client {
	t.Helper()
	settings := make([]embedded.Setting, len(configure))
	for i, change := range configure {
		settings[i] = change
	}
	client, err := h.here.Database(ctx, name, settings...)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { client.Close() })
	return client
}

func (held) Server() *databasetest.Server { return nil }

func TestTheClientsIntegrationSuite(t *testing.T) {
	here, err := embedded.Open(filepath.Join(t.TempDir(), "data"))
	must(t, err)
	t.Cleanup(func() { must(t, here.Close()) })
	databasetest.Run(t, held{here})
}

// ---------------------------------------------------------------------

// The environment that makes this test binary, run again, the other
// process of a test: what it does there is named by its value.
const (
	elsewhereVariable = "HOIE_DATABASE_TEST_ELSEWHERE"
	pathVariable      = "HOIE_DATABASE_TEST_PATH"
)

func TestMain(m *testing.M) {
	if action := os.Getenv(elsewhereVariable); action != "" {
		if err := act(action, os.Getenv(pathVariable)); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		os.Exit(0)
	}
	os.Exit(m.Run())
}

// act is what the other process does with the directory at path.
func act(action, path string) error {
	var options []embedded.Option
	switch action {
	case "planned", "unplanned":
		options = []embedded.Option{embedded.Plan(action == "planned"), embedded.SlowStatement(0)}
	case "quiet":
		options = []embedded.Option{embedded.Plan(true)}
	}
	here, err := embedded.Open(path, options...)
	if err != nil {
		return err
	}
	switch action {
	case "planned", "unplanned", "quiet":
		// Ten rows, and one of them queried by its key.
		db, err := here.Database(ctx, "shop")
		if err != nil {
			return err
		}
		if err := db.CreateTable(ctx, database.NewTable("items").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id")); err != nil {
			return err
		}
		for id := 1; id <= 10; id++ {
			if _, err := db.Insert(ctx, database.InsertInto("items").Set("id", id)); err != nil {
				return err
			}
		}
		if _, err := db.Query(ctx, database.QueryTable("items").Planned().Filter(database.Col("id").Eq(3))); err != nil {
			return err
		}
		return here.Close()
	case "open":
		return nil
	case "insert":
		// Then ends without closing, as a process that is killed ends,
		// with its client idle: an idle client keeps no process alive.
		db, err := here.Database(ctx, "shop")
		if err != nil {
			return err
		}
		_, err = db.Insert(ctx, database.InsertInto("accounts").Set("id", 2).Set("balance", 20))
		return err
	case "list":
		admin, err := here.Admin(ctx)
		if err != nil {
			return err
		}
		names, err := admin.Admin().ListDatabases(ctx)
		if err != nil {
			return err
		}
		fmt.Print(strings.Join(names, ","))
		return here.Close()
	}
	return fmt.Errorf("nothing to do for %q", action)
}

// elsewhere runs action in a process of its own on the directory at
// path: what it printed, and whether it failed. It fails the test if the
// process does not end of itself within a minute.
func elsewhere(t *testing.T, path, action string) (string, error) {
	t.Helper()
	out, _, err := elsewhereWithErrors(t, path, action)
	return out, err
}

// elsewhereWithErrors is elsewhere, with what the process wrote to its
// standard error.
func elsewhereWithErrors(t *testing.T, path, action string) (string, string, error) {
	t.Helper()
	run, cancel := context.WithTimeout(ctx, time.Minute)
	defer cancel()
	cmd := exec.CommandContext(run, os.Args[0])
	cmd.Env = append(os.Environ(), elsewhereVariable+"="+action, pathVariable+"="+path)
	var out, errOut bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errOut
	err := cmd.Run()
	if run.Err() != nil {
		t.Fatalf("the other process did not end: %v", run.Err())
	}
	if err != nil {
		return out.String(), errOut.String(), fmt.Errorf("%v: %s", err, errOut.String())
	}
	return out.String(), errOut.String(), nil
}

func must(t testing.TB, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

func code(t testing.TB, want database.ErrorCode, err error) *database.DbError {
	t.Helper()
	var e *database.DbError
	if !errors.As(err, &e) || e.Code != want {
		t.Fatalf("expected an error with the code %v, got %v", want, err)
	}
	return e
}

func same(t testing.TB, got, want any) {
	t.Helper()
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("got %#v, want %#v", got, want)
	}
}

func accounts() database.TableDef {
	return database.NewTable("accounts").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("balance", database.TypeInt)).PrimaryKey("id")
}

func balances(t testing.TB, db *database.Client) []any {
	t.Helper()
	rows, err := db.Query(ctx, database.QueryTable("accounts").Planned())
	must(t, err)
	return rows.Column("balance")
}

func directory(t *testing.T) string {
	return filepath.Join(t.TempDir(), "data")
}

func open(t *testing.T, path string) *embedded.Embedded {
	t.Helper()
	here, err := embedded.Open(path)
	must(t, err)
	return here
}

func TestAClientOfTheDirectoryIsTheClientOfClientsGoAndItsOwner(t *testing.T) {
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	db, err := here.Database(ctx, "shop")
	must(t, err)
	must(t, db.CreateTable(ctx, accounts()))
	_, err = db.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 10))
	must(t, err)
	must(t, db.Transaction(ctx, func(tx *database.Transaction) error {
		_, err := tx.Update(ctx, database.UpdateTable("accounts").Key(1).Set("balance", 11))
		return err
	}))
	same(t, balances(t, db), []any{int64(11)})

	// Whoever holds the directory is its administrator, with no password.
	client, err := here.Admin(ctx)
	must(t, err)
	admin := client.Admin()
	code(t, database.CodeInvalidRequest, admin.CreateDatabase(ctx, "other", ""))
	must(t, admin.CreateDatabase(ctx, "other", "other-password"))
	names, err := admin.ListDatabases(ctx)
	must(t, err)
	slices.Sort(names)
	same(t, names, []string{"other", "shop"})
	must(t, admin.DropDatabase(ctx, "other"))
	names, err = admin.ListDatabases(ctx)
	must(t, err)
	same(t, names, []string{"shop"})
	// A dump is a server's, streamed to a connection.
	_, err = admin.Dump(ctx, &bytes.Buffer{})
	if dump := code(t, database.CodeInvalidRequest, err); !strings.Contains(dump.Message, "database dump") {
		t.Fatalf("the refusal of a dump says %q", dump.Message)
	}
	// A name that cannot be a database's is refused as a server refuses it.
	_, err = here.Database(ctx, "no/such name")
	code(t, database.CodeInvalidRequest, err)
}

func TestWhatWasCommittedIsThereWhenTheDirectoryIsOpenedAgain(t *testing.T) {
	path := directory(t)
	here := open(t, path)
	db, err := here.Database(ctx, "shop")
	must(t, err)
	must(t, db.CreateTable(ctx, accounts()))
	_, err = db.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 10))
	must(t, err)
	must(t, here.Close())

	// Opened again after a clean close, in this process. Then written to
	// by another that ends without closing. The next opening replays the
	// log.
	here = open(t, path)
	db, err = here.Database(ctx, "shop")
	must(t, err)
	same(t, balances(t, db), []any{int64(10)})
	must(t, here.Close())
	_, err = elsewhere(t, path, "insert")
	must(t, err)
	here = open(t, path)
	db, err = here.Database(ctx, "shop")
	must(t, err)
	same(t, balances(t, db), []any{int64(10), int64(20)})
	must(t, here.Close())
}

func TestOneProcessHasTheDirectoryAtATime(t *testing.T) {
	path := directory(t)
	here := open(t, path)
	db, err := here.Database(ctx, "shop")
	must(t, err)
	db.Close()
	if _, err := embedded.Open(path); err == nil || !strings.Contains(err.Error(), "in use") {
		t.Fatalf("a directory held was opened again: %v", err)
	}
	if _, err := elsewhere(t, path, "open"); err == nil || !strings.Contains(err.Error(), "in use") {
		t.Fatalf("another process opened a directory held: %v", err)
	}
	must(t, here.Close())
	listed, err := elsewhere(t, path, "list")
	must(t, err)
	same(t, listed, "shop")
}

func TestClosingTheDirectoryEndsTheClientsMadeFromIt(t *testing.T) {
	here := open(t, directory(t))
	db, err := here.Database(ctx, "shop")
	must(t, err)
	must(t, db.Ping(ctx))
	must(t, here.Close())
	code(t, database.CodeUnavailable, db.Ping(ctx))
	_, err = here.Database(ctx, "shop")
	code(t, database.CodeUnavailable, err)
	must(t, here.Close())
}

func TestADatabaseThatWasDroppedIsGoneForThoseWhoHeldIt(t *testing.T) {
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	db, err := here.Database(ctx, "shop")
	must(t, err)
	must(t, db.CreateTable(ctx, accounts()))
	admin, err := here.Admin(ctx)
	must(t, err)
	must(t, admin.Admin().DropDatabase(ctx, "shop"))
	_, err = db.Query(ctx, database.QueryTable("accounts").Planned())
	code(t, database.CodeUnavailable, err)
	// Asked for again, it is a new one.
	again, err := here.Database(ctx, "shop")
	must(t, err)
	tables, err := again.Describe(ctx)
	must(t, err)
	same(t, len(tables), 0)
}

// A caller that stops waiting is not kept waiting, also without a
// deadline the library could have been given: the connection it was on
// is closed, and the client opens another for the next request.
func TestACallerThatStopsWaitingIsNotKeptWaiting(t *testing.T) {
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	db, err := here.Database(ctx, "shop", embedded.PoolSize(1))
	must(t, err)
	other, err := here.Database(ctx, "shop")
	must(t, err)
	guard, err := other.Lock(ctx, "held")
	must(t, err)
	// The lock is waited for in slices of a few seconds, each one call.
	waiting, cancel := context.WithCancel(ctx)
	defer time.AfterFunc(200*time.Millisecond, cancel).Stop()
	began := time.Now()
	_, err = db.Lock(waiting, "held")
	if took := time.Since(began); took > 2*time.Second {
		t.Fatalf("the caller was kept waiting %v", took)
	}
	if err == nil {
		t.Fatal("a lock held was taken")
	}
	must(t, guard.Unlock(ctx))
	must(t, db.Ping(ctx))
}

// A client asked for while the directory closes is either refused or
// ended with the rest: none is left open, holding the directory, once
// Close has returned.
func TestAClientMadeWhileTheDirectoryClosesIsEndedWithIt(t *testing.T) {
	path := directory(t)
	for round := range 20 {
		here := open(t, path)
		var made sync.WaitGroup
		type asked struct {
			db  *database.Client
			err error
		}
		answers := make(chan asked, 16)
		for range cap(answers) {
			made.Add(1)
			go func() {
				defer made.Done()
				db, err := here.Database(ctx, "shop")
				answers <- asked{db, err}
			}()
		}
		must(t, here.Close())
		made.Wait()
		close(answers)
		for got := range answers {
			if got.err != nil {
				code(t, database.CodeUnavailable, got.err)
			} else {
				code(t, database.CodeUnavailable, got.db.Ping(ctx))
			}
		}
		again, err := embedded.Open(path)
		if err != nil {
			t.Fatalf("round %d: the directory is still held after Close: %v", round, err)
		}
		must(t, again.Close())
	}
}

// A client dropped without being closed, with a transaction open on its
// connection, lets go of the directory once it is collected, as an
// Embedded dropped without Close does.
func TestAClientDroppedWithoutClosingLetsGoOfTheDirectory(t *testing.T) {
	path := directory(t)
	func() {
		here := open(t, path)
		db, err := here.Database(ctx, "shop")
		must(t, err)
		must(t, db.CreateTable(ctx, accounts()))
		tx, err := db.Begin(ctx)
		must(t, err)
		_, err = tx.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 10))
		must(t, err)
	}()
	deadline := time.Now().Add(30 * time.Second)
	for {
		runtime.GC()
		here, err := embedded.Open(path)
		if err == nil {
			db, err := here.Database(ctx, "shop")
			must(t, err)
			// The transaction never committed.
			same(t, len(balances(t, db)), 0)
			must(t, here.Close())
			return
		}
		if !strings.Contains(err.Error(), "in use") || time.Now().After(deadline) {
			t.Fatalf("the directory is still held: %v", err)
		}
		time.Sleep(10 * time.Millisecond)
	}
}

// numberBefore is the number in report right before after, on the line
// that begins with line.
func numberBefore(t testing.TB, report, line, after string) int64 {
	t.Helper()
	for _, l := range strings.Split(report, "\n") {
		if strings.HasPrefix(l, line) && strings.Contains(l, after) {
			words := strings.FieldsFunc(l[:strings.Index(l, after)], func(r rune) bool { return r == ' ' || r == ',' })
			var n int64
			if _, err := fmt.Sscan(words[len(words)-1], &n); err != nil {
				t.Fatalf("no number before %q in %q", after, l)
			}
			return n
		}
	}
	t.Fatalf("no line %s in %s", line, report)
	return 0
}

func TestADirectoryIsOpenedAsItsSettingsSay(t *testing.T) {
	for _, c := range []struct {
		cacheMB uint64
		sync    bool
	}{{3, false}, {5, true}} {
		dir := t.TempDir()
		archive := filepath.Join(dir, "archive")
		here, err := embedded.Open(filepath.Join(dir, "data"), embedded.CacheMB(c.cacheMB), embedded.Sync(c.sync),
			embedded.WriteLockWait(200*time.Millisecond), embedded.Archive(archive))
		must(t, err)
		db, err := here.Database(ctx, "shop")
		must(t, err)
		must(t, db.CreateTable(ctx, accounts()))
		stats := func() string {
			report, err := db.Admin().Stats(ctx)
			must(t, err)
			return report
		}
		before := numberBefore(t, stats(), "database shop:", "syncs of the log")
		for id := 1; id <= 5; id++ {
			_, err := db.Insert(ctx, database.InsertInto("accounts").Set("id", id).Set("balance", 0))
			must(t, err)
		}
		report := stats()
		same(t, numberBefore(t, report, "cache:", "pages"), int64(c.cacheMB*(1<<20)/8192))
		// Each of the five commits is synced, or none is.
		synced := numberBefore(t, report, "database shop:", "syncs of the log") - before
		if c.sync && synced < 5 || !c.sync && synced != 0 {
			t.Fatalf("%d syncs of the log for five commits, with sync %v", synced, c.sync)
		}
		if !strings.Contains(report, "\narchive of shop:") {
			t.Fatalf("no archive in %s", report)
		}
		// A write waits for the write lock as long as the directory says.
		tx, err := db.Begin(ctx)
		must(t, err)
		_, err = tx.Update(ctx, database.UpdateTable("accounts").Key(1).Set("balance", 1))
		must(t, err)
		other, err := here.Database(ctx, "shop")
		must(t, err)
		_, err = other.Insert(ctx, database.InsertInto("accounts").Set("id", 9).Set("balance", 0))
		waited := code(t, database.CodeLockTimeout, err)
		if !strings.Contains(waited.Message, "waited 200ms for the write lock") {
			t.Fatal(waited.Message)
		}
		must(t, tx.Rollback(ctx))
		must(t, here.Close())
		archived, err := os.ReadDir(archive)
		must(t, err)
		if len(archived) == 0 {
			t.Fatalf("nothing was archived in %s", archive)
		}
	}
	// Unless given, each setting is a server's.
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	admin, err := here.Admin(ctx)
	must(t, err)
	report, err := admin.Admin().Stats(ctx)
	must(t, err)
	same(t, numberBefore(t, report, "cache:", "pages"), int64(32*(1<<20)/8192))
}

func TestADirectoryLogsItsSlowStatementsAndPlansItsQueriesAsItsSettingsSay(t *testing.T) {
	query := func(action string) string {
		t.Helper()
		_, log, err := elsewhereWithErrors(t, directory(t), action)
		must(t, err)
		for _, line := range strings.Split(log, "\n") {
			if strings.HasPrefix(line, "database: slow:") && strings.Contains(line, "query") {
				return line
			}
		}
		t.Fatalf("no slow query in %s", log)
		return ""
	}
	// Planned, the query reads the one row its key names; not, the whole table.
	if line := query("planned"); !strings.Contains(line, "read 0 index entries and 1 rows; chose ") {
		t.Fatal(line)
	}
	if line := query("unplanned"); !strings.HasSuffix(line, "read 0 index entries and 10 rows") {
		t.Fatal(line)
	}
	_, log, err := elsewhereWithErrors(t, directory(t), "quiet")
	must(t, err)
	if strings.Contains(log, "database: slow:") {
		t.Fatal(log)
	}
}

func TestSettingsThatCannotBeAreRefusedBeforeAnythingIsOpened(t *testing.T) {
	path := directory(t)
	for _, c := range []struct {
		option embedded.Option
		why    string
	}{
		{embedded.WriteLockWait(-time.Second), "negative"},
		{embedded.SlowStatement(-time.Second), "negative"},
		{embedded.ArchiveEvery(-time.Second), "negative"},
		{embedded.Archive(""), "archive"},
		{embedded.ArchiveKeep(embedded.LongestArchiveKeep + time.Millisecond), "36500 days"},
		{embedded.CacheMB(math.MaxUint64), "more than this machine can address"},
		// The library refuses it too, as the same error.
		{embedded.UncheckedArchiveKeep(uint64((embedded.LongestArchiveKeep + time.Millisecond).Milliseconds())), "36500 days"},
	} {
		_, err := embedded.Open(path, c.option)
		refused := code(t, database.CodeInvalidRequest, err)
		if !strings.HasPrefix(refused.Message, "invalid setting of the directory: ") || !strings.Contains(refused.Message, c.why) {
			t.Fatal(refused.Message)
		}
	}
	if _, err := os.Stat(path); !os.IsNotExist(err) {
		t.Fatal("a directory was made for settings that were refused")
	}
}

// counted is a connection of the directory that counts the serial
// transactions it begins.
type counted struct {
	database.SerialTransport
	begun *[]time.Duration
}

func (c counted) BeginSerial(ctx context.Context, lockWait time.Duration) ([]byte, error) {
	*c.begun = append(*c.begun, lockWait)
	return c.SerialTransport.BeginSerial(ctx, lockWait)
}

func TestSerialBeginsASerialTransactionOnTheDirectorysConnection(t *testing.T) {
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	connect, err := embedded.ConnectorOf(here, "shop")
	must(t, err)
	var begun []time.Duration
	config := database.NewConfig("", 0, "shop", "")
	config.LockWait = 7 * time.Second
	config.Connector = func() (database.Transport, error) {
		t, err := connect()
		if err != nil {
			return nil, err
		}
		return counted{t.(database.SerialTransport), &begun}, nil
	}
	db, err := database.ConnectConfig(ctx, config)
	must(t, err)
	defer db.Close()
	must(t, db.CreateTable(ctx, accounts()))
	_, err = db.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 100))
	must(t, err)
	var seen int64
	must(t, db.Serial(ctx, func(tx *database.Transaction) error {
		row, _, err := tx.Get(ctx, "accounts", 1)
		if err != nil {
			return err
		}
		seen = row.Get("balance").(int64)
		_, err = tx.Update(ctx, database.UpdateTable("accounts").Key(1).Set("balance", database.Col("balance").Sub(30)))
		return err
	}))
	same(t, seen, int64(100))
	same(t, begun, []time.Duration{7 * time.Second})
	same(t, balances(t, db), []any{int64(70)})
	refused := errors.New("insufficient funds")
	err = db.Serial(ctx, func(tx *database.Transaction) error {
		if _, err := tx.Update(ctx, database.UpdateTable("accounts").Key(1).Set("balance", 0)); err != nil {
			return err
		}
		return refused
	})
	if !errors.Is(err, refused) {
		t.Fatal(err)
	}
	same(t, balances(t, db), []any{int64(70)})
	same(t, len(begun), 2)
}

// callsCounted is a connection of the directory that keeps the frames it
// is called with.
type callsCounted struct {
	database.Transport
	mu     *sync.Mutex
	frames *[][]byte
}

func (c callsCounted) Call(ctx context.Context, frame []byte) ([]byte, error) {
	c.mu.Lock()
	*c.frames = append(*c.frames, append([]byte(nil), frame...))
	c.mu.Unlock()
	return c.Transport.Call(ctx, frame)
}

// The database held here keeps no prepared statements: each execute of
// one is one call, carrying the statement whole.
func TestAPreparedStatementIsHandedWholeToTheDatabaseEachTimeItRuns(t *testing.T) {
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	setup, err := here.Database(ctx, "shop")
	must(t, err)
	must(t, setup.CreateTable(ctx, accounts()))
	_, err = setup.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 100))
	must(t, err)

	connect, err := embedded.ConnectorOf(here, "shop")
	must(t, err)
	var mu sync.Mutex
	var frames [][]byte
	config := database.NewConfig("", 0, "shop", "")
	config.PoolSize = 1
	config.Connector = func() (database.Transport, error) {
		t, err := connect()
		if err != nil {
			return nil, err
		}
		return callsCounted{t, &mu, &frames}, nil
	}
	db, err := database.ConnectConfig(ctx, config)
	must(t, err)
	defer db.Close()
	byID := database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)))
	mu.Lock()
	frames = nil // the greeting
	mu.Unlock()
	const n = 10
	for range n {
		rows, err := db.Execute(ctx, byID, 1)
		must(t, err)
		same(t, rows.Column("balance"), []any{int64(100)})
	}
	mu.Lock()
	defer mu.Unlock()
	same(t, len(frames), n)
	for i, frame := range frames {
		// After the frame's length and the timeout: the tag of a
		// prepared statement (19), its number, and 1 for the statement
		// whole after it.
		payload := frame[4:]
		_, k := binary.Uvarint(payload)
		payload = payload[k:]
		if payload[0] != 19 {
			t.Fatalf("call %d is a request of tag %d", i, payload[0])
		}
		_, k = binary.Uvarint(payload[1:])
		if payload[1+k] != 1 {
			t.Fatalf("call %d carries the statement by its number alone", i)
		}
	}
}

// OptimisticRuns is carried into the client's configuration: with 0 a
// transaction holds the write lock from its first statement, so that
// another writer waiting a short time for it times out.
func TestATransactionTakesTheWriteLockFromItsStartWithNoOptimisticRuns(t *testing.T) {
	here := open(t, directory(t))
	defer func() { must(t, here.Close()) }()
	other, err := here.Database(ctx, "shop", embedded.LockWait(50*time.Millisecond))
	must(t, err)
	must(t, other.CreateTable(ctx, accounts()))
	_, err = other.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 100))
	must(t, err)
	// While a transaction of db has read a row, the other writes
	// another row in a transaction of its own.
	beside := func(db *database.Client, id int) error {
		runs := 0
		var besideErr error
		err := db.Transaction(ctx, func(tx *database.Transaction) error {
			runs++
			if _, _, err := tx.Get(ctx, "accounts", 1); err != nil {
				return err
			}
			if runs == 1 {
				besideErr = other.Exclusive(ctx, func(tx *database.Transaction) error {
					_, err := tx.Insert(ctx, database.InsertInto("accounts").Set("id", id).Set("balance", 0))
					return err
				})
			}
			return nil
		})
		must(t, err)
		return besideErr
	}
	optimistic, err := here.Database(ctx, "shop")
	must(t, err)
	must(t, beside(optimistic, 2))
	locked, err := here.Database(ctx, "shop", embedded.OptimisticRuns(0))
	must(t, err)
	code(t, database.CodeLockTimeout, beside(locked, 3))
}
