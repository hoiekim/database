//! A sharded database, as its client sees it: one database, whose
//! statements the client sends each to the shard that has its rows.
//!
//! A sharded database is made of shards, each a database on some server
//! of a cluster. A connection that names the database itself reaches a
//! server that answers for all of it, at the price of that server
//! sending each statement on. So a client that is told the database is
//! sharded (the server's welcome says so) asks once for its **map**,
//! which says how many shards there are and which columns of each table
//! decide a row's shard, and from then on sends a statement that names
//! those columns straight to its shard: it then costs what it costs on
//! any database. Whatever names no one shard still goes to a server
//! that answers for the whole database.
//!
//! A shard that is sent a row that is not its own, or a statement for
//! rows by a key that is not its own, refuses it
//! (`ErrorCode::WrongShard`): the map changed, as a split changes it. The
//! client reads the map again, and the statement goes by the long way
//! that once.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::Poll;
use std::sync::{Arc, Mutex};

use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Request, Response, Shard, TxnKind};
use database_protocol::shard::{Map, Route};

use crate::conn::{Pool, PooledConn};

/// The shard that holds the rows with this shard key, in a sharded
/// database made with `shards` shards and not split since: for whoever
/// lays data out by shard before it is loaded. A statement finds its
/// shard by the database's own map, which this does not read.
pub fn shard_of(key: &[database_protocol::value::Value], shards: u32) -> u32 {
    database_protocol::shard::hash(key) & shards.saturating_sub(1)
}

/// What a client keeps of the sharded database it is connected to.
pub(crate) struct Shards {
    map: Mutex<Arc<Map>>,
    /// The connections to each shard this client has sent something.
    pools: Mutex<HashMap<u32, Arc<Pool>>>,
    /// Which shard is next asked what any shard can answer.
    next: AtomicU32,
}

/// The name of shard `n` of `database`, as a connection to it gives it.
fn shard_name(database: &str, n: u32) -> String {
    format!("{database}--{n}")
}

async fn read_map(whole: &Arc<Pool>) -> DbResult<Map> {
    let mut conn = whole.acquire().await?;
    let text = match conn.conn().call(Request::Shard(Shard::Map)).await? {
        Response::Text(text) => text,
        _ => return Err(DbError::new(ErrorCode::Internal, "the server gave no shard map")),
    };
    let tables = match conn.conn().call(Request::Describe).await? {
        Response::Tables(tables) => tables,
        _ => return Err(DbError::new(ErrorCode::Internal, "the server gave no tables with its shard map")),
    };
    Map::parse(&text, &tables)
}

impl Shards {
    /// Reads the database's map through `whole`, the connections to the
    /// database itself.
    pub(crate) async fn read(whole: &Arc<Pool>) -> DbResult<Shards> {
        Ok(Shards { map: Mutex::new(Arc::new(read_map(whole).await?)), pools: Mutex::new(HashMap::new()), next: AtomicU32::new(0) })
    }

    /// Reads the map again: a shard has said that the one kept is old.
    pub(crate) async fn read_again(&self, whole: &Arc<Pool>) -> DbResult<()> {
        let map = read_map(whole).await?;
        *self.map.lock().unwrap() = Arc::new(map);
        Ok(())
    }

    /// The shard a request can be sent straight to, if there is one:
    /// the one that holds every row it names, or any shard for what
    /// reads only tables that every shard holds whole.
    pub(crate) fn shard_for(&self, request: &Request) -> Option<u32> {
        let map = self.map.lock().unwrap().clone();
        match map.route(request, &[]) {
            Route::Any => Some(self.next.fetch_add(1, Ordering::Relaxed) % map.bits.len() as u32),
            route => route.one(),
        }
    }

    /// The connections to one shard, as `whole` is configured.
    pub(crate) fn pool(&self, whole: &Pool, shard: u32) -> Arc<Pool> {
        let mut pools = self.pools.lock().unwrap();
        pools
            .entry(shard)
            .or_insert_with(|| {
                let mut config = whole.config.clone();
                config.database = shard_name(&config.database, shard);
                Arc::new(Pool::new(config, None))
            })
            .clone()
    }

    pub(crate) fn clear(&self) {
        self.pools.lock().unwrap().values().for_each(|pool| pool.clear());
    }
}

