//! Answering for a sharded database: a connection that greeted with the
//! database's own name, on a server that has none of it
//! (`docs/SCALING.md`, section 2).
//!
//! A statement that names its shard is sent to it, as the connection's
//! role, and its answer passed on. A query that names none is sent to
//! every shard and the answers put together. A write that falls on
//! several shards, a batch that does, a write to a reference table and
//! a change to the tables or the roles are each one entry of the
//! database's order (`order.rs`): they happen on every shard they
//! touch, or on none.

use std::collections::BTreeMap;

use database_engine::engine::shard_name;
use database_protocol::query::{Delete, Insert, Select, Update};
use database_protocol::shard::{inner_queries, Route};

use super::*;
use crate::order::{self, Outcome, Part, RoleChange, Step};
use crate::shards::{sharded, Sharded};

/// How many times a request is sent, where shards are split, merged or
/// moved while it is answered.
pub(super) const TRIES: u32 = 8;

/// How the answers of several shards to one statement become one.
#[derive(Clone, PartialEq)]
enum Merge {
    /// Each shard did the same to the same rows: any one's answer.
    Same,
    /// Each shard wrote rows of its own: theirs together.
    Together,
    /// Each shard read rows of its own for this query, asked of it as
    /// `asked_of_each` makes it: theirs, as the query orders and cuts
    /// them.
    Read(Box<Query>),
}

fn merged(answers: Vec<Vec<Response>>, merge: &Merge) -> DbResult<Vec<Response>> {
    let mut sets = answers.into_iter().flatten().map(|response| match response {
        Response::Rows { set, .. } => Ok(set),
        other => Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} where rows were expected"))),
    });
    if let Merge::Read(q) = merge {
        return Ok(rows(read_of(q, sets.collect::<DbResult<_>>()?)?));
    }
    let mut all = sets.next().ok_or_else(|| DbError::new(ErrorCode::Internal, "no shard answered a statement"))??;
    if *merge != Merge::Same {
        for set in sets {
            let set = set?;
            all.rows.extend(set.rows);
            all.affected += set.affected;
            all.total = match (all.total, set.total) {
                (Some(a), Some(b)) => Some(a + b),
                _ => None,
            };
        }
    }
    Ok(rows(all))
}

/// The answer to `q` from what each of several shards answered
/// `asked_of_each(q)`, in the order of the shards: their groups put
/// together, for a query that groups or aggregates, and else their
/// rows, in the query's order and cut as it says.
pub(super) fn read_of(q: &Query, sets: Vec<RowSet>) -> DbResult<RowSet> {
    if q.is_aggregate() {
        // What it selects outside its aggregates each shard worked
        // out, parameters and the time among it: none is needed here.
        return database_engine::exec::of_shards(q, &[], 0, sets).map_err(|e| e.into_db());
    }
    let mut sets = sets.into_iter();
    let mut all = sets.next().ok_or_else(|| DbError::new(ErrorCode::Internal, "no shard answered a query"))?;
    for set in sets {
        all.rows.extend(set.rows);
        all.total = match (all.total, set.total) {
            (Some(a), Some(b)) => Some(a + b),
            _ => None,
        };
    }
    put_in_order(q, &mut all);
    Ok(all)
}

/// A query for several shards as each of them is asked it: its first
/// rows, as many as could be asked for of all, with what they are
/// ordered by after their columns.
pub(super) fn asked_of_each(known: &Sharded, q: &Query) -> DbResult<Query> {
    if q.is_aggregate() {
        return database_engine::exec::asked_of_each_shard(q).map_err(|e| e.into_db());
    }
    let mut each = q.clone();
    each.offset = 0;
    each.limit = q.limit.map(|limit| limit.saturating_add(q.offset));
    if !q.order_by.is_empty() {
        if each.select.is_empty() && !q.joins.is_empty() {
            return Err(DbError::invalid("a join over several shards that is ordered names the columns it selects: the rows of all the shards are put in order by them"));
        }
        if each.select.is_empty() {
            let table = known.tables.iter().find(|table| table.name == q.table).ok_or_else(|| DbError::not_found(format!("no table {:?}", q.table)))?;
            each.select = table.columns.iter().map(|column| Select { name: column.name.clone(), expr: database_protocol::expr::col(&column.name) }).collect();
        }
        each.select.extend(q.order_by.iter().enumerate().map(|(n, order)| Select { name: format!("order by {n}"), expr: order.expr.clone() }));
    }
    Ok(each)
}

/// The rows every shard gave for `asked_of_each(q)`, made the answer
/// to `q`: in its order, each once if it asks so, and its rows alone.
fn put_in_order(q: &Query, all: &mut RowSet) {
    let keys = q.order_by.len();
    if keys > 0 {
        let at = all.columns.len() - keys;
        all.rows.sort_by(|a, b| database_engine::exec::order_cmp(&a[at..], &b[at..], &q.order_by));
        all.columns.truncate(at);
        all.rows.iter_mut().for_each(|row| row.truncate(at));
    }
    if q.distinct {
        let mut seen = std::collections::HashSet::new();
        all.rows.retain(|row| seen.insert(database_engine::exec::row_key(row)));
    }
    let from = (q.offset as usize).min(all.rows.len());
    all.rows.drain(..from);
    if let Some(limit) = q.limit {
        all.rows.truncate(limit as usize);
    }
    all.affected = all.rows.len() as u64;
}

/// A transaction across shards, placed: each shard's part, and how the
/// answers to each of its statements are put together.
type Placed = (Vec<(u32, Part)>, Vec<Merge>);

/// The statement of a request, and its parameters, for whoever looks
/// at what it is and not at how it was sent.
pub(super) fn bare(statement: &Request) -> (&Request, &[Value]) {
    match statement {
        Request::Prepared { statement: Some(statement), params, .. } => (statement, params),
        other => (other, &[]),
    }
}

