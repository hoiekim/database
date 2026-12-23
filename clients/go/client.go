package database

import (
	"context"
	"errors"
	"io"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/hoiekim/database/clients/go/ast"
)

// The client: statements, transactions, named locks, administration.

// OptimisticRuns is how many times Client.Transaction runs its work
// beside other writers before it runs it as the only one, unless
// Config.OptimisticRuns says otherwise.
const OptimisticRuns = 2

// runsAcrossShards is how many times in all Client.Transaction runs work
// that writes on several shards of a sharded database, where it can only
// run beside other writers, before it returns a conflict.
const runsAcrossShards = 24

// lockSlice is how long one LOCK request waits, so that a statement
// timeout cannot cut a longer wait: Lock asks again until it has the lock.
const lockSlice = 5_000

func unexpected(what string) *DbError {
	return dbError(CodeConnection, "the server answered %s with something else", what)
}

func ok(res response, err error) error {
	if err != nil {
		return err
	}
	if res.tag != resOk {
		return unexpected("a command")
	}
	return nil
}

// ------------------------------------------------------------------- rows

// Row is one row of a result: its values in order, also read by column name.
type Row struct {
	columns []string
	values  []any
}

// Columns are the names of the row's values, in order.
func (r Row) Columns() []string { return r.columns }

// Values are the row's values, in the order of Columns.
func (r Row) Values() []any { return r.values }

// Len is the number of values.
func (r Row) Len() int { return len(r.values) }

// At is the i-th value.
func (r Row) At(i int) any { return r.values[i] }

// Lookup is the value of the named column, and whether the result has
// such a column.
func (r Row) Lookup(name string) (any, bool) {
	for i, c := range r.columns {
		if c == name {
			return r.values[i], true
		}
	}
	return nil, false
}

// Get is the value of the named column: nil if it is NULL, and nil also
// if the result has no such column (Lookup tells the two apart).
func (r Row) Get(name string) any {
	v, _ := r.Lookup(name)
	return v
}

// Map is the row as a map from column name to value.
func (r Row) Map() map[string]any {
	out := make(map[string]any, len(r.columns))
	for i, c := range r.columns {
		out[c] = r.values[i]
	}
	return out
}

// Rows is the rows a statement returned, and how many rows it touched.
type Rows struct {
	// Columns are the names of each row's values.
	Columns []string
	// Affected is the rows a write inserted, updated or deleted, whether
	// or not it returned them; the rows a read returned.
	Affected uint64
	// Total is, for a query built WithTotal, how many rows there are
	// before offset and limit; nil otherwise.
	Total *uint64
	rows  []Row
}

func newRows(set *rowSet) *Rows {
	out := &Rows{Columns: set.columns, Affected: set.affected, Total: set.total, rows: make([]Row, len(set.rows))}
	for i, values := range set.rows {
		out.rows[i] = Row{set.columns, values}
	}
	return out
}

// All is every row.
func (r *Rows) All() []Row { return r.rows }

// Len is the number of rows.
func (r *Rows) Len() int { return len(r.rows) }

// At is the i-th row.
func (r *Rows) At(i int) Row { return r.rows[i] }

// First is the first row, and whether there is one.
func (r *Rows) First() (Row, bool) {
	if len(r.rows) == 0 {
		return Row{}, false
	}
	return r.rows[0], true
}

// One is the only row. An error with CodeNotFound if there is none, and
// with CodeInvalidRequest if there is more than one.
func (r *Rows) One() (Row, error) {
	switch len(r.rows) {
	case 1:
		return r.rows[0], nil
	case 0:
		return Row{}, dbError(CodeNotFound, "expected one row, got none")
	}
	return Row{}, dbError(CodeInvalidRequest, "expected one row, got several")
}

// Column is the named column of every row. A row without it gives nil.
func (r *Rows) Column(name string) []any {
	out := make([]any, len(r.rows))
	for i, row := range r.rows {
		out[i] = row.Get(name)
	}
	return out
}

// ColumnAt is the i-th column of every row.
func (r *Rows) ColumnAt(i int) []any {
	out := make([]any, len(r.rows))
	for j, row := range r.rows {
		out[j] = row.values[i]
	}
	return out
}

// Maps is every row as a map from column name to value.
func (r *Rows) Maps() []map[string]any {
	out := make([]map[string]any, len(r.rows))
	for i, row := range r.rows {
		out[i] = row.Map()
	}
	return out
}

func rowsOf(res response, err error) (*Rows, error) {
	if err != nil {
		return nil, err
	}
	if res.tag != resRows {
		return nil, unexpected("a statement")
	}
	return newRows(res.rows), nil
}

// ---------------------------------------------------------------- the Db

