//! A shard's part in the entries of its database's order (`order.rs`):
//! running the part of an entry it is sent, voting, and recording the
//! outcome. And, for any connection of a shard, waiting for an entry
//! that holds a row the connection would write.

use database_engine::aside::Vote;

use super::*;
use crate::order::{Part, RoleChange, Word};

/// How long a shard that is brought an entry waits for the one before
/// it, which another server is on its way with, before it says that it
/// is behind: counted from the last entry it ran, so that a shard with
/// many to run is not brought again those that wait there for their turn.
const BEHIND: Duration = Duration::from_millis(200);

/// How much of `BEHIND` is left to a shard that has run its order's
/// entries up to `ran`, for one entry that waits there. `since` is the
/// caller's, from one look to the next: what the shard had run at the
/// last, and since when. One that is not the first of those who wait
/// (`Turns::is_first`) never has none left: if each of them had the
/// shard brought all it misses, they would do so for one another.
fn left_behind(since: &mut Option<(u64, Instant)>, ran: u64, first: bool) -> Duration {
    match since {
        Some((at, when)) if *at == ran && (first || when.elapsed() < BEHIND) => BEHIND.saturating_sub(when.elapsed()),
        _ => {
            *since = Some((ran, Instant::now()));
            BEHIND
        }
    }
}

/// The requests of an optimistic transaction on one shard, kept from
/// when the transaction was sealed there until its entry of the order
/// comes to the shard, to be run again as the shard's part of it.
pub(crate) struct Sealed {
    /// The shard it ran on, and as whom: it is run again there, as
    /// that role, and for nobody else. A ticket names it to whoever
    /// holds the ticket, which is no proof of either.
    shard: String,
    role: Option<Arc<str>>,
    /// What `now()` read in the transaction.
    time: i64,
    steps: Vec<Step>,
    bytes: usize,
}

/// What a server keeps of the transactions sealed on its shards. A
/// transaction whose client went away after sealing it is forgotten
/// after a while; a shard brought the entry of one it has forgotten
/// votes no, and the transaction is run again by its client.
#[derive(Default)]
pub(crate) struct KeptSealed {
    sealed: HashMap<[u8; 16], Arc<std::sync::Mutex<Sealed>>>,
    /// The tickets given to transactions when they began on a shard,
    /// still open there: each with what tells a server waiting for the
    /// seal that the transaction has been sealed or has ended.
    reserved: HashMap<[u8; 16], tokio::sync::watch::Receiver<()>>,
    /// The tickets in the order they were given, with when.
    given: std::collections::VecDeque<(Instant, [u8; 16], usize)>,
    bytes: usize,
}

/// How long a sealed transaction is kept for its entry.
const KEPT_FOR: Duration = Duration::from_secs(60);
/// The most the requests of sealed transactions may take in memory.
const KEPT_BYTES: usize = 64 * 1024 * 1024;

/// A ticket given to a transaction when it began on a shard, for its part
/// once sealed. The transaction holds it: a server brought the entry of
/// the order that names it before the seal has come waits for the seal
/// while the transaction is open, and the ticket names nothing once the
/// transaction ends any other way, by a rollback, a failure or its
/// connection closing.
pub(crate) struct Reservation {
    ticket: [u8; 16],
    state: Arc<State>,
    /// Dropped with it: what a waiting server is told.
    _open: tokio::sync::watch::Sender<()>,
}

impl Reservation {
    fn new(state: &Arc<State>) -> Option<Reservation> {
        let cluster = state.cluster.as_ref()?;
        let (ticket, open) = cluster.sealed.lock().unwrap().reserve();
        Some(Reservation { ticket, state: state.clone(), _open: open })
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(cluster) = &self.state.cluster {
            cluster.sealed.lock().unwrap().reserved.remove(&self.ticket);
        }
    }
}

impl KeptSealed {
    fn reserve(&mut self) -> ([u8; 16], tokio::sync::watch::Sender<()>) {
        loop {
            let ticket = database_engine::db::random_uuid();
            if !self.sealed.contains_key(&ticket) && !self.reserved.contains_key(&ticket) {
                let (open, waiting) = tokio::sync::watch::channel(());
                self.reserved.insert(ticket, waiting);
                return (ticket, open);
            }
        }
    }

    /// Keeps a sealed part under the ticket its transaction was given,
    /// or under a new one.
    fn keep(&mut self, sealed: Sealed, given: Option<[u8; 16]>) -> DbResult<[u8; 16]> {
        while self.given.front().is_some_and(|(at, _, _)| at.elapsed() > KEPT_FOR) {
            let (_, ticket, _) = self.given.pop_front().expect("there is one");
            self.forget(&ticket);
        }
        if self.bytes + sealed.bytes > KEPT_BYTES {
            return Err(DbError::new(ErrorCode::Unavailable, "this server keeps as many transactions across shards waiting for their commit as it has room for: try again"));
        }
        let ticket = match given {
            Some(ticket) => {
                self.reserved.remove(&ticket);
                ticket
            }
            None => database_engine::db::random_uuid(),
        };
        self.bytes += sealed.bytes;
        self.given.push_back((Instant::now(), ticket, sealed.bytes));
        self.sealed.insert(ticket, Arc::new(std::sync::Mutex::new(sealed)));
        Ok(ticket)
    }

