package databasetest

import (
	"context"
	"errors"
	"strconv"
	"strings"
	"sync"
	"time"

	database "github.com/hoiekim/database/clients/go"
)

// Prepared statements, batches, transactions that begin with their first
// statement, explaining a query, and how often a transaction runs beside
// the other writers.

// withLedger is a test on a database with n accounts of balance each,
// numbered from 0, which may not go below 0, and a ledger of transfers.
func withLedger(name string, n int, balance int64, run func(e *env)) test {
	return test{name, func(e *env) {
		e.ledger(e.db, n, balance)
		run(e)
	}}
}

func (e *env) ledger(db *database.Client, n int, balance int64) {
	e.Helper()
	e.must(db.CreateTable(ctx, database.NewTable("accounts").
		Column(database.NewColumn("id", database.TypeInt)).
		Column(database.NewColumn("balance", database.TypeInt)).
		PrimaryKey("id").
		Check("not_negative", database.Col("balance").Ge(0))))
	e.must(db.CreateTable(ctx, database.NewTable("ledger").
		Column(database.NewColumn("id", database.TypeInt).AutoIncrement()).
		Column(database.NewColumn("from_id", database.TypeInt)).
		Column(database.NewColumn("to_id", database.TypeInt)).
		Column(database.NewColumn("amount", database.TypeInt)).
		PrimaryKey("id")))
	insert := database.InsertInto("accounts").Columns("id", "balance")
	for id := range n {
		insert = insert.Values(id, balance)
	}
	e.rows(db.Insert(ctx, insert))
}

// total is the money in every account.
func (e *env) total(db database.Db) int64 {
	e.Helper()
	return e.row(db.QueryOne(ctx, database.QueryTable("accounts").Planned().Select("total", database.Sum(database.Col("balance"))))).Get("total").(int64)
}

// oneConnection is a client on the test's database that keeps to one
// connection, so that what one request leaves on the connection the next
// one meets.
func (e *env) oneConnection(configure ...func(*database.Config)) *database.Client {
	return e.h.Client(e, e.name, append([]func(*database.Config){func(c *database.Config) { c.PoolSize = 1 }}, configure...)...)
}

// stat is a number from the server's counters: the first on the line
// that starts with label, or the nth after it.
func (e *env) stat(db *database.Client, label string, nth int) uint64 {
	e.Helper()
	stats, err := db.Admin().Stats(ctx)
	e.must(err)
	for _, line := range strings.Split(stats, "\n") {
		if !strings.HasPrefix(line, label) {
			continue
		}
		numbers := strings.FieldsFunc(line, func(r rune) bool { return r < '0' || r > '9' })
		n, err := strconv.ParseUint(numbers[nth], 10, 64)
		e.must(err)
		return n
	}
	e.Fatalf("no line %q in %q", label, stats)
	return 0
}

// requests is the requests the server has received, where there is a
// server to count them; -1 where there is none.
func (e *env) requests(db *database.Client) int64 {
	e.Helper()
	if e.h.Server() == nil {
		return -1
	}
	return int64(e.stat(db, "requests:", 0))
}

// ---------------------------------------------------------------- prepared