// Db is what a Client and a Transaction have in common, so code that
// reads and writes can be handed either.
//
// On a Client each statement is its own transaction: it takes effect
// whole or not at all, and is durable when the call returns.
type Db interface {
	// Query runs a query.
	Query(ctx context.Context, q Query) (*Rows, error)
	// QueryOpt runs a query and gives its first row, if it has one.
	QueryOpt(ctx context.Context, q Query) (Row, bool, error)
	// QueryOne runs a query that must give exactly one row.
	QueryOne(ctx context.Context, q Query) (Row, error)
	// Get is the row of the table with this primary key, if there is one.
	Get(ctx context.Context, table string, key ...any) (Row, bool, error)
	// Insert inserts rows. The result holds what Returning asked for and,
	// as Affected, how many rows were inserted or updated.
	Insert(ctx context.Context, i Insert) (*Rows, error)
	Update(ctx context.Context, u Update) (*Rows, error)
	Delete(ctx context.Context, d Delete) (*Rows, error)
	// CreateTable creates a table. An error if one of that name exists.
	CreateTable(ctx context.Context, t TableDef) error
	// CreateTableIfNotExists creates a table unless one of that name
	// exists. It does not compare the definitions.
	CreateTableIfNotExists(ctx context.Context, t TableDef) error
	DropTable(ctx context.Context, name string) error
	DropTableIfExists(ctx context.Context, name string) error
	// AddColumn adds a column. Existing rows read its default, or NULL.
	AddColumn(ctx context.Context, table string, c ColumnDef) error
	AddColumnIfNotExists(ctx context.Context, table string, c ColumnDef) error
	DropColumn(ctx context.Context, table, column string) error
	DropColumnIfExists(ctx context.Context, table, column string) error
	// CreateIndex adds an index and fills it from the rows already there.
	CreateIndex(ctx context.Context, table string, i IndexDef) error
	CreateIndexIfNotExists(ctx context.Context, table string, i IndexDef) error
	DropIndex(ctx context.Context, table, index string) error
	DropIndexIfExists(ctx context.Context, table, index string) error
	// Describe is every table's definition as the server holds it.
	Describe(ctx context.Context) ([]ast.TableSpec, error)
	// DescribeTable is one table's definition, if the table exists.
	DescribeTable(ctx context.Context, name string) (*ast.TableSpec, error)
	// Now is the server's clock, in UTC. Inside a transaction, the
	// moment it began.
	Now(ctx context.Context) (time.Time, error)
	// NowMicros is the server's clock, in microseconds since
	// 1970-01-01T00:00:00Z.
	NowMicros(ctx context.Context) (int64, error)
	// Execute runs a prepared statement with a value for each of its
	// Params, in order: see Prepared. The result is what the statement
	// gives when run as it is: a query's rows, or what a write returns.
	Execute(ctx context.Context, p *Prepared, params ...any) (*Rows, error)
	// Explain runs a query and says what it made the server read,
	// instead of giving its rows: see Explained. For finding out why a
	// query is slow, or whether one will be when the table has grown.
	Explain(ctx context.Context, q Query) (Explained, error)
	// ExplainPrepared is Explain for a prepared query run with these
	// values.
	ExplainPrepared(ctx context.Context, p *Prepared, params ...any) (Explained, error)
}

// statements is Db over a way to call: a Client's pool, or a
// transaction's one connection.
type statements struct {
	call func(ctx context.Context, req request) (response, error)
}

func (s statements) Query(ctx context.Context, q Query) (*Rows, error) {
	return rowsOf(s.call(ctx, queryRequest(q.spec)))
}

func (s statements) QueryOpt(ctx context.Context, q Query) (Row, bool, error) {
	rows, err := s.Query(ctx, q)
	if err != nil {
		return Row{}, false, err
	}
	row, found := rows.First()
	return row, found, nil
}

func (s statements) QueryOne(ctx context.Context, q Query) (Row, error) {
	rows, err := s.Query(ctx, q)
	if err != nil {
		return Row{}, err
	}
	return rows.One()
}

func (s statements) Get(ctx context.Context, table string, key ...any) (Row, bool, error) {
	return s.QueryOpt(ctx, QueryTable(table).Key(key...))
}

func (s statements) Insert(ctx context.Context, i Insert) (*Rows, error) {
	return rowsOf(s.call(ctx, insertRequest(i.spec)))
}

func (s statements) Update(ctx context.Context, u Update) (*Rows, error) {
	return rowsOf(s.call(ctx, updateRequest(u.spec)))
}

func (s statements) Delete(ctx context.Context, d Delete) (*Rows, error) {
	return rowsOf(s.call(ctx, deleteRequest(d.spec)))
}

func (s statements) CreateTable(ctx context.Context, t TableDef) error {
	return ok(s.call(ctx, createTableRequest(t.spec, false)))
}

func (s statements) CreateTableIfNotExists(ctx context.Context, t TableDef) error {
	return ok(s.call(ctx, createTableRequest(t.spec, true)))
}

func (s statements) DropTable(ctx context.Context, name string) error {
	return ok(s.call(ctx, dropTableRequest(name, false)))
}

func (s statements) DropTableIfExists(ctx context.Context, name string) error {
	return ok(s.call(ctx, dropTableRequest(name, true)))
}

func (s statements) AddColumn(ctx context.Context, table string, c ColumnDef) error {
	return ok(s.call(ctx, addColumnRequest(table, c.spec, false)))
}

func (s statements) AddColumnIfNotExists(ctx context.Context, table string, c ColumnDef) error {
	return ok(s.call(ctx, addColumnRequest(table, c.spec, true)))
}