/// Whether a statement names a table that `known` has not: the table
/// its rows are in, or one that a query inside it reads.
fn names_unknown(known: &Sharded, statements: &[&Request]) -> bool {
    let mut unknown = false;
    for statement in statements {
        let (statement, _) = bare(statement);
        let mut look = |table: &str| unknown |= !table.is_empty() && !known.map.tables.contains_key(table);
        match statement {
            Request::Query(q) => look(&q.table),
            Request::Update(u) => look(&u.rows.table),
            Request::Delete(d) => look(&d.rows.table),
            Request::Insert(ins) => look(&ins.table),
            _ => {}
        }
        inner_queries(statement, &mut |q| look(&q.table));
    }
    unknown
}

/// Whether a request changes nothing where it is run, so that it may
/// be run there twice: named one by one, and any other is a write.
fn only_reads(request: &Request) -> bool {
    match bare(request).0 {
        Request::Query(_) | Request::Describe | Request::Explain(_) | Request::Admin(Admin::ListRoles) => true,
        Request::Batch(items) => items.iter().all(|item| only_reads(&item.statement)),
        _ => false,
    }
}

/// The same request with another statement in the place of its own.
fn with_statement(whole: &Request, statement: Request) -> Request {
    match whole {
        Request::Prepared { params, .. } => Request::Prepared { id: 0, statement: Some(Arc::new(statement)), params: params.clone() },
        _ => statement,
    }
}

/// `statement` as `shard` is to run it: where it names the rows of
/// several shards by their keys, with that shard's keys alone
/// (`Map::of_shard`).
fn for_shard(known: &Sharded, statement: &Request, shard: u32) -> Request {
    let (inner, params) = bare(statement);
    let mine = match inner {
        Request::Query(q) => known.map.of_shard(q, params, shard).map(Request::Query),
        Request::Update(u) => known.map.of_shard(&u.rows, params, shard).map(|rows| Request::Update(Update { rows, ..u.clone() })),
        Request::Delete(d) => known.map.of_shard(&d.rows, params, shard).map(|rows| Request::Delete(Delete { rows, ..d.clone() })),
        _ => None,
    };
    mine.map_or_else(|| statement.clone(), |mine| with_statement(statement, mine))
}

/// The number of low bits a shard holds the keys of, from what it said
/// to `Shard::Map`.
fn bits_said(said: &[Response]) -> Option<u8> {
    match said.first() {
        Some(Response::Text(text)) => text.lines().find_map(|line| line.strip_prefix("shards ")).and_then(|held| held.parse::<u8>().ok()),
        _ => None,
    }
}

fn map_changed(name: &str, held: Option<u8>, bits: u8) -> DbError {
    DbError::new(ErrorCode::WrongShard, format!("{name:?} holds the keys of {held:?} low bits, where the map that sent it a query has {bits}: the map changed"))
}

/// Asks shard `shard` of `database` a query as `role`, as `read_held` does: where it
/// was, if this server knows; else, if no server has it, where it lies;
/// else of the server that has it, or of one that takes it up. Each
/// answer counts only from a shard that holds the keys of `bits` low
/// bits of its number, as the asker's map says.
async fn ask_shard(state: &Arc<crate::State>, database: &str, shard: u32, role: &str, query: Request, bits: u8) -> DbResult<Vec<Response>> {
    let name = &shard_name(database, shard);
    let cluster = state.cluster.as_ref().expect("a sharded database is in a cluster");
    let as_role = |request: Request| Request::Shard(Shard::As { role: role.to_string(), request: Box::new(request) });
    if let Some(answer) = cluster.peers.ask_where_it_was(name, &as_role(query.clone()), 1).await {
        let answer = answer?;
        // Asked after the query on the same connection to the shard: a
        // shard split or merged since the query closed it, or says
        // other bits.
        if let Some(said) = cluster.peers.ask_where_it_was(name, &as_role(Request::Shard(Shard::Map)), 1).await {
            let held = bits_said(&said?);
            return if held == Some(bits) { Ok(answer) } else { Err(map_changed(name, held, bits)) };
        }
    }
    if let Some(answer) = crate::asleep::answer(state, name, role, &query).await? {
        // A shard is split or merged only where a server has it, and its
        // record says so before: the bits of the database's record,
        // read after its pages, are those of the pages read.
        let (catalog, database) = (cluster.catalog.clone(), database.to_string());
        let record = crate::cluster::blocking(move || catalog.read(&database)).await?.map_err(crate::cluster::io_error)?;
        let held = record.and_then(|record| record.shards.get(shard as usize).copied());
        return if held == Some(bits) { Ok(answer) } else { Err(map_changed(name, held, bits)) };
    }
    read_held(state, name, role, query, bits).await
}

/// Asks shard `name` a query as `role`, of a shard that holds the keys
/// of `bits` low bits of its number, as the asker's map says. On the
/// connection that ran the query, the shard is then asked which bits it
/// holds: a shard split since holds more, and so only some of the rows
/// the query was for, and the answer is refused as a statement by a key
/// that is not the shard's would be (`ErrorCode::WrongShard`), for the
/// asker to read the map again. One connection is to one database: a
/// shard that is split, or moves, closes its connections, and the query
/// is then asked again.
async fn read_held(state: &Arc<crate::State>, name: &str, role: &str, query: Request, bits: u8) -> DbResult<Vec<Response>> {
    let cluster = state.cluster.as_ref().expect("a sharded database is in a cluster");
    let as_role = |request: Request| Request::Shard(Shard::As { role: role.to_string(), request: Box::new(request) });
    let mut last = None;
    for attempt in 0..5u32 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
        }
        let asked = async {
            let mut kept = cluster.peers.keep(state, name).await?;
            let answer = kept.ask(as_role(query.clone()), 1).await?;
            let said = kept.ask(as_role(Request::Shard(Shard::Map)), 1).await?;
            kept.settled();
            Ok::<_, DbError>((answer, said))
        };
        match asked.await {
            Ok((answer, said)) => {
                let held = bits_said(&said);
                if held != Some(bits) {
                    return Err(map_changed(name, held, bits));
                }
                return Ok(answer);
            }
            Err(e) if matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection) => {
                cluster.peers.forget(name);
                last = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("asked at least once"))
}