var prepared = []test{
	withLedger("APreparedStatementRunsAgainWithOtherValues", 5, 100, func(e *env) {
		db := e.db
		byID := database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)).Columns("balance"))
		for id := range 5 {
			e.same(e.row(e.rows(db.Execute(ctx, byID, id)).One()).Get("balance"), int64(100))
		}
		e.same(e.rows(db.Execute(ctx, byID, 99)).Len(), 0)

		// Every kind of statement, with values in keys, filters,
		// assignments and inserted rows.
		add := database.NewPrepared(database.InsertInto("accounts").Columns("id", "balance").Values(database.Param(0), database.Param(1)).Returning("id", "balance"))
		e.same(e.row(e.rows(db.Execute(ctx, add, 7, 70)).One()).Values(), []any{int64(7), int64(70)})
		credit := database.NewPrepared(database.UpdateTable("accounts").Key(database.Param(0)).Filter(database.Col("balance").Lt(database.Param(2))).Set("balance", database.Col("balance").Add(database.Param(1))).Returning("balance"))
		e.same(e.row(e.rows(db.Execute(ctx, credit, 7, 5, 1000)).One()).Get("balance"), int64(75))
		e.same(e.rows(db.Execute(ctx, credit, 7, 5, 10)).Affected, uint64(0))
		remove := database.NewPrepared(database.DeleteFrom("accounts").Key(database.Param(0)))
		e.same(e.rows(db.Execute(ctx, remove, 7)).Affected, uint64(1))
		e.same(e.rows(db.Execute(ctx, remove, 7)).Affected, uint64(0))

		// A value of the wrong kind is the error it would be if written
		// into the statement, and a constraint is named as usual.
		_, err := db.Execute(ctx, byID, "seven")
		e.code(database.CodeTypeMismatch, err)
		_, err = db.Execute(ctx, add, 1, 1)
		e.code(database.CodeUniqueViolation, err)
		_, err = db.Execute(ctx, add, 8, -1)
		e.same(e.code(database.CodeCheckViolation, err).Constraint, "not_negative")

		// Too few values is said so; a value nothing reads is ignored.
		_, err = db.Execute(ctx, credit, 1, 1)
		e.code(database.CodeInvalidRequest, err)
		e.same(e.rows(db.Execute(ctx, byID, 1, 2, 3)).Len(), 1)
		// A statement sent as it is has no values to read.
		_, err = db.Query(ctx, database.QueryTable("accounts").Key(database.Param(0)))
		e.code(database.CodeInvalidRequest, err)
		// Nor has a definition: a check is the same for every statement.
		e.code(database.CodeInvalidRequest, db.CreateTable(ctx, database.NewTable("t").Column(database.NewColumn("id", database.TypeInt)).PrimaryKey("id").Check("known", database.Col("id").Lt(database.Param(0)))))

		// What is not a prepared statement, or not a value, is refused
		// before anything is sent.
		for _, refused := range []error{
			func() error { _, err := db.Execute(ctx, nil); return err }(),
			func() error { _, err := db.Execute(ctx, &database.Prepared{}); return err }(),
			func() error { _, err := db.Execute(ctx, database.NewPrepared(nil)); return err }(),
			func() error { _, err := db.Execute(ctx, byID, time.Second); return err }(),
			func() error { _, err := db.Execute(ctx, byID, database.Col("id")); return err }(),
		} {
			if _, isDb := database.CodeOf(refused); refused == nil || isDb {
				e.Fatalf("expected an error of the client's own, got %v", refused)
			}
		}
		e.same(e.rows(db.Execute(ctx, byID, 1)).Len(), 1)
	}),

	withLedger("APreparedStatementTheServerLetGoIsSentAgain", 3, 100, func(e *env) {
		db := e.oneConnection()
		byID := database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)).Columns("balance"))
		e.same(e.rows(db.Execute(ctx, byID, 1)).Len(), 1)
		// A new connection is sent the statement again, without being
		// asked; so is another client's.
		db.Close()
		e.same(e.rows(db.Execute(ctx, byID, 0)).Len(), 1)
		e.same(e.rows(e.db.Execute(ctx, byID, 0)).Len(), 1)

		// A connection keeps 256. Past that the ones used longest ago
		// make way, and are sent again when next used: nothing the
		// caller sees.
		many := make([]*database.Prepared, 300)
		for n := range many {
			many[n] = database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)).Select("n", database.Val(n)))
		}
		for round := range 2 {
			for n, p := range many {
				e.same(e.row(e.rows(db.Execute(ctx, p, 1)).One()).Get("n"), int64(n))
			}
			if e.rows(db.Execute(ctx, byID, 1)).Len() != 1 {
				e.Fatalf("round %d: the first statement was not found", round)
			}
		}

		// What a server cannot keep is refused, and nothing is kept in
		// its place: the connection is as usable as before. The database
		// held in the process keeps no statements, being handed them, so
		// there it runs.
		pad := strings.Repeat("x", 70_000)
		huge := database.NewPrepared(database.QueryTable("accounts").Planned().Select("pad", database.Val(pad)))
		if e.h.Server() == nil {
			rows := e.rows(db.Execute(ctx, huge))
			e.same(rows.Column("pad"), []any{pad, pad, pad})
			return
		}
		_, err := db.Execute(ctx, huge)
		e.code(database.CodeInvalidRequest, err)
		_, err = db.Execute(ctx, huge)
		e.code(database.CodeInvalidRequest, err)
		e.same(e.rows(db.Execute(ctx, byID, 1)).Len(), 1)
	}),

	withLedger("PreparedStatementsRunInEveryKindOfTransaction", 4, 100, func(e *env) {
		db := e.db
		read := database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)).Columns("balance"))
		add := database.NewPrepared(database.UpdateTable("accounts").Key(database.Param(0)).Set("balance", database.Col("balance").Add(database.Param(1))))
		log := database.NewPrepared(database.InsertInto("ledger").Columns("from_id", "to_id", "amount").Values(database.Param(0), database.Param(1), database.Param(2)).Returning("id"))
		balanceOf := func(tx database.Db, id int) int64 {
			return e.row(e.rows(tx.Execute(ctx, read, id)).One()).Get("balance").(int64)
		}
		// The first statement of a transaction, and later ones.
		work := func(tx *database.Transaction) error {
			before := balanceOf(tx, 0)
			e.rows(tx.Execute(ctx, add, 0, -10))
			e.rows(tx.Execute(ctx, add, 1, 10))
			e.rows(tx.Execute(ctx, log, 0, 1, 10))
			e.same(balanceOf(tx, 0), before-10)
			return nil
		}
		e.must(db.Transaction(ctx, work))
		e.must(db.Exclusive(ctx, work))
		e.same([]int64{e.balance(db, 0), e.balance(db, 1)}, []int64{80, 120})
		e.must(db.Read(ctx, func(tx *database.Transaction) error {
			e.same(balanceOf(tx, 1), int64(120))
			return nil
		}))

		// A transaction that ran beside another writer is run again by
		// the server with the values each statement had, and what it
		// drew: the ledger's number it was told is the number stored.
		tx, err := db.BeginOptimistic(ctx)
		e.must(err)
		e.rows(tx.Execute(ctx, add, 2, -1))
		told := e.row(e.rows(tx.Execute(ctx, log, 2, 3, 1)).One()).Get("id")
		e.rows(db.Execute(ctx, add, 3, 1000))
		e.rows(tx.Execute(ctx, add, 3, 1))
		e.must(tx.Commit(ctx))
		e.same([]int64{e.balance(db, 2), e.balance(db, 3)}, []int64{99, 1101})
		e.same(e.row(db.QueryOne(ctx, database.QueryTable("ledger").Planned().Filter(database.Col("from_id").Eq(2)))).Get("id"), told)

		// And one that read what the other changed conflicts, as ever.
		tx, err = db.BeginOptimistic(ctx)
		e.must(err)
		seen := balanceOf(tx, 3)
		e.rows(db.Execute(ctx, add, 3, 1))
		e.rows(tx.Execute(ctx, add, 2, seen))
		e.code(database.CodeConflict, tx.Commit(ctx))
		e.same(e.balance(db, 2), int64(99))
	}),

	withLedger("AStatementTheServerLetGoIsSentAgainAsATransactionBegins", 2, 100, func(e *env) {
		db := e.oneConnection()
		credit := database.NewPrepared(database.UpdateTable("accounts").Key(database.Param(0)).Set("balance", database.Col("balance").Add(database.Param(1))))
		e.rows(db.Execute(ctx, credit, 0, 1))
		// Enough other statements that the connection lets that one go.
		for n := range 300 {
			e.rows(db.Execute(ctx, database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)).Select("n", database.Val(n))), 0))
		}
		for _, kind := range []string{"transaction", "exclusive"} {
			work := func(tx *database.Transaction) error {
				if _, err := tx.Execute(ctx, credit, 0, 1); err != nil {
					return err
				}
				_, err := tx.Execute(ctx, credit, 1, 1)
				return err
			}
			if kind == "transaction" {
				e.must(db.Transaction(ctx, work))
			} else {
				e.must(db.Exclusive(ctx, work))
				for n := range 300 {
					e.rows(db.Execute(ctx, database.NewPrepared(database.QueryTable("accounts").Key(database.Param(0)).Select("n", database.Val(n))), 0))
				}
			}
		}
		e.same([]int64{e.balance(db, 0), e.balance(db, 1)}, []int64{103, 102})
		// Nothing was left open by the request that was refused and
		// sent again.
		tx, err := db.Begin(ctx)
		e.must(err)
		e.must(tx.Commit(ctx))
	}),
}