    fn forget(&mut self, ticket: &[u8; 16]) {
        if let Some(sealed) = self.sealed.remove(ticket) {
            self.bytes -= sealed.lock().unwrap().bytes;
        }
    }
}

/// What came of a try at running an entry's part, with the turn held.
enum Tried {
    /// The shard has voted, now or before: what it answers, and the
    /// version that must be on disk before it does.
    Voted(Vec<u8>, u64),
    /// The entry has its outcome here, or the shard is behind.
    Said(Word),
    /// The part waits for an earlier entry to have its outcome, the one
    /// at this position: it set aside what this one touches. Or, with
    /// none, for a writer that waits to have the shard alone.
    Aside(Option<u64>),
}

/// The part a transaction sealed under `ticket`. One given the ticket
/// when it began and not sealed yet is waited for, up to `wait`, while it
/// is open: its seal is on its way, sent with the commit that brought the
/// entry here.
async fn sealed_part(cluster: &crate::cluster::Cluster, ticket: [u8; 16], wait: Duration) -> Option<Arc<std::sync::Mutex<Sealed>>> {
    let until = tokio::time::Instant::now() + wait;
    loop {
        let mut open = {
            let kept = cluster.sealed.lock().unwrap();
            if let Some(sealed) = kept.sealed.get(&ticket) {
                return Some(sealed.clone());
            }
            kept.reserved.get(&ticket)?.clone()
        };
        // Told when the transaction is sealed or has ended: nothing is
        // ever sent, the sender is dropped.
        if tokio::time::timeout_at(until, open.changed()).await.is_err() {
            return None;
        }
    }
}

fn into_db(e: database_engine::error::Error) -> DbError {
    e.into_db()
}

/// A statement as an entry's part or another server sends it: with the
/// values for its parameters, if it has any, and never by a number
/// alone.
fn sent(statement: &Request, bytes: usize) -> DbResult<Stmt> {
    match statement {
        Request::Prepared { statement: Some(statement), params, .. } => Ok(Stmt { request: Held::Kept(statement.clone()), params: params.clone(), bytes }),
        Request::Prepared { statement: None, .. } => Err(DbError::invalid("a statement between servers is sent whole")),
        other => Ok(Stmt { request: Held::Own(Box::new(other.clone())), params: Vec::new(), bytes }),
    }
}

/// Runs a part's statements in `txn`. Fails with the number of the
/// statement that failed.
fn run_part(txn: &mut WriteTxn, part: &Part, sealed: Option<&std::sync::Mutex<Sealed>>, position: u64, time: i64, deadline: Option<Instant>) -> Result<Vec<Vec<Response>>, (u32, DbError)> {
    match part {
        Part::Of { bits, part } => {
            let shard = txn.raw().map_err(|e| (0, into_db(e)))?.catalog.shard.clone();
            if shard.bits != *bits {
                return Err((0, DbError::new(ErrorCode::WrongShard, format!("shard {} holds the keys of {} low bits, and was sent a part for one of {bits}, by version {} of the map: the map changed", shard.number, shard.bits, shard.map))));
            }
            run_part(txn, part, sealed, position, time, deadline)
        }
        // The requests of a transaction that ran here, each to answer
        // as it did: its client has the answers already.
        Part::Sealed(_) => match sealed {
            Some(sealed) => replay(txn, &mut sealed.lock().unwrap().steps, deadline).map(|()| Vec::new()).map_err(|e| (0, e)),
            None => Err((0, DbError::new(ErrorCode::Conflict, "the transaction's requests are no longer kept by one of its shards: nothing of it took effect, and it can be run again"))),
        },
        Part::Statements(steps) => {
            let mut answers = Vec::with_capacity(steps.len());
            for step in steps {
                let mut statement = sent(&step.statement, 0).map_err(|e| (step.n, e))?;
                if !matches!(*statement.request, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_)) {
                    return Err((step.n, DbError::invalid("a transaction across shards holds queries, inserts, updates and deletes")));
                }
                // What must be the same on every shard is drawn from
                // what every shard has of the entry: its place, its
                // time and the statement's number.
                let seed = step.seeded.then(|| position.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ (time as u64).rotate_left(32) ^ u64::from(step.n));
                txn.seed(seed).map_err(|e| (step.n, into_db(e)))?;
                let answer = run_write(txn, &mut statement, deadline).map_err(|e| (step.n, e))?;
                let affected = match answer.first() {
                    Some(Response::Rows { set, .. }) => set.affected,
                    _ => 0,
                };
                // What it had to affect over every shard is checked by
                // whoever has every shard's count.
                if let (false, Some(expected)) = (step.summed, step.expect) {
                    if expected != affected {
                        return Err((step.n, DbError::new(ErrorCode::Unmet, format!("it affected {affected} rows where it had to affect {expected}: nothing of the transaction took effect"))));
                    }
                }
                answers.push(answer);
            }
            Ok(answers)
        }
        Part::Tables { ddl, key, map } => {
            let changed = (|| {
                txn.ddl(ddl, deadline)?;
                let tx = txn.raw()?;
                if let (Some(key), Ddl::CreateTable { def, .. }) = (key, ddl) {
                    tx.set_shard_key(&def.name, *key)?;
                }
                tx.check_shard_tables()?;
                // A change that names no version is at the one its
                // place in the order gives it.
                tx.set_map(if *map == 0 { position } else { *map });
                Ok(())
            })();
            changed.map_err(|e| (0, into_db(e)))?;
            Ok(vec![vec![Response::Ok]])
        }
        // A place that queries read at is read, and never run.
        Part::Reads => Err((0, DbError::invalid("an entry of the order that only reads is read at its place, and not run"))),
        Part::Roles(change) => {
            let changed = txn.change_roles(|tx| match change {
                RoleChange::Create { name, secret, if_not_exists } => tx.create_role(name, secret, *if_not_exists),
                RoleChange::Drop { name, if_exists } => tx.drop_role(name, *if_exists),
                RoleChange::Secret { name, secret } => tx.set_role_secret(name, secret),
                RoleChange::Grant { role, table, rights } => tx.grant(role, table.as_deref(), *rights),
                RoleChange::Revoke { role, table, rights } => tx.revoke(role, table.as_deref(), *rights),
            });
            changed.map_err(|e| (0, into_db(e)))?;
            Ok(vec![vec![Response::Ok]])
        }
    }
}