func (s statements) DropColumn(ctx context.Context, table, column string) error {
	return ok(s.call(ctx, dropColumnRequest(table, column, false)))
}

func (s statements) DropColumnIfExists(ctx context.Context, table, column string) error {
	return ok(s.call(ctx, dropColumnRequest(table, column, true)))
}

func (s statements) CreateIndex(ctx context.Context, table string, i IndexDef) error {
	return ok(s.call(ctx, createIndexRequest(table, i.spec, false)))
}

func (s statements) CreateIndexIfNotExists(ctx context.Context, table string, i IndexDef) error {
	return ok(s.call(ctx, createIndexRequest(table, i.spec, true)))
}

func (s statements) DropIndex(ctx context.Context, table, index string) error {
	return ok(s.call(ctx, dropIndexRequest(table, index, false)))
}

func (s statements) DropIndexIfExists(ctx context.Context, table, index string) error {
	return ok(s.call(ctx, dropIndexRequest(table, index, true)))
}

func (s statements) Describe(ctx context.Context) ([]ast.TableSpec, error) {
	res, err := s.call(ctx, plain(reqDescribe))
	if err != nil {
		return nil, err
	}
	if res.tag != resTables {
		return nil, unexpected("describe")
	}
	return res.tables, nil
}

func (s statements) DescribeTable(ctx context.Context, name string) (*ast.TableSpec, error) {
	tables, err := s.Describe(ctx)
	if err != nil {
		return nil, err
	}
	for i := range tables {
		if tables[i].Name == name {
			return &tables[i], nil
		}
	}
	return nil, nil
}

func (s statements) Now(ctx context.Context) (time.Time, error) {
	micros, err := s.NowMicros(ctx)
	if err != nil {
		return time.Time{}, err
	}
	return Timestamp(micros).Time(), nil
}

func (s statements) NowMicros(ctx context.Context) (int64, error) {
	res, err := s.call(ctx, plain(reqNow))
	if err != nil {
		return 0, err
	}
	if res.tag != resTime {
		return 0, unexpected("now")
	}
	return res.micros, nil
}

// ------------------------------------------------------------ transaction

func ended() *DbError {
	return dbError(CodeTransactionAborted, "the transaction has already ended")
}

// Transaction is an open transaction. Statements run through it see each
// other's effects; nobody else sees them until Commit.
//
// After a statement fails, the transaction can only be rolled back, or
// rolled back to a savepoint taken before the failure. A transaction must
// be ended with Commit or Rollback: until then it occupies a connection
// of the pool, and an exclusive one keeps every other writer waiting.
type Transaction struct {
	statements
	mu    sync.Mutex
	lease *lease
	// across is, in a sharded database, the transaction as it is on each
	// shard it has come to, in place of lease; nil once it has ended.
	across *across
	// spanned is whether it has come to more than one shard of a sharded
	// database.
	spanned bool
	// pending is how to begin the transaction while it has not begun on
	// the server: its first statement takes the begin along.
	pending *beginning
	// conflicted is whether the server has ended the transaction because
	// a commit made beside it changed something it had read.
	conflicted bool
	// severalShards is whether the server has refused the transaction,
	// an exclusive one, a statement for a second shard.
	severalShards bool
}

// beginning is a transaction's begin, still to be sent.
type beginning struct {
	kind       ast.TxnKind
	lockWaitMs uint64
}

var _ Db = (*Transaction)(nil)

func newTransaction(l *lease) *Transaction {
	tx := &Transaction{lease: l}
	tx.statements = statements{tx.call}
	return tx
}

func (tx *Transaction) note(err error) {
	switch code, _ := CodeOf(err); code {
	case CodeConflict:
		tx.conflicted = true
	case CodeSeveralShards:
		tx.severalShards = true
	}
}

func (tx *Transaction) call(ctx context.Context, req request) (response, error) {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	if a := tx.across; a != nil {
		res, err := a.call(ctx, req)
		tx.spanned = tx.spanned || a.spans()
		tx.note(err)
		return res, err
	}
	l := tx.lease
	if l == nil {
		return response{}, ended()
	}
	begin := tx.pending
	if begin != nil {
		// Its first statement: the server begins the transaction and
		// runs the statement in it. Whatever it answers, the connection
		// then carries a transaction that has to be ended.
		tx.pending = nil
		l.held = true
		req = beginWithRequest(begin.kind, begin.lockWaitMs, req)
	}
	res, err := l.conn.call(ctx, req)
	if err != nil && begin != nil && l.conn.unsent {
		// Refused here, before it was sent: the server has begun
		// nothing. The transaction is still to begin, with whatever
		// statement comes next; were it taken for begun, that statement
		// would go out alone.
		tx.pending = begin
		l.held = false
	}
	tx.note(err)
	return res, err
}

func (tx *Transaction) finish(ctx context.Context, tag uint8) error {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	if a := tx.across; a != nil {
		tx.across = nil
		err := a.finish(ctx, tag == reqCommit)
		tx.note(err)
		return err
	}
	l := tx.lease
	if l == nil {
		return ended()
	}
	tx.lease = nil
	if tx.pending != nil {
		// It ran no statement, so it never began: there is nothing on
		// the server to end.
		tx.pending = nil
		l.release()
		return nil
	}
	// Whatever the answer, the server has ended the transaction: an
	// error on commit means it was rolled back.
	res, err := l.conn.call(ctx, plain(tag))
	tx.note(err)
	if !l.conn.unsent {
		// Sent, the server has ended it; never sent, it is still open
		// there, and the connection is closed rather than pooled.
		l.held = false
	}
	l.release()
	return ok(res, err)
}