// ----------------------------------------------------------------- batches

func transfer(from, to, amount int) database.Batch {
	return database.NewBatch().
		Add(database.UpdateTable("accounts").Key(from).Filter(database.Col("balance").Ge(amount)).Set("balance", database.Col("balance").Sub(amount))).
		Expect(1).
		Add(database.UpdateTable("accounts").Key(to).Set("balance", database.Col("balance").Add(amount))).
		Expect(1).
		Add(database.InsertInto("ledger").Set("from_id", from).Set("to_id", to).Set("amount", amount).Returning("id"))
}

var batches = []test{
	withLedger("ABatchIsOneTransactionInOneRequest", 3, 100, func(e *env) {
		db := e.oneConnection()
		before := e.requests(db)
		answers, err := db.Batch(ctx, transfer(0, 1, 30))
		e.must(err)
		if before >= 0 {
			// One request for the three statements, and one to ask how many.
			e.same(e.requests(db), before+2)
		}
		e.same(len(answers), 3)
		e.same([]uint64{answers[0].Affected, answers[1].Affected, answers[2].Affected}, []uint64{1, 1, 1})
		first, _ := answers[2].First()
		e.same(first.Get("id"), int64(1))
		e.same([]int64{e.balance(db, 0), e.balance(db, 1)}, []int64{70, 130})

		// A statement that does not affect the rows it must ends the
		// batch, and what ran before it is undone.
		_, err = db.Batch(ctx, transfer(0, 1, 500))
		e.code(database.CodeUnmet, err)
		_, err = db.Batch(ctx, transfer(1, 99, 10))
		e.contains(e.code(database.CodeUnmet, err).Message, "statement 2")
		e.same([]int64{e.balance(db, 0), e.balance(db, 1)}, []int64{70, 130})

		// So does one that fails, with the error it would give alone.
		_, err = db.Batch(ctx, database.NewBatch().
			Add(setBalance(0, 0)).
			Add(database.InsertInto("accounts").Set("id", 1).Set("balance", 5)).
			Add(setBalance(2, 0)))
		e.same(e.code(database.CodeUniqueViolation, err).Constraint, database.Primary)
		_, err = db.Batch(ctx, database.NewBatch().Add(setBalance(2, 1)).Add(setBalance(0, database.Col("balance").Sub(1000))))
		e.same(e.code(database.CodeCheckViolation, err).Constraint, "not_negative")
		e.same([]int64{e.balance(db, 0), e.balance(db, 2)}, []int64{70, 100})
		e.same(e.rows(db.Query(ctx, database.QueryTable("ledger").Planned())).Len(), 1)

		// Statements see what those before them did; results come in
		// order.
		answers, err = db.Batch(ctx, database.NewBatch().
			Add(database.InsertInto("accounts").Set("id", 10).Set("balance", 1)).
			Add(database.QueryTable("accounts").Key(10).Columns("balance")).
			Expect(1).
			Add(database.DeleteFrom("accounts").Key(10).Returning("id")).
			Add(database.QueryTable("accounts").Key(10)))
		e.must(err)
		read, _ := answers[1].First()
		e.same(read.Get("balance"), int64(1))
		e.same([]int{answers[2].Len(), answers[3].Len()}, []int{1, 0})

		// Prepared statements in a batch: sent the first time, named
		// after.
		credit := database.NewPrepared(database.UpdateTable("accounts").Key(database.Param(0)).Set("balance", database.Col("balance").Add(database.Param(1))))
		for range 3 {
			answers, err := db.Batch(ctx, database.NewBatch().AddPrepared(credit, 0, 1).Expect(1).AddPrepared(credit, 1, -1).Expect(1))
			e.must(err)
			e.same(len(answers), 2)
		}
		e.same([]int64{e.balance(db, 0), e.balance(db, 1)}, []int64{73, 127})

		// No statements, no request; Expect on none does nothing.
		before = e.requests(db)
		answers, err = db.Batch(ctx, database.NewBatch().Expect(1))
		e.must(err)
		e.same(len(answers), 0)
		if before >= 0 {
			e.same(e.requests(db), before+1)
		}
		// A statement that is missing is refused before anything is sent.
		if _, err := db.Batch(ctx, database.NewBatch().Add(setBalance(0, 0)).Add(nil)); err == nil {
			e.Fatal("a batch with a missing statement was sent")
		}
		e.same(e.total(db), int64(300))
	}),

	{"ABatchOfQueriesReadsOneMomentAndLargeResultsComeWhole", func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, database.NewTable("notes").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("body", database.TypeText)).PrimaryKey("id")))
		// Results of several megabytes each, which travel as several frames.
		body := strings.Repeat("x", 100_000)
		for chunk := range 4 {
			insert := database.InsertInto("notes").Columns("id", "body")
			for id := chunk * 25; id < (chunk+1)*25; id++ {
				insert = insert.Values(id, body)
			}
			e.rows(db.Insert(ctx, insert))
		}
		answers, err := db.Batch(ctx, database.NewBatch().
			Add(database.QueryTable("notes").Planned()).
			Add(database.QueryTable("notes").Planned().Select("n", database.Count())).
			Expect(1).
			Add(database.QueryTable("notes").Planned().Reverse().Limit(60)))
		e.must(err)
		e.same([]int{answers[0].Len(), answers[2].Len()}, []int{100, 60})
		e.same(answers[1].At(0).Get("n"), int64(100))
		e.same(answers[2].At(0).Get("id"), int64(99))
		for _, row := range answers[0].All() {
			e.same(len(row.Get("body").(string)), 100_000)
		}
		// The same with a write among them.
		answers, err = db.Batch(ctx, database.NewBatch().Add(database.QueryTable("notes").Planned()).Add(database.DeleteFrom("notes").Key(0)).Add(database.QueryTable("notes").Planned()))
		e.must(err)
		e.same([]any{answers[0].Len(), answers[1].Affected, answers[2].Len()}, []any{100, uint64(1), 99})
	}},

	withLedger("BatchesFromManyConnectionsNeverLoseOrMakeMoney", 8, 50, func(e *env) {
		debit := database.NewPrepared(database.UpdateTable("accounts").Key(database.Param(0)).Filter(database.Col("balance").Ge(database.Param(1))).Set("balance", database.Col("balance").Sub(database.Param(1))))
		credit := database.NewPrepared(database.UpdateTable("accounts").Key(database.Param(0)).Set("balance", database.Col("balance").Add(database.Param(1))))
		var mu sync.Mutex
		var done, refused int64
		var failed error
		var wg sync.WaitGroup
		for worker := range 8 {
			db := e.h.Client(e, e.name)
			wg.Add(1)
			go func() {
				defer wg.Done()
				for n := range 150 {
					from, to, amount := (worker+n)%8, (worker*3+n*5+1)%8, 1+n%40
					if from == to {
						continue
					}
					_, err := db.Batch(ctx, database.NewBatch().
						AddPrepared(debit, from, amount).Expect(1).
						AddPrepared(credit, to, amount).Expect(1).
						Add(database.InsertInto("ledger").Set("from_id", from).Set("to_id", to).Set("amount", amount)))
					mu.Lock()
					switch code, _ := database.CodeOf(err); {
					case err == nil:
						done++
					case code == database.CodeUnmet:
						refused++
					default:
						failed = errors.Join(failed, err)
					}
					mu.Unlock()
				}
			}()
		}
		wg.Wait()
		e.must(failed)
		if done == 0 || refused == 0 {
			e.Fatalf("%d done, %d refused: the test means to see both", done, refused)
		}
		e.same(e.total(e.db), int64(8*50))
		// A transfer is in the ledger exactly when it happened.
		e.same(e.row(e.db.QueryOne(ctx, database.QueryTable("ledger").Planned().Select("n", database.Count()))).Get("n"), done)
		lowest := e.row(e.db.QueryOne(ctx, database.QueryTable("accounts").Planned().Select("low", database.Min(database.Col("balance"))))).Get("low").(int64)
		if lowest < 0 {
			e.Fatalf("an account went below 0: %d", lowest)
		}
	}),
}

