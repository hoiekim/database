package embedded_test

import (
	"bytes"
	"context"
	"errors"
	"fmt"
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
	here, err := embedded.Open(path)
	if err != nil {
		return err
	}
	switch action {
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
		return out.String(), fmt.Errorf("%v: %s", err, errOut.String())
	}
	return out.String(), nil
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
	rows, err := db.Query(ctx, database.QueryTable("accounts"))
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
	_, err = db.Query(ctx, database.QueryTable("accounts"))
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