/// A transaction of a sharded database: begun on each shard a statement
/// of it comes to, with the one clock, and ended on all of them at
/// once.
///
/// A statement inside it names its shard, or reads tables every shard
/// holds whole. A transaction that stays on one shard is that shard's,
/// and commits there as on any database. One that came to several
/// commits through the database's order: each shard **seals** its part
/// (ends it without committing, keeping its requests), and a server
/// that answers for the database has every shard run its part again at
/// one place in the order, where each request must answer as it did.
pub(crate) struct Across {
    /// The connections to the database itself.
    whole: Arc<Pool>,
    shards: Arc<Shards>,
    kind: TxnKind,
    lock_wait_ms: u64,
    /// What `now()` reads in it, once it has begun somewhere.
    time: Option<i64>,
    /// The shards it has begun on, each with the connection it holds.
    open: Vec<(u32, PooledConn)>,
    /// The ticket each shard gave an optimistic transaction when it began
    /// there, for its part once sealed: the seals are sent with the
    /// commit that names them.
    tickets: Vec<(u32, Vec<u8>)>,
    /// The savepoints that stand, the oldest first: a shard it comes to
    /// later is given them before anything else.
    savepoints: Vec<String>,
    /// It was refused a second shard, as its first shard's only writer:
    /// it can only be ended, and nothing of it takes effect.
    refused: bool,
    /// A statement of it failed: only a rollback is left.
    failed: bool,
}

/// What each of `futures` comes to, waited for together: one request to
/// each of several shards takes the time of the slowest, not of all.
async fn all<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut futures: Vec<Pin<Box<F>>> = futures.into_iter().map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(cx) {
                    Poll::Ready(done) => *output = Some(done),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending { Poll::Pending } else { Poll::Ready(()) }
    })
    .await;
    outputs.into_iter().map(|output| output.expect("every one is ready")).collect()
}

/// The first error of several answers, or none.
fn first_error<T>(answers: Vec<DbResult<T>>) -> DbResult<()> {
    answers.into_iter().find_map(Result::err).map_or(Ok(()), Err)
}

fn failed() -> DbError {
    DbError::new(ErrorCode::TransactionAborted, "an earlier statement failed: the transaction can only be rolled back")
}

fn several_shards() -> DbError {
    DbError::new(ErrorCode::SeveralShards, "a transaction that is its shard's only writer is on one shard: this one has come to a second. Run it with `transaction`, which runs beside other writers and may span shards")
}

fn unexpected(what: &str) -> DbError {
    DbError::new(ErrorCode::Internal, format!("a shard gave an unexpected answer to {what}"))
}

impl Across {
    pub(crate) fn new(whole: Arc<Pool>, shards: Arc<Shards>, kind: TxnKind, lock_wait_ms: u64) -> Across {
        Across { whole, shards, kind, lock_wait_ms, time: None, open: Vec::new(), tickets: Vec::new(), savepoints: Vec::new(), refused: false, failed: false }
    }

    /// Whether it has begun on more than one shard.
    pub(crate) fn spans(&self) -> bool {
        self.open.len() > 1
    }

    /// The shard a request of the transaction is for.
    fn shard_for(&self, request: &Request) -> DbResult<u32> {
        let map = self.shards.map.lock().unwrap().clone();
        let route = match request {
            Request::Ddl(_) => return Err(DbError::invalid("the tables of a sharded database are changed outside a transaction")),
            request => map.route(request, &[]),
        };
        match route {
            // What any shard answers alike, a shard it is on already does.
            Route::Any => Ok(self.open.first().map_or_else(|| self.shards.next.fetch_add(1, Ordering::Relaxed) % map.bits.len() as u32, |(shard, _)| *shard)),
            route => route.one().ok_or_else(|| DbError::invalid("inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: this one is for several shards, or for all of them. Send it on its own, or in a batch")),
        }
    }

    /// The transaction's connection to a shard, begun there if it has
    /// not been.
    async fn on(&mut self, shard: u32) -> DbResult<&mut PooledConn> {
        if let Some(at) = self.open.iter().position(|(open, _)| *open == shard) {
            return Ok(&mut self.open[at].1);
        }
        if self.kind == TxnKind::Exclusive && !self.open.is_empty() {
            self.refused = true;
            return Err(several_shards());
        }
        let pool = self.shards.pool(&self.whole, shard);
        let mut conn = pool.acquire().await?;
        match self.begin(shard, &mut conn, None).await {
            // The shard's server closed the connection: the shard was let
            // go there, as a move does, and the connections kept to it are
            // no good. Nothing of the transaction was on it; it is begun
            // again on a new connection, which finds the shard where it is
            // now.
            Err(e) if e.code == ErrorCode::Connection => {
                drop(conn);
                pool.clear();
                conn = pool.acquire().await?;
                self.begin(shard, &mut conn, None).await?;
            }
            begun => {
                begun?;
            }
        }
        for name in &self.savepoints {
            conn.conn().call(Request::Savepoint(name.clone())).await?;
        }
        self.open.push((shard, conn));
        Ok(&mut self.open.last_mut().expect("just pushed").1)
    }