// ------------------------------------------- transactions that begin later

var firstStatements = []test{
	withLedger("ATransactionBeginsWithItsFirstStatement", 3, 100, func(e *env) {
		db := e.oneConnection()
		// Two statements are three requests: the first brings the begin.
		before := e.requests(db)
		e.must(db.Transaction(ctx, func(tx *database.Transaction) error {
			e.must(update(tx, setBalance(0, database.Col("balance").Sub(1))))
			return update(tx, setBalance(1, database.Col("balance").Add(1)))
		}))
		if before >= 0 {
			e.same(e.requests(db), before+4)
		}
		e.same([]int64{e.balance(db, 0), e.balance(db, 1)}, []int64{99, 101})

		// One that runs no statement sends nothing, and still ends well.
		before = e.requests(db)
		e.must(db.Transaction(ctx, func(*database.Transaction) error { return nil }))
		e.must(db.Read(ctx, func(*database.Transaction) error { return nil }))
		if err := db.Exclusive(ctx, func(*database.Transaction) error { return errChangedMyMind }); !errors.Is(err, errChangedMyMind) {
			e.Fatalf("expected the work's own error, got %v", err)
		}
		tx, err := db.Begin(ctx)
		e.must(err)
		e.must(tx.Rollback(ctx))
		if before >= 0 {
			// The begin and the rollback asked for by hand, and the count.
			e.same(e.requests(db), before+3)
		}

		// What it sees is the database as of its first statement.
		other := e.h.Client(e, e.name)
		e.must(db.Read(ctx, func(tx *database.Transaction) error {
			e.must(update(other, setBalance(2, 7)))
			e.same(e.balance(tx, 2), int64(7))
			e.must(update(other, setBalance(2, 8)))
			e.same(e.balance(tx, 2), int64(7))
			return nil
		}))

		// Every kind of first statement.
		e.must(db.Exclusive(ctx, func(tx *database.Transaction) error {
			e.must(tx.Savepoint(ctx, "start"))
			e.must(tx.AddColumn(ctx, "accounts", database.NewColumn("note", database.TypeText).Default("")))
			e.must(tx.RollbackTo(ctx, "start"))
			table, err := tx.DescribeTable(ctx, "accounts")
			e.must(err)
			e.same(len(table.Columns), 2)
			return nil
		}))
		e.must(db.Transaction(ctx, func(tx *database.Transaction) error {
			now, err := tx.NowMicros(ctx)
			e.must(err)
			again, err := tx.NowMicros(ctx)
			e.must(err)
			e.same(again, now)
			return nil
		}))
		e.must(db.Read(ctx, func(tx *database.Transaction) error {
			explained, err := tx.Explain(ctx, database.QueryTable("accounts").Key(0))
			e.must(err)
			e.same(explained.RowsReturned, uint64(1))
			return nil
		}))
	}),

	withLedger("AFirstStatementThatFailsLeavesATransactionToEndNotAStatementRunAlone", 2, 100, func(e *env) {
		db := e.oneConnection()
		// The statement fails: the transaction is open and can only be
		// rolled back, as after any failed statement.
		err := db.Transaction(ctx, func(tx *database.Transaction) error {
			_, err := tx.Insert(ctx, database.InsertInto("accounts").Set("id", 0).Set("balance", 1))
			e.code(database.CodeUniqueViolation, err)
			// Swallowed, and the work carries on: nothing of it may stay.
			e.code(database.CodeTransactionAborted, update(tx, setBalance(1, 0)))
			return nil
		})
		e.code(database.CodeTransactionAborted, err)
		e.same(e.balance(db, 1), int64(100))

		// The transaction cannot begin: another holds the write lock for
		// longer than this one waits. What follows the first statement
		// was meant for the transaction too, and must not run outside one.
		holder, err := e.h.Client(e, e.name).Begin(ctx)
		e.must(err)
		e.must(update(holder, setBalance(0, 50)))
		impatient := e.oneConnection(func(c *database.Config) { c.LockWait = 50 * time.Millisecond })
		err = impatient.Exclusive(ctx, func(tx *database.Transaction) error {
			e.code(database.CodeLockTimeout, update(tx, setBalance(1, 1)))
			e.code(database.CodeTransactionAborted, update(tx, setBalance(1, 2)))
			_, err := tx.Query(ctx, database.QueryTable("accounts").Planned())
			e.code(database.CodeTransactionAborted, err)
			return nil
		})
		// The commit says why the transaction is gone.
		e.code(database.CodeLockTimeout, err)
		e.must(holder.Rollback(ctx))
		e.same(e.balance(db, 1), int64(100))
		// The connection it was on is as good as new.
		e.must(update(impatient, setBalance(1, 3)))
		e.same(e.balance(impatient, 1), int64(3))

		// The first statement is refused before the transaction could
		// begin: here one too large for a server to keep, which the
		// database held in the process does not refuse. The client
		// cannot tell that from a statement that failed, and goes on
		// sending the transaction's statements: they must find a
		// transaction that can only be ended, not run one by one.
		tooLarge := database.NewPrepared(database.QueryTable("accounts").Planned().Filter(database.Col("id").Ne(strings.Repeat("x", 70_000))))
		for _, exclusive := range []bool{true, false} {
			if e.h.Server() == nil {
				break
			}
			work := func(tx *database.Transaction) error {
				_, err := tx.Execute(ctx, tooLarge)
				e.code(database.CodeInvalidRequest, err)
				e.code(database.CodeTransactionAborted, update(tx, setBalance(1, 0)))
				return nil
			}
			if exclusive {
				err = db.Exclusive(ctx, work)
			} else {
				err = db.Transaction(ctx, work)
			}
			e.code(database.CodeInvalidRequest, err)
			e.same(e.balance(db, 1), int64(3))
		}

		// The first statement is refused by the client itself, before it
		// is sent: here a text that is not UTF-8, or a caller already
		// gone. The server has heard of no transaction, so the client
		// must not take one for begun: the next statement begins it, and
		// is undone with it.
		gone, cancel := contextCanceled()
		defer cancel()
		for _, commit := range []bool{false, true} {
			err := db.Exclusive(ctx, func(tx *database.Transaction) error {
				_, err := tx.Query(ctx, database.QueryTable("accounts").Planned().Filter(database.Col("id").Ne("\xff")))
				if _, isDb := database.CodeOf(err); err == nil || isDb {
					e.Fatalf("expected an error of the client's own, got %v", err)
				}
				_, err = tx.Query(gone, database.QueryTable("accounts").Planned())
				e.code(database.CodeConnection, err)
				e.must(update(tx, setBalance(1, database.Col("balance").Add(10))))
				e.same(e.balance(tx, 1), int64(13))
				if commit {
					return nil
				}
				return errChangedMyMind
			})
			if commit {
				e.must(err)
				e.same(e.balance(db, 1), int64(13))
			} else {
				if !errors.Is(err, errChangedMyMind) {
					e.Fatalf("expected the work's own error, got %v", err)
				}
				e.same(e.balance(db, 1), int64(3))
			}
		}
	}),
}