/// Runs the part of the entry at `position` if it is the shard's next,
/// and casts the shard's vote on it. The caller has the turn.
#[allow(clippy::too_many_arguments)]
fn vote_on(db: &Arc<Database>, role: Option<Arc<str>>, position: u64, prev: u64, settled: u64, time: i64, part: &Part, sealed: Option<&std::sync::Mutex<Sealed>>, turns: &crate::cluster::Turns, deadline: Option<Instant>, wait: Duration) -> DbResult<Tried> {
    let shard = db.shard();
    if position <= shard.ran {
        return Ok(match (shard.votes.get(&position), shard.decided.get(&position)) {
            (Some(vote), _) => Tried::Voted(vote.word.clone(), db.latest_version()),
            // Another server recorded the outcome before the one asking
            // heard the vote: it is given the vote again, with what the
            // part answered, kept with the outcome.
            (None, Some(true)) => match shard.answered.get(&position) {
                Some(word) => Tried::Voted(word.to_vec(), db.latest_version()),
                None => Tried::Said(Word::Committed),
            },
            (None, Some(false)) => Tried::Said(Word::Aborted),
            (None, None) => Tried::Said(Word::Settled),
        });
    }
    if prev > shard.ran {
        return Ok(Tried::Said(Word::Behind(shard.ran)));
    }
    // A change to the tables or the roles waits for every entry in
    // flight: what those voted on rests on the tables as they are. And
    // every entry waits for a writer that waits to have the shard with
    // none in flight.
    let first = shard.votes.keys().next().copied().filter(|_| part.changes_all());
    if first.is_some() || turns.alone.load(Ordering::Relaxed) > 0 {
        return Ok(Tried::Aside(first));
    }
    // A sealed transaction runs as whoever ran it, at its own time.
    let (role, time) = match sealed {
        Some(sealed) => {
            let sealed = sealed.lock().unwrap();
            (sealed.role.clone(), sealed.time)
        }
        None => (role, time),
    };
    let mut txn = begin_write(&As::new(db.clone(), role), wait, false)?;
    txn.set_now(time);
    txn.watch().map_err(into_db)?;
    let (word, mut vote) = match run_part(&mut txn, part, sealed, position, time, deadline) {
        Ok(answers) => match txn.watched() {
            Ok(mut vote) => {
                vote.all = part.changes_all();
                (Word::Yes(answers), vote)
            }
            // Its statements ran as they did for its client, and one of
            // them failed there too: nothing of it is to take effect.
            // A shard that only failed here would leave its entry in
            // the order with no vote, for ever.
            Err(e) => (Word::No { step: 0, error: into_db(e) }, Vote::default()),
        },
        Err((step, error)) => match txn.aside() {
            Some(position) => return Ok(Tried::Aside(Some(position))),
            None => (Word::No { step, error }, Vote::default()),
        },
    };
    // The part's writes are not made: they are in the vote.
    drop(txn);
    vote.word = word.encode();
    let word = vote.word.clone();
    let mut txn = begin_write(&As::new(db.clone(), None), wait, false)?;
    txn.vote(position, settled, vote).map_err(into_db)?;
    let version = txn.commit_start().map_err(into_db)?.map_or(db.latest_version(), |committed| committed.version());
    Ok(Tried::Voted(word, version))
}

