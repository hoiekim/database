package database

import (
	"context"
	"sync/atomic"
	"time"

	"github.com/hoiekim/database/clients/go/ast"
)

// Prepared statements, batches, and explaining a query.

// Statement is a query, an insert, an update or a delete: what can be
// prepared, and what a batch holds. Query, Insert, Update and Delete are
// the only ones.
type Statement interface {
	statement() request
}

func (q Query) statement() request  { return queryRequest(q.spec) }
func (i Insert) statement() request { return insertRequest(i.spec) }
func (u Update) statement() request { return updateRequest(u.spec) }
func (d Delete) statement() request { return deleteRequest(d.spec) }

// Param is, in a prepared statement, the nth value it is run with,
// counting from 0. The statement is then sent once and run many times
// with different values, as SQL's $1 is. A statement sent as it is, not
// prepared, has no values for it to read, and is refused.
func Param(n uint32) Expr { return Expr{ast.Param{N: n}} }

// preparedNumbers is where the numbers of prepared statements come from:
// each is unlike any other's in this process.
var preparedNumbers atomic.Uint64

// Prepared is a statement to run many times with different values, as a
// prepared statement is in SQL. Where the values go it says Param(0),
// Param(1), and so on; Execute then runs it with a value for each.
//
// Each connection sends the statement to the server once, which keeps it
// as it is decoded; after that only its number and the values travel.
// That is most of what a small request costs either side, so it is worth
// doing for whatever an application runs often: build each such
// statement once, when the application starts, and keep it. The
// database held in the application's own process (Config.Connector)
// keeps no statements: there each run hands it the statement whole,
// which costs no more than any other request does there.
//
//	byToken := database.NewPrepared(database.QueryTable("sessions").
//		Index("sessions_token", database.KeyEq(database.Param(0))).
//		Filter(database.Col("expires_at").Gt(database.Now())))
//	// ... and for each request:
//	rows, err := db.Execute(ctx, byToken, tokenHash)
//
// It is safe to share between goroutines. It belongs to no client or
// connection, and may be used with any, inside a transaction or not. A
// statement a server cannot keep (one larger than 64 KiB once encoded)
// is refused by the server with CodeInvalidRequest when it is run; the
// database held in the process, which keeps none, runs it.
type Prepared struct {
	id        uint64
	statement request
}

// NewPrepared prepares a statement: a Query, an Insert, an Update or a
// Delete.
func NewPrepared(s Statement) *Prepared {
	p := &Prepared{id: preparedNumbers.Add(1)}
	if s != nil {
		p.statement = s.statement()
	}
	return p
}

// Batch is statements to run as one transaction, sent to the server
// whole: see Client.Batch. Like the builders it is a value, and each
// method returns a new one.
type Batch struct{ items []batchItem }

// NewBatch is a batch of no statements.
func NewBatch() Batch { return Batch{} }

// Add adds a statement, to run after those added before it.
func (b Batch) Add(s Statement) Batch {
	item := batchItem{}
	if s != nil {
		item.statement = s.statement()
	} else {
		item.statement = request{tag: reqQuery, fields: func(w *writer) { w.fail("a statement of the batch is missing") }}
	}
	return Batch{appended(b.items, item)}
}

// AddPrepared adds a prepared statement with the values to run it with.
func (b Batch) AddPrepared(p *Prepared, params ...any) Batch {
	return Batch{appended(b.items, batchItem{statement: preparedRequest(p, params)})}
}

// Expect says how many rows the statement added last must affect (a
// query: return). If it affects any other number the batch stops there
// with CodeUnmet, and nothing of it takes effect. This is how a later
// statement is made to depend on an earlier one: debit an account
// filtered on its balance and Expect(1), and the credit after it happens
// only if the debit did. On a batch of no statements it does nothing.
func (b Batch) Expect(rows uint64) Batch {
	if len(b.items) == 0 {
		return b
	}
	items := appended(b.items)
	items[len(items)-1].expect = &rows
	return Batch{items}
}

// Len is the number of statements.
func (b Batch) Len() int { return len(b.items) }

// Explained is what a query made the server read: the answer of
// Db.Explain.
//
// A query reads the range it names, in order, and filters what that
// gives; one that names none reads a range the server chose from its
// filter, or the whole table. What can be wrong with either is that far
// more is read than the query returns, and these figures say so, with
// the way in that was taken.
type Explained struct {
	// IndexEntries is the entries read from indexes: those of an ordered
	// index's range, the children a tree walk found, a search's hits.
	IndexEntries uint64
	// RowsRead is the rows read from tables: in key order, through an
	// index, and by joins and subqueries.
	RowsRead uint64
	// RowsReturned is the rows the query returned.
	RowsReturned uint64
	// Took is how long the server took over it.
	Took time.Duration
	// Way is the way into each table: the query's own if it named one,
	// then each the server chose, for the query or for a join or
	// subquery of it, marked chosen. For example `"mails" by index
	// "mails_user_date", chosen`, or `"mails" by the whole table,
	// chosen` where nothing fit.
	Way string
}