// ---------------------------------------------------------------- explain

// withNotes is a test on 1,000 notes of 20 owners, 50 each, with an index
// by owner and day, and the 20 owners.
func withNotes(name string, run func(e *env)) test {
	return test{name, func(e *env) {
		db := e.db
		e.must(db.CreateTable(ctx, database.NewTable("owners").Column(database.NewColumn("id", database.TypeInt)).Column(database.NewColumn("name", database.TypeText)).PrimaryKey("id")))
		e.must(db.CreateTable(ctx, database.NewTable("notes").
			Column(database.NewColumn("id", database.TypeInt)).
			Column(database.NewColumn("owner", database.TypeInt)).
			Column(database.NewColumn("day", database.TypeInt)).
			Column(database.NewColumn("body", database.TypeText)).
			PrimaryKey("id").
			Index(database.NewIndex("notes_owner_day").On("owner", "day"))))
		owners := database.InsertInto("owners").Columns("id", "name")
		for id := range 20 {
			owners = owners.Values(id, "owner "+strconv.Itoa(id))
		}
		e.rows(db.Insert(ctx, owners))
		for chunk := range 4 {
			insert := database.InsertInto("notes").Columns("id", "owner", "day", "body")
			for id := chunk * 250; id < (chunk+1)*250; id++ {
				insert = insert.Values(id, id%20, id/20, "note "+strconv.Itoa(id))
			}
			e.rows(db.Insert(ctx, insert))
		}
		run(e)
	}}
}

