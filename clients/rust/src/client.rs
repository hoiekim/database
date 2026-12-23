//! The client: statements, transactions, named locks, administration.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::expr::Expr;
use database_protocol::message::{Admin as AdminRequest, BatchItem, Ddl, Moment, Request, Response, TxnKind, EXPLAIN_COLUMNS, EXPLAIN_WAY};
use database_protocol::query::{Delete, Insert, Query, Update};
use database_protocol::rights::Rights;
use database_protocol::schema::{ColumnDef, IndexDef, TableDef};
use database_protocol::value::{Timestamp, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::config::Config;
use crate::conn::{Pool, PooledConn};
use crate::local::Local;
use crate::row::{Row, Rows};

fn unexpected(what: &str) -> DbError {
    DbError::new(ErrorCode::Connection, format!("the server answered {what} with something else"))
}

fn rows(response: Response) -> DbResult<Rows> {
    match response {
        Response::Rows { set, .. } => Ok(Rows::new(set)),
        _ => Err(unexpected("a statement")),
    }
}

fn ok(response: Response) -> DbResult<()> {
    match response {
        Response::Ok => Ok(()),
        _ => Err(unexpected("a command")),
    }
}

/// What a query made the server read: the answer of `Db::explain`.
///
/// A query reads the range it names, in order, and filters what that
/// gives; one that names none reads a range the server chose from its
/// filter, or the whole table. What can be wrong with either is that
/// far more is read than the query returns, and these figures say so,
/// with the way in that was taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Explained {
    /// Entries read from indexes: those of an ordered index's range, the
    /// children a tree walk found, a search's hits.
    pub index_entries: u64,
    /// Rows read from tables: in key order, through an index, and by
    /// joins and subqueries.
    pub rows_read: u64,
    /// Rows the query returned.
    pub rows_returned: u64,
    /// How long the server took over it.
    pub took: std::time::Duration,
    /// The way into each table: the query's own if it named one, then
    /// each the server chose, for the query or for a join or subquery
    /// of it, marked `chosen`. For example `"mails" by index
    /// "mails_user_date", chosen`, or `"mails" by the whole table,
    /// chosen` where nothing fit.
    pub way: String,
}

fn explained(response: Response) -> DbResult<Explained> {
    let rows = rows(response)?;
    let row = rows.one()?;
    let figure = |n: usize| row.get::<i64>(EXPLAIN_COLUMNS[n]).map(|v| v.max(0) as u64);
    Ok(Explained { index_entries: figure(0)?, rows_read: figure(1)?, rows_returned: figure(2)?, took: std::time::Duration::from_micros(figure(3)?), way: row.get(EXPLAIN_WAY)? })
}

/// A query, an insert, an update or a delete: what can be prepared, and
/// what a batch holds.
pub trait Statement {
    #[doc(hidden)]
    fn into_request(self) -> Request;
}

impl Statement for Query {
    fn into_request(self) -> Request {
        Request::Query(self)
    }
}

impl Statement for Insert {
    fn into_request(self) -> Request {
        Request::Insert(self)
    }
}

impl Statement for Update {
    fn into_request(self) -> Request {
        Request::Update(self)
    }
}

impl Statement for Delete {
    fn into_request(self) -> Request {
        Request::Delete(self)
    }
}

/// A statement to run many times with different values, as a prepared
/// statement is in SQL. Where the values go it says `param(0)`,
/// `param(1)`, and so on; `Db::execute` then runs it with a value for
/// each.
///
/// Each connection sends the statement to the server once, which keeps
/// it as it is decoded; after that only its number and the values
/// travel. That is most of what a small request costs either side, so it
/// is worth doing for whatever an application runs often: build each such
/// statement once, when the application starts, and keep it.
///
/// ```ignore
/// let by_token = Prepared::new(
///     Query::table("sessions").index("sessions_token", KeyRange::eq([param(0)])).filter(col("expires_at").gt(now())),
/// );
/// let session = db.execute(&by_token, [token_hash]).await?.opt();
/// ```
///
/// Cheap to clone and to share between tasks. It belongs to no client or
/// connection, and may be used with any, inside a transaction or not.
#[derive(Clone, Debug)]
pub struct Prepared {
    /// What connections know it by: unlike any other's in this process.
    id: u64,
    statement: Arc<Request>,
}

impl Prepared {
    pub fn new(statement: impl Statement) -> Prepared {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Prepared { id: NEXT.fetch_add(1, Ordering::Relaxed), statement: Arc::new(statement.into_request()) }
    }

    /// The request that runs it with these values. The statement goes
    /// along; a connection that has sent it before leaves it out.
    fn run<V: Into<Value>>(&self, params: impl IntoIterator<Item = V>) -> Request {
        Request::Prepared { id: self.id, statement: Some(self.statement.clone()), params: params.into_iter().map(Into::into).collect() }
    }
}

/// Statements to run as one transaction, sent to the server whole: see
/// `Client::batch`.
#[derive(Clone, Debug, Default)]
pub struct Batch {
    items: Vec<BatchItem>,
}

impl Batch {
    pub fn new() -> Batch {
        Batch::default()
    }

    /// Adds a statement, to run after those added before it.
    #[allow(clippy::should_implement_trait)]
    pub fn add(mut self, statement: impl Statement) -> Batch {
        self.items.push(BatchItem { statement: statement.into_request(), expect: None });
        self
    }

    /// Adds a prepared statement with the values to run it with.
    pub fn add_prepared<V: Into<Value>>(mut self, prepared: &Prepared, params: impl IntoIterator<Item = V>) -> Batch {
        self.items.push(BatchItem { statement: prepared.run(params), expect: None });
        self
    }

