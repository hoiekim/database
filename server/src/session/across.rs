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
use database_protocol::query::{Insert, Select};
use database_protocol::shard::{inner_queries, Route};

use super::*;
use crate::order::{self, Outcome, Part, RoleChange, Step};
use crate::shards::{sharded, Sharded};

/// How the answers of several shards to one statement become one.
#[derive(Clone, Copy, PartialEq)]
enum Merge {
    /// Each shard did the same to the same rows: any one's answer.
    Same,
    /// Each shard has rows of its own: theirs together.
    Together,
}

fn merged(answers: Vec<Vec<Response>>, merge: Merge) -> DbResult<Vec<Response>> {
    let mut sets = answers.into_iter().flatten().map(|response| match response {
        Response::Rows { set, .. } => Ok(set),
        other => Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} where rows were expected"))),
    });
    let mut all = sets.next().ok_or_else(|| DbError::new(ErrorCode::Internal, "no shard answered a statement"))??;
    if merge == Merge::Together {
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

/// A transaction across shards, placed: each shard's part, and how the
/// answers to each of its statements are put together.
type Placed = (Vec<(u32, Part)>, Vec<Merge>);

/// The statement of a request, and its parameters, for whoever looks
/// at what it is and not at how it was sent.
fn bare(statement: &Request) -> (&Request, &[Value]) {
    match statement {
        Request::Prepared { statement: Some(statement), params, .. } => (statement, params),
        other => (other, &[]),
    }
}

/// The same request with another statement in the place of its own.
fn with_statement(whole: &Request, statement: Request) -> Request {
    match whole {
        Request::Prepared { params, .. } => Request::Prepared { id: 0, statement: Some(Arc::new(statement)), params: params.clone() },
        _ => statement,
    }
}

fn reads_another_shard() -> DbError {
    DbError::invalid("the statement reads rows of another shard than the one its own rows are in: read them in a statement of their own, in the same transaction")
}

impl Session {
    fn role_name(&self) -> String {
        self.role.as_deref().unwrap_or("").to_string()
    }

    /// Sends a shard what this connection asked, to be answered as the
    /// connection's role would be.
    async fn to_shard(&self, shard: u32, request: Request, answers: usize) -> DbResult<Vec<Response>> {
        let cluster = self.state.cluster.as_ref().expect("a sharded database is in a cluster");
        let request = Request::Shard(Shard::As { role: self.role_name(), request: Box::new(request) });
        cluster.peers.ask(&self.state, &shard_name(&self.name, shard), &request, answers).await
    }

    /// A statement as it is sent on: whole, with its values.
    fn whole(&mut self, request: Request) -> DbResult<Request> {
        let statement = self.resolve_unboxed(request)?;
        Ok(match statement.request {
            Held::Kept(kept) => Request::Prepared { id: 0, statement: Some(kept), params: statement.params },
            Held::Own(own) => *own,
        })
    }

    /// The map, read again if the statement names a table it has not.
    async fn map_for(&self, statements: &[&Request]) -> DbResult<Arc<Sharded>> {
        let known = sharded(&self.state, &self.name, false).await?;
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
        if unknown {
            return sharded(&self.state, &self.name, true).await;
        }
        Ok(known)
    }

    /// Answers a request to a sharded database.
    pub(super) async fn across(&mut self, request: Box<Request>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        // A shard's map may have changed under the one this server
        // keeps: the shard says so, and the request is sent once more
        // by the map as it is now.
        let again = request.clone();
        match self.across_once(request, deadline).await {
            Err(e) if e.code == ErrorCode::WrongShard => {
                sharded(&self.state, &self.name, true).await?;
                self.across_once(again, deadline).await
            }
            other => other,
        }
    }

    async fn across_once(&mut self, request: Box<Request>, _deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        match *request {
            Request::Ping => Ok(vec![Response::Ok]),
            Request::Now => Ok(vec![Response::Time(now_micros())]),
            Request::Describe => self.to_shard(0, Request::Describe, 1).await,
            Request::Shard(Shard::Map) => Ok(vec![Response::Text(sharded(&self.state, &self.name, true).await?.text.clone())]),
            Request::Shard(Shard::CreateTable { def, key, if_not_exists }) => self.change_tables(Ddl::CreateTable { def, if_not_exists }, Some(key)).await,
            Request::Shard(Shard::Commit { parts }) => {
                let known = sharded(&self.state, &self.name, false).await?;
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
                let known = sharded(&self.state, &self.name, false).await?;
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
            Request::Batch(items) => self.batch_across(items).await,
            Request::Explain(statement) => {
                let statement = self.whole(*statement)?;
                let known = self.map_for(&[&statement]).await?;
                match known.map.route(&statement, &[]).one() {
                    Some(shard) => self.to_shard(shard, Request::Explain(Box::new(statement)), 1).await,
                    None => Err(DbError::invalid("only a statement that runs on one shard is explained: this one names no shard key")),
                }
            }
            Request::Begin { .. } | Request::BeginWith { .. } | Request::Commit | Request::Rollback | Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_) => Err(DbError::invalid(
                "a transaction on a sharded database is begun on its shards, by a client that knows them: this connection takes statements and batches, each a transaction of its own",
            )),
            Request::Lock { .. } | Request::Unlock { .. } => Err(DbError::invalid("a named lock is held on one database: take it on a database that is not sharded")),
            Request::Hello { .. } => Err(DbError::invalid("already greeted")),
            statement => {
                let statement = self.whole(statement)?;
                self.statement_across(statement).await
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

    async fn statement_across(&mut self, statement: Request) -> DbResult<Vec<Response>> {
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
            _ if route != own => return Err(reads_another_shard()),
            _ => {}
        }
        if let Request::Query(q) = inner {
            return self.fan_out(&known, &route, q, params).await;
        }
        // A write on several shards: one entry of the order.
        let (parts, merges) = Self::parts(&known, vec![(statement, None)])?;
        match order::across(&self.state, &self.name, &self.role_name(), parts).await? {
            Outcome::Committed(answers) => merged(answers.into_iter().flatten().collect(), merges[0]),
            Outcome::Refused(e) => Err(e),
        }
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
            if route != own && route.one().is_none() {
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
            for shard in &shards {
                steps.entry(*shard).or_default().push(Step { n, statement: statement.clone(), expect, summed, seeded: reference });
            }
            merges.push(if reference || shards.len() == 1 { Merge::Same } else { Merge::Together });
        }
        let first = steps.keys().next().copied().unwrap_or(0);
        steps.entry(first).or_default().extend(anywhere);
        let parts = steps
            .into_iter()
            .map(|(shard, mut steps)| {
                steps.sort_by_key(|step| step.n);
                (shard, Part::Statements(steps))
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

    async fn batch_across(&mut self, items: Vec<BatchItem>) -> DbResult<Vec<Response>> {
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
        let (parts, merges) = Self::parts(&known, statements)?;
        // Which statements each part holds, to find their answers by.
        let held: Vec<Vec<u32>> = parts
            .iter()
            .map(|(_, part)| match part {
                Part::Statements(steps) => steps.iter().map(|step| step.n).collect(),
                _ => Vec::new(),
            })
            .collect();
        let answers = match order::across(&self.state, &self.name, &self.role_name(), parts).await? {
            Outcome::Committed(answers) => answers,
            Outcome::Refused(e) => return Err(e),
        };
        let mut by_statement: Vec<Vec<Vec<Response>>> = (0..count).map(|_| Vec::new()).collect();
        for (numbers, part) in held.into_iter().zip(answers) {
            for (n, answer) in numbers.into_iter().zip(part) {
                by_statement[n as usize].push(answer);
            }
        }
        let mut responses = Vec::with_capacity(count);
        for (answers, merge) in by_statement.into_iter().zip(merges) {
            responses.extend(merged(answers, merge)?);
        }
        Ok(responses)
    }

    /// A query that names no one shard: each shard answers for the rows
    /// it has, and the answers are put together.
    async fn fan_out(&self, known: &Sharded, route: &Route, q: &Query, params: &[Value]) -> DbResult<Vec<Response>> {
        if q.is_aggregate() {
            return Err(DbError::invalid("a query that counts or groups over several shards is not answered yet: give the shard key, or ask each shard"));
        }
        if !q.joins.is_empty() {
            return Err(DbError::invalid("a join over several shards is answered only where every table it reads but the first is a reference table: this one is not"));
        }
        // Each shard gives its first rows, as many as could be asked
        // for, with what they are ordered by; the order is then made
        // over all of them, and the rows asked for are taken.
        let mut each = q.clone();
        each.offset = 0;
        each.limit = q.limit.map(|limit| limit.saturating_add(q.offset));
        if !q.order_by.is_empty() {
            if each.select.is_empty() {
                let table = known.tables.iter().find(|table| table.name == q.table).ok_or_else(|| DbError::not_found(format!("no table {:?}", q.table)))?;
                each.select = table.columns.iter().map(|column| Select { name: column.name.clone(), expr: database_protocol::expr::col(&column.name) }).collect();
            }
            each.select.extend(q.order_by.iter().enumerate().map(|(n, order)| Select { name: format!("order by {n}"), expr: order.expr.clone() }));
        }
        let each = if params.is_empty() { Request::Query(each) } else { Request::Prepared { id: 0, statement: Some(Arc::new(Request::Query(each))), params: params.to_vec() } };
        let mut asked = tokio::task::JoinSet::new();
        for shard in Self::shards_of(known, route) {
            let (state, name, role, each) = (self.state.clone(), shard_name(&self.name, shard), self.role_name(), each.clone());
            asked.spawn(async move {
                let request = Request::Shard(Shard::As { role, request: Box::new(each) });
                let answer = state.cluster.as_ref().expect("a sharded database is in a cluster").peers.ask(&state, &name, &request, 1).await;
                (shard, answer)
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
        let mut all: Option<RowSet> = None;
        for set in sets.into_values() {
            match &mut all {
                None => all = Some(set),
                Some(all) => {
                    all.rows.extend(set.rows);
                    all.total = match (all.total, set.total) {
                        (Some(a), Some(b)) => Some(a + b),
                        _ => None,
                    };
                }
            }
        }
        let mut all = all.ok_or_else(|| DbError::new(ErrorCode::Internal, "a sharded database of no shards"))?;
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
        Ok(rows(all))
    }

    /// A change to the tables: the same on every shard, at one place in
    /// the order.
    async fn change_tables(&mut self, ddl: Ddl, key: Option<u32>) -> DbResult<Vec<Response>> {
        let known = sharded(&self.state, &self.name, false).await?;
        let parts = (0..known.map.bits.len() as u32).map(|shard| (shard, Part::Tables { ddl: ddl.clone(), key, map: 0 })).collect();
        let outcome = order::across(&self.state, &self.name, &self.role_name(), parts).await?;
        // Whatever came of it, the map this server keeps may be behind.
        sharded(&self.state, &self.name, true).await?;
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
        let known = sharded(&self.state, &self.name, false).await?;
        let parts = (0..known.map.bits.len() as u32).map(|shard| (shard, Part::Roles(change.clone()))).collect();
        match order::across(&self.state, &self.name, "", parts).await? {
            Outcome::Committed(_) => {}
            Outcome::Refused(e) => return Err(e),
        }
        let (state, name) = (self.state.clone(), self.name.clone());
        in_place(move || crate::cluster::note_roles(&state, &name, &change))?;
        Ok(vec![Response::Ok])
    }
}