// Conflicted is whether the server has ended the transaction because a
// commit made beside it changed something it had read: it can be run
// again. Only an optimistic transaction ever is.
func (tx *Transaction) Conflicted() bool {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	return tx.conflicted
}

// spansShards is whether the server has refused the transaction a
// statement because it is the only writer of one shard of a sharded
// database, and the statement was for another: its work can only be run
// beside other writers.
func (tx *Transaction) spansShards() bool {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	return tx.severalShards
}

// spans is whether, in a sharded database, the transaction has come to
// more than one shard: no run of its work can then be the only writer.
func (tx *Transaction) spans() bool {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	return tx.spanned
}

// Ended is whether the transaction was committed or rolled back.
func (tx *Transaction) Ended() bool {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	return tx.lease == nil && tx.across == nil
}

// savepoint sends a request about a savepoint: tag, of the one named.
func (tx *Transaction) savepoint(ctx context.Context, tag uint8, name string) error {
	tx.mu.Lock()
	if a := tx.across; a != nil {
		defer tx.mu.Unlock()
		err := a.savepoint(ctx, tag, name)
		tx.note(err)
		return err
	}
	tx.mu.Unlock()
	return ok(tx.call(ctx, named(tag, name)))
}

// Commit makes the transaction's changes permanent and visible. When it
// returns they are on disk.
func (tx *Transaction) Commit(ctx context.Context) error { return tx.finish(ctx, reqCommit) }

// Rollback undoes the transaction.
func (tx *Transaction) Rollback(ctx context.Context) error { return tx.finish(ctx, reqRollback) }

// Savepoint marks a point to return to with RollbackTo.
func (tx *Transaction) Savepoint(ctx context.Context, name string) error {
	return tx.savepoint(ctx, reqSavepoint, name)
}

// RollbackTo undoes everything since the savepoint, which stays in
// place. It also clears the failed state a statement error left behind.
func (tx *Transaction) RollbackTo(ctx context.Context, name string) error {
	return tx.savepoint(ctx, reqRollbackTo, name)
}

// Release forgets the savepoint, keeping what was done since.
func (tx *Transaction) Release(ctx context.Context, name string) error {
	return tx.savepoint(ctx, reqRelease, name)
}

// abandon rolls back a transaction that has not ended, on a context of
// its own, since the caller's may be what ended the work.
func (tx *Transaction) abandon() {
	if !tx.Ended() {
		tx.Rollback(context.Background())
	}
}

// LockGuard is a named lock held on the server. See Client.Lock. It must
// be given up with Unlock, or it is held for as long as the client lives.
type LockGuard struct {
	mu    sync.Mutex
	lease *lease
	name  string
}

// Name is the lock's name.
func (g *LockGuard) Name() string { return g.name }

// Unlock gives the lock up. A second call does nothing.
func (g *LockGuard) Unlock(ctx context.Context) error {
	g.mu.Lock()
	defer g.mu.Unlock()
	l := g.lease
	if l == nil {
		return nil
	}
	g.lease = nil
	// Still held, the connection is closed, which gives the lock up too.
	defer l.release()
	if err := ok(l.conn.call(ctx, named(reqUnlock, g.name))); err != nil {
		return err
	}
	l.held = false
	return nil
}

// ----------------------------------------------------------------- client

// Client is a handle on the database, safe to share between goroutines.
// It keeps a small pool of connections and opens them as they are needed.
type Client struct {
	statements
	config Config
	pool   *pool
	// shards is what the client keeps of a sharded database: see
	// onItsShard.
	shards shards
}

var _ Db = (*Client)(nil)

// LazyConfig builds a client from a configuration without opening a
// connection: connections open on the first request, so a service can
// start while the database is unreachable for a while.
func LazyConfig(config Config) (*Client, error) {
	if err := config.check(); err != nil {
		return nil, err
	}
	c := &Client{config: config, pool: newPool(config)}
	c.statements = statements{c.call}
	return c, nil
}

// Lazy builds a client from a database:// URL (see ParseURL) without
// opening a connection. A malformed URL is still an error here.
func Lazy(url string) (*Client, error) {
	config, err := ParseURL(url)
	if err != nil {
		return nil, err
	}
	return LazyConfig(config)
}

// ConnectConfig connects with a configuration, checking the address and
// the password with one connection.
func ConnectConfig(ctx context.Context, config Config) (*Client, error) {
	c, err := LazyConfig(config)
	if err != nil {
		return nil, err
	}
	if err := c.Ping(ctx); err != nil {
		c.Close()
		return nil, err
	}
	return c, nil
}

// Connect connects to a database:// URL (see ParseURL), checking the
// address and the password with one connection.
func Connect(ctx context.Context, url string) (*Client, error) {
	config, err := ParseURL(url)
	if err != nil {
		return nil, err
	}
	return ConnectConfig(ctx, config)
}