    /// Says how many rows the statement added last must affect (a query:
    /// return). If it affects any other number the batch stops there
    /// with `ErrorCode::Unmet`, and nothing of it takes effect. This is
    /// how a later statement is made to depend on an earlier one: debit
    /// an account `filter`ed on its balance and `expect(1)`, and the
    /// credit after it happens only if the debit did.
    pub fn expect(mut self, rows: u64) -> Batch {
        if let Some(last) = self.items.last_mut() {
            last.expect = Some(rows);
        }
        self
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// What a `Client` and a `Transaction` have in common, so code that reads
/// and writes can be handed either: `async fn find(db: &impl Db, ..)`.
///
/// On a `Client` each statement is its own transaction: it takes effect
/// whole or not at all, and is durable when the call returns.
pub trait Db: Sync {
    /// Sends one request and returns its answer. The other methods are
    /// built on this.
    fn call(&self, request: Request) -> impl Future<Output = DbResult<Response>> + Send;

    /// `call`, for a request that is behind a pointer already. A request
    /// is some hundreds of bytes whatever it asks, and passes through
    /// several hands on its way; the statements below are put behind a
    /// pointer where they are made, and are handed on as that.
    #[doc(hidden)]
    fn call_boxed(&self, request: Box<Request>) -> impl Future<Output = DbResult<Response>> + Send {
        async move { self.call(*request).await }
    }

    /// Runs a query.
    fn query(&self, query: Query) -> impl Future<Output = DbResult<Rows>> + Send {
        let request = Box::new(Request::Query(query));
        async move { rows(self.call_boxed(request).await?) }
    }

    /// Runs a query that gives at most one row.
    fn query_opt(&self, query: Query) -> impl Future<Output = DbResult<Option<Row>>> + Send {
        async move { Ok(self.query(query).await?.opt()) }
    }

    /// Runs a query that must give exactly one row.
    fn query_one(&self, query: Query) -> impl Future<Output = DbResult<Row>> + Send {
        async move { self.query(query).await?.one() }
    }

    /// The row with this primary key.
    fn get<E: Into<Expr> + Send>(&self, table: &str, key: impl IntoIterator<Item = E> + Send) -> impl Future<Output = DbResult<Option<Row>>> + Send {
        let query = Query::table(table).key(key);
        async move { self.query_opt(query).await }
    }

    /// Inserts rows. The result holds what `returning` asked for and, as
    /// `affected`, how many rows were inserted or updated.
    fn insert(&self, insert: Insert) -> impl Future<Output = DbResult<Rows>> + Send {
        let request = Box::new(Request::Insert(insert));
        async move { rows(self.call_boxed(request).await?) }
    }

    fn update(&self, update: Update) -> impl Future<Output = DbResult<Rows>> + Send {
        let request = Box::new(Request::Update(update));
        async move { rows(self.call_boxed(request).await?) }
    }

    fn delete(&self, delete: Delete) -> impl Future<Output = DbResult<Rows>> + Send {
        let request = Box::new(Request::Delete(delete));
        async move { rows(self.call_boxed(request).await?) }
    }

    /// Runs a query and says what it made the server read, instead of
    /// giving its rows: see `Explained`. For finding out why a query is
    /// slow, or whether one will be when the table has grown.
    fn explain(&self, query: Query) -> impl Future<Output = DbResult<Explained>> + Send {
        async move { explained(self.call(Request::Explain(Box::new(Request::Query(query)))).await?) }
    }

    /// The same for a prepared query run with these values.
    fn explain_prepared<V: Into<Value>>(&self, prepared: &Prepared, params: impl IntoIterator<Item = V>) -> impl Future<Output = DbResult<Explained>> + Send {
        let request = Request::Explain(Box::new(prepared.run(params)));
        async move { explained(self.call(request).await?) }
    }

    /// Runs a prepared statement with a value for each of its `param`s,
    /// in order: see `Prepared`. The result is what the statement gives
    /// when run as it is: a query's rows, or what a write returns.
    fn execute<V: Into<Value>>(&self, prepared: &Prepared, params: impl IntoIterator<Item = V>) -> impl Future<Output = DbResult<Rows>> + Send {
        let request = Box::new(prepared.run(params));
        async move { rows(self.call_boxed(request).await?) }
    }

    /// Creates a table. An error if one of that name exists.
    fn create_table(&self, def: TableDef) -> impl Future<Output = DbResult<()>> + Send {
        async move { ok(self.call(Request::Ddl(Ddl::CreateTable { def, if_not_exists: false })).await?) }
    }

    /// Creates a table unless one of that name exists. Does not compare
    /// the definitions: use `describe` and `add_column` to bring an
    /// existing table up to date.
    fn create_table_if_not_exists(&self, def: TableDef) -> impl Future<Output = DbResult<()>> + Send {
        async move { ok(self.call(Request::Ddl(Ddl::CreateTable { def, if_not_exists: true })).await?) }
    }

    fn drop_table(&self, name: &str) -> impl Future<Output = DbResult<()>> + Send {
        let name = name.to_string();
        async move { ok(self.call(Request::Ddl(Ddl::DropTable { name, if_exists: false })).await?) }
    }

    fn drop_table_if_exists(&self, name: &str) -> impl Future<Output = DbResult<()>> + Send {
        let name = name.to_string();
        async move { ok(self.call(Request::Ddl(Ddl::DropTable { name, if_exists: true })).await?) }
    }

    /// Adds a column. Existing rows read its default, or NULL.
    fn add_column(&self, table: &str, column: ColumnDef) -> impl Future<Output = DbResult<()>> + Send {
        let table = table.to_string();
        async move { ok(self.call(Request::Ddl(Ddl::AddColumn { table, column, if_not_exists: false })).await?) }
    }

    fn add_column_if_not_exists(&self, table: &str, column: ColumnDef) -> impl Future<Output = DbResult<()>> + Send {
        let table = table.to_string();
        async move { ok(self.call(Request::Ddl(Ddl::AddColumn { table, column, if_not_exists: true })).await?) }
    }

    fn drop_column(&self, table: &str, column: &str) -> impl Future<Output = DbResult<()>> + Send {
        let (table, column) = (table.to_string(), column.to_string());
        async move { ok(self.call(Request::Ddl(Ddl::DropColumn { table, column, if_exists: false })).await?) }
    }

    /// Adds an index and fills it from the rows already there. A unique
    /// index fails with `UniqueViolation` if they hold duplicates.
    fn create_index(&self, table: &str, index: IndexDef) -> impl Future<Output = DbResult<()>> + Send {
        let table = table.to_string();
        async move { ok(self.call(Request::Ddl(Ddl::CreateIndex { table, index, if_not_exists: false })).await?) }
    }

    fn create_index_if_not_exists(&self, table: &str, index: IndexDef) -> impl Future<Output = DbResult<()>> + Send {
        let table = table.to_string();
        async move { ok(self.call(Request::Ddl(Ddl::CreateIndex { table, index, if_not_exists: true })).await?) }
    }

    fn drop_index(&self, table: &str, index: &str) -> impl Future<Output = DbResult<()>> + Send {
        let (table, index) = (table.to_string(), index.to_string());
        async move { ok(self.call(Request::Ddl(Ddl::DropIndex { table, index, if_exists: false })).await?) }
    }

    fn drop_index_if_exists(&self, table: &str, index: &str) -> impl Future<Output = DbResult<()>> + Send {
        let (table, index) = (table.to_string(), index.to_string());
        async move { ok(self.call(Request::Ddl(Ddl::DropIndex { table, index, if_exists: true })).await?) }
    }

    /// Every table's definition as the server holds it.
    fn describe(&self) -> impl Future<Output = DbResult<Vec<TableDef>>> + Send {
        async move {
            match self.call(Request::Describe).await? {
                Response::Tables(tables) => Ok(tables),
                _ => Err(unexpected("describe")),
            }
        }
    }

    /// One table's definition, if the table exists.
    fn describe_table(&self, name: &str) -> impl Future<Output = DbResult<Option<TableDef>>> + Send {
        let name = name.to_string();
        async move { Ok(self.describe().await?.into_iter().find(|t| t.name == name)) }
    }

    /// The server's clock. Inside a transaction, the moment it began.
    fn now(&self) -> impl Future<Output = DbResult<Timestamp>> + Send {
        async move {
            match self.call(Request::Now).await? {
                Response::Time(t) => Ok(Timestamp(t)),
                _ => Err(unexpected("now")),
            }
        }
    }
}

/// A handle on the database, cheap to clone and share between tasks. It
/// keeps a small pool of connections and opens them as they are needed.
#[derive(Clone)]
pub struct Client {
    pool: Arc<Pool>,
}

impl Client {
    /// Connects, checking the address and the password with one
    /// connection.
    pub async fn connect(config: Config) -> DbResult<Client> {
        let client = Client::lazy(config);
        client.ping().await?;
        Ok(client)
    }

    /// Builds a client without opening a connection. Connections are
    /// opened on the first request, so a service can start while the
    /// database is temporarily unreachable.
    pub fn lazy(config: Config) -> Client {
        Client { pool: Arc::new(Pool::new(config, None)) }
    }

    /// A client of a database that is in this process (`Local`), with
    /// nothing to connect to: `hoie_database::Embedded` makes these.
    /// Of `config`, what is about statements and transactions holds
    /// (`statement_timeout`, `lock_wait`, `optimistic_runs`); what says
    /// where a server is and how many connections to keep is not read.
    pub fn local(local: Arc<dyn Local>, config: Config) -> Client {
        Client { pool: Arc::new(Pool::new(config, Some(local))) }
    }

    pub async fn connect_url(url: &str) -> DbResult<Client> {
        Client::connect(Config::from_url(url)?).await
    }

    /// Parses the URL and builds a client without opening a connection.
    /// A malformed URL still fails here; network and authentication
    /// errors wait for the first request.
    pub fn lazy_url(url: &str) -> DbResult<Client> {
        Ok(Client::lazy(Config::from_url(url)?))
    }

    pub fn config(&self) -> &Config {
        &self.pool.config
    }

    /// Whether the server answers.
    pub async fn ping(&self) -> DbResult<()> {
        ok(self.call(Request::Ping).await?)
    }

    /// In a sharded database: creates a table whose rows are split
    /// between the shards by `key`, the first columns of its primary
    /// key. Rows that agree on it are in one shard, and a statement
    /// that names it runs on that shard alone.
    #[cfg(feature = "cluster")]
    pub async fn create_sharded_table<S: AsRef<str>>(&self, def: TableDef, key: impl IntoIterator<Item = S>) -> DbResult<()> {
        let key: Vec<String> = key.into_iter().map(|column| column.as_ref().to_string()).collect();
        if key.is_empty() || !def.primary_key.starts_with(&key) {
            return Err(DbError::invalid(format!("the shard key of table {:?} is the first columns of its primary key {:?}: not {key:?}", def.name, def.primary_key)));
        }
        ok(self.call(Request::Shard(database_protocol::message::Shard::CreateTable { def, key: key.len() as u32, if_not_exists: false })).await?)
    }

    /// In a sharded database: creates a reference table, copied whole
    /// into every shard. For small tables read beside the others and
    /// seldom written: every statement finds it on its own shard, and a
    /// write to it is made on all of them at once.
    #[cfg(feature = "cluster")]
    pub async fn create_reference_table(&self, def: TableDef) -> DbResult<()> {
        ok(self.call(Request::Shard(database_protocol::message::Shard::CreateTable { def, key: 0, if_not_exists: false })).await?)
    }

    /// Sends a request that is answered in `answers` parts, and gives
    /// them: what a server of a cluster asks another on behalf of a
    /// connection of its own, whose every answer it passes on.
    #[cfg(feature = "cluster")]
    #[doc(hidden)]
    pub async fn answers(&self, request: Request, answers: usize) -> DbResult<Vec<Response>> {
        let mut conn = self.pool.acquire().await?;
        conn.conn().call_batch(request, answers).await
    }

    /// A connection of its own for several requests in a row: what a
    /// server of a cluster holds to another for a transaction of one of
    /// its own connections.
    #[cfg(feature = "cluster")]
    #[doc(hidden)]
    pub async fn keep(&self) -> DbResult<Kept> {
        let mut conn = self.pool.acquire().await?;
        conn.held = true;
        Ok(Kept(std::sync::Mutex::new(conn)))
    }

    /// Closes idle connections. The client can still be used and will
    /// reconnect.
    pub fn close(&self) {
        self.pool.clear();
    }

    /// Starts a transaction that is the database's only writer until it
    /// ends. It waits for any other writer to finish, and every other
    /// writer then waits for it: keep it short, and do not wait on
    /// anything but the database inside it. Its commit cannot conflict.
    pub async fn begin(&self) -> DbResult<Transaction> {
        self.begin_with(TxnKind::Exclusive).await
    }

    /// Starts a transaction that may write and holds nobody up: it runs
    /// beside other writers, on a copy of the database that only it
    /// sees. Its `commit` checks that no commit made meanwhile has
    /// changed anything it was told; if one has, the commit fails with
    /// `ErrorCode::Conflict`, nothing of the transaction takes effect,
    /// and it can be run again. `transaction` does all of that.
    pub async fn begin_optimistic(&self) -> DbResult<Transaction> {
        self.begin_with(TxnKind::Optimistic).await
    }

    /// Starts a transaction that only reads. It sees the database as of
    /// this moment whatever is written meanwhile, and blocks nobody.
    pub async fn begin_read(&self) -> DbResult<Transaction> {
        self.begin_with(TxnKind::Read).await
    }

    async fn begin_with(&self, kind: TxnKind) -> DbResult<Transaction> {
        let mut conn = self.pool.acquire().await?;
        let lock_wait_ms = self.pool.config.lock_wait.as_millis() as u64;
        #[cfg(feature = "cluster")]
        if let Some(shards) = self.pool.shards().await? {
            return Ok(Transaction::across(crate::shards::Across::new(self.pool.clone(), shards.clone(), kind, lock_wait_ms)));
        }
        ok(conn.conn().call(Request::Begin { kind, lock_wait_ms }).await?)?;
        conn.held = true;
        Ok(Transaction::on(conn, None))
    }

    /// A transaction that begins on the server with its first statement:
    /// the two travel as one request. Until then nothing has been sent,
    /// and it reads and holds nothing.
    async fn begin_later(&self, kind: TxnKind) -> DbResult<Transaction> {
        let conn = self.pool.acquire().await?;
        let lock_wait_ms = self.pool.config.lock_wait.as_millis() as u64;
        // In a sharded database a transaction begins on each shard its
        // statements come to, and on none before.
        #[cfg(feature = "cluster")]
        if let Some(shards) = self.pool.shards().await? {
            return Ok(Transaction::across(crate::shards::Across::new(self.pool.clone(), shards.clone(), kind, lock_wait_ms)));
        }
        Ok(Transaction::on(conn, Some((kind, lock_wait_ms))))
    }

    /// `transaction`, in a sharded database. A transaction that came to
    /// span shards cannot be the only writer of them all, so it is run
    /// beside the others again for as long as it conflicts, some dozens
    /// of times, and then fails with `ErrorCode::Conflict`. One that
    /// stayed on one shard is run there as on any database.
    #[cfg(feature = "cluster")]
    async fn transaction_across<T, E, F, Fut>(&self, mut work: F) -> Result<T, E>
    where
        F: FnMut(Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: From<DbError>,
    {
        const RUNS_ACROSS: usize = 24;
        let mut spanned = false;
        for run in 0..RUNS_ACROSS {
            if run >= self.pool.config.optimistic_runs && !spanned {
                break;
            }
            if run > 1 {
                tokio::time::sleep(std::time::Duration::from_millis(run.min(10) as u64)).await;
            }
            let tx = self.begin_later(TxnKind::Optimistic).await?;
            let outcome = work(tx.clone()).await;
            spanned = tx.spanned();
            match outcome {
                Ok(value) => match tx.commit().await {
                    Ok(()) => return Ok(value),
                    Err(e) if e.code == ErrorCode::Conflict => {}
                    Err(e) => return Err(e.into()),
                },
                Err(e) => {
                    let conflicted = tx.conflicted();
                    let _ = tx.rollback().await;
                    if !conflicted {
                        return Err(e);
                    }
                }
            }
        }
        if spanned {
            return Err(DbError::new(ErrorCode::Conflict, "the transaction across shards conflicted with other commits every time it was run").into());
        }
        self.exclusive(work).await
    }

    /// Runs `work` in a writing transaction: commits if it returns `Ok`,
    /// rolls back if it returns `Err` or panics. The result is as if
    /// nothing else had written while it ran.
    ///
    /// `work` may be called more than once. It runs first beside other
    /// writers (see `begin_optimistic`), so that it holds nobody up
    /// while it waits for its statements' answers. If another writer's
    /// commit then proves to have changed something it read, that run is
    /// undone whole and `work` is called again: once more the same way,
    /// and after that as the database's only writer, which cannot fail
    /// so. `work` should therefore do nothing but talk to the database
    /// through the transaction it is given; use `exclusive` for one that
    /// must run exactly once.
    ///
    /// How many runs it gets beside the others is `Config::optimistic_runs`,
    /// 2 unless set. While more than a third of this client's
    /// transactions conflict on their first run, a second such run would
    /// mostly conflict again, and a transaction that conflicts goes
    /// straight to the write lock instead; and only one transaction in
    /// eight is then run beside the others at all, which is enough to
    /// notice when the conflicts are over.
    ///
    /// The transaction begins on the server with its first statement, not
    /// when `work` is called: the two are sent as one request. What it
    /// sees of the database is as of that statement. (For statements
    /// that need no answers from each other, `batch` sends the whole
    /// transaction as one.)
    ///
    /// ```ignore
    /// let id = db.transaction(|tx| async move {
    ///     let row = tx.insert(Insert::into("users").set("name", "ann").returning(["id"])).await?.one()?;
    ///     tx.insert(Insert::into("audit").set("action", "user.create")).await?;
    ///     row.get::<i64>("id")
    /// }).await?;
    /// ```
    pub async fn transaction<T, E, F, Fut>(&self, mut work: F) -> Result<T, E>
    where
        F: FnMut(Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: From<DbError>,
    {
        #[cfg(feature = "cluster")]
        if self.pool.is_sharded() {
            return self.transaction_across(work).await;
        }
        // Where conflicts are the rule, a run beside the others mostly
        // conflicts: a second such run is not made, and of the first
        // runs only enough to notice when that is over.
        let first = self.pool.first_run();
        for run in 0..self.pool.config.optimistic_runs {
            if if run == 0 { first.is_none() } else { self.pool.contended() } {
                break;
            }
            let tx = self.begin_later(TxnKind::Optimistic).await?;
            let conflicted = match work(tx.clone()).await {
                Ok(value) => match tx.commit().await {
                    Ok(()) => {
                        if run == 0 {
                            self.pool.note_first_run(false, first.unwrap_or(1));
                        }
                        return Ok(value);
                    }
                    Err(e) if e.code == ErrorCode::Conflict => true,
                    Err(e) => return Err(e.into()),
                },
                Err(e) => {
                    let conflicted = tx.conflicted();
                    let _ = tx.rollback().await;
                    if !conflicted {
                        return Err(e);
                    }
                    true
                }
            };
            if run == 0 && conflicted {
                self.pool.note_first_run(true, 1);
            }
        }
        self.exclusive(work).await
    }

    /// Runs the statements of `batch` as one transaction, in one request:
    /// all of them take effect or none does, nothing else is written
    /// between them, and they are on disk when this returns. Gives one
    /// result for each statement, in order.
    ///
    /// This is for a transaction whose statements need nothing from each
    /// other's answers. Where `transaction` talks to the server once per
    /// statement and may be run again after a conflict, a batch is one
    /// round trip and runs once, as the database's only writer for the
    /// moment it takes. A statement can still be made a condition of the
    /// rest: see `Batch::expect`. A batch of queries alone reads one
    /// moment of the database and holds nobody up.
    ///
    /// ```ignore
    /// db.batch(
    ///     Batch::new()
    ///         .add(Update::table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount))
    ///         .expect(1)
    ///         .add(Update::table("accounts").key([to]).set("balance", col("balance") + amount))
    ///         .expect(1)
    ///         .add(Insert::into("ledger").set("from_id", from).set("to_id", to).set("amount", amount)),
    /// ).await?;
    /// ```
    pub async fn batch(&self, batch: Batch) -> DbResult<Vec<Rows>> {
        let statements = batch.items.len();
        if statements == 0 {
            return Ok(Vec::new());
        }
        let request = Request::Batch(batch.items);
        #[cfg(feature = "cluster")]
        let request = match self.on_its_shard(Box::new(request), statements).await {
            Ok(answers) => return answers?.into_iter().map(rows).collect(),
            Err(request) => *request,
        };
        let mut conn = self.pool.acquire().await?;
        let answers = conn.conn().call_batch(request, statements).await?;
        answers.into_iter().map(rows).collect()
    }

    /// Runs a batch of queries with every shard of a sharded database
    /// read at one moment, the same for all of them: no transaction
    /// across shards is seen on one shard and not on another. Without
    /// it, a query or a batch over several shards reads each shard as
    /// of its newest commit. A batch of queries on one database, or on
    /// one shard, reads one moment of it already, and is sent as
    /// `batch` sends it (`docs/PROTOCOL.md`, "One moment across
    /// shards").
    ///
    /// ```ignore
    /// let [orders, total] = db.batch_at_one_moment(Batch::new().add(Query::table("orders").whole()).add(Query::table("ledger").whole().select("sum", sum(col("amount"))))).await?.try_into().unwrap();
    /// ```
    #[cfg(feature = "cluster")]
    pub async fn batch_at_one_moment(&self, batch: Batch) -> DbResult<Vec<Rows>> {
        let statements = batch.items.len();
        if statements == 0 {
            return Ok(Vec::new());
        }
        if !matches!(self.pool.shards().await, Ok(Some(_))) {
            return self.batch(batch).await;
        }
        let request = match self.on_its_shard(Box::new(Request::Batch(batch.items)), statements).await {
            Ok(answers) => return answers?.into_iter().map(rows).collect(),
            Err(request) => Request::Shard(database_protocol::message::Shard::Moment(request)),
        };
        let mut conn = self.pool.acquire().await?;
        let answers = conn.conn().call_batch(request, statements).await?;
        answers.into_iter().map(rows).collect()
    }

    /// Runs `work`, once, in a transaction that is the database's only
    /// writer while it runs (see `begin`): commits if it returns `Ok`,
    /// rolls back if it returns `Err` or panics. It becomes the writer
    /// with its first statement, which is when it begins on the server.
    pub async fn exclusive<T, E, F, Fut>(&self, work: F) -> Result<T, E>
    where
        F: FnOnce(Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: From<DbError>,
    {
        let tx = self.begin_later(TxnKind::Exclusive).await?;
        match work(tx.clone()).await {
            Ok(value) => {
                tx.commit().await?;
                Ok(value)
            }
            Err(e) => {
                let _ = tx.rollback().await;
                Err(e)
            }
        }
    }

    /// Runs `work`, once, in a transaction that is the database's only
    /// writer while it runs, as `exclusive` does, but without first
    /// waiting for the commits before it to reach the disk: for
    /// transactions that queue for the same rows.
    ///
    /// An `exclusive` transaction shows `work` only what is on disk, so
    /// each begins by waiting for the sync of the one before it, and a
    /// queue of them moves at one sync apiece. Here `work` reads the
    /// newest commit as it stands, which a crash in the next moment may
    /// still take back, and nothing leaves this call until that cannot
    /// happen: the value or the error `work` returns is given to the
    /// caller only once every commit the transaction read is on disk,
    /// and its own with them. The transactions then follow each other as
    /// fast as they run and share the syncs.
    ///
    /// If that never comes to pass, because the disk fails first, the
    /// call fails with the disk's error whatever `work` returned: what
    /// `work` made of a commit that may never have been is nobody's to
    /// act on.
    ///
    /// The price is a rule for `work`: it must do nothing but talk to
    /// the database through the transaction it is given. Whatever else
    /// it did with what it read (a message sent, a line written) could
    /// be about a commit that, after a crash, was never made. What it
    /// returns is safe to act on, as with any other transaction.
    ///
    /// Only a database held in this process (`hoie_database::Embedded`)
    /// has such transactions. Over a connection to a server this is
    /// `exclusive`.
    pub async fn serial<T, E, F, Fut>(&self, work: F) -> Result<T, E>
    where
        F: FnOnce(Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: From<DbError>,
    {
        let mut conn = self.pool.acquire().await?;
        if !conn.conn().begin_serial().await? {
            drop(conn);
            return self.exclusive(work).await;
        }
        conn.held = true;
        let tx = Transaction::on(conn, None);
        match work(tx.clone()).await {
            Ok(value) => {
                tx.commit().await?;
                Ok(value)
            }
            Err(e) => {
                // `work`'s error may rest on what it read, so it is the
                // caller's only once that is on disk, which is what the
                // rollback waits for. If the wait fails (the disk did,
                // and the commit `work` read may be one that never was),
                // the caller is told that and not what `work` made of
                // the commit. A transaction `work` ended itself has
                // waited already.
                if tx.has_ended().await {
                    return Err(e);
                }
                match tx.rollback().await {
                    Ok(()) => Err(e),
                    Err(lost) => Err(lost.into()),
                }
            }
        }
    }

    /// The same for a transaction that only reads: `work` sees one moment
    /// of the database, that of its first statement.
    pub async fn read<T, E, F, Fut>(&self, work: F) -> Result<T, E>
    where
        F: FnOnce(Transaction) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: From<DbError>,
    {
        let tx = self.begin_later(TxnKind::Read).await?;
        let result = work(tx.clone()).await;
        let _ = tx.rollback().await;
        result
    }

    /// Takes the named lock, waiting as long as it takes. The lock belongs
    /// to this guard, not to a transaction: it is held until `unlock`, or
    /// until the guard is dropped or the process dies. For work that only
    /// one process should do at a time, such as migrations.
    pub async fn lock(&self, name: &str) -> DbResult<LockGuard> {
        loop {
            // Wait in slices, so a statement timeout cannot cut the wait.
            if let Some(guard) = self.lock_for(name, 5_000).await? {
                return Ok(guard);
            }
        }
    }

    /// Takes the named lock if nobody holds it.
    pub async fn try_lock(&self, name: &str) -> DbResult<Option<LockGuard>> {
        self.lock_for(name, 0).await
    }

    async fn lock_for(&self, name: &str, wait_ms: u64) -> DbResult<Option<LockGuard>> {
        let mut conn = self.pool.acquire().await?;
        match conn.conn().call(Request::Lock { name: name.to_string(), wait_ms }).await? {
            Response::Flag(true) => {
                conn.held = true;
                Ok(Some(LockGuard { conn: Some(conn), name: name.to_string() }))
            }
            Response::Flag(false) => Ok(None),
            _ => Err(unexpected("lock")),
        }
    }

    /// Server-wide operations. They need the administrator's password.
    pub fn admin(&self) -> Admin<'_> {
        Admin { client: self }
    }

    /// The roles of this client's database: who else may connect to it,
    /// and what they may do. For a client that connected with the
    /// database's own password or the administrator's, not as a role.
    pub fn roles(&self) -> Roles<'_> {
        Roles { client: self }
    }
}

impl Db for Client {
    async fn call(&self, request: Request) -> DbResult<Response> {
        self.call_boxed(Box::new(request)).await
    }

    async fn call_boxed(&self, request: Box<Request>) -> DbResult<Response> {
        // A database in this process answers a query where it is asked,
        // on no connection at all.
        let request = match &self.pool.local {
            Some(local) => match local.at_once(request, self.pool.config.statement_timeout) {
                Ok(answer) => return answer,
                Err(request) => request,
            },
            None => request,
        };
        #[cfg(feature = "cluster")]
        let request = match self.on_its_shard(request, 1).await {
            Ok(answer) => return answer.map(|mut answers| answers.pop().expect("one answer was asked for")),
            Err(request) => request,
        };
        let mut conn = self.pool.acquire().await?;
        conn.conn().call_boxed(request).await
    }
}

#[cfg(feature = "cluster")]
impl Client {
    /// Sends a statement or a batch of a sharded database straight to
    /// the shard that holds every row it names, and gives its `answers`
    /// answers. Gives the request back where there is no such shard, or
    /// the database is not sharded: it then goes to the database itself.
    async fn on_its_shard(&self, mut request: Box<Request>, answers: usize) -> Result<DbResult<Vec<Response>>, Box<Request>> {
        if !matches!(*request, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_) | Request::Prepared { .. } | Request::Batch(_)) {
            return Err(request);
        }
        let shards = match self.pool.shards().await {
            Ok(Some(shards)) => shards,
            Ok(None) => return Err(request),
            Err(e) => return Ok(Err(e)),
        };
        let Some(shard) = shards.shard_for(&request) else { return Err(request) };
        let mut conn = match shards.pool(&self.pool, shard).acquire().await {
            Ok(conn) => conn,
            Err(e) => return Ok(Err(e)),
        };
        match conn.conn().call_lent(&mut request, answers).await {
            // The map this client keeps is old: it is read again, and
            // the request, which the shard did not run, goes the long
            // way this once.
            Err(e) if e.code == ErrorCode::WrongShard => match shards.read_again(&self.pool).await {
                Ok(()) => Err(request),
                Err(e) => Ok(Err(e)),
            },
            answer => Ok(answer),
        }
    }
}

struct TxState {
    /// `None` once the transaction has ended.
    conn: Option<PooledConn>,
    /// How to begin it, while it has not begun on the server: its first
    /// statement takes the begin along.
    pending: Option<(TxnKind, u64)>,
    /// In a sharded database: the transaction as it is on each shard
    /// it has come to, in place of `conn`. `None` once it has ended.
    #[cfg(feature = "cluster")]
    across: Option<Box<crate::shards::Across>>,
}

struct TxInner {
    state: Mutex<TxState>,
    /// Whether the server has said that the transaction conflicted.
    conflicted: AtomicBool,
    /// Whether it has come to more than one shard of a sharded database.
    #[cfg(feature = "cluster")]
    spanned: AtomicBool,
}

/// An open transaction. Statements run through it see each other's
/// effects; nobody else sees them until `commit`. Dropped without a
/// commit, it is rolled back.
///
/// After a statement fails, the transaction can only be rolled back, or
/// rolled back to a savepoint taken before the failure.
#[derive(Clone)]
pub struct Transaction {
    inner: Arc<TxInner>,
}

fn ended() -> DbError {
    DbError::new(ErrorCode::TransactionAborted, "the transaction has already ended")
}

impl Transaction {
    fn on(conn: PooledConn, pending: Option<(TxnKind, u64)>) -> Transaction {
        Transaction {
            inner: Arc::new(TxInner {
                state: Mutex::new(TxState {
                    conn: Some(conn),
                    pending,
                    #[cfg(feature = "cluster")]
                    across: None,
                }),
                conflicted: AtomicBool::new(false),
                #[cfg(feature = "cluster")]
                spanned: AtomicBool::new(false),
            }),
        }
    }

    /// A transaction of a sharded database, which has begun nowhere.
    #[cfg(feature = "cluster")]
    fn across(across: crate::shards::Across) -> Transaction {
        Transaction { inner: Arc::new(TxInner { state: Mutex::new(TxState { conn: None, pending: None, across: Some(Box::new(across)) }), conflicted: AtomicBool::new(false), spanned: AtomicBool::new(false) }) }
    }

    /// Whether the transaction has come to more than one shard.
    #[cfg(feature = "cluster")]
    fn spanned(&self) -> bool {
        self.inner.spanned.load(Ordering::Relaxed)
    }

    /// Makes the transaction's changes permanent and visible. When this
    /// returns `Ok` they are on disk.
    pub async fn commit(self) -> DbResult<()> {
        self.finish(Request::Commit).await
    }

    pub async fn rollback(self) -> DbResult<()> {
        self.finish(Request::Rollback).await
    }

    async fn finish(self, request: Request) -> DbResult<()> {
        let mut state = self.inner.state.lock().await;
        #[cfg(feature = "cluster")]
        if let Some(across) = state.across.take() {
            let result = across.finish(matches!(request, Request::Commit)).await;
            return self.inner.note(result.map(|()| Response::Ok)).map(|_| ());
        }
        let mut conn = state.conn.take().ok_or_else(ended)?;
        if state.pending.take().is_some() {
            // It ran no statement, so it never began: there is nothing
            // on the server to end.
            return Ok(());
        }
        // Whatever the answer, the server has ended the transaction: an
        // error on commit means it was rolled back.
        let result = conn.conn().call(request).await;
        conn.held = false;
        ok(self.inner.note(result)?)
    }

    /// Whether the transaction was committed or rolled back already,
    /// through this handle or a clone of it.
    async fn has_ended(&self) -> bool {
        let state = self.inner.state.lock().await;
        #[cfg(feature = "cluster")]
        if state.across.is_some() {
            return false;
        }
        state.conn.is_none()
    }

    /// Whether the server has ended the transaction because a commit
    /// made beside it changed something it had read: it can be run
    /// again. Only an optimistic transaction ever is.
    pub fn conflicted(&self) -> bool {
        self.inner.conflicted.load(Ordering::Relaxed)
    }

    /// Marks a point to return to with `rollback_to`.
    pub async fn savepoint(&self, name: &str) -> DbResult<()> {
        ok(self.call(Request::Savepoint(name.to_string())).await?)
    }

    /// Undoes everything since the savepoint, which stays in place. Also
    /// clears the failed state a statement error left behind.
    pub async fn rollback_to(&self, name: &str) -> DbResult<()> {
        ok(self.call(Request::RollbackTo(name.to_string())).await?)
    }

    /// Forgets the savepoint, keeping what was done since.
    pub async fn release(&self, name: &str) -> DbResult<()> {
        ok(self.call(Request::Release(name.to_string())).await?)
    }
}

impl TxInner {
    fn note(&self, result: DbResult<Response>) -> DbResult<Response> {
        if matches!(&result, Err(e) if e.code == ErrorCode::Conflict) {
            self.conflicted.store(true, Ordering::Relaxed);
        }
        result
    }
}

impl Db for Transaction {
    async fn call(&self, request: Request) -> DbResult<Response> {
        self.call_boxed(Box::new(request)).await
    }

    async fn call_boxed(&self, request: Box<Request>) -> DbResult<Response> {
        let mut state = self.inner.state.lock().await;
        #[cfg(feature = "cluster")]
        if let Some(across) = &mut state.across {
            let result = across.call(request).await;
            if across.spans() {
                self.inner.spanned.store(true, Ordering::Relaxed);
            }
            return self.inner.note(result);
        }
        let TxState { conn, pending, .. } = &mut *state;
        let conn = conn.as_mut().ok_or_else(ended)?;
        let begin = pending.take();
        let request = match begin {
            // Its first statement: the server begins the transaction and
            // runs the statement in it. Whatever it answers, the
            // connection then carries a transaction that has to be
            // ended (see `Request::BeginWith`).
            Some((kind, lock_wait_ms)) => {
                conn.held = true;
                Box::new(Request::BeginWith { kind, lock_wait_ms, statement: request })
            }
            None => request,
        };
        let result = conn.conn().call_boxed(request).await;
        if result.is_err() && begin.is_some() && conn.conn().never_left() {
            // Refused here, before it was sent (it was too large to
            // send): the server has begun nothing. The transaction is
            // still to begin, with whatever statement comes next; were
            // it taken for begun, that statement would go out alone.
            *pending = begin;
            conn.held = false;
        }
        self.inner.note(result)
    }
}

/// A named lock held on the server. See `Client::lock`.
pub struct LockGuard {
    conn: Option<PooledConn>,
    name: String,
}

impl LockGuard {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Gives the lock up. Dropping the guard does the same by closing its
    /// connection.
    pub async fn unlock(mut self) -> DbResult<()> {
        let mut conn = self.conn.take().expect("held until unlocked");
        let result = conn.conn().call(Request::Unlock { name: self.name.clone() }).await;
        if result.is_ok() {
            conn.held = false;
        }
        ok(result?)
    }
}

/// What a role of the database may do: one entry of `Roles::list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleRights {
    pub role: String,
    /// The table the rights are on; `None` for the rights the role holds
    /// on every table, which every role is listed with, held or not.
    pub table: Option<String>,
    pub rights: Rights,
}

/// A connection kept for several requests in a row (`Client::keep`).
/// Dropped, it is closed, and its server undoes what it held: unless it
/// was `settled` after the last of them.
///
/// Behind a lock that is never waited for: whoever asks has it to
/// itself, and the lock is what lets a task that holds one be shared.
#[cfg(feature = "cluster")]
#[doc(hidden)]
pub struct Kept(std::sync::Mutex<crate::conn::PooledConn>);

#[cfg(feature = "cluster")]
impl Kept {
    /// Sends a request that is answered in `answers` parts.
    pub async fn ask(&mut self, request: Request, answers: usize) -> DbResult<Vec<Response>> {
        self.0.get_mut().unwrap_or_else(|held| held.into_inner()).conn().call_batch(request, answers).await
    }

    /// The server holds nothing for it any more: it may serve others.
    pub fn settled(mut self) {
        self.0.get_mut().unwrap_or_else(|held| held.into_inner()).held = false;
    }
}

/// The roles of a database. See `Client::roles`.
///
/// A role is a name with a password of its own and rights on tables. A
/// client connects as one by naming it (`Config::role`, `?role=` in the
/// URL) with the role's password, and each of its statements is then
/// refused unless the role holds the right for everything the statement
/// would read or change.
pub struct Roles<'a> {
    client: &'a Client,
}

impl Roles<'_> {
    async fn call(&self, request: AdminRequest) -> DbResult<Response> {
        self.client.call(Request::Admin(request)).await
    }