/// The answers of `count` statements, each put together from what each
/// part that `held` it answered.
fn by_statement(count: usize, held: Vec<Vec<u32>>, answers: Vec<Vec<Vec<Response>>>, merges: Vec<Merge>) -> DbResult<Vec<Response>> {
    let mut by_statement: Vec<Vec<Vec<Response>>> = (0..count).map(|_| Vec::new()).collect();
    for (numbers, part) in held.into_iter().zip(answers) {
        for (n, answer) in numbers.into_iter().zip(part) {
            by_statement[n as usize].push(answer);
        }
    }
    let mut responses = Vec::with_capacity(count);
    for (answers, merge) in by_statement.into_iter().zip(merges) {
        responses.extend(merged(answers, &merge)?);
    }
    Ok(responses)
}

pub(super) fn reads_another_shard() -> DbError {
    DbError::invalid("the statement reads rows of another shard than the one its own rows are in: read them in a statement of their own, in the same transaction")
}

impl Session {
    fn role_name(&self) -> String {
        self.role.as_deref().unwrap_or("").to_string()
    }

    /// Sends a shard what this connection asked, to be answered as the
    /// connection's role would be. What only reads is sent again if
    /// its connection breaks, and nothing else is: a write is run once
    /// or its outcome is not known, as for a client of the shard.
    async fn to_shard(&self, shard: u32, request: Request, answers: usize) -> DbResult<Vec<Response>> {
        let cluster = self.state.cluster.as_ref().expect("a sharded database is in a cluster");
        let twice = only_reads(&request);
        let (name, request) = (shard_name(&self.name, shard), Request::Shard(Shard::As { role: self.role_name(), request: Box::new(request) }));
        match twice {
            true => cluster.peers.ask(&self.state, &name, &request, answers).await,
            false => cluster.peers.ask_once(&self.state, &name, &request, answers).await,
        }
    }

    /// A statement as it is sent on: whole, with its values.
    fn whole(&mut self, request: Request) -> DbResult<Request> {
        let statement = self.resolve_unboxed(request)?;
        Ok(match statement.request {
            Held::Kept(kept) => Request::Prepared { id: 0, statement: Some(kept), params: statement.params },
            Held::Own(own) => *own,
        })
    }

    /// The database as this connection may know it: its shards, and
    /// the tables its role holds a right on (`shards::sharded`).
    pub(super) async fn known(&self, fresh: bool) -> DbResult<Arc<Sharded>> {
        sharded(&self.state, &self.name, self.role.as_deref(), fresh).await
    }

    /// The map, read again if a statement names a table it has not.
    /// Where it then still has not, the database is asked what it says
    /// of such a statement, which is not this server's to say: that
    /// there is no such table, or to a role only that it may not, as
    /// of a table it holds no right on. The first shard says it, in a
    /// transaction that is undone, so that the statement takes no
    /// effect there whatever comes of it.
    async fn map_for(&self, statements: &[&Request]) -> DbResult<Arc<Sharded>> {
        let known = self.known(false).await?;
        if !names_unknown(&known, statements) {
            return Ok(known);
        }
        let known = self.known(true).await?;
        if self.spanning.is_some() || !names_unknown(&known, statements) {
            return Ok(known);
        }
        let cluster = self.state.cluster.as_ref().expect("a sharded database is in a cluster");
        let mut shard = cluster.peers.keep(&self.state, &shard_name(&self.name, 0)).await?;
        shard.ask(self.as_role(Request::Begin { kind: TxnKind::Optimistic, lock_wait_ms: 0 }), 1).await?;
        for statement in statements.iter().filter(|statement| names_unknown(&known, &[statement])) {
            shard.ask(self.as_role((*statement).clone()), 1).await?;
        }
        shard.ask(self.as_role(Request::Rollback), 1).await?;
        shard.settled();
        // It has the table by now: so has the map.
        self.known(true).await
    }

    /// Answers a request to a sharded database.
    pub(super) async fn across(&mut self, request: Box<Request>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        // The map may have changed under the one this server keeps: a
        // shard says so, and then nothing of the request took effect on
        // any (a write of several shards did not commit in their order;
        // where that is not known, the error is another), so it is sent
        // again by the map as it is now. Shards may be split several
        // times in a row, so that map may be old in its turn: after the
        // second try it is waited for, a little longer each time. No try
        // begins past the request's deadline.
        let past = |wait: Duration| deadline.is_some_and(|deadline| Instant::now() + wait >= deadline);
        let mut tried = 0;
        loop {
            let error = match self.across_once(request.clone(), deadline).await {
                Err(e) if e.code == ErrorCode::WrongShard => e,
                other => return other,
            };
            tried += 1;
            let wait = Duration::from_millis(if tried == 1 { 0 } else { 10 << tried.min(6) });
            if tried == TRIES || past(wait) {
                return Err(error);
            }
            tokio::time::sleep(wait).await;
            self.known(true).await?;
            if past(Duration::ZERO) {
                return Err(error);
            }
        }
    }