impl Session {
    /// Fails if the connection is to a shard: `what` is the same on
    /// every shard of a database, and is changed on all of them at one
    /// place in the database's order, by a connection to the database.
    pub(super) fn not_on_a_shard(&self, what: &str) -> DbResult<()> {
        use database_engine::engine::{order_name, sharded_of};
        match sharded_of(&self.name) {
            Some(database) if self.name != order_name(database) => Err(DbError::invalid(format!("{:?} is a shard of the database {database:?}: {what} are changed through the database, on every shard at once", self.name))),
            _ => Ok(()),
        }
    }

    /// Fails unless the request is from a server of the cluster, to a
    /// shard this connection is on.
    fn among_servers(&self) -> DbResult<Arc<Database>> {
        if !self.admin {
            return Err(admin_only());
        }
        Ok(self.database()?.database().clone())
    }

    /// Answers a query that reads, beside the shard's tables, those
    /// given with it (`Shard::With`): in the reading transaction this
    /// connection holds, so that each step of a query over every shard
    /// reads the shard at one version.
    fn with_given(&mut self, most: u64, given: Vec<database_protocol::message::Given>, request: Request, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let db = self.database()?;
        self.role_still_stands(&db)?;
        let (query, params) = match request {
            Request::Prepared { statement: Some(statement), params, .. } => (Arc::unwrap_or_clone(statement), params),
            other => (other, Vec::new()),
        };
        let Request::Query(q) = query else { return Err(DbError::invalid("tables are given with a query, and with no other statement")) };
        let txn = match self.txn.take() {
            Some(Txn::Read(txn)) => txn,
            other => {
                self.txn = other;
                return Err(DbError::invalid("a query with tables given is asked in a transaction that reads"));
            }
        };
        let started = Instant::now();
        let (txn, answer) = in_place(move || {
            let answer = given.into_iter().map(|given| database_engine::given::Given::new(&given.name, given.keys as usize, given.rows)).collect::<Result<Vec<_>, _>>().and_then(|given| txn.query_given(&q, &params, &given, deadline));
            (txn, answer)
        });
        self.read = txn.take_read();
        self.txn = Some(Txn::Read(txn));
        self.slow(started, || "a step of a query over every shard".to_string());
        let set = answer.map_err(into_db)?;
        // Refused here, before it is sent to where there is no room.
        if database_engine::given::weight(&set.rows) > most {
            return Err(crate::session::steps::too_much());
        }
        Ok(rows(set))
    }

