//! A shard's part in the entries of its database's order (`order.rs`):
//! running the part of an entry it is sent, voting, and recording the
//! outcome. And, for any connection of a shard, waiting for an entry
//! that holds a row the connection would write.

use database_engine::aside::Vote;

use super::*;
use crate::order::{Part, RoleChange, Word};

/// How long a shard that is brought an entry waits for the one before
/// it, which another server is on its way with, before it says that it
/// is behind.
const BEHIND: Duration = Duration::from_millis(200);

/// What came of a try at running an entry's part, with the turn held.
enum Tried {
    /// The shard has voted, now or before: what it answers, and the
    /// version that must be on disk before it does.
    Voted(Vec<u8>, u64),
    /// The entry has its outcome here, or the shard is behind.
    Said(Word),
    /// The part waits for an earlier entry to have its outcome: that
    /// one set aside what this one touches.
    Aside,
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
fn run_part(txn: &mut WriteTxn, part: &Part, position: u64, time: i64, deadline: Option<Instant>) -> Result<Vec<Vec<Response>>, (u32, DbError)> {
    match part {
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
fn vote_on(db: &Arc<Database>, role: Option<Arc<str>>, position: u64, prev: u64, settled: u64, time: i64, part: &Part, deadline: Option<Instant>, wait: Duration) -> DbResult<Tried> {
    let shard = db.shard();
    if position <= shard.ran {
        return Ok(match (shard.votes.get(&position), shard.decided.get(&position)) {
            (Some(vote), _) => Tried::Voted(vote.word.clone(), db.latest_version()),
            (None, Some(true)) => Tried::Said(Word::Committed),
            (None, Some(false)) => Tried::Said(Word::Aborted),
            (None, None) => Tried::Said(Word::Settled),
        });
    }
    if prev > shard.ran {
        return Ok(Tried::Said(Word::Behind(shard.ran)));
    }
    // A change to the tables or the roles waits for every entry in
    // flight: what those voted on rests on the tables as they are.
    if part.changes_all() && !shard.votes.is_empty() {
        return Ok(Tried::Aside);
    }
    let mut txn = begin_write(&As::new(db.clone(), role), wait, false)?;
    txn.set_now(time);
    txn.watch().map_err(into_db)?;
    let (word, mut vote) = match run_part(&mut txn, part, position, time, deadline) {
        Ok(answers) => {
            let mut vote = txn.watched().map_err(into_db)?;
            vote.all = part.changes_all();
            (Word::Yes(answers), vote)
        }
        Err((step, error)) => match txn.aside() {
            Some(_) => return Ok(Tried::Aside),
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
            Shard::As { role, request } => {
                self.among_servers()?;
                if self.txn.is_some() || !(is_statement(&request) || matches!(*request, Request::Batch(_) | Request::Explain(_) | Request::Prepared { .. } | Request::Admin(Admin::ListRoles))) {
                    return Err(DbError::invalid("a server answers another, for one of its connections, a statement or a batch"));
                }
                // As the role would be answered on a connection of its
                // own: with its rights and no other.
                let owner = (std::mem::replace(&mut self.role, (!role.is_empty()).then(|| Arc::from(role.as_str()))), std::mem::replace(&mut self.admin, false));
                let answer = Box::pin(self.answer(request, deadline)).await;
                (self.role, self.admin) = owner;
                answer
            }
            Shard::Map => {
                let db = self.database()?.database().clone();
                let (shard, tables) = (db.shard(), db.begin_read().catalog().clone());
                let keys: Vec<(String, u32)> = tables.tables.values().filter_map(|table| Some((table.name.clone(), *shard.keys.get(&table.id)?))).collect();
                Ok(vec![Response::Text(database_protocol::shard::Map::text(shard.map, &[shard.bits], &keys))])
            }
            Shard::CreateTable { .. } => Err(DbError::invalid("a table that is split is made in a sharded database: connect to the database, not to its shard")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_entry(&mut self, db: Arc<Database>, position: u64, prev: u64, settled: u64, time: i64, role: String, part: &[u8], deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let part = Arc::new(Part::decode(part)?);
        let role: Option<Arc<str>> = (!role.is_empty()).then(|| Arc::from(role.as_str()));
        let wait = self.state.config.lock_wait;
        let turned = self.state.cluster.as_ref().expect("a shard is in a cluster").turns_of(&self.name);
        let mut seen = turned.subscribe();
        let (started, mut behind) = (Instant::now(), None);
        loop {
            // What is told from here on is news to this try.
            seen.borrow_and_update();
            let turn = self.turn(wait).await?;
            let (trying, part, role) = (db.clone(), part.clone(), role.clone());
            let tried = in_place(move || vote_on(&trying, role, position, prev, settled, time, &part, deadline, wait));
            drop(turn);
            let left = match tried? {
                Tried::Voted(word, version) => {
                    // The vote is on disk before any server hears it.
                    durable_commit(&As::new(db, None), version).await?;
                    turned.send_modify(|turns| *turns += 1);
                    return Ok(vec![Response::Chunk(word)]);
                }
                Tried::Said(Word::Behind(ran)) => {
                    let left = BEHIND.saturating_sub(behind.get_or_insert_with(Instant::now).elapsed());
                    if left.is_zero() {
                        return Ok(vec![Response::Chunk(Word::Behind(ran).encode())]);
                    }
                    left
                }
                Tried::Said(word) => {
                    // What it says of an outcome rests on the record of
                    // it, which is on disk before any server hears it.
                    durable(&As::new(db.clone(), None), db.latest_version()).await?;
                    return Ok(vec![Response::Chunk(word.encode())]);
                }
                Tried::Aside => {
                    let left = wait.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        return Err(lock_timeout(wait));
                    }
                    left
                }
            };
            // Until the shard votes or records an outcome, or the wait
            // is over: then it is looked at again.
            let _ = tokio::time::timeout(left, seen.changed()).await;
        }
    }

    async fn decide_entry(&mut self, db: Arc<Database>, position: u64, commit: bool) -> DbResult<Vec<Response>> {
        let wait = self.state.config.lock_wait;
        let turn = self.turn(wait).await?;
        let writing = db.clone();
        let recorded = in_place(move || {
            let shard = writing.shard();
            if !shard.votes.contains_key(&position) {
                return match shard.decided.get(&position) {
                    Some(recorded) if *recorded != commit => Err(DbError::new(ErrorCode::Internal, format!("the entry at {position} of the order has another outcome on this shard than the one it is now told"))),
                    None if position > shard.ran => Err(DbError::invalid(format!("this shard has not run the entry at {position} of the order"))),
                    _ => Ok((writing.latest_version(), false)),
                };
            }
            let mut txn = begin_write(&As::new(writing.clone(), None), wait, false)?;
            let vote = txn.outcome(position, commit).map_err(into_db)?;
            let version = txn.commit_start().map_err(into_db)?.map_or(writing.latest_version(), |committed| committed.version());
            Ok((version, commit && vote.all))
        });
        drop(turn);
        let (version, changed_all) = recorded?;
        durable_commit(&As::new(db.clone(), None), version).await?;
        let cluster = self.state.cluster.as_ref().expect("a shard is in a cluster");
        cluster.turns_of(&self.name).send_modify(|turns| *turns += 1);
        // The cluster's record of the shard holds its roles too.
        if changed_all {
            let (state, name) = (self.state.clone(), self.name.clone());
            in_place(move || crate::cluster::note(&state, &name))?;
        }
        Ok(vec![Response::Ok])
    }

    /// Waits until the entry at `position` of the order has its outcome
    /// on this connection's shard: the entry set aside a row that a
    /// statement of the connection would write, and the statement is
    /// run again then. Fails if that takes longer than a writer waits
    /// for its turn.
    pub(super) async fn outcome_of(&self, db: &As, position: u64, started: Instant) -> DbResult<()> {
        let wait = self.state.config.lock_wait;
        let Some(cluster) = &self.state.cluster else { return Ok(()) };
        let mut seen = cluster.turns_of(&self.name).subscribe();
        loop {
            seen.borrow_and_update();
            if !db.shard().votes.contains_key(&position) {
                return Ok(());
            }
            let left = wait.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(DbError::new(ErrorCode::LockTimeout, format!("a transaction across shards has held a row this statement would write for {wait:?}: try again")));
            }
            let _ = tokio::time::timeout(left, seen.changed()).await;
        }
    }
}
