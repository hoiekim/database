package databasetest

import (
	"context"
	"errors"
	"fmt"
	"sync"
	"time"

	database "github.com/hoiekim/database/clients/go"
)

// withAccounts is a test on a database with two accounts of 100.
func withAccounts(name string, run func(e *env)) test {
	return test{name, func(e *env) {
		e.must(e.db.CreateTable(ctx, database.NewTable("accounts").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("balance", database.TypeInt)).PrimaryKey("id")))
		e.rows(e.db.Insert(ctx, database.InsertInto("accounts").Columns("id", "balance").Values(1, 100).Values(2, 100)))
		run(e)
	}}
}

// balance is what an account holds, as db sees it.
func (e *env) balance(db database.Db, account int) int64 {
	e.Helper()
	return e.found(db.Get(ctx, "accounts", account)).Get("balance").(int64)
}

func setBalance(account int, to any) database.Update {
	return database.UpdateTable("accounts").Key(account).Set("balance", to)
}

// update runs an update and gives its error alone.
func update(db database.Db, u database.Update) error {
	_, err := db.Update(ctx, u)
	return err
}

var errChangedMyMind = errors.New("changed my mind")

var transactions = []test{
	withAccounts("CommitAndRollback", func(e *env) {
		db := e.db
		tx, err := db.Begin(ctx)
		e.must(err)
		e.must(update(tx, setBalance(1, 50)))
		e.same(e.balance(tx, 1), int64(50))
		// Nobody else sees it until the commit.
		e.same(e.balance(db, 1), int64(100))
		e.must(tx.Commit(ctx))
		e.same(e.balance(db, 1), int64(50))
		e.same(tx.Ended(), true)
		_, err = tx.Query(ctx, database.QueryTable("accounts").Planned())
		e.code(database.CodeTransactionAborted, err)
		e.code(database.CodeTransactionAborted, tx.Commit(ctx))

		// Work that returns an error is rolled back, and the error is returned.
		err = db.Transaction(ctx, func(tx *database.Transaction) error {
			if err := update(tx, setBalance(1, 0)); err != nil {
				return err
			}
			return errChangedMyMind
		})
		if !errors.Is(err, errChangedMyMind) {
			e.Fatalf("expected the work's own error, got %v", err)
		}
		e.same(e.balance(db, 1), int64(50))
		// So is work that panics, and the panic goes on.
		func() {
			defer func() {
				if recover() == nil {
					e.Fatal("the panic did not go on")
				}
			}()
			db.Exclusive(ctx, func(tx *database.Transaction) error {
				if err := update(tx, setBalance(1, 0)); err != nil {
					return err
				}
				panic("changed my mind")
			})
		}()
		e.same(e.balance(db, 1), int64(50))

		tx, err = db.Begin(ctx)
		e.must(err)
		e.must(update(tx, setBalance(1, 1)))
		e.must(tx.Rollback(ctx))
		e.same(e.balance(db, 1), int64(50))
		var affected uint64
		e.must(db.Exclusive(ctx, func(tx *database.Transaction) error {
			rows, err := tx.Update(ctx, setBalance(1, 60))
			if err == nil {
				affected = rows.Affected
			}
			return err
		}))
		e.same(affected, uint64(1))
		e.same(e.balance(db, 1), int64(60))
	}),
	// Against a server Serial is Exclusive; against a directory held in
	// this process (the package embedded) it begins a serial transaction,
	// and the same holds of it.
	withAccounts("SerialRunsItsWorkOnceAloneAndGivesTheCallerItsOutcome", func(e *env) {
		db := e.db
		runs := 0
		var seen int64
		e.must(db.Serial(ctx, func(tx *database.Transaction) error {
			runs++
			seen = e.balance(tx, 1)
			return update(tx, setBalance(1, seen-30))
		}))
		e.same([]int64{seen, int64(runs)}, []int64{100, 1})
		e.same(e.balance(db, 1), int64(70))
		// What work returns is the caller's, and nothing of it is written.
		err := db.Serial(ctx, func(tx *database.Transaction) error {
			if err := update(tx, setBalance(1, 0)); err != nil {
				return err
			}
			return errChangedMyMind
		})
		if !errors.Is(err, errChangedMyMind) {
			e.Fatalf("expected the work's own error, got %v", err)
		}
		e.same(e.balance(db, 1), int64(70))
		// A statement that fails fails the call, and the rest goes with it.
		e.code(database.CodeUniqueViolation, db.Serial(ctx, func(tx *database.Transaction) error {
			if err := update(tx, setBalance(2, 0)); err != nil {
				return err
			}
			_, err := tx.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 0))
			return err
		}))
		e.same(e.balance(db, 2), int64(100))
		// Work that ends the transaction itself: its rollback is kept, and
		// its error given.
		err = db.Serial(ctx, func(tx *database.Transaction) error {
			if err := update(tx, setBalance(2, 0)); err != nil {
				return err
			}
			if err := tx.Rollback(ctx); err != nil {
				return err
			}
			return errChangedMyMind
		})
		if !errors.Is(err, errChangedMyMind) {
			e.Fatalf("expected the work's own error, got %v", err)
		}
		e.same(e.balance(db, 2), int64(100))
		// The connection it ran on goes back to the pool holding nothing.
		var after int64
		e.must(db.Exclusive(ctx, func(tx *database.Transaction) error {
			after = e.balance(tx, 2)
			return nil
		}))
		e.same(after, int64(100))
	}),
	withAccounts("AFailedStatementEndsTheTransactionUnlessASavepointWasTaken", func(e *env) {
		db := e.db
		tx, err := db.Begin(ctx)
		e.must(err)
		e.must(update(tx, setBalance(1, 10)))
		e.must(tx.Savepoint(ctx, "before"))
		_, err = tx.Insert(ctx, database.InsertInto("accounts").Set("id", 1).Set("balance", 0))
		e.code(database.CodeUniqueViolation, err)
		_, err = tx.Query(ctx, database.QueryTable("accounts").Planned())
		e.code(database.CodeTransactionAborted, err)
		e.must(tx.RollbackTo(ctx, "before"))
		e.must(update(tx, setBalance(2, 20)))
		e.must(tx.Savepoint(ctx, "again"))
		e.must(update(tx, setBalance(2, 0)))
		e.must(tx.RollbackTo(ctx, "again"))
		e.must(tx.Release(ctx, "again"))
		e.must(tx.Commit(ctx))
		e.same([]int64{e.balance(db, 1), e.balance(db, 2)}, []int64{10, 20})

		tx, err = db.Begin(ctx)
		e.must(err)
		_, err = tx.Query(ctx, database.QueryTable("nothing").Planned())
		e.code(database.CodeNotFound, err)
		e.code(database.CodeTransactionAborted, tx.Commit(ctx))
		e.same(tx.Ended(), true)
	}),
	withAccounts("ATransactionThatConflictsIsRunAgain", func(e *env) {
		db := e.db
		other := e.h.Client(e, e.name)
		bump := setBalance(1, database.Col("balance").Add(1))

		// By hand: what this one read was changed by a commit made beside it.
		tx, err := db.BeginOptimistic(ctx)
		e.must(err)
		seen := e.balance(tx, 1)
		e.must(update(other, bump))
		e.must(update(tx, setBalance(1, seen-30)))
		e.same(tx.Conflicted(), false)
		e.code(database.CodeConflict, tx.Commit(ctx))
		e.same(tx.Conflicted(), true)
		e.same(e.balance(db, 1), int64(101))

		// Transaction does the running again by itself.
		var runs []int
		var available int64
		e.must(db.Transaction(ctx, func(tx *database.Transaction) error {
			runs = append(runs, len(runs))
			available = e.balance(tx, 1)
			if len(runs) == 1 {
				// Another writer gets in between the read and the write.
				e.must(update(other, bump))
			}
			if err := update(tx, setBalance(1, available-30)); err != nil {
				return err
			}
			return update(tx, setBalance(2, database.Col("balance").Add(30)))
		}))
		e.same(available, int64(102))
		e.same(runs, []int{0, 1})
		e.same([]int64{e.balance(db, 1), e.balance(db, 2)}, []int64{72, 130})

		// Beaten twice, the third run is the database's only writer: it
		// cannot conflict, and the other writer waits for it.
		runs = nil
		e.must(db.Transaction(ctx, func(tx *database.Transaction) error {
			runs = append(runs, len(runs))
			available := e.balance(tx, 1)
			if len(runs) <= 2 {
				e.must(update(other, bump))
			}
			return update(tx, setBalance(1, available-1))
		}))
		e.same(runs, []int{0, 1, 2})
		e.same(e.balance(db, 1), int64(73))

		// An error of the work's own is not a conflict: it is returned, once.
		runs = nil
		err = db.Transaction(ctx, func(tx *database.Transaction) error {
			runs = append(runs, 1)
			if err := update(tx, setBalance(2, 0)); err != nil {
				return err
			}
			return errChangedMyMind
		})
		if !errors.Is(err, errChangedMyMind) {
			e.Fatalf("expected the work's own error, got %v", err)
		}
		e.same(runs, []int{1})
		e.same(e.balance(db, 2), int64(130))
	}),
	withAccounts("ATransactionThatConflictsBeforeItsCommitIsRunAgain", func(e *env) {
		db := e.db
		other := e.h.Client(e, e.name)
		bump := setBalance(1, database.Col("balance").Add(1))

		// More than eight rows in one insert is more than the server does
		// twice: a transaction asked for it becomes the database's writer
		// there and then, running what it did again on the newest version.
		// If another commit has changed what it read, that fails with
		// CodeConflict at the insert, before any commit.
		many := func(start int) database.Insert {
			insert := database.InsertInto("accounts").Columns("id", "balance")
			for id := start; id < start+9; id++ {
				insert = insert.Values(id, 0)
			}
			return insert
		}

		tx, err := db.BeginOptimistic(ctx)
		e.must(err)
		e.balance(tx, 1)
		e.must(update(other, bump))
		_, err = tx.Insert(ctx, many(10))
		e.code(database.CodeConflict, err)
		e.same(tx.Conflicted(), true)
		e.code(database.CodeConflict, tx.Commit(ctx))

		// Transaction runs the work again when that happens.
		var runs []int
		e.must(db.Transaction(ctx, func(tx *database.Transaction) error {
			runs = append(runs, len(runs))
			available := e.balance(tx, 1)
			if len(runs) == 1 {
				e.must(update(other, bump))
			}
			if _, err := tx.Insert(ctx, many(10*len(runs))); err != nil {
				return err
			}
			return update(tx, setBalance(1, available-1))
		}))
		e.same(runs, []int{0, 1})
		e.same(e.balance(db, 1), int64(101))
		e.same(e.rows(db.Query(ctx, database.QueryTable("accounts").Planned().Filter(database.Col("id").Ge(10)))).Column("id"), ints(20, 21, 22, 23, 24, 25, 26, 27, 28))
	}),
	withAccounts("AReadingTransactionSeesOneMoment", func(e *env) {
		db := e.db
		tx, err := db.BeginRead(ctx)
		e.must(err)
		e.same(e.balance(tx, 1), int64(100))
		e.must(update(db, setBalance(1, 7)))
		e.rows(db.Insert(ctx, database.InsertInto("accounts").Set("id", 3).Set("balance", 1)))
		e.same(e.balance(tx, 1), int64(100))
		e.same(e.rows(tx.Query(ctx, database.QueryTable("accounts").Planned())).Len(), 2)
		e.code(database.CodeInvalidRequest, update(tx, setBalance(1, 0)))
		moment, err := tx.NowMicros(ctx)
		e.must(err)
		time.Sleep(10 * time.Millisecond)
		later, err := tx.NowMicros(ctx)
		e.must(err)
		e.same(later, moment)
		e.must(tx.Commit(ctx))
		e.same(e.balance(db, 1), int64(7))
		var total int64
		e.must(db.Read(ctx, func(tx *database.Transaction) error {
			rows, err := tx.Query(ctx, database.QueryTable("accounts").Planned())
			if err != nil {
				return err
			}
			for _, balance := range rows.Column("balance") {
				total += balance.(int64)
			}
			return nil
		}))
		e.same(total, int64(108))
	}),
	withAccounts("ManyGoroutinesShareThePool", func(e *env) {
		db := e.h.Client(e, e.name, func(c *database.Config) { c.PoolSize = 3 })
		errs := make(chan error, 8)
		var wg sync.WaitGroup
		for range 8 {
			wg.Add(1)
			go func() {
				defer wg.Done()
				for range 10 {
					err := db.Transaction(ctx, func(tx *database.Transaction) error {
						row, ok, err := tx.Get(ctx, "accounts", 2)
						if err != nil {
							return err
						}
						if !ok {
							return fmt.Errorf("the account is gone")
						}
						return update(tx, setBalance(2, row.Get("balance").(int64)+1))
					})
					if err != nil {
						errs <- err
						return
					}
				}
			}()
		}
		wg.Wait()
		close(errs)
		for err := range errs {
			e.Error(err)
		}
		e.same(e.balance(e.db, 2), int64(180))
	}),
}