    /// Answers a request of a sharded database that came to one of its
    /// shards.
    pub(super) async fn shard(&mut self, request: Shard, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        match request {
            Shard::Run { position, prev, settled, time, role, part } => {
                let db = self.among_servers()?;
                self.run_entry(db, position, prev, settled, time, role, &part, deadline).await
            }
            Shard::Decide { position, commit } => {
                let db = self.among_servers()?;
                self.decide_entry(db, position, commit).await
            }
            Shard::Read { position, prev, time, role, part } => {
                let db = self.among_servers()?;
                self.read_at_entry(db, position, prev, time, role, &part, deadline).await
            }
            Shard::As { role, request } => {
                self.among_servers()?;
                // A statement or a batch, alone or in a transaction that
                // the other server holds this connection for.
                let within = matches!(*request, Request::Begin { .. } | Request::Commit | Request::Rollback | Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_) | Request::Now | Request::Shard(Shard::Begin { .. } | Shard::Seal | Shard::Map));
                if !(within || is_statement(&request) || matches!(*request, Request::Batch(_) | Request::Explain(_) | Request::Prepared { .. } | Request::Admin(Admin::ListRoles))) {
                    return Err(DbError::invalid("a server answers another, for one of its connections, a statement, a batch or a transaction of them"));
                }
                // As the role would be answered on a connection of its
                // own: with its rights and no other.
                let owner = (std::mem::replace(&mut self.role, (!role.is_empty()).then(|| Arc::from(role.as_str()))), std::mem::replace(&mut self.admin, false));
                let answer = Box::pin(self.answer(request, deadline)).await;
                (self.role, self.admin) = owner;
                answer
            }
            Shard::With { role, most, given, request } => {
                self.among_servers()?;
                let owner = (std::mem::replace(&mut self.role, (!role.is_empty()).then(|| Arc::from(role.as_str()))), std::mem::replace(&mut self.admin, false));
                let answer = self.with_given(most, given, *request, deadline);
                (self.role, self.admin) = owner;
                answer
            }
            Shard::Map => {
                let db = self.database()?.database().clone();
                let (shard, tables) = (db.shard(), db.begin_read().catalog().clone());
                // To a role, of the tables it holds a right on, as
                // `Describe` is: a name is not told to it otherwise.
                let role = self.role.as_deref().map(|role| tables.roles.get(role));
                let told = |table: &str| match role {
                    None => true,
                    Some(role) => role.is_some_and(|role| !role.rights_on(table).is_empty()),
                };
                let keys: Vec<(String, u32)> = tables.tables.values().filter(|table| told(&table.name)).filter_map(|table| Some((table.name.clone(), *shard.keys.get(&table.id)?))).collect();
                Ok(vec![Response::Text(database_protocol::shard::Map::text(shard.map, &[shard.bits], &keys))])
            }
            Shard::Follow { .. } => unreachable!("answered before a database is asked for"),
            Shard::Make { tables } => {
                self.among_servers()?;
                let name = { self.database()?; self.name.clone() };
                crate::split::make(&self.state, &name, tables).await?;
                Ok(vec![Response::Ok])
            }
            Shard::Split { number, bits } => {
                self.among_servers()?;
                let name = { self.database()?; self.name.clone() };
                let Some(database) = database_engine::engine::sharded_of(&name).filter(|database| name == database_engine::engine::shard_name(database, number)) else {
                    return Err(DbError::invalid(format!("{name:?} is not shard {number} of a sharded database")));
                };
                crate::split::split(&self.state, &database.to_string(), number, bits).await?;
                Ok(vec![Response::Ok])
            }
            Shard::CreateTable { .. } => Err(DbError::invalid("a table that is split is made in a sharded database: connect to the database, not to its shard")),
            Shard::Commit { .. } => Err(DbError::invalid("a transaction across shards is committed by its sharded database: connect to the database, not to its shard")),
            Shard::Begin { at } => {
                if self.txn.is_some() {
                    return Err(already_open());
                }
                self.read = Read::default();
                self.begin(TxnKind::Optimistic, self.state.config.lock_wait).await?;
                let Some(Txn::Fork(fork)) = &mut self.txn else { unreachable!("it has just begun") };
                if let Some(at) = at {
                    fork.txn.set_now(at);
                }
                Ok(vec![Response::Time(fork.txn.now())])
            }
            Shard::BeginWith { at, statement } => {
                if self.txn.is_some() {
                    return Err(already_open());
                }
                if self.state.cluster.is_none() {
                    return Err(DbError::invalid("only a shard of a sharded database gives a transaction a ticket"));
                }
                let started = Instant::now();
                // As `Request::BeginWith`: whatever this answers, the
                // connection holds a transaction from here on, dead if
                // anything was refused, and its client takes it so. Only
                // a statement the connection does not keep is said before
                // anything begins.
                let statement = match statement.map(|statement| self.resolve(statement)) {
                    Some(Err(e)) if e.code == ErrorCode::NotPrepared => return Err(e),
                    Some(Ok(statement)) if !is_statement(&statement.request) => Some(Err(not_a_statement())),
                    other => other,
                };
                let statement = match statement.transpose() {
                    Ok(statement) => statement,
                    Err(e) => {
                        self.txn = Some(Txn::Dead(e.clone()));
                        return Err(e);
                    }
                };
                let time = match Box::pin(self.shard(Shard::Begin { at }, deadline)).await {
                    Ok(mut time) => time.pop().expect("a begin answers the time"),
                    Err(e) => {
                        self.txn = Some(Txn::Dead(e.clone()));
                        return Err(e);
                    }
                };
                let Some(Txn::Fork(fork)) = &mut self.txn else { unreachable!("it has just begun") };
                let reservation = Reservation::new(&self.state).expect("a server of a cluster");
                let ticket = Response::Chunk(reservation.ticket.to_vec());
                fork.reserved = Some(reservation);
                let Some(statement) = statement else {
                    return Ok(vec![time, ticket]);
                };
                let mut answer = self.timed(started, statement, deadline).await?;
                answer.splice(0..0, [time, ticket]);
                Ok(answer)
            }
            Shard::Seal => {
                let fork = match self.txn.take() {
                    Some(Txn::Fork(fork)) => fork,
                    other => {
                        self.txn = other;
                        return Err(DbError::invalid("only an optimistic transaction that still runs beside the shard's writers is sealed: this connection has none, or one that has become the shard's writer for what it holds, and so cannot span shards"));
                    }
                };
                // As its commit on one database would be refused.
                if fork.txn.has_failed() {
                    in_place(move || drop(fork));
                    return Err(DbError::new(ErrorCode::TransactionAborted, "an earlier statement failed: the transaction can only be rolled back"));
                }
                let Fork { txn, steps, bytes, reserved, .. } = *fork;
                let sealed = Sealed { shard: self.name.clone(), role: self.role.clone(), time: txn.now(), steps, bytes };
                // Its pages go back: what it did is in its requests.
                in_place(move || drop(txn));
                let not_a_shard = || DbError::invalid("only a shard of a sharded database seals a transaction");
                let cluster = self.state.cluster.as_ref().ok_or_else(not_a_shard)?;
                if !database_engine::engine::sharded_of(&self.name).is_some_and(|database| self.name != database_engine::engine::order_name(database)) {
                    return Err(not_a_shard());
                }
                let ticket = cluster.sealed.lock().unwrap().keep(sealed, reserved.as_ref().map(|reserved| reserved.ticket))?;
                // Kept, the ticket names the part: a server that waits
                // for it is told so.
                drop(reserved);
                Ok(vec![Response::Chunk(ticket.to_vec())])
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_entry(&mut self, db: Arc<Database>, position: u64, prev: u64, settled: u64, time: i64, role: String, part: &[u8], deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let part = Arc::new(Part::decode(part)?);
        let role: Option<Arc<str>> = (!role.is_empty()).then(|| Arc::from(role.as_str()));
        let wait = self.state.config.lock_wait;
        let state = self.state.clone();
        let cluster = state.cluster.as_ref().expect("a shard is in a cluster");
        let turned = cluster.turns_of(&self.name);
        let (_place, came) = (turned.at_shard(position), Instant::now());
        // The requests a sealed transaction left here, if they are
        // still kept: they stay kept until the shard has voted.
        let ticket = match &*part {
            Part::Sealed(ticket) => <[u8; 16]>::try_from(ticket.as_slice()).ok(),
            _ => None,
        };
        // A ticket of another shard's transaction, or of another
        // role's, is a ticket of nothing here: whoever commits names
        // tickets, and may name any.
        let sealed = match ticket {
            Some(ticket) => sealed_part(cluster, ticket, wait).await,
            None => None,
        }
        .filter(|sealed| {
            let sealed = sealed.lock().unwrap();
            sealed.shard == self.name && sealed.role == role
        });
        let mut seen = turned.told.subscribe();
        let (started, mut behind) = (Instant::now(), None);
        loop {
            // What is told from here on is news to this try.
            seen.borrow_and_update();
            // One that is not next takes no turn to find that out: every
            // one that waits here looks again at each vote and outcome.
            let ran = db.shard().ran;
            let tried = if prev > ran {
                Ok(Tried::Said(Word::Behind(ran)))
            } else {
                let turn = self.turn(wait).await?;
                let (trying, part, role, kept, turns) = (db.clone(), part.clone(), role.clone(), sealed.clone(), turned.clone());
                let tried = in_place(move || vote_on(&trying, role, position, prev, settled, time, &part, kept.as_deref(), &turns, deadline, wait));
                drop(turn);
                tried
            };
            let (left, holds) = match tried? {
                Tried::Voted(word, version) => {
                    if let (Some(ticket), true) = (ticket, sealed.is_some()) {
                        cluster.sealed.lock().unwrap().forget(&ticket);
                    }
                    let shard = db.shard();
                    turned.voted(position, came, |position| shard.votes.contains_key(&position));
                    // The next entry is run from now on: its vote is on
                    // disk no sooner than this one, which comes before
                    // it in the log.
                    turned.tell();
                    // The vote is on disk before any server hears it.
                    durable_commit(&As::new(db, None), version).await?;
                    // And those who read see it only now.
                    turned.tell();
                    return Ok(vec![Response::Chunk(word)]);
                }
                Tried::Said(Word::Behind(ran)) => {
                    let left = left_behind(&mut behind, ran, turned.is_first(position));
                    if left.is_zero() {
                        return Ok(vec![Response::Chunk(Word::Behind(ran).encode())]);
                    }
                    (left, None)
                }
                Tried::Said(word) => {
                    // What it says of an outcome rests on the record of
                    // it, which is on disk before any server hears it.
                    durable(&As::new(db.clone(), None), db.latest_version()).await?;
                    return Ok(vec![Response::Chunk(word.encode())]);
                }
                Tried::Aside(holds) => {
                    let left = wait.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        return Err(lock_timeout(wait));
                    }
                    (left, holds)
                }
            };
            // Until the shard votes or records an outcome, or the wait
            // is over: then it is looked at again.
            self.told_of(&turned, &mut seen, holds, left).await;
        }
    }

    /// Answers the queries of `part` from a version of the shard at the
    /// place of the entry at `position` (`Shard::Read`): with no turn,
    /// no vote, and nothing written. A version is at that place once
    /// every entry before it that touched the shard has its outcome
    /// here, and while no entry after it has committed here
    /// (`aside::Shard::at_place_of`): it waits for the first, and says
    /// `Passed` past the second.
    #[allow(clippy::too_many_arguments)]
    async fn read_at_entry(&mut self, db: Arc<Database>, position: u64, prev: u64, time: i64, role: String, part: &[u8], deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        // A part for a shard of so many bits: refused, as a part run in
        // the order is, by a shard that holds another number.
        let (bits, steps) = match Part::decode(part)? {
            Part::Of { bits, part } => (Some(bits), *part),
            part => (None, part),
        };
        let Part::Statements(steps) = steps else { return Err(DbError::invalid("what is read at a place in the order is a part of queries")) };
        // A part of no query: the connection keeps the version.
        if steps.is_empty() && self.txn.is_some() {
            return Err(already_open());
        }
        let steps = Arc::new(steps);
        let wait = self.state.config.lock_wait;
        let cluster = self.state.cluster.as_ref().expect("a shard is in a cluster");
        let turned = cluster.turns_of(&self.name);
        let mut seen = turned.told.subscribe();
        let (started, mut behind) = (Instant::now(), None);
        loop {
            seen.borrow_and_update();
            let (reading, steps, role) = (db.clone(), steps.clone(), role.clone());
            let (read, held) = in_place(move || {
                let mut txn = reading.begin_read();
                let shard = txn.catalog().shard.clone();
                match shard.at_place_of(position, prev) {
                    Some(true) => {}
                    Some(false) => return Ok((Some(Word::Passed), None)),
                    None if shard.ran < prev => return Ok((Some(Word::Behind(shard.ran)), None)),
                    None => return Ok((None, None)),
                }
                if let Some(bits) = bits.filter(|bits| *bits != shard.bits) {
                    return Ok((Some(Word::No { step: 0, error: DbError::new(ErrorCode::WrongShard, format!("shard {} holds the keys of {} low bits, and was sent a part for one of {bits}, by version {} of the map: the map changed", shard.number, shard.bits, shard.map)) }), None));
                }
                txn.set_now(time);
                txn.set_role((!role.is_empty()).then_some(role.as_str()));
                let mut answers = Vec::with_capacity(steps.len());
                for step in steps.iter() {
                    let (statement, params) = match &step.statement {
                        Request::Prepared { statement: Some(statement), params, .. } => (&**statement, params.as_slice()),
                        other => (other, &[][..]),
                    };
                    let Request::Query(q) = statement else { return Ok((Some(Word::No { step: step.n, error: DbError::invalid("what is read at one moment is queries") }), None)) };
                    let set = match txn.query_with(q, params, deadline) {
                        Ok(set) => set,
                        Err(e) => return Ok((Some(Word::No { step: step.n, error: e.into_db() }), None)),
                    };
                    if let (false, Some(expected)) = (step.summed, step.expect) {
                        if expected != set.affected {
                            return Ok((Some(Word::No { step: step.n, error: DbError::new(ErrorCode::Unmet, format!("it returned {} rows where it had to return {expected}", set.affected)) }), None));
                        }
                    }
                    answers.push(vec![Response::Rows { set, more: false }]);
                }
                Ok::<_, DbError>((Some(Word::Yes(answers)), steps.is_empty().then_some(txn)))
            })?;
            if let Some(txn) = held {
                self.began_as = txn.role().cloned();
                self.txn = Some(Txn::Read(txn));
            }
            let (left, holds) = match read {
                Some(Word::Behind(ran)) => {
                    let left = left_behind(&mut behind, ran, turned.is_first(position));
                    if left.is_zero() {
                        return Ok(vec![Response::Chunk(Word::Behind(ran).encode())]);
                    }
                    (left, None)
                }
                Some(word) => return Ok(vec![Response::Chunk(word.encode())]),
                // An entry before it waits for its outcome here.
                None => {
                    let left = wait.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        return Err(lock_timeout(wait));
                    }
                    (left, db.shard().votes.range(..position).next().map(|(position, _)| *position))
                }
            };
            self.told_of(&turned, &mut seen, holds, left).await;
        }
    }