// Config is the client's configuration.
func (c *Client) Config() Config { return c.config }

func (c *Client) call(ctx context.Context, req request) (response, error) {
	var res response
	if done, err := c.onItsShard(ctx, req, func(l *lease) (err error) {
		res, err = l.conn.call(ctx, req)
		return err
	}); done {
		return res, err
	}
	l, err := c.pool.acquire(ctx)
	if err != nil {
		return response{}, err
	}
	defer l.release()
	return l.conn.call(ctx, req)
}

// Ping is whether the server answers.
func (c *Client) Ping(ctx context.Context) error { return ok(c.call(ctx, plain(reqPing))) }

// Close closes the idle connections. The client can still be used, and
// reconnects.
func (c *Client) Close() error {
	c.pool.clear()
	c.shards.clear()
	return nil
}

// CreateShardedTable creates a table of a sharded database whose rows
// are split between the shards by keyColumns, the first columns of its
// primary key. Rows that agree on them are in one shard, and a statement
// that names them runs on that shard alone. keyColumns that are none, or
// not the first columns of the primary key, are refused with
// CodeInvalidRequest before anything is sent. A sharded database refuses
// CreateTable: each of its tables is made by this or by
// CreateReferenceTable.
func (c *Client) CreateShardedTable(ctx context.Context, t TableDef, keyColumns ...string) error {
	primary := t.spec.PrimaryKey
	if len(keyColumns) == 0 || len(keyColumns) > len(primary) || !slices.Equal(primary[:len(keyColumns)], keyColumns) {
		return dbError(CodeInvalidRequest, "the shard key of table %q is the first columns of its primary key %s: not %s", t.spec.Name, quotedNames(primary), quotedNames(keyColumns))
	}
	return ok(c.call(ctx, shardCreateTableRequest(t.spec, len(keyColumns), false)))
}

// quotedNames is names as a refusal lists them: ["customer", "n"].
func quotedNames(names []string) string {
	quoted := make([]string, len(names))
	for i, name := range names {
		quoted[i] = strconv.Quote(name)
	}
	return "[" + strings.Join(quoted, ", ") + "]"
}

// CreateReferenceTable creates a reference table of a sharded database,
// copied whole into every shard. For small tables read beside the others
// and seldom written: every statement finds it on its own shard, and a
// write to it is made on all of the shards or on none.
func (c *Client) CreateReferenceTable(ctx context.Context, t TableDef) error {
	return ok(c.call(ctx, shardCreateTableRequest(t.spec, 0, false)))
}

// ------------------------------------------------------------ transactions

func (c *Client) begin(ctx context.Context, kind ast.TxnKind) (*Transaction, error) {
	l, err := c.pool.acquire(ctx)
	if err != nil {
		return nil, err
	}
	if c.pool.sharded.Load() {
		l.release()
		return c.across(kind), nil
	}
	if err := ok(l.conn.call(ctx, beginRequest(kind, millis(c.config.LockWait)))); err != nil {
		l.release()
		return nil, err
	}
	l.held = true
	return newTransaction(l), nil
}

// beginLater is a transaction that begins on the server with its first
// statement: the two travel as one request. Until then nothing has been
// sent, and it reads and holds nothing.
func (c *Client) beginLater(ctx context.Context, kind ast.TxnKind) (*Transaction, error) {
	l, err := c.pool.acquire(ctx)
	if err != nil {
		return nil, err
	}
	if c.pool.sharded.Load() {
		l.release()
		return c.across(kind), nil
	}
	tx := newTransaction(l)
	tx.pending = &beginning{kind, millis(c.config.LockWait)}
	return tx, nil
}

// across is a transaction of a sharded database, which has begun
// nowhere: it begins on each shard its statements come to, and on none
// before.
func (c *Client) across(kind ast.TxnKind) *Transaction {
	tx := newTransaction(nil)
	tx.across = &across{whole: c.pool, shards: &c.shards, kind: kind, lockWaitMs: millis(c.config.LockWait)}
	return tx
}

// Begin starts a transaction that is the database's only writer until it
// ends. It waits for any other writer to finish, and every other writer
// then waits for it: keep it short. Its commit cannot conflict. In a
// sharded database it is the only writer of one shard, and a statement
// of it for a second is refused with CodeSeveralShards.
func (c *Client) Begin(ctx context.Context) (*Transaction, error) {
	return c.begin(ctx, ast.TxnExclusive)
}

// BeginOptimistic starts a transaction that may write and holds nobody
// up: it runs beside other writers, on a copy of the database that only
// it sees. Its Commit checks that no commit made meanwhile has changed
// anything it was told; if one has, the commit fails with CodeConflict,
// nothing of the transaction takes effect, and it can be run again.
// Transaction does all of that.
func (c *Client) BeginOptimistic(ctx context.Context) (*Transaction, error) {
	return c.begin(ctx, ast.TxnOptimistic)
}

// BeginRead starts a transaction that only reads. It sees the database
// as of this moment whatever is written meanwhile, and blocks nobody.
func (c *Client) BeginRead(ctx context.Context) (*Transaction, error) {
	return c.begin(ctx, ast.TxnRead)
}