    /// Makes a role, which may do nothing until it is granted rights.
    pub async fn create(&self, name: &str, password: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::CreateRole { name: name.into(), password: password.into(), if_not_exists: false }).await?)
    }

    /// Makes a role unless there is one of that name, which is left as
    /// it is, password and rights.
    pub async fn create_if_not_exists(&self, name: &str, password: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::CreateRole { name: name.into(), password: password.into(), if_not_exists: true }).await?)
    }

    /// Removes a role and its rights. Its connections are refused from
    /// their next statement on.
    pub async fn drop(&self, name: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::DropRole { name: name.into(), if_exists: false }).await?)
    }

    pub async fn drop_if_exists(&self, name: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::DropRole { name: name.into(), if_exists: true }).await?)
    }

    /// Changes a role's password. Connections already open stay open.
    pub async fn set_password(&self, name: &str, password: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::SetRolePassword { name: name.into(), password: password.into() }).await?)
    }

    /// Gives a role rights on one table.
    pub async fn grant(&self, role: &str, rights: Rights, table: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::Grant { role: role.into(), table: Some(table.into()), rights }).await?)
    }

    /// Gives a role rights on every table of the database, those made
    /// later included. `Rights::SCHEMA` so given is also the right to
    /// create tables.
    pub async fn grant_everywhere(&self, role: &str, rights: Rights) -> DbResult<()> {
        ok(self.call(AdminRequest::Grant { role: role.into(), table: None, rights }).await?)
    }

    /// Takes rights on one table from a role. Fails, having changed
    /// nothing, if the role holds one of them on every table: such a
    /// right is taken with `revoke_everywhere`.
    pub async fn revoke(&self, role: &str, rights: Rights, table: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::Revoke { role: role.into(), table: Some(table.into()), rights }).await?)
    }

    /// Takes rights from a role on every table, however they were
    /// granted. When this returns, no statement that begins runs by them.
    pub async fn revoke_everywhere(&self, role: &str, rights: Rights) -> DbResult<()> {
        ok(self.call(AdminRequest::Revoke { role: role.into(), table: None, rights }).await?)
    }

    /// Every role and what it may do, by role and then by table.
    pub async fn list(&self) -> DbResult<Vec<RoleRights>> {
        let Response::Rows { set, .. } = self.call(AdminRequest::ListRoles).await? else { return Err(unexpected("list roles")) };
        let mut listed = Vec::with_capacity(set.rows.len());
        for row in set.rows {
            let [Value::Text(role), table, Value::List(names)] = <[Value; 3]>::try_from(row).map_err(|_| unexpected("list roles"))? else { return Err(unexpected("list roles")) };
            let table = match table {
                Value::Text(table) => Some(table),
                _ => None,
            };
            let mut rights = Rights::NONE;
            for name in &names {
                let Value::Text(name) = name else { return Err(unexpected("list roles")) };
                rights = rights | Rights::parse(name)?;
            }
            listed.push(RoleRights { role, table, rights });
        }
        Ok(listed)
    }
}