    async fn decide_entry(&mut self, db: Arc<Database>, position: u64, commit: bool) -> DbResult<Vec<Response>> {
        let wait = self.state.config.lock_wait;
        let turn = self.turn(wait).await?;
        let turned = self.state.cluster.as_ref().expect("a shard is in a cluster").turns_of(&self.name);
        let (writing, turns) = (db.clone(), turned.clone());
        let recorded = in_place(move || {
            let shard = writing.shard();
            if !shard.votes.contains_key(&position) {
                return match shard.decided.get(&position) {
                    Some(recorded) if *recorded != commit => Err(DbError::new(ErrorCode::Internal, format!("the entry at {position} of the order has another outcome on this shard than the one it is now told"))),
                    None if position > shard.ran => Err(DbError::invalid(format!("this shard has not run the entry at {position} of the order"))),
                    _ => Ok(writing.latest_version()),
                };
            }
            let mut txn = begin_write(&As::new(writing.clone(), None), wait, false)?;
            let vote = txn.outcome(position, commit).map_err(into_db)?;
            let version = txn.commit_start().map_err(into_db)?.map_or(writing.latest_version(), |committed| committed.version());
            // In the turn: whoever finds the outcome here in a later one
            // finds that it is to be noted too.
            if commit && vote.all {
                turns.changed.fetch_add(1, Ordering::SeqCst);
            }
            Ok(version)
        });
        drop(turn);
        durable_commit(&As::new(db.clone(), None), recorded?).await?;
        turned.tell();
        // The cluster's catalog holds the roles too. Also where another
        // server had the outcome recorded, and its note is not made yet.
        if turned.unnoted() {
            let (state, name) = (self.state.clone(), self.name.clone());
            in_place(move || crate::cluster::note_shard(&state, &name))?;
        }
        Ok(vec![Response::Ok])
    }