func explained(res response, err error) (Explained, error) {
	rows, err := rowsOf(res, err)
	if err != nil {
		return Explained{}, err
	}
	row, err := rows.One()
	if err != nil {
		return Explained{}, unexpected("explain")
	}
	figure := func(name string) (uint64, bool) {
		v, ok := row.Get(name).(int64)
		return uint64(max(v, 0)), ok
	}
	var out Explained
	var ok [4]bool
	out.IndexEntries, ok[0] = figure("index_entries")
	out.RowsRead, ok[1] = figure("rows_read")
	out.RowsReturned, ok[2] = figure("rows_returned")
	micros, tookOk := figure("micros")
	ok[3] = tookOk
	out.Took = time.Duration(micros) * time.Microsecond
	way, wayOk := row.Get("way").(string)
	if ok != [4]bool{true, true, true, true} || !wayOk {
		return Explained{}, unexpected("explain")
	}
	out.Way = way
	return out, nil
}

func (s statements) Execute(ctx context.Context, p *Prepared, params ...any) (*Rows, error) {
	return rowsOf(s.call(ctx, preparedRequest(p, params)))
}

func (s statements) Explain(ctx context.Context, q Query) (Explained, error) {
	return explained(s.call(ctx, explainRequest(q.statement())))
}

func (s statements) ExplainPrepared(ctx context.Context, p *Prepared, params ...any) (Explained, error) {
	return explained(s.call(ctx, explainRequest(preparedRequest(p, params))))
}

// Batch runs the statements of b as one transaction, in one request: all
// of them take effect or none does, nothing else is written between
// them, and they are on disk when this returns. It gives one result for
// each statement, in order.
//
// This is for a transaction whose statements need nothing from each
// other's answers. Where Transaction talks to the server once per
// statement and may be run again after a conflict, a batch is one round
// trip and runs once, as the database's only writer for the moment it
// takes. A statement can still be made a condition of the rest: see
// Batch.Expect. A batch of queries alone reads one moment of the
// database and holds nobody up. A batch of no statements sends nothing.
//
//	_, err := db.Batch(ctx, database.NewBatch().
//		Add(database.UpdateTable("accounts").Key(from).
//			Filter(database.Col("balance").Ge(amount)).
//			Set("balance", database.Col("balance").Sub(amount))).
//		Expect(1).
//		Add(database.UpdateTable("accounts").Key(to).
//			Set("balance", database.Col("balance").Add(amount))).
//		Expect(1))
func (c *Client) Batch(ctx context.Context, b Batch) ([]*Rows, error) {
	return c.batch(ctx, b, false)
}

// BatchAtOneMoment runs a batch of queries with every shard of a sharded
// database read at one moment, the same for all of them: no transaction
// across shards is seen on one shard and not on another. Without it, a
// query or a batch over several shards reads each shard as of its newest
// commit. On a database that is not sharded, a batch of queries reads one
// moment already, and this is Batch (docs/PROTOCOL.md, "One moment across
// shards").
func (c *Client) BatchAtOneMoment(ctx context.Context, b Batch) ([]*Rows, error) {
	return c.batch(ctx, b, c.pool.sharded.Load())
}

func (c *Client) batch(ctx context.Context, b Batch, moment bool) ([]*Rows, error) {
	if len(b.items) == 0 {
		return []*Rows{}, nil
	}
	req := batchRequest(b.items)
	var answers []response
	var done bool
	var err error
	if moment {
		req = shardMomentRequest(req)
	} else {
		done, err = c.onItsShard(ctx, req, func(l *lease) (err error) {
			answers, err = l.conn.callBatch(ctx, req, len(b.items))
			return err
		})
	}
	if !done {
		var l *lease
		if l, err = c.pool.acquire(ctx); err != nil {
			return nil, err
		}
		defer l.release()
		answers, err = l.conn.callBatch(ctx, req, len(b.items))
	}
	if err != nil {
		return nil, err
	}
	out := make([]*Rows, len(answers))
	for i, res := range answers {
		if out[i], err = rowsOf(res, nil); err != nil {
			return nil, err
		}
	}
	return out, nil
}