    /// Whether the transaction is begun on `shard` with `request`, its
    /// first statement there, in one round trip: where it has not begun
    /// there yet, is not one that only reads, which goes on past a
    /// statement that failed, and has no savepoint the shard must be
    /// given before the statement.
    fn with_begin(&self, shard: u32, request: &Request) -> bool {
        self.kind != TxnKind::Read
            && self.savepoints.is_empty()
            && matches!(request, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_) | Request::Prepared { .. })
            && !self.open.iter().any(|(open, _)| *open == shard)
    }

    /// Begins the transaction on `shard` with its first statement there,
    /// and answers what the statement does. Whatever the answer, the
    /// shard holds the transaction from then on, unless the connection
    /// was lost.
    async fn begin_with(&mut self, shard: u32, request: Box<Request>) -> DbResult<Response> {
        if self.kind == TxnKind::Exclusive && !self.open.is_empty() {
            self.refused = true;
            return Err(several_shards());
        }
        let pool = self.shards.pool(&self.whole, shard);
        let mut conn = pool.acquire().await?;
        let mut answer = self.begin(shard, &mut conn, Some(request.clone())).await;
        // As in `on`: the shard was let go where the connection was
        // kept, and what was sent on it was undone with it.
        if matches!(&answer, Err(e) if e.code == ErrorCode::Connection) {
            drop(conn);
            pool.clear();
            conn = pool.acquire().await?;
            answer = self.begin(shard, &mut conn, Some(request)).await;
        }
        if !matches!(&answer, Err(e) if e.code == ErrorCode::Connection) {
            conn.held = true;
            self.open.push((shard, conn));
        }
        answer?.ok_or_else(|| unexpected("a statement"))
    }

    /// Begins the transaction on a shard's connection, with `statement`,
    /// its first there, if there is one: what that answers is given. An
    /// optimistic one is given the ticket its part will be sealed under.
    async fn begin(&mut self, shard: u32, conn: &mut PooledConn, statement: Option<Box<Request>>) -> DbResult<Option<Response>> {
        let answer = match (self.kind, statement) {
            (TxnKind::Optimistic, statement) => {
                let answers = if statement.is_some() { 3 } else { 2 };
                let mut answers = conn.conn().call_batch(Request::Shard(Shard::BeginWith { at: self.time, statement }), answers).await?.into_iter();
                match (answers.next(), answers.next()) {
                    (Some(Response::Time(time)), Some(Response::Chunk(ticket))) => {
                        self.time = Some(time);
                        self.tickets.push((shard, ticket));
                    }
                    _ => return Err(unexpected("the beginning of a transaction")),
                }
                answers.next()
            }
            (kind, Some(statement)) => Some(conn.conn().call(Request::BeginWith { kind, lock_wait_ms: self.lock_wait_ms, statement }).await?),
            (kind, None) => match conn.conn().call(Request::Begin { kind, lock_wait_ms: self.lock_wait_ms }).await? {
                Response::Ok => None,
                _ => return Err(unexpected("the beginning of a transaction")),
            },
        };
        conn.held = true;
        Ok(answer)
    }

    /// A savepoint made, gone back to or let go of: on every shard the
    /// transaction has begun on.
    async fn savepoint(&mut self, request: Request) -> DbResult<Response> {
        let unknown = |name: &str| DbError::not_found(format!("no savepoint {name:?}"));
        match &request {
            Request::Savepoint(name) => self.savepoints.push(name.clone()),
            Request::RollbackTo(name) => {
                let at = self.savepoints.iter().rposition(|kept| kept == name).ok_or_else(|| unknown(name))?;
                self.savepoints.truncate(at + 1);
            }
            Request::Release(name) => {
                let at = self.savepoints.iter().rposition(|kept| kept == name).ok_or_else(|| unknown(name))?;
                self.savepoints.truncate(at);
            }
            _ => unreachable!("asked only for the requests about savepoints"),
        }
        first_error(all(self.open.iter_mut().map(|(_, conn)| conn.conn().call(request.clone()))).await)?;
        Ok(Response::Ok)
    }

    pub(crate) async fn call(&mut self, request: Box<Request>) -> DbResult<Response> {
        // After a statement that failed, only a rollback is left, to
        // the transaction's beginning or to a savepoint: as on one
        // database, where the server holds to it. Here a statement can
        // fail before any shard is sent it, and no shard knows.
        if self.failed && !matches!(*request, Request::RollbackTo(_)) {
            return Err(failed());
        }
        if matches!(*request, Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_)) {
            let back = matches!(*request, Request::RollbackTo(_));
            let answer = self.savepoint(*request).await;
            // Every savepoint that stands was made before anything
            // failed: back at one, nothing has.
            self.failed &= !(back && answer.is_ok());
            return answer;
        }
        let answer = self.statement(request).await;
        // One that only reads has nothing to commit, and goes on.
        self.failed |= self.kind != TxnKind::Read && answer.is_err();
        answer
    }

    async fn statement(&mut self, request: Box<Request>) -> DbResult<Response> {
        let shard = self.shard_for(&request)?;
        let (shards, whole) = (self.shards.clone(), self.whole.clone());
        let answer = if self.with_begin(shard, &request) { self.begin_with(shard, request).await } else { self.on(shard).await?.conn().call_boxed(request).await };
        match answer {
            // The shards changed under it: nothing was run, and the
            // transaction can be run again by the map as it is now.
            Err(e) if e.code == ErrorCode::WrongShard => {
                shards.read_again(&whole).await?;
                Err(DbError::new(ErrorCode::Conflict, "the shards of the database changed while the transaction ran: nothing of it took effect, and it can be run again"))
            }
            answer => answer,
        }
    }

    /// Commits the transaction, or rolls it back, on every shard it
    /// has begun on.
    pub(crate) async fn finish(mut self, commit: bool) -> DbResult<()> {
        // Refused a second shard, what it did on the first is undone:
        // also for whoever goes on to commit regardless.
        let failed_before = commit && self.failed && !self.refused;
        let (commit, refused) = (commit && !self.refused && !self.failed, commit && self.refused);
        let mut open = std::mem::take(&mut self.open);
        let end = async |conn: &mut PooledConn, request: Request| {
            // Whatever the answer, the shard has ended it.
            let result = conn.conn().call(request).await;
            conn.held = false;
            result.map(|_| ())
        };
        if !commit || open.len() < 2 || self.kind != TxnKind::Optimistic {
            let request = if commit { Request::Commit } else { Request::Rollback };
            // Each shard ends its part at once.
            let outcome = first_error(all(open.iter_mut().map(|(_, conn)| end(conn, request.clone()))).await);
            if refused {
                return Err(DbError::new(ErrorCode::TransactionAborted, "the transaction was refused a second shard: nothing of it took effect"));
            }
            if failed_before {
                return Err(failed());
            }
            return outcome;
        }
        // On several shards: each seals its part, under the ticket it gave
        // the transaction when it began there, and the database is asked
        // to commit the parts, at one place in its order or none of them:
        // all at once. A shard brought the commit before the seal waits
        // for it.
        let parts: Option<Vec<(u32, Vec<u8>)>> = open.iter().map(|(shard, _)| self.tickets.iter().find(|(given, _)| given == shard).cloned()).collect();
        let Some(parts) = parts else {
            return Err(unexpected("the beginning of a transaction"));
        };
        let mut whole = self.whole.acquire().await?;
        type Asked<'a> = Pin<Box<dyn Future<Output = DbResult<Response>> + Send + 'a>>;
        let mut asked: Vec<Asked<'_>> = open.iter_mut().map(|(_, conn)| Box::pin(conn.conn().call(Request::Shard(Shard::Seal))) as Asked<'_>).collect();
        asked.push(Box::pin(whole.conn().call(Request::Shard(Shard::Commit { parts }))));
        let mut answers = all(asked).await;
        let committed = answers.pop().expect("the commit's answer");
        let mut failed = None;
        let mut unsealed = Vec::new();
        for ((_, conn), answer) in open.iter_mut().zip(answers) {
            match answer {
                Ok(Response::Chunk(_)) => {
                    conn.held = false;
                    continue;
                }
                Ok(_) => failed = failed.or(Some(unexpected("the sealing of a transaction"))),
                Err(e) => failed = failed.or(Some(e)),
            }
            unsealed.push(conn);
        }
        if let Some(e) = failed {
            // A part not sealed is not committed: the database's answer
            // says so, and the seal's says why. What was not sealed is
            // rolled back.
            all(unsealed.into_iter().map(|conn| end(conn, Request::Rollback))).await;
            return Err(e);
        }
        committed.map(|_| ())
    }
}