    /// The connection's turn to write, taken when no transaction across
    /// shards holds rows of its shard, and with none let to take any
    /// until the turn is given up. For a writer that keeps the turn
    /// across its client's requests: it could not wait for a row such a
    /// transaction holds, since that one needs the turn for its
    /// outcome.
    pub(super) async fn turn_alone(&mut self, db: &As, wait: Duration) -> DbResult<Turn> {
        let turn = self.turn(wait).await?;
        let Some(cluster) = self.state.cluster.as_ref().filter(|_| !db.shard().votes.is_empty()) else { return Ok(turn) };
        drop(turn);
        /// One who waits to have the shard alone, until dropped.
        struct Waiting(Arc<crate::cluster::Turns>);
        impl Drop for Waiting {
            fn drop(&mut self) {
                self.0.alone.fetch_sub(1, Ordering::Relaxed);
                self.0.tell();
            }
        }
        let turns = cluster.turns_of(&self.name);
        turns.alone.fetch_add(1, Ordering::Relaxed);
        let _waiting = Waiting(turns.clone());
        let mut seen = turns.told.subscribe();
        let started = Instant::now();
        loop {
            seen.borrow_and_update();
            let turn = self.turn(wait).await?;
            let Some(first) = db.shard().votes.keys().next().copied() else { return Ok(turn) };
            drop(turn);
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(lock_timeout(wait));
            }
            self.told_of(&turns, &mut seen, Some(first), left).await;
        }
    }

    /// Commits a fork of a shard that transactions across shards hold
    /// rows of: its requests are run again in the turn, and where one
    /// would write a row such a transaction holds, all of it is undone
    /// and run again once that one has its outcome.
    pub(super) async fn commit_fork_beside(&mut self, fork: Fork, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let db = self.database()?;
        let Fork { txn, mut steps, wait, .. } = fork;
        let now = txn.now();
        in_place(move || drop(txn));
        let started = Instant::now();
        loop {
            let turn = self.turn(wait).await?;
            let writing = db.clone();
            let ((result, version, read, aside), back) = in_place(move || {
                let mut again = match begin_write(&writing, wait, false) {
                    Ok(again) => again,
                    Err(e) => return ((Err(e), 0, Read::default(), None), steps),
                };
                again.set_now(now);
                let base = again.base();
                let replayed = replay(&mut again, &mut steps, deadline);
                let read = again.take_read();
                let outcome = match replayed {
                    Ok(()) => match again.commit_start() {
                        Ok(committed) => (Ok(()), committed.map_or(base, |c| c.version()), read, None),
                        Err(e) => (Err(e.into_db()), base, read, None),
                    },
                    Err(e) => {
                        let aside = again.aside();
                        drop(again);
                        (Err(e), base, read, aside)
                    }
                };
                (outcome, steps)
            });
            drop(turn);
            if let Some(position) = aside {
                Box::pin(self.outcome_of(&db, position, started)).await?;
                steps = back;
                continue;
            }
            let how = match &result {
                Ok(()) => Some(RUN_AGAIN),
                Err(e) if e.code == ErrorCode::Conflict => Some(IN_CONFLICT),
                _ => None,
            };
            if let Some(how) = how {
                self.state.forks[how].fetch_add(1, Ordering::Relaxed);
            }
            self.read = read;
            durable_commit(&db, version).await?;
            return result.map(|()| vec![Response::Ok]);
        }
    }

    /// Waits until the entry at `position` of the order has its outcome
    /// on this connection's shard: the entry set aside a row that a
    /// statement of the connection would write, and the statement is
    /// run again then. Fails if that takes longer than a writer waits
    /// for its turn.
    pub(super) async fn outcome_of(&self, db: &As, position: u64, started: Instant) -> DbResult<()> {
        let wait = self.state.config.lock_wait;
        let Some(cluster) = &self.state.cluster else { return Ok(()) };
        let turns = cluster.turns_of(&self.name);
        let mut seen = turns.told.subscribe();
        loop {
            seen.borrow_and_update();
            if !db.shard().votes.contains_key(&position) {
                return Ok(());
            }
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(DbError::new(ErrorCode::LockTimeout, format!("a transaction across shards has held a row this statement would write for {wait:?}: try again")));
            }
            self.told_of(&turns, &mut seen, Some(position), left).await;
        }
    }

    /// Waits until something is told of this connection's shard, `left`
    /// at the most. `holds` is the entry whose outcome is waited for, if
    /// one is: this server finishes it once it is due (`Turns::due`), and
    /// again for as long as it is waited for, since the order or another
    /// shard may be on no server yet.
    async fn told_of(&self, turns: &Arc<crate::cluster::Turns>, seen: &mut tokio::sync::watch::Receiver<u64>, holds: Option<u64>, mut left: Duration) {
        if let Some(position) = holds {
            match turns.due(position) {
                Some(due) if due.is_zero() => crate::order::finish(&self.state, &self.name, turns, position),
                Some(due) => left = left.min(due),
                // It is being finished, and is told of once it was tried.
                None => {}
            }
        }
        let _ = tokio::time::timeout(left, seen.changed()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // R-O22. A shard is behind once it has run no entry for a while, and
    // not while it runs those before the one it was brought, however
    // many they are.
    #[test]
    fn a_shard_that_runs_its_entries_is_not_behind() {
        let mut since = None;
        assert_eq!(left_behind(&mut since, 4, true), BEHIND);
        std::thread::sleep(BEHIND);
        assert_eq!(left_behind(&mut since, 5, true), BEHIND, "it ran one meanwhile");
        std::thread::sleep(BEHIND);
        assert_eq!(left_behind(&mut since, 5, false), BEHIND, "one before it waits there too");
        std::thread::sleep(BEHIND);
        assert_eq!(left_behind(&mut since, 5, true), Duration::ZERO);
    }
}