// Transaction runs work in a writing transaction: commits if it returns
// nil, rolls back if it returns an error or panics. The result is as if
// nothing else had written while it ran.
//
// work may be called more than once. It runs first beside other writers
// (see BeginOptimistic), so that it holds nobody up while it waits for
// its statements' answers. If another writer's commit then proves to
// have changed something it read, that run is undone whole and work is
// called again: once more the same way, and after that as the
// database's only writer, which cannot fail so. work should therefore do
// nothing but talk to the database through the transaction it is given;
// use Exclusive for work that must run exactly once.
//
// How many runs it gets beside the others is Config.OptimisticRuns, 2
// unless set. While more than a third of this client's transactions
// conflict on their first run, a second such run would mostly conflict
// again, and a transaction that conflicts goes straight to the write
// lock instead; and only one transaction in eight is then run beside the
// others at all, which is enough to notice when the conflicts are over.
//
// The transaction begins on the server with its first statement, not
// when work is called: the two are sent as one request. What it sees of
// the database is as of that statement. (For statements that need no
// answers from each other, Batch sends the whole transaction as one.)
//
// In a sharded database the only writer of one shard is not the only
// writer of another. Work whose run came to several shards, or that, run
// as the only writer, is refused a second with CodeSeveralShards, is run
// beside the other writers again for as long as it conflicts: 24 runs
// in all, after which the last conflict is returned.
func (c *Client) Transaction(ctx context.Context, work func(tx *Transaction) error) error {
	// Where conflicts are the rule, a run beside the others mostly
	// conflicts: a second such run is not made, and of the first runs
	// only enough to notice when that is over.
	standsFor, first := c.pool.firstRun()
	runs := 0
	var conflict error
	// spanned is whether a run came to several shards: none can then be
	// the only writer.
	spanned := false
	for attempt := range c.config.OptimisticRuns {
		if attempt == 0 && !first || attempt > 0 && c.pool.contended() {
			break
		}
		runs++
		conflicted, across, err := c.optimistic(ctx, work)
		if !conflicted {
			if err == nil && attempt == 0 {
				c.pool.noteFirstRun(false, standsFor)
			}
			return err
		}
		conflict = err
		if attempt == 0 {
			c.pool.noteFirstRun(true, 1)
		}
		if across {
			spanned = true
			break
		}
	}
	if !spanned {
		runs++
		severalShards, err := c.exclusive(ctx, work)
		if !severalShards {
			return err
		}
	}
	for ; runs < runsAcrossShards; runs++ {
		// After the second run each waits a moment first, more each time
		// up to 10 ms, for the commits it conflicts with to be over.
		if runs > 1 {
			select {
			case <-time.After(time.Duration(min(runs, 10)) * time.Millisecond):
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		conflicted, _, err := c.optimistic(ctx, work)
		if !conflicted {
			return err
		}
		conflict = err
	}
	return conflict
}

// optimistic runs work once beside the other writers and commits it.
// conflicted is whether a commit made meanwhile changed something the
// run was told: nothing of it took effect, and it can be run again.
// spanned is whether the run came to several shards of a sharded
// database.
func (c *Client) optimistic(ctx context.Context, work func(tx *Transaction) error) (conflicted, spanned bool, err error) {
	tx, err := c.beginLater(ctx, ast.TxnOptimistic)
	if err != nil {
		return false, false, err
	}
	if err := run(tx, work); err != nil {
		conflicted := tx.Conflicted()
		tx.abandon()
		return conflicted, tx.spans(), err
	}
	err = tx.Commit(ctx)
	return isCode(err, CodeConflict), tx.spans(), err
}

// run calls work, rolling the transaction back if work panics.
func run(tx *Transaction, work func(tx *Transaction) error) error {
	finished := false
	defer func() {
		if !finished {
			tx.abandon()
		}
	}()
	err := work(tx)
	finished = true
	return err
}

// Exclusive runs work, once, in a transaction that is the database's
// only writer while it runs (see Begin). It becomes the writer with its
// first statement, which is when it begins on the server.
func (c *Client) Exclusive(ctx context.Context, work func(tx *Transaction) error) error {
	_, err := c.exclusive(ctx, work)
	return err
}

// exclusive is Exclusive. severalShards is whether the run failed where
// the server refused it a second shard of a sharded database: nothing of
// it took effect, and it can be run beside the other writers.
func (c *Client) exclusive(ctx context.Context, work func(tx *Transaction) error) (severalShards bool, err error) {
	tx, err := c.beginLater(ctx, ast.TxnExclusive)
	if err != nil {
		return false, err
	}
	if err := run(tx, work); err != nil {
		severalShards := tx.spansShards()
		tx.abandon()
		return severalShards, err
	}
	err = tx.Commit(ctx)
	return isCode(err, CodeSeveralShards) || err != nil && tx.spansShards(), err
}

// Serial runs work, once, in a transaction that is the database's only
// writer while it runs, as Exclusive does, but without first waiting for
// the commits before it to reach the disk: for transactions that queue
// for the same rows.
//
// An Exclusive transaction shows work only what is on disk, so each
// begins by waiting for the sync of the one before it, and a queue of
// them moves at one sync apiece. Here work reads the newest commit as it
// stands, which a crash in the next moment may still take back, and
// nothing leaves this call until that cannot happen: the error work
// returns, or nil, is given to the caller only once every commit the
// transaction read is on disk, and its own with them. The transactions
// then follow each other as fast as they run and share the syncs.
//
// If that never comes to pass, because the disk fails first, the call
// returns the disk's error whatever work returned: what work made of a
// commit that may never have been is nobody's to act on.
//
// The price is a rule for work: it must do nothing but talk to the
// database through the transaction it is given. Whatever else it did
// with what it read (a message sent, a line written) could be about a
// commit that, after a crash, was never made. What it leaves for the
// caller once Serial returns is safe to act on, as with any other
// transaction.
//
// Only a database held in this process (the package embedded) has such
// transactions. Over a connection to a server this is Exclusive.
func (c *Client) Serial(ctx context.Context, work func(tx *Transaction) error) error {
	l, err := c.pool.acquire(ctx)
	if err != nil {
		return err
	}
	began, err := l.conn.beginSerial(ctx, c.config.LockWait)
	if err != nil {
		l.release()
		return err
	}
	if !began {
		l.release()
		return c.Exclusive(ctx, work)
	}
	l.held = true
	tx := newTransaction(l)
	if err := run(tx, work); err != nil {
		// work's error may rest on what it read, so it is the caller's
		// only once that is on disk, which is what the rollback waits
		// for. If the wait fails (the disk did, and the commit work read
		// may be one that never was), the caller is told that and not
		// what work made of the commit. A transaction work ended itself
		// has waited already.
		if tx.Ended() {
			return err
		}
		if lost := tx.Rollback(context.Background()); lost != nil {
			return lost
		}
		return err
	}
	return tx.Commit(ctx)
}

// Read runs work in a transaction that only reads: work sees one moment
// of the database, that of its first statement.
func (c *Client) Read(ctx context.Context, work func(tx *Transaction) error) error {
	tx, err := c.beginLater(ctx, ast.TxnRead)
	if err != nil {
		return err
	}
	defer tx.abandon()
	return run(tx, work)
}

// ------------------------------------------------------------ named locks

// Lock takes the named lock, waiting as long as it takes, or until ctx
// is done. The lock belongs to the guard, not to a transaction: it is
// held until Unlock. For work that only one process should do at a time,
// such as migrations.
func (c *Client) Lock(ctx context.Context, name string) (*LockGuard, error) {
	for {
		guard, err := c.lockFor(ctx, name, lockSlice)
		if err != nil || guard != nil {
			return guard, err
		}
		if err := ctx.Err(); err != nil {
			return nil, &DbError{Code: CodeLockTimeout, Message: "waiting for the lock " + strconv.Quote(name) + ": " + err.Error(), cause: err}
		}
	}
}

// TryLock takes the named lock if nobody holds it, and gives nil if
// somebody does.
func (c *Client) TryLock(ctx context.Context, name string) (*LockGuard, error) {
	return c.lockFor(ctx, name, 0)
}

func (c *Client) lockFor(ctx context.Context, name string, waitMs uint64) (*LockGuard, error) {
	l, err := c.pool.acquire(ctx)
	if err != nil {
		return nil, err
	}
	res, err := l.conn.call(ctx, lockRequest(name, waitMs))
	if err == nil && res.tag != resFlag {
		err = unexpected("lock")
	}
	if err != nil || !res.flag {
		l.release()
		return nil, err
	}
	l.held = true
	return &LockGuard{lease: l, name: name}, nil
}

// Admin is the server-wide operations. Most need the administrator's
// password.
func (c *Client) Admin() *Admin { return &Admin{c} }

// ------------------------------------------------------------------ admin

// Admin is the server-wide operations. See Client.Admin.
type Admin struct{ client *Client }

func (a *Admin) CreateDatabase(ctx context.Context, name, password string) error {
	return ok(a.client.call(ctx, createDatabaseRequest(name, password, false)))
}

func (a *Admin) CreateDatabaseIfNotExists(ctx context.Context, name, password string) error {
	return ok(a.client.call(ctx, createDatabaseRequest(name, password, true)))
}

// CreateShardedDatabase asks a server of a cluster to make a sharded
// database: one database to whoever connects to it by its name, with its
// tables split between shards, which the cluster spreads over its
// servers. shards is how many: a power of two from 1 to 1024. Its tables
// are made with Client.CreateShardedTable and
// Client.CreateReferenceTable. A server that is not one of a cluster
// refuses with CodeInvalidRequest.
func (a *Admin) CreateShardedDatabase(ctx context.Context, name, password string, shards uint32) error {
	return ok(a.client.call(ctx, createShardedRequest(name, password, shards, false)))
}

// CreateShardedDatabaseIfNotExists is CreateShardedDatabase unless a
// database of that name exists, which is left as it is.
func (a *Admin) CreateShardedDatabaseIfNotExists(ctx context.Context, name, password string, shards uint32) error {
	return ok(a.client.call(ctx, createShardedRequest(name, password, shards, true)))
}

// ShardKey is a table of a database that Admin.ShardDatabase makes
// sharded, with the columns it is split by: the first columns of its
// primary key, in their order, or none for a reference table.
type ShardKey struct {
	Table   string
	Columns []string
}

// ShardDatabase asks a server of a cluster to make database name sharded
// where it is, of at least shards shards, with nothing copied and writes
// refused only for moments (docs/SCALING.md, section 7). A database that
// is not sharded names each of its tables in tables with the columns it
// is split by, the first of its primary key, or none for a reference
// table, sent in the order given; a table that may not be what that
// makes it is refused by name, and nothing is changed. Of a sharded
// database, tables is empty, and shards are split until there are
// shards.
func (a *Admin) ShardDatabase(ctx context.Context, name string, shards uint32, tables ...ShardKey) error {
	return ok(a.client.call(ctx, shardDatabaseRequest(name, shards, tables)))
}

// DropDatabase removes a database and its files.
func (a *Admin) DropDatabase(ctx context.Context, name string) error {
	return ok(a.client.call(ctx, dropDatabaseRequest(name, false)))
}

func (a *Admin) DropDatabaseIfExists(ctx context.Context, name string) error {
	return ok(a.client.call(ctx, dropDatabaseRequest(name, true)))
}

func (a *Admin) SetPassword(ctx context.Context, name, password string) error {
	return ok(a.client.call(ctx, setPasswordRequest(name, password)))
}

func (a *Admin) ListDatabases(ctx context.Context) ([]string, error) {
	res, err := a.client.call(ctx, adminRequest(adminListDatabases, nil))
	if err != nil {
		return nil, err
	}
	if res.tag != resNames {
		return nil, unexpected("list databases")
	}
	return res.names, nil
}

// Checkpoint moves everything the log holds into the data file.
func (a *Admin) Checkpoint(ctx context.Context) error {
	return ok(a.client.call(ctx, adminRequest(adminCheckpoint, nil)))
}

func (a *Admin) text(ctx context.Context, sub uint8, what string) (string, error) {
	res, err := a.client.call(ctx, adminRequest(sub, nil))
	if err != nil {
		return "", err
	}
	if res.tag != resText {
		return "", unexpected(what)
	}
	return res.text, nil
}

// Check verifies the files of the connection's database, or of every
// database on an administering connection. It returns a report, and an
// error if anything is wrong.
func (a *Admin) Check(ctx context.Context) (string, error) {
	return a.text(ctx, adminCheck, "check")
}

// Stats is a report of the server's counters.
func (a *Admin) Stats(ctx context.Context) (string, error) {
	return a.text(ctx, adminStats, "stats")
}

// Dump writes a dump of the named databases, or of all of them when none
// is named, to out. The dump is each database as of one moment, taken
// without stopping writers. It returns the bytes written.
func (a *Admin) Dump(ctx context.Context, out io.Writer, databases ...string) (int64, error) {
	l, err := a.client.pool.acquire(ctx)
	if err != nil {
		return 0, err
	}
	defer l.release()
	c := l.conn
	if err := c.send(ctx, dumpRequest(databases)); err != nil {
		return 0, err
	}
	var written int64
	for {
		// Each frame is waited for as long as a whole answer is.
		frameCtx, cancel := context.WithTimeout(ctx, c.patience)
		res, err := c.receive(frameCtx)
		cancel()
		if err != nil {
			return written, err
		}
		switch res.tag {
		case resChunk:
			n, err := out.Write(res.chunk)
			written += int64(n)
			if err != nil {
				// The rest of the dump is still on its way: the
				// connection stays marked broken and is closed.
				return written, err
			}
		case resOk:
			c.settle()
			return written, nil
		case resError:
			c.settle()
			if res.err.Code == CodeUnavailable {
				c.gone = true
			}
			return written, res.err
		default:
			return written, unexpected("dump")
		}
	}
}

// restoreChunk is how much of a dump each request of a restore carries.
const restoreChunk = 1 << 20

// Restore loads a dump read from source. Each database in it is created;
// one that already exists is an error unless replace is set, which swaps
// it for the dump's. Nothing is changed unless the whole dump is read and
// verified.
func (a *Admin) Restore(ctx context.Context, source io.Reader, replace bool) error {
	l, err := a.client.pool.acquire(ctx)
	if err != nil {
		return err
	}
	defer l.release()
	c := l.conn
	// Until the restore ends, the connection holds a half-loaded dump.
	l.held = true
	if err := ok(c.call(ctx, restoreBeginRequest(replace))); err != nil {
		return err
	}
	chunk := make([]byte, restoreChunk)
	for {
		n, readErr := io.ReadFull(source, chunk)
		if n > 0 {
			if err := ok(c.call(ctx, restoreChunkRequest(chunk[:n]))); err != nil {
				return err
			}
		}
		if errors.Is(readErr, io.EOF) || errors.Is(readErr, io.ErrUnexpectedEOF) {
			break
		}
		if readErr != nil {
			return readErr
		}
	}
	err = ok(c.call(ctx, adminRequest(adminRestoreEnd, nil)))
	if !c.unsent {
		// Never sent, the restore is still unfinished on the server,
		// and the connection is closed rather than pooled.
		l.held = false
	}
	return err
}