// read is what an explained query read and returned.
func read(explained database.Explained) [3]uint64 {
	return [3]uint64{explained.IndexEntries, explained.RowsRead, explained.RowsReturned}
}

var explain = []test{
	withNotes("AQueryIsExplainedByWhatItReadAndTheWayItTook", func(e *env) {
		db := e.db
		explain := func(q database.Query) database.Explained {
			e.Helper()
			explained, err := db.Explain(ctx, q)
			e.must(err)
			return explained
		}
		byKey := explain(database.QueryTable("notes").Key(7))
		e.same(read(byKey), [3]uint64{0, 1, 1})
		e.same(byKey.Way, `"notes" by its primary key`)
		if byKey.Took < 0 {
			e.Fatalf("it took %v", byKey.Took)
		}
		e.same(read(explain(database.QueryTable("notes").Index("notes_owner_day", database.KeyEq(3)))), [3]uint64{50, 50, 50})
		// Where it names none, what the server chose, marked so.
		chosen := explain(database.QueryTable("notes").Planned().Filter(database.Col("owner").Eq(3)))
		e.same(chosen.Way, `"notes" by index "notes_owner_day", chosen`)
		e.same(read(chosen), [3]uint64{50, 50, 50})
		e.same(explain(database.QueryTable("notes").Planned()).Way, `"notes" by the whole table, chosen`)
		// Whole reads every row whatever the filter, and is not chosen.
		whole := explain(database.QueryTable("notes").Whole().Filter(database.Col("owner").Eq(3)))
		e.same(whole.Way, `"notes" by the whole table`)
		e.same(read(whole), [3]uint64{0, 1000, 50})
		e.same(e.rows(db.Query(ctx, database.QueryTable("notes").Whole().Filter(database.Col("owner").Eq(3)))).Len(), 50)
		// A join has a way in of its own.
		joined := database.QueryTable("notes").Alias("n").Index("notes_owner_day", database.KeyEq(3)).Join(database.QueryTable("owners").Alias("o").Planned().Filter(database.Col("o.id").Eq(database.Col("n.owner"))))
		explained := explain(joined)
		e.same(explained.Way, `"notes" by index "notes_owner_day"; "owners" by its primary key, chosen`)
		e.same(read(explained), [3]uint64{50, 100, 50})

		// A prepared query is chosen for each time it runs, by the values
		// it is run with: a NULL owner is no range at all.
		byOwner := database.NewPrepared(database.QueryTable("notes").Planned().Filter(database.Col("owner").Eq(database.Param(0))))
		explained, err := db.ExplainPrepared(ctx, byOwner, 4)
		e.must(err)
		e.same([]any{explained.Way, explained.RowsRead}, []any{`"notes" by index "notes_owner_day", chosen`, uint64(50)})
		explained, err = db.ExplainPrepared(ctx, byOwner, nil)
		e.must(err)
		e.same([]any{explained.Way, explained.RowsRead}, []any{`"notes" by its primary key, chosen`, uint64(0)})

		// Only a query is explained: a write would take effect.
		_, err = db.ExplainPrepared(ctx, database.NewPrepared(database.DeleteFrom("notes").Key(database.Param(0))), 1)
		e.code(database.CodeInvalidRequest, err)
		e.same(e.rows(db.Query(ctx, database.QueryTable("notes").Key(1))).Len(), 1)
		// Inside a transaction, as anywhere.
		tx, err := db.BeginRead(ctx)
		e.must(err)
		defer tx.Rollback(ctx)
		explained, err = tx.Explain(ctx, database.QueryTable("notes").Key(1))
		e.must(err)
		e.same(read(explained), [3]uint64{0, 1, 1})
	}),
}