    async fn across_once(&mut self, request: Box<Request>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        // A transaction of the connection's own, or one it begins or
        // ends here.
        if self.spanning.is_some() || matches!(*request, Request::Begin { .. } | Request::BeginWith { .. } | Request::Commit | Request::Rollback) {
            return self.spanning(*request).await;
        }
        match *request {
            Request::Ping => Ok(vec![Response::Ok]),
            Request::Now => Ok(vec![Response::Time(now_micros())]),
            // As the first shard says, read where it lies if it sleeps.
            Request::Describe => Ok(vec![Response::Tables(self.known(true).await?.tables.clone())]),
            Request::Shard(Shard::Map) => Ok(vec![Response::Text(self.known(true).await?.text.clone())]),
            Request::Shard(Shard::CreateTable { def, key, if_not_exists }) => self.change_tables(Ddl::CreateTable { def, if_not_exists }, Some(key)).await,
            Request::Shard(Shard::Commit { parts }) => {
                let known = self.known(false).await?;
                let mut shards = std::collections::BTreeSet::new();
                if parts.len() < 2 || !parts.iter().all(|(shard, _)| (*shard as usize) < known.map.bits.len() && shards.insert(*shard)) {
                    return Err(DbError::invalid("a transaction across shards names two shards of the database or more, each once"));
                }
                let parts = parts.into_iter().map(|(shard, ticket)| (shard, Part::Sealed(ticket))).collect();
                match order::across(&self.state, &self.name, &self.role_name(), parts).await? {
                    Outcome::Committed(_) => Ok(vec![Response::Ok]),
                    Outcome::Refused(e) => Err(e),
                }
            }
            Request::Shard(_) => Err(DbError::invalid("this is asked of a shard, by a client that has begun a transaction there or by a server of its cluster")),
            Request::Ddl(Ddl::CreateTable { def, .. }) => Err(DbError::invalid(format!("table {:?} of a sharded database says how it is split: its shard key, or that it is a reference table, copied to every shard", def.name))),
            Request::Ddl(ddl) => self.change_tables(ddl, None).await,
            Request::Admin(Admin::ListRoles) => {
                self.not_for_a_role_here()?;
                self.to_shard(0, Request::Admin(Admin::ListRoles), 1).await
            }
            Request::Admin(admin @ (Admin::CreateRole { .. } | Admin::DropRole { .. } | Admin::SetRolePassword { .. } | Admin::Grant { .. } | Admin::Revoke { .. })) => self.change_roles_across(admin).await,
            // What is asked of a database's files is asked of each
            // shard's, and of the order's: by the database's owner.
            Request::Admin(admin @ (Admin::Checkpoint | Admin::Check | Admin::Stats)) => {
                self.not_for_a_role_here()?;
                let known = self.known(false).await?;
                let cluster = self.state.cluster.as_ref().expect("a sharded database is in a cluster");
                let parts = (0..known.map.bits.len() as u32).map(|shard| shard_name(&self.name, shard)).chain([database_engine::engine::order_name(&self.name)]);
                let mut report = String::new();
                for part in parts {
                    if let Some(Response::Text(said)) = cluster.peers.ask(&self.state, &part, &Request::Admin(admin.clone()), 1).await?.pop() {
                        report.push_str(&said);
                    }
                }
                Ok(vec![if matches!(admin, Admin::Checkpoint) { Response::Ok } else { Response::Text(report) }])
            }
            Request::Admin(_) => Err(DbError::invalid("this is asked of a server, or of a shard: a sharded database is its shards")),
            Request::Batch(items) => self.batch_across(items, deadline).await,
            Request::Explain(statement) => {
                let statement = self.whole(*statement)?;
                let known = self.map_for(&[&statement]).await?;
                match known.map.route(&statement, &[]).one() {
                    Some(shard) => self.to_shard(shard, Request::Explain(Box::new(statement)), 1).await,
                    None => Err(DbError::invalid("only a statement that runs on one shard is explained: this one names no shard key")),
                }
            }
            Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_) => Err(DbError::new(ErrorCode::TransactionAborted, "no transaction is open")),
            Request::Begin { .. } | Request::BeginWith { .. } | Request::Commit | Request::Rollback => unreachable!("answered before"),
            Request::Lock { .. } | Request::Unlock { .. } => Err(DbError::invalid("a named lock is held on one database: take it on a database that is not sharded")),
            Request::Hello { .. } => Err(DbError::invalid("already greeted")),
            statement => {
                let statement = self.whole(statement)?;
                self.statement_across(statement, deadline).await
            }
        }
    }

    fn not_for_a_role_here(&self) -> DbResult<()> {
        match self.role {
            Some(_) => Err(not_for_a_role()),
            None => Ok(()),
        }
    }

    /// The shards a route names, of those the map has.
    fn shards_of(known: &Sharded, route: &Route) -> Vec<u32> {
        match route {
            Route::Shards(shards) => shards.iter().copied().collect(),
            _ => (0..known.map.bits.len() as u32).collect(),
        }
    }

    async fn statement_across(&mut self, statement: Request, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let known = self.map_for(&[&statement]).await?;
        let (inner, params) = bare(&statement);
        if !matches!(inner, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_)) {
            return Err(not_a_statement());
        }
        let (route, own) = (known.map.route(&statement, &[]), known.map.own(&statement, &[]));
        // On one shard: sent there, and answered as on any database.
        match &route {
            Route::Any => return self.to_shard(self.id as u32 % known.map.bits.len() as u32, statement, 1).await,
            Route::Shards(shards) if shards.len() == 1 => return self.to_shard(shards.first().copied().expect("one"), statement, 1).await,
            _ => {}
        }
        // On several: each runs it on its own rows, and so can read no
        // other shard's. A query inside it that does is answered first
        // (`steps.rs`).
        if route != own || !known.map.apart(&statement, &[]) {
            return match inner {
                // Behind a pointer: what every other statement's task
                // keeps room for is not to grow by this one's.
                Request::Query(q) => Box::pin(self.in_steps(&known, q, params, deadline)).await,
                _ => Err(reads_another_shard()),
            };
        }
        if let Request::Query(q) = inner {
            return self.fan_out(&known, &route, q, params).await;
        }
        // A write on several shards: one entry of the order.
        let (parts, merges) = Self::parts(&known, vec![(statement, None)])?;
        match order::across(&self.state, &self.name, &self.role_name(), parts).await? {
            Outcome::Committed(answers) => merged(answers.into_iter().flatten().collect(), &merges[0]),
            Outcome::Refused(e) => Err(e),
        }
    }

    /// Whether a statement reads, in a query inside it, rows that the
    /// shard of its own rows has not.
    fn needs_steps(known: &Sharded, statement: &Request) -> bool {
        let route = known.map.route(statement, &[]);
        route != Route::Any && route.one().is_none() && (route != known.map.own(statement, &[]) || !known.map.apart(statement, &[]))
    }

    /// The parts of a transaction across shards: each statement on the
    /// shards its rows are in, and how the answers of each statement
    /// are then put together.
    fn parts(known: &Sharded, statements: Vec<(Request, Option<u64>)>) -> DbResult<Placed> {
        let mut steps: BTreeMap<u32, Vec<Step>> = BTreeMap::new();
        let (mut merges, mut anywhere) = (Vec::new(), Vec::new());
        for (n, (statement, expect)) in statements.into_iter().enumerate() {
            let n = n as u32;
            let (inner, params) = bare(&statement);
            let (route, own) = (known.map.route(&statement, &[]), known.map.own(&statement, &[]));
            // What reads a reference table alone runs on any shard of
            // the transaction: which, is known once the rest is placed.
            if route == Route::Any {
                merges.push(Merge::Same);
                anywhere.push(Step { n, statement, expect, summed: false, seeded: false });
                continue;
            }
            if route.one().is_none() && (route != own || !known.map.apart(&statement, &[])) {
                return Err(reads_another_shard());
            }
            let shards = Self::shards_of(known, &route);
            // An insert of rows into a table that is split gives each
            // shard its rows; into a reference table, every shard all.
            if let (Request::Insert(ins), true) = (inner, shards.len() > 1) {
                let reference = known.map.tables.get(&ins.table).is_some_and(|split| split.key.is_empty());
                if !reference {
                    let Some(rows) = known.map.rows_of(ins, params) else {
                        return Err(DbError::invalid(format!("each row for table {:?} gives its shard key as values of its columns' types: which shard a row is in is worked out from them", ins.table)));
                    };
                    let InsertSource::Values(values) = &ins.source else { unreachable!("its rows were placed") };
                    for shard in &shards {
                        let theirs: Vec<Vec<database_protocol::expr::Expr>> = values.iter().zip(&rows).filter(|(_, at)| *at == shard).map(|(row, _)| row.clone()).collect();
                        let insert = Insert { source: InsertSource::Values(theirs), ..ins.clone() };
                        steps.entry(*shard).or_default().push(Step { n, statement: with_statement(&statement, Request::Insert(insert)), expect, summed: expect.is_some(), seeded: false });
                    }
                    merges.push(Merge::Together);
                    continue;
                }
            }
            // A write to a reference table does the same on every
            // shard; any other statement on several shards finds on
            // each the rows that shard has.
            let reference = matches!(inner, Request::Insert(_) | Request::Update(_) | Request::Delete(_)) && own == Route::Every && Self::written_table(inner).is_some_and(|table| known.map.tables.get(table).is_some_and(|split| split.key.is_empty()));
            let summed = !reference && shards.len() > 1 && expect.is_some();
            // A query for several shards is asked of each for what the
            // whole needs of it, and its rows are put in order after.
            let (statement, merge) = match inner {
                Request::Query(q) if shards.len() > 1 => (with_statement(&statement, Request::Query(asked_of_each(known, q)?)), Merge::Read(Box::new(q.clone()))),
                _ if reference || shards.len() == 1 => (statement, Merge::Same),
                _ => (statement, Merge::Together),
            };
            for shard in &shards {
                steps.entry(*shard).or_default().push(Step { n, statement: for_shard(known, &statement, *shard), expect, summed, seeded: reference });
            }
            merges.push(merge);
        }
        let first = steps.keys().next().copied().unwrap_or(0);
        steps.entry(first).or_default().extend(anywhere);
        let parts = steps
            .into_iter()
            .map(|(shard, mut steps)| {
                steps.sort_by_key(|step| step.n);
                // For the shard as this map has it: a shard split since
                // refuses it, and the statement is sent again by the
                // map as it is then.
                (shard, Part::Statements(steps).of(&known.map.bits, shard))
            })
            .collect();
        Ok((parts, merges))
    }

    fn written_table(statement: &Request) -> Option<&str> {
        match statement {
            Request::Insert(ins) => Some(&ins.table),
            Request::Update(u) => Some(&u.rows.table),
            Request::Delete(d) => Some(&d.rows.table),
            _ => None,
        }
    }

    async fn batch_across(&mut self, items: Vec<BatchItem>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        if items.is_empty() {
            return Err(DbError::invalid("a batch of no statements"));
        }
        let mut statements = Vec::with_capacity(items.len());
        for item in items {
            let statement = self.whole(item.statement)?;
            if !matches!(bare(&statement).0, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_)) {
                return Err(DbError::invalid("a batch holds queries, inserts, updates and deletes"));
            }
            statements.push((statement, item.expect));
        }
        let known = self.map_for(&statements.iter().map(|(statement, _)| statement).collect::<Vec<_>>()).await?;
        // All of it on one shard: the batch as it is, sent there.
        let route = statements.iter().fold(Route::Any, |route, (statement, _)| route.with(known.map.route(statement, &[])));
        let one = match &route {
            Route::Any => Some(self.id as u32 % known.map.bits.len() as u32),
            route => route.one(),
        };
        if let Some(shard) = one {
            let answers = statements.len();
            let batch = statements.into_iter().map(|(statement, expect)| BatchItem { statement, expect }).collect();
            return self.to_shard(shard, Request::Batch(batch), answers).await;
        }
        let count = statements.len();
        let reads = statements.iter().all(|(statement, _)| matches!(bare(statement).0, Request::Query(_)));
        // Queries that a shard cannot answer for what is inside them:
        // all of the batch in steps, at one place in the order.
        if reads && statements.iter().any(|(statement, _)| Self::needs_steps(&known, statement)) {
            return Box::pin(self.batch_in_steps(&known, statements, deadline)).await;
        }
        let (parts, merges) = Self::parts(&known, statements)?;
        let held = Self::held(&parts);
        // Queries alone are read at one place in the order with no turn
        // and no vote, where the shards are found there (`order::moment`).
        if reads {
            if let Some(answers) = order::moment(&self.state, &self.name, &self.role_name(), &parts).await? {
                return by_statement(count, held, answers, merges);
            }
        }
        let answers = match order::across(&self.state, &self.name, &self.role_name(), parts).await? {
            Outcome::Committed(answers) => answers,
            Outcome::Refused(e) => return Err(e),
        };
        by_statement(count, held, answers, merges)
    }

    /// Which statements each part holds, by their numbers: to find
    /// their answers by.
    fn held(parts: &[(u32, Part)]) -> Vec<Vec<u32>> {
        parts
            .iter()
            .map(|(_, part)| match part.inner() {
                Part::Statements(steps) => steps.iter().map(|step| step.n).collect(),
                _ => Vec::new(),
            })
            .collect()
    }

    /// A query that names no one shard: each shard answers for the rows
    /// it has, and the answers are put together.
    async fn fan_out(&self, known: &Sharded, route: &Route, q: &Query, params: &[Value]) -> DbResult<Vec<Response>> {
        let each = asked_of_each(known, q)?;
        let each = if params.is_empty() { Request::Query(each) } else { Request::Prepared { id: 0, statement: Some(Arc::new(Request::Query(each))), params: params.to_vec() } };
        let mut asked = tokio::task::JoinSet::new();
        for shard in Self::shards_of(known, route) {
            let (state, database, role, each) = (self.state.clone(), self.name.clone(), self.role_name(), for_shard(known, &each, shard));
            let bits = known.map.bits.get(shard as usize).copied().unwrap_or_default();
            asked.spawn(async move {
                (shard, ask_shard(&state, &database, shard, &role, each, bits).await)
            });
        }
        let mut sets = BTreeMap::new();
        while let Some(joined) = asked.join_next().await {
            let (shard, answer) = joined.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?;
            match answer?.pop() {
                Some(Response::Rows { set, .. }) => sets.insert(shard, set),
                other => return Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} to a query"))),
            };
        }
        Ok(rows(read_of(q, sets.into_values().collect())?))
    }

    /// A change to the tables: the same on every shard, at one place in
    /// the order.
    async fn change_tables(&mut self, ddl: Ddl, key: Option<u32>) -> DbResult<Vec<Response>> {
        let known = self.known(false).await?;
        let parts = (0..known.map.bits.len() as u32).map(|shard| (shard, Part::Tables { ddl: ddl.clone(), key, map: 0 }.of(&known.map.bits, shard))).collect();
        let outcome = order::across(&self.state, &self.name, &self.role_name(), parts).await?;
        // Whatever came of it, the map this server keeps may be behind.
        self.known(true).await?;
        match outcome {
            Outcome::Committed(_) => Ok(vec![Response::Ok]),
            Outcome::Refused(e) => Err(e),
        }
    }

    /// A change to the roles: the same on every shard, at one place in
    /// the order, and then in the cluster's record of the database,
    /// which a connection's password is checked against.
    async fn change_roles_across(&mut self, admin: Admin) -> DbResult<Vec<Response>> {
        self.not_for_a_role_here()?;
        let secret = |password: &str| crate::access::secret(password).ok_or_else(|| DbError::invalid("a role's password must not be empty"));
        let change = match admin {
            Admin::CreateRole { name, password, if_not_exists } => RoleChange::Create { name, secret: secret(&password)?, if_not_exists },
            Admin::DropRole { name, if_exists } => RoleChange::Drop { name, if_exists },
            Admin::SetRolePassword { name, password } => RoleChange::Secret { name, secret: secret(&password)? },
            Admin::Grant { role, table, rights } => RoleChange::Grant { role, table, rights },
            Admin::Revoke { role, table, rights } => RoleChange::Revoke { role, table, rights },
            _ => unreachable!("only a change to the roles comes here"),
        };
        let known = self.known(false).await?;
        let parts = (0..known.map.bits.len() as u32).map(|shard| (shard, Part::Roles(change.clone()).of(&known.map.bits, shard))).collect();
        match order::across(&self.state, &self.name, "", parts).await? {
            Outcome::Committed(_) => {}
            Outcome::Refused(e) => return Err(e),
        }
        let (state, name) = (self.state.clone(), self.name.clone());
        in_place(move || crate::cluster::note_roles(&state, &name, &change))?;
        Ok(vec![Response::Ok])
    }
}