/// Server-wide operations. See `Client::admin`.
pub struct Admin<'a> {
    client: &'a Client,
}

impl Admin<'_> {
    async fn call(&self, request: AdminRequest) -> DbResult<Response> {
        self.client.call(Request::Admin(request)).await
    }

    pub async fn create_database(&self, name: &str, password: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::CreateDatabase { name: name.into(), password: password.into(), if_not_exists: false }).await?)
    }

    pub async fn create_database_if_not_exists(&self, name: &str, password: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::CreateDatabase { name: name.into(), password: password.into(), if_not_exists: true }).await?)
    }

    /// Removes a database and its files. Connections to it are refused
    /// from then on.
    pub async fn drop_database(&self, name: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::DropDatabase { name: name.into(), if_exists: false }).await?)
    }

    pub async fn drop_database_if_exists(&self, name: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::DropDatabase { name: name.into(), if_exists: true }).await?)
    }

    pub async fn set_password(&self, name: &str, password: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::SetPassword { name: name.into(), password: password.into() }).await?)
    }

    pub async fn list_databases(&self) -> DbResult<Vec<String>> {
        match self.call(AdminRequest::ListDatabases).await? {
            Response::Names(names) => Ok(names),
            _ => Err(unexpected("list databases")),
        }
    }

    /// Moves everything the log holds into the data file. The server does
    /// this by itself; tests and backups of the raw files call it.
    pub async fn checkpoint(&self) -> DbResult<()> {
        ok(self.call(AdminRequest::Checkpoint).await?)
    }

    /// Verifies the files of the connection's database, or of every
    /// database on an administering connection. Returns a report; an
    /// error if anything is wrong.
    pub async fn check(&self) -> DbResult<String> {
        match self.call(AdminRequest::Check).await? {
            Response::Text(report) => Ok(report),
            _ => Err(unexpected("check")),
        }
    }

    pub async fn stats(&self) -> DbResult<String> {
        match self.call(AdminRequest::Stats).await? {
            Response::Text(report) => Ok(report),
            _ => Err(unexpected("stats")),
        }
    }

    /// Writes a base of the named databases, or of all of them when
    /// none is named, to the server's archive: the data file as of a
    /// checkpoint, which the archived log after it brings to any later
    /// moment. The server writes one by itself where the archive has
    /// none; a newer one makes a restore shorter, and lets what is older
    /// be removed from the archive. Returns a line for each base.
    pub async fn base(&self, databases: &[&str]) -> DbResult<String> {
        match self.call(AdminRequest::Base { databases: databases.iter().map(|d| d.to_string()).collect() }).await? {
            Response::Text(report) => Ok(report),
            _ => Err(unexpected("base")),
        }
    }

    /// Reads the server's archive and reports what it holds of the
    /// histories `history` names: a database's name, one history's
    /// name, or nothing for all of them. An error if one is not whole:
    /// a base or a log file is damaged or missing. With `commits`, the
    /// report has a line for every commit: its position in the log, as
    /// `Moment::Position` takes it, and its time.
    pub async fn archive(&self, history: &str, commits: bool) -> DbResult<String> {
        match self.call(AdminRequest::Archive { history: history.into(), commits }).await? {
            Response::Text(report) => Ok(report),
            _ => Err(unexpected("archive")),
        }
    }

    /// Makes the database `target` what `from` held at the moment `to`,
    /// from the server's archive. `from` is a database's name, or the
    /// name of one history in the archive. `target` must not exist
    /// unless `replace` is given; replaced, it keeps its password, and
    /// new, it takes `password`. The server is as it was if this fails.
    pub async fn recover(&self, from: &str, to: Moment, target: &str, replace: bool, password: &str) -> DbResult<String> {
        match self.call(AdminRequest::Recover { from: from.into(), to, target: target.into(), replace, password: password.into() }).await? {
            Response::Text(report) => Ok(report),
            _ => Err(unexpected("recover")),
        }
    }

    /// Holds the named database for a move to another server: once this
    /// returns it takes no write, and a dump taken from then on holds
    /// every commit it ever acknowledged. Reads go on. The hold lasts as
    /// long as the guard: dropped, or lost with its connection or with
    /// the server, the database takes writes again. See `move_database`.
    #[cfg(feature = "cluster")]
    pub async fn hold(&self, name: &str) -> DbResult<Held> {
        let mut conn = self.client.pool.acquire().await?;
        // Closed when the guard goes, never used again by another.
        conn.held = true;
        ok(conn.conn().call(Request::Admin(AdminRequest::Hold { name: name.into() })).await?)?;
        Ok(Held { conn, name: name.to_string() })
    }

    /// Asks a server of a cluster to have the named database, restoring
    /// it from the cluster's archive if no server has it. With `force`,
    /// also when another server has it: for a server that is gone for
    /// good, at the price of what it committed since its last log file
    /// reached the archive.
    #[cfg(feature = "cluster")]
    pub async fn attach(&self, name: &str, force: bool) -> DbResult<()> {
        ok(self.call(AdminRequest::Attach { name: name.into(), force }).await?)
    }

    /// Asks a server of a cluster to let the named database go: all of
    /// it is then in the cluster's archive, and the next connection to
    /// it has it restored on whichever server is given it.
    #[cfg(feature = "cluster")]
    pub async fn detach(&self, name: &str) -> DbResult<()> {
        ok(self.call(AdminRequest::Detach { name: name.into() }).await?)
    }

    /// Asks a server of a cluster to make a database split into `shards`
    /// shards, a power of two: each a database of its own with this
    /// password, on that server until the cluster moves them
    /// (`docs/SCALING.md`).
    #[cfg(feature = "cluster")]
    pub async fn create_sharded_database(&self, name: &str, password: &str, shards: u32) -> DbResult<()> {
        ok(self.call(AdminRequest::CreateSharded { name: name.into(), password: password.into(), shards, if_not_exists: false }).await?)
    }

    #[cfg(feature = "cluster")]
    pub async fn create_sharded_database_if_not_exists(&self, name: &str, password: &str, shards: u32) -> DbResult<()> {
        ok(self.call(AdminRequest::CreateSharded { name: name.into(), password: password.into(), shards, if_not_exists: true }).await?)
    }

    /// Asks a server of a cluster to make database `name` sharded where it
    /// is, of at least `shards` shards, with nothing copied and writes
    /// refused only for moments (`docs/SCALING.md`, section 7). A database
    /// that is not sharded names each of its tables in `tables` with the
    /// columns it is split by, the first of its primary key, or none for
    /// a reference table; a table that may not be what that makes it is
    /// refused by name, and nothing is changed. Of a sharded database,
    /// `tables` is empty, and shards are split until there are `shards`.
    #[cfg(feature = "cluster")]
    pub async fn shard_database(&self, name: &str, shards: u32, tables: &[(&str, &[&str])]) -> DbResult<()> {
        let tables = tables.iter().map(|(table, columns)| (table.to_string(), columns.iter().map(|column| column.to_string()).collect())).collect();
        ok(self.call(AdminRequest::Shard { name: name.into(), shards, tables }).await?)
    }

    /// Writes a dump of the named databases, or of all of them when none
    /// is named, to `out`. The dump is each database as of one moment,
    /// taken without stopping writers. Returns the bytes written.
    pub async fn dump<W: AsyncWrite + Unpin>(&self, databases: &[&str], out: &mut W) -> DbResult<u64> {
        let mut conn = self.client.pool.acquire().await?;
        let request = Request::Admin(AdminRequest::Dump { databases: databases.iter().map(|d| d.to_string()).collect() });
        let wire = conn.conn().wire("a dump")?;
        wire.send(&request).await?;
        let mut written = 0u64;
        loop {
            match wire.receive().await? {
                Response::Chunk(bytes) => {
                    out.write_all(&bytes).await.map_err(|e| DbError::new(ErrorCode::Io, format!("writing the dump: {e}")))?;
                    written += bytes.len() as u64;
                }
                Response::Ok => {
                    wire.settle();
                    out.flush().await.map_err(|e| DbError::new(ErrorCode::Io, format!("writing the dump: {e}")))?;
                    return Ok(written);
                }
                Response::Error(e) => {
                    wire.settle();
                    return Err(e);
                }
                _ => return Err(unexpected("dump")),
            }
        }
    }

    /// Loads a dump read from `input`. Each database in it is created;
    /// one that already exists is an error unless `replace`, which swaps
    /// it for the dump's. Nothing is changed unless the whole dump is
    /// read and verified.
    pub async fn restore<R: AsyncRead + Unpin>(&self, input: &mut R, replace: bool) -> DbResult<()> {
        let mut conn = self.client.pool.acquire().await?;
        // Until the restore ends, the connection holds a half-loaded dump.
        conn.held = true;
        ok(conn.conn().call(Request::Admin(AdminRequest::RestoreBegin { replace })).await?)?;
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = input.read(&mut buf).await.map_err(|e| DbError::new(ErrorCode::Io, format!("reading the dump: {e}")))?;
            if n == 0 {
                break;
            }
            ok(conn.conn().call(Request::Admin(AdminRequest::RestoreChunk(buf[..n].to_vec()))).await?)?;
        }
        let result = conn.conn().call(Request::Admin(AdminRequest::RestoreEnd)).await;
        conn.held = false;
        ok(result?)
    }
}