// ------------------------------------------------------ locks and timeouts

var locksAndTimeouts = []test{
	withAccounts("ACallerAlreadyGoneSendsNothing", func(e *env) {
		gone, cancel := context.WithCancel(ctx)
		cancel()
		db := e.h.Client(e, e.name, func(c *database.Config) { c.PoolSize = 1 })
		_, err := db.Insert(gone, database.InsertInto("accounts").Set("id", 3).Set("balance", 300))
		e.code(database.CodeConnection, err)
		// Nor is the transaction's connection given up: it goes on, and
		// what was asked with the canceled ctx was never done.
		tx, err := db.Begin(ctx)
		e.must(err)
		_, err = tx.Update(gone, setBalance(1, 0))
		e.code(database.CodeConnection, err)
		_, err = tx.Query(gone, database.QueryTable("accounts").Planned())
		e.code(database.CodeConnection, err)
		e.must(update(tx, setBalance(2, 50)))
		e.must(tx.Commit(ctx))
		e.same(e.balance(db, 1), int64(100))
		e.same(e.balance(db, 2), int64(50))
		_, found, err := db.Get(ctx, "accounts", 3)
		e.must(err)
		e.same(found, false)
	}),
	{"ANamedLockIsHeldByOneAtATime", func(e *env) {
		db := e.db
		other := e.h.Client(e, e.name)
		guard, err := db.TryLock(ctx, "migrate")
		e.must(err)
		if guard == nil {
			e.Fatal("a lock nobody holds was not taken")
		}
		e.same(guard.Name(), "migrate")
		taken, err := other.TryLock(ctx, "migrate")
		e.must(err)
		if taken != nil {
			e.Fatal("a lock was taken twice")
		}
		elsewhere, err := other.TryLock(ctx, "something else")
		e.must(err)
		if elsewhere == nil {
			e.Fatal("another lock was not taken")
		}
		e.must(elsewhere.Unlock(ctx))

		type waited struct {
			took time.Duration
			err  error
		}
		done := make(chan waited, 1)
		go func() {
			began := time.Now()
			held, err := other.Lock(ctx, "migrate")
			if err == nil {
				took := time.Since(began)
				err = held.Unlock(ctx)
				done <- waited{took, err}
				return
			}
			done <- waited{err: err}
		}()
		time.Sleep(200 * time.Millisecond)
		select {
		case got := <-done:
			e.Fatalf("the lock was taken while it was held (%v)", got.err)
		default:
		}
		e.must(guard.Unlock(ctx))
		select {
		case got := <-done:
			e.must(got.err)
			if got.took < 150*time.Millisecond {
				e.Fatalf("the lock was waited for only %v", got.took)
			}
		case <-time.After(30 * time.Second):
			e.Fatal("the lock was not taken once given up")
		}
		again, err := db.Lock(ctx, "migrate")
		e.must(err)
		taken, err = other.TryLock(ctx, "migrate")
		e.must(err)
		if taken != nil {
			e.Fatal("a lock was taken twice")
		}
		e.must(again.Unlock(ctx))
	}},
	{"AStatementPastItsDeadlineIsStopped", func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, database.NewTable("big").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("text", database.TypeText)).PrimaryKey("id")))
		text := ""
		for range 40 {
			text += "lorem ipsum dolor sit amet "
		}
		for batch := range 8 {
			insert := database.InsertInto("big").Columns("id", "text")
			for n := range 500 {
				insert = insert.Values(batch*500+n, text)
			}
			e.rows(db.Insert(ctx, insert))
		}
		// Every row is read and matched against a pattern that never matches.
		never := database.Col("text").ILike("%a%b%c%d%e%f%g%h%zzz%")
		slow := database.QueryTable("big").Planned().Filter(never).Select("n", database.Count())
		quickest := time.Duration(1<<63 - 1)
		for range 3 {
			began := time.Now()
			e.same(e.row(db.QueryOne(ctx, slow)).Get("n"), int64(0))
			quickest = min(quickest, time.Since(began))
		}
		// The deadline must fall while the statement runs, however fast
		// the machine is.
		hurried := e.h.Client(e, e.name, func(c *database.Config) { c.StatementTimeout = max(quickest/8, time.Millisecond) })
		_, err := hurried.Query(ctx, slow)
		e.code(database.CodeTimeout, err)
		e.code(database.CodeTimeout, update(hurried, database.UpdateTable("big").Planned().Filter(never.Not()).Set("text", "x")))
		// The connection is still good, and nothing was changed.
		e.same(len(e.found(hurried.Get(ctx, "big", 1)).Get("text").(string)), 27*40)
	}},
}