/// A transaction of a connection to a sharded database: begun on each
/// shard a statement of it comes to, over a connection this server
/// keeps to that shard, and committed on all of them or on none. It is
/// what a client that knows the shards does itself (`docs/SCALING.md`,
/// section 5): held here for a client that does not.
pub(super) struct Spanning {
    kind: TxnKind,
    lock_wait_ms: u64,
    /// What `now()` reads in it, once it has begun somewhere.
    time: Option<i64>,
    /// The shards it has begun on, each with the connection kept to it.
    open: Vec<(u32, database_client::Kept)>,
    /// The savepoints that stand, the oldest first: a shard it comes to
    /// later is given them before anything else.
    savepoints: Vec<String>,
    /// It began with a statement that was refused, or was sent a
    /// statement it cannot take as the kind it is: it can only be
    /// ended, and nothing of it takes effect.
    dead: bool,
    /// A statement of it failed: it can only be rolled back, to its
    /// beginning or to a savepoint, as a transaction on one database
    /// (R-X1). A statement that failed here, before any shard was
    /// sent it, is known to no shard.
    failed: bool,
}

fn failed() -> DbError {
    DbError::new(ErrorCode::TransactionAborted, "an earlier statement failed: the transaction can only be rolled back")
}

fn only_one_shard() -> DbError {
    DbError::invalid("inside a transaction on a sharded database a statement names the shard key of its rows, or reads only reference tables: this one is for several shards, or for all of them. Send it on its own, or in a batch")
}