/// A database held for a move: see `Admin::hold`.
#[cfg(feature = "cluster")]
pub struct Held {
    conn: PooledConn,
    name: String,
}

#[cfg(feature = "cluster")]
impl Held {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Drops the held database, on the connection that holds it. If the
    /// hold was lost meanwhile (the server restarted, the connection
    /// broke), so was the connection, and nothing is dropped: a database
    /// that took writes since it was copied is never removed by this.
    pub async fn drop_database(mut self) -> DbResult<()> {
        ok(self.conn.conn().call(Request::Admin(AdminRequest::DropDatabase { name: self.name.clone(), if_exists: false })).await?)
    }

    /// Lets go of the database, which takes writes again. Dropping the
    /// guard does the same: either closes its connection.
    pub fn release(self) {}
}

/// Moves a database from one server to another, with everything it
/// holds: tables, rows, counters, roles and its password. `source` and
/// `destination` are clients with each server's administrator's
/// password. Returns the bytes copied.
///
/// The database takes no write from the moment the move begins: a write
/// is answered `Unavailable`, and reads go on. It is then copied as it
/// stands, and dropped from the source only once the destination holds
/// all of it. So every commit acknowledged before the move is at the
/// destination after it, and none was acknowledged during it. A move
/// that fails, or is cut off, before the destination has been sent the
/// end of the restore leaves the database on the source, taking writes
/// again, and nothing at the destination.
///
/// The outcomes that are not one of those two come after that. The
/// connection to the source lost while it is asked to drop the
/// database: whether it did is then not known here. The connection to
/// the destination lost once it has been sent the end of the restore:
/// whether the destination put the database in place is not known
/// here. Either error says so and what to look at, and nothing is
/// removed. And a move cut off once the destination has been sent that
/// end (this future dropped, or its process or the source killed) may
/// leave the database on both; the source's then takes writes again and
/// is the one to keep.
#[cfg(feature = "cluster")]
pub async fn move_database(source: &Client, destination: &Client, name: &str) -> DbResult<u64> {
    if destination.admin().list_databases().await?.iter().any(|there| there == name) {
        return Err(DbError::new(ErrorCode::AlreadyExists, format!("the destination already has a database {name:?}: nothing was moved")));
    }
    let held = source.admin().hold(name).await?;
    let (mut into, from) = tokio::io::duplex(1 << 20);
    let dump = async {
        let dumped = source.admin().dump(&[name], &mut into).await;
        // The end of the stream, which the restore waits for.
        drop(into);
        dumped
    };
    let restore = async {
        let mut from = from;
        // When this ends early, `from` goes with it, and the dump stops
        // at its next write instead of waiting for a reader.
        destination.admin().restore(&mut from, false).await
    };
    let (dumped, restored) = tokio::join!(dump, restore);
    // A restore that failed stopped the dump too: its reason is the one.
    let bytes = match (restored, dumped) {
        // Lost on the way, the restore's end may have reached the
        // destination, which then put the database in place.
        (Err(e), _) if e.code == ErrorCode::Connection => {
            return Err(DbError::new(
                e.code,
                format!("database {name:?} was not moved: the connection to the destination was lost ({}); it takes writes again here; if the destination now has {name:?} (`database list` there), drop it there", e.message),
            ))
        }
        (Err(e), _) => return Err(DbError::new(e.code, format!("database {name:?} was not moved: the destination did not take it: {}", e.message))),
        (Ok(()), Err(e)) => {
            // The restore ended on a stream that did: it loaded nothing,
            // or it would have failed. Nothing is left to chance.
            let _ = destination.admin().drop_database_if_exists(name).await;
            return Err(DbError::new(e.code, format!("database {name:?} was not moved: the source did not give it whole: {}", e.message)));
        }
        (Ok(()), Ok(bytes)) => bytes,
    };
    match held.drop_database().await {
        Ok(()) => Ok(bytes),
        Err(e) if e.code == ErrorCode::Connection => Err(DbError::new(
            ErrorCode::Connection,
            format!(
                "database {name:?} was copied to the destination, and the connection to the source was lost as it was asked to drop it: {}. Look at the source (`database list`). If it no longer has {name:?}, the move is done. If it has, it takes writes again and is the one to keep: drop the copy at the destination",
                e.message
            ),
        )),
        Err(e) => {
            // The source refused, and keeps the database: the copy goes.
            let cleaned = destination.admin().drop_database(name).await;
            let copy = match cleaned {
                Ok(()) => "the copy at the destination was removed".to_string(),
                Err(cleaning) => format!("the copy at the destination could not be removed ({}): drop it there", cleaning.message),
            };
            Err(DbError::new(e.code, format!("database {name:?} was not moved: the source would not drop it ({}); it takes writes again, and {copy}", e.message)))
        }
    }
}