// --------------------------------------------------- runs beside the others

// bumper runs transactions that read account 0 and add one to it, beside
// a meddler: on the calls of the work that meddle picks (counted from 1),
// another client tries to change the account between the read and the
// write, as the only writer, waiting no longer than a moment for the
// write lock. Beside a run that is optimistic it gets the lock, and the
// run conflicts; beside one that is the only writer, it finds the lock
// held, and gives up.
type bumper struct {
	e       *env
	meddler *database.Client
}

func (e *env) bumper() bumper {
	return bumper{e, e.h.Client(e, e.name, func(c *database.Config) { c.LockWait = 200 * time.Millisecond })}
}

// bump runs one such transaction through db. It returns how many times
// the work was called, and for each call the meddler tried, whether the
// run was then the only writer.
func (b bumper) bump(db *database.Client, meddle func(call int) bool) (calls int, alone []bool) {
	e := b.e
	e.Helper()
	e.must(db.Transaction(ctx, func(tx *database.Transaction) error {
		calls++
		seen := e.balance(tx, 0)
		if meddle(calls) {
			err := b.meddler.Exclusive(ctx, func(other *database.Transaction) error {
				return update(other, setBalance(0, database.Col("balance").Add(1000)))
			})
			if err != nil {
				e.code(database.CodeLockTimeout, err)
			}
			alone = append(alone, err != nil)
		}
		return update(tx, setBalance(0, seen+1))
	}))
	return calls, alone
}