impl Session {
    /// A request for a shard, as the connection's role would send it.
    fn as_role(&self, request: Request) -> Request {
        Request::Shard(Shard::As { role: self.role_name(), request: Box::new(request) })
    }

    /// The transaction's connection to a shard, begun there if it has
    /// not been.
    async fn spanning_on(&mut self, shard: u32) -> DbResult<usize> {
        let spanning = self.spanning.as_mut().expect("a transaction is open");
        if let Some(at) = spanning.open.iter().position(|(open, _)| *open == shard) {
            return Ok(at);
        }
        if spanning.kind == TxnKind::Exclusive && !spanning.open.is_empty() {
            return Err(DbError::new(ErrorCode::SeveralShards, "a transaction that is its shard's only writer is on one shard: this one has come to a second. End it, and run it as an optimistic one, which runs beside other writers and may span shards"));
        }
        let (kind, lock_wait_ms, time, savepoints) = (spanning.kind, spanning.lock_wait_ms, spanning.time, spanning.savepoints.clone());
        let cluster = self.state.cluster.as_ref().expect("a sharded database is in a cluster");
        let mut kept = cluster.peers.keep(&self.state, &shard_name(&self.name, shard)).await?;
        let begin = match kind {
            TxnKind::Optimistic => Request::Shard(Shard::Begin { at: time }),
            kind => Request::Begin { kind, lock_wait_ms },
        };
        let began = kept.ask(self.as_role(begin), 1).await?.pop();
        for name in savepoints {
            kept.ask(self.as_role(Request::Savepoint(name)), 1).await?;
        }
        let spanning = self.spanning.as_mut().expect("a transaction is open");
        if let Some(Response::Time(time)) = began {
            spanning.time = Some(time);
        }
        spanning.open.push((shard, kept));
        Ok(spanning.open.len() - 1)
    }

    /// Answers a request inside the connection's transaction.
    async fn spanning_request(&mut self, request: Request) -> DbResult<Vec<Response>> {
        if self.spanning.as_ref().is_some_and(|spanning| spanning.dead) {
            return Err(DbError::new(ErrorCode::TransactionAborted, "a statement of the transaction was refused in a way that leaves it nothing to do: it can only be ended"));
        }
        if self.spanning.as_ref().is_some_and(|spanning| spanning.failed) && !matches!(request, Request::RollbackTo(_)) {
            return Err(failed());
        }
        // A savepoint named that is not there, and a statement to be
        // sent again whole, leave the transaction as it was, as they
        // do on one database; and so does any statement of one that
        // only reads, which has nothing to commit. Anything else that
        // fails is a statement of the transaction that failed.
        let fails = !matches!(request, Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_) | Request::Now | Request::Describe | Request::Ping);
        let answer = Box::pin(self.spanning_statement(request)).await;
        if let (true, Err(e), Some(spanning)) = (fails, &answer, self.spanning.as_mut()) {
            spanning.failed |= spanning.kind != TxnKind::Read && e.code != ErrorCode::NotPrepared;
        }
        answer
    }

    async fn spanning_statement(&mut self, request: Request) -> DbResult<Vec<Response>> {
        match request {
            Request::Savepoint(name) => {
                self.spanning_all(Request::Savepoint(name.clone())).await?;
                self.spanning.as_mut().unwrap().savepoints.push(name);
                Ok(vec![Response::Ok])
            }
            Request::RollbackTo(name) => {
                let spanning = self.spanning.as_mut().unwrap();
                let at = spanning.savepoints.iter().rposition(|kept| *kept == name).ok_or_else(|| DbError::not_found(format!("no savepoint {name:?}")))?;
                spanning.savepoints.truncate(at + 1);
                self.spanning_all(Request::RollbackTo(name)).await?;
                // Every savepoint that stands was made before anything
                // failed: back at one, nothing has.
                self.spanning.as_mut().unwrap().failed = false;
                Ok(vec![Response::Ok])
            }
            Request::Release(name) => {
                let spanning = self.spanning.as_mut().unwrap();
                let at = spanning.savepoints.iter().rposition(|kept| *kept == name).ok_or_else(|| DbError::not_found(format!("no savepoint {name:?}")))?;
                spanning.savepoints.truncate(at);
                self.spanning_all(Request::Release(name)).await?;
                Ok(vec![Response::Ok])
            }
            Request::Now => {
                if let Some(time) = self.spanning.as_ref().unwrap().time {
                    return Ok(vec![Response::Time(time)]);
                }
                // The clock of a shard it is on already, if it is on
                // one: its only writer is on no other.
                let shard = self.spanning.as_ref().unwrap().open.first().map_or(0, |(shard, _)| *shard);
                let at = self.spanning_on(shard).await?;
                let role = self.as_role(Request::Now);
                self.spanning.as_mut().unwrap().open[at].1.ask(role, 1).await
            }
            // As the first shard says, read where it lies if it sleeps.
            Request::Describe => Ok(vec![Response::Tables(self.known(true).await?.tables.clone())]),
            Request::Ping => Ok(vec![Response::Ok]),
            Request::Ddl(_) | Request::Shard(_) | Request::Admin(_) => Err(DbError::invalid("the tables and the roles of a sharded database are changed outside a transaction")),
            Request::Lock { .. } | Request::Unlock { .. } => Err(DbError::invalid("a named lock is held on one database: take it on a database that is not sharded")),
            statement => {
                let statement = self.whole(statement)?;
                let known = self.map_for(&[&statement]).await?;
                let answers = match &statement {
                    Request::Batch(items) => items.len(),
                    _ => 1,
                };
                let shard = match known.map.route(&statement, &[]) {
                    // What any shard answers alike, a shard it is on
                    // already does.
                    Route::Any => self.spanning.as_ref().unwrap().open.first().map_or(0, |(shard, _)| *shard),
                    route => route.one().ok_or_else(only_one_shard)?,
                };
                let at = match self.spanning_on(shard).await {
                    Ok(at) => at,
                    Err(e) => {
                        // Its shard's only writer, come to a second
                        // shard: what it did on the first is not to be
                        // committed by a client that goes on regardless.
                        if e.code == ErrorCode::SeveralShards {
                            self.spanning.as_mut().unwrap().dead = true;
                        }
                        return Err(e);
                    }
                };
                let sent = self.as_role(statement);
                self.spanning.as_mut().unwrap().open[at].1.ask(sent, answers).await
            }
        }
    }

    /// Sends every shard the transaction has begun on the same request.
    async fn spanning_all(&mut self, request: Request) -> DbResult<()> {
        let sent = self.as_role(request);
        for (_, kept) in &mut self.spanning.as_mut().unwrap().open {
            kept.ask(sent.clone(), 1).await?;
        }
        Ok(())
    }

    /// Ends the connection's transaction: committed on every shard it
    /// came to, or on none.
    async fn spanning_end(&mut self, commit: bool) -> DbResult<Vec<Response>> {
        let Some(spanning) = self.spanning.take() else {
            return if commit { Err(DbError::new(ErrorCode::TransactionAborted, "no transaction is open")) } else { Ok(vec![Response::Ok]) };
        };
        let Spanning { kind, mut open, dead, failed: has_failed, .. } = *spanning;
        let (rollback, commit_one, seal) = (self.as_role(Request::Rollback), self.as_role(Request::Commit), self.as_role(Request::Shard(Shard::Seal)));
        // Undone on every shard: what is not told so is undone when its
        // connection closes.
        let undo = async |open: Vec<(u32, database_client::Kept)>| {
            for (_, mut kept) in open {
                if kept.ask(rollback.clone(), 1).await.is_ok() {
                    kept.settled();
                }
            }
        };
        if !commit || dead || has_failed {
            undo(open).await;
            return match (commit, has_failed) {
                (false, _) => Ok(vec![Response::Ok]),
                (true, true) => Err(failed()),
                (true, false) => Err(DbError::new(ErrorCode::TransactionAborted, "a statement of the transaction was refused in a way that left it nothing to do: nothing of it took effect")),
            };
        }
        // On one shard, or reading only: each shard ends its own.
        if open.len() < 2 || kind != TxnKind::Optimistic {
            let mut refused = None;
            for (_, mut kept) in open {
                match kept.ask(commit_one.clone(), 1).await {
                    Ok(_) => kept.settled(),
                    Err(e) => refused = refused.or(Some(e)),
                }
            }
            return refused.map_or(Ok(vec![Response::Ok]), Err);
        }
        // On several: each shard seals its part, and all of them run
        // the parts again at one place in the order.
        let mut parts = Vec::new();
        for at in 0..open.len() {
            match open[at].1.ask(seal.clone(), 1).await.map(|mut answers| answers.pop()) {
                Ok(Some(Response::Chunk(ticket))) => parts.push((open[at].0, Part::Sealed(ticket))),
                Ok(other) => {
                    undo(open).await;
                    return Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} where it was to seal its part of a transaction")));
                }
                Err(e) => {
                    undo(open).await;
                    return Err(e);
                }
            }
        }
        // Sealed, a connection holds nothing.
        for (_, kept) in open {
            kept.settled();
        }
        match order::across(&self.state, &self.name, &self.role_name(), parts).await? {
            Outcome::Committed(_) => Ok(vec![Response::Ok]),
            Outcome::Refused(e) => Err(e),
        }
    }

    /// Answers a request that begins, ends or is inside a transaction
    /// of a connection to a sharded database.
    async fn spanning(&mut self, request: Request) -> DbResult<Vec<Response>> {
        match request {
            Request::Begin { kind, lock_wait_ms } => {
                if self.spanning.is_some() {
                    return Err(already_open());
                }
                self.spanning = Some(Box::new(Spanning { kind, lock_wait_ms, time: None, open: Vec::new(), savepoints: Vec::new(), dead: false, failed: false }));
                Ok(vec![Response::Ok])
            }
            Request::BeginWith { kind, lock_wait_ms, statement } => {
                if self.spanning.is_some() {
                    return Err(already_open());
                }
                // A statement the connection does not keep is said
                // before anything begins, and sent again whole.
                let statement = match self.whole(*statement) {
                    Err(e) if e.code == ErrorCode::NotPrepared => return Err(e),
                    other => other,
                };
                self.spanning = Some(Box::new(Spanning { kind, lock_wait_ms, time: None, open: Vec::new(), savepoints: Vec::new(), dead: false, failed: false }));
                let answer = match statement {
                    Ok(statement) => Box::pin(self.spanning_request(statement)).await,
                    Err(e) => Err(e),
                };
                // Refused, it is a transaction that can only be ended:
                // the client sends the rest as part of it.
                if answer.is_err() {
                    self.spanning.as_mut().unwrap().dead = true;
                }
                answer
            }
            Request::Commit => self.spanning_end(true).await,
            Request::Rollback => self.spanning_end(false).await,
            other => Box::pin(self.spanning_request(other)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_protocol::query::{Delete, Query, Update};

    #[test]
    fn only_what_reads_is_sent_to_a_shard_a_second_time() {
        let prepared = |statement: Request| Request::Prepared { id: 0, statement: Some(Arc::new(statement)), params: Vec::new() };
        let batch = |statements: Vec<Request>| Request::Batch(statements.into_iter().map(|statement| BatchItem { statement, expect: None }).collect());
        let read = || Request::Query(Query::table("t").planned());
        let writes = || [Request::Insert(Insert::into("t").set("id", 1)), Request::Update(Update::table("t").key([1]).set("n", 2)), Request::Delete(Delete::from("t").key([1]))];
        for reads in [read(), prepared(read()), batch(vec![read(), prepared(read())]), Request::Describe, Request::Explain(Box::new(read())), Request::Admin(Admin::ListRoles)] {
            assert!(only_reads(&reads), "{reads:?}");
        }
        for write in writes() {
            assert!(!only_reads(&write), "{write:?}");
            assert!(!only_reads(&prepared(write.clone())), "prepared: {write:?}");
            assert!(!only_reads(&batch(vec![read(), write.clone()])), "in a batch, after a read: {write:?}");
            assert!(!only_reads(&batch(vec![prepared(write.clone()), read()])), "prepared in a batch: {write:?}");
        }
        for other in [Request::Commit, Request::Now, Request::Ping, Request::Admin(Admin::Checkpoint)] {
            assert!(!only_reads(&other), "{other:?}");
        }
    }
}