func never(int) bool { return false }

// contextCanceled is a context that is done already.
func contextCanceled() (context.Context, context.CancelFunc) {
	done, cancel := context.WithCancel(ctx)
	cancel()
	return done, cancel
}

func upTo(n int) func(int) bool { return func(call int) bool { return call <= n } }

var contention = []test{
	withLedger("HowOftenATransactionRunsBesideTheOthersIsTheClientsToSay", 1, 0, func(e *env) {
		b := e.bumper()
		// Two runs beside the others unless told otherwise: the third is
		// the only writer.
		calls, alone := b.bump(e.h.Client(e, e.name), upTo(2))
		e.same(calls, 3)
		e.same(alone, []bool{false, false})
		// One: after its first conflict it is the only writer, and nobody
		// can be in its way.
		once := e.h.Client(e, e.name, func(c *database.Config) { c.OptimisticRuns = 1 })
		calls, alone = b.bump(once, upTo(2))
		e.same(calls, 2)
		e.same(alone, []bool{false, true})
		// None: it takes the lock from the start, and conflicts with
		// nothing.
		never := e.h.Client(e, e.name, func(c *database.Config) { c.OptimisticRuns = 0 })
		calls, alone = b.bump(never, upTo(1))
		e.same(calls, 1)
		e.same(alone, []bool{true})
		e.same(e.balance(e.db, 0), int64(2000+1+1000+1+1))
	}),

	withLedger("WhereConflictsAreTheRuleATransactionGoesStraightToTheLock", 1, 0, func(e *env) {
		b := e.bumper()
		db := e.h.Client(e, e.name)
		var conflicts func() uint64
		if s := e.h.Server(); s != nil {
			conflicts = func() uint64 { return e.stat(db, "optimistic transactions:", 2) }
		}
		// While its first runs mostly commit, a transaction that
		// conflicts is run beside the others once more: here that run
		// conflicts too, and the third is alone.
		calls, alone := b.bump(db, upTo(2))
		e.same(calls, 3)
		e.same(alone, []bool{false, false})
		// After several whose first run conflicted, the client stops
		// trying twice.
		for range 3 {
			calls, _ := b.bump(db, upTo(1))
			e.same(calls, 2)
		}
		// One conflict, then the lock: the second run is alone. (This one
		// was still run beside the others first: one in eight is, so that
		// the client notices when the conflicts are over.)
		calls, alone = b.bump(db, upTo(2))
		e.same(calls, 2)
		e.same(alone, []bool{false, true})
		// From here on, while conflicts stay the rule, a transaction is
		// not run beside the others even once: it takes the lock from the
		// start, and conflicts with nothing.
		var before uint64
		if conflicts != nil {
			before = conflicts()
		}
		calls, alone = b.bump(db, upTo(1))
		e.same(calls, 1)
		e.same(alone, []bool{true})
		// Nor the six after it; the eighth after the one run beside the
		// others is run so again, and conflicts.
		for range 6 {
			calls, alone = b.bump(db, upTo(1))
			e.same(calls, 1)
			e.same(alone, []bool{true})
		}
		if conflicts != nil {
			e.same(conflicts(), before)
		}
		calls, alone = b.bump(db, upTo(1))
		e.same(calls, 2)
		e.same(alone, []bool{false})
		// When first runs commit again, so does the second chance come
		// back.
		for range 20 {
			calls, _ := b.bump(db, never)
			e.same(calls, 1)
		}
		calls, alone = b.bump(db, upTo(2))
		e.same(calls, 3)
		e.same(alone, []bool{false, false})
		// The client's counts are its own: another client still gives a
		// transaction two runs beside the others.
		calls, alone = b.bump(e.h.Client(e, e.name), upTo(2))
		e.same(calls, 3)
		e.same(alone, []bool{false, false})
	}),
}
