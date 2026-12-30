//! Transactions across the shards of a sharded database: what a server
//! that answers for the database asks of its shards, and how they come
//! to one outcome (`docs/SCALING.md`, section 5).
//!
//! **The order** of a sharded database `shop` is the database
//! `shop--order`: a database like any other, on one server of the
//! cluster. A transaction that touches several shards is first a row of
//! its table `entries`, whose number is the entry's **position**; the
//! rows of `ran` say which shards the entry touches and, for each, the
//! entry before it that touched the same shard.
//!
//! **Each shard runs its part at the entry's place** and answers its
//! **vote** (`Shard::Run`). The part's writes are not made then: they
//! are kept in the shard's log with the vote, and the rows the part
//! touched are set aside (`database_engine::aside`). When every shard
//! of the entry has voted, the outcome is what the votes say, and each
//! shard is told it (`Shard::Decide`): it makes the writes, or lets
//! them go.
//!
//! **Whoever carries the entry to the shards decides nothing.** A vote
//! is in its shard's log before it is answered, and the outcome is the
//! same function of the votes whoever works it out. So a server that
//! dies between an entry's commit in the order and its last outcome
//! leaves nothing undone that another cannot finish: the server that
//! has the order carries on with every entry that is still in it after
//! a while (`sweep`), and so does whoever brings a later entry to a
//! shard that has not run an earlier one (`Word::Behind`), and, sooner
//! than `sweep`, the server of a shard on which somebody waits for the
//! entry's outcome (`finish`).
//!
//! **An entry leaves the order once its author has heard what came of
//! it**, or `sweep` finds it there after that while. A shard keeps an
//! outcome until every entry up to it has left (`Entry::settled`). So
//! whoever settles another's entry on the way leaves it in the order
//! (`bring_missed`, `finish`): its author may not have asked yet.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use database_client::{Client, Config};
use database_engine::engine::{order_name, shard_name};
use database_protocol::codec::{Reader, Writer};
use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::expr::{coalesce, col, scalar, val};
use database_protocol::message::{decode_request, decode_response, encode_request, encode_response, BatchItem, Ddl, Request, Response, RowSet, Shard};
use database_protocol::rights::Rights;
use database_protocol::query::{Bound, Delete, Insert, KeyRange, Query};
use database_protocol::schema::{ColumnDef, IndexDef, TableDef};
use database_protocol::value::{Type, Value};

use crate::State;

/// One statement of a part.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Step {
    /// Which statement of the transaction it is, counted from 0 over
    /// every part: a statement that runs on several shards has one
    /// number on all of them.
    pub n: u32,
    /// A query, an insert, an update or a delete; with values for its
    /// parameters, as a `Request::Prepared` that holds the statement.
    pub statement: Request,
    /// How many rows it must affect for the entry to commit.
    pub expect: Option<u64>,
    /// The statement runs on every shard, and `expect` is of the rows
    /// they affect together: whoever has every vote checks it, and the
    /// shard only says how many it affected.
    pub summed: bool,
    /// The statement writes a reference table, and must do the same on
    /// every shard: the random ids it draws come from the entry, the
    /// same ones on each.
    pub seeded: bool,
}

/// What an entry of the order asks of one shard.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Part {
    /// Statements, run in order as one transaction.
    Statements(Vec<Step>),
    /// A change to the tables. `key` is the shard key of a table that
    /// is made: how many leading columns of its primary key, 0 for a
    /// reference table. The shard is at version `map` of the database's
    /// shard map once the change is made.
    Tables { ddl: Ddl, key: Option<u32>, map: u64 },
    /// A change to the roles.
    Roles(RoleChange),
    /// The requests of an optimistic transaction that ran on the shard,
    /// which the shard keeps under this ticket (`Shard::Seal`): run
    /// again, each must answer as it did.
    Sealed(Vec<u8>),
    /// `part`, for the shard that holds the keys of `bits` low bits of
    /// its number, as the map it was made by says: a shard that holds
    /// another number of bits refuses it (`ErrorCode::WrongShard`). A
    /// statement for every shard, sent by a map from before a split, is
    /// so refused by the shard that was split, rather than run on half
    /// of the rows it was for; its sender reads the map again.
    Of { bits: u8, part: Box<Part> },
    /// Nothing to run: the entry is a place in the order that queries
    /// read the shard at (`moment`). What they ask is sent with
    /// `Shard::Read`, and is not kept in the order.
    Reads,
}

/// A change to a database's roles, as each shard makes it. A password
/// is here as the database stores it, never as it was given: an entry
/// stays in the order's log and its archive.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RoleChange {
    Create { name: String, secret: Vec<u8>, if_not_exists: bool },
    Drop { name: String, if_exists: bool },
    Secret { name: String, secret: Vec<u8> },
    Grant { role: String, table: Option<String>, rights: Rights },
    Revoke { role: String, table: Option<String>, rights: Rights },
}

fn malformed(what: &str) -> DbError {
    DbError::invalid(format!("malformed message between servers: {what}"))
}

impl Part {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Part::Statements(steps) => {
                w.u8(1);
                w.varint(steps.len() as u64);
                for step in steps {
                    w.varint(u64::from(step.n));
                    w.bytes(&encode_request(&step.statement, 0));
                    match step.expect {
                        Some(rows) => {
                            w.u8(1);
                            w.varint(rows);
                        }
                        None => w.u8(0),
                    }
                    w.u8(u8::from(step.summed) | u8::from(step.seeded) << 1);
                }
            }
            Part::Tables { ddl, key, map } => {
                w.u8(2);
                w.bytes(&encode_request(&Request::Ddl(ddl.clone()), 0));
                match key {
                    Some(key) => {
                        w.u8(1);
                        w.varint(u64::from(*key));
                    }
                    None => w.u8(0),
                }
                w.varint(*map);
            }
            Part::Sealed(ticket) => {
                w.u8(4);
                w.bytes(ticket);
            }
            Part::Of { bits, part } => {
                w.u8(6);
                w.u8(*bits);
                w.bytes(&part.encode());
            }
            Part::Reads => w.u8(5),
            Part::Roles(change) => {
                w.u8(3);
                match change {
                    RoleChange::Create { name, secret, if_not_exists } => {
                        w.u8(1);
                        w.str(name);
                        w.bytes(secret);
                        w.bool(*if_not_exists);
                    }
                    RoleChange::Drop { name, if_exists } => {
                        w.u8(2);
                        w.str(name);
                        w.bool(*if_exists);
                    }
                    RoleChange::Secret { name, secret } => {
                        w.u8(3);
                        w.str(name);
                        w.bytes(secret);
                    }
                    RoleChange::Grant { role, table, rights } | RoleChange::Revoke { role, table, rights } => {
                        w.u8(if matches!(change, RoleChange::Grant { .. }) { 4 } else { 5 });
                        w.str(role);
                        match table {
                            Some(table) => {
                                w.u8(1);
                                w.str(table);
                            }
                            None => w.u8(0),
                        }
                        w.u8(rights.bits());
                    }
                }
            }
        }
        w.buf
    }

    pub fn decode(bytes: &[u8]) -> DbResult<Part> {
        let mut r = Reader::new(bytes);
        let part = match r.u8()? {
            1 => {
                let mut steps = Vec::new();
                for _ in 0..r.count()? {
                    let n = u32::try_from(r.varint()?).map_err(|_| malformed("a statement's number"))?;
                    let statement = decode_request(r.bytes()?)?.0;
                    let expect = if r.bool()? { Some(r.varint()?) } else { None };
                    let flags = r.u8()?;
                    steps.push(Step { n, statement, expect, summed: flags & 1 != 0, seeded: flags & 2 != 0 });
                }
                Part::Statements(steps)
            }
            2 => {
                let Request::Ddl(ddl) = decode_request(r.bytes()?)?.0 else { return Err(malformed("a change to the tables that is none")) };
                let key = if r.bool()? { Some(u32::try_from(r.varint()?).map_err(|_| malformed("a shard key of too many columns"))?) } else { None };
                Part::Tables { ddl, key, map: r.varint()? }
            }
            3 => Part::Roles(match r.u8()? {
                1 => RoleChange::Create { name: r.str()?, secret: r.bytes()?.to_vec(), if_not_exists: r.bool()? },
                2 => RoleChange::Drop { name: r.str()?, if_exists: r.bool()? },
                3 => RoleChange::Secret { name: r.str()?, secret: r.bytes()?.to_vec() },
                tag @ (4 | 5) => {
                    let role = r.str()?;
                    let table = if r.bool()? { Some(r.str()?) } else { None };
                    let rights = Rights::from_bits(r.u8()?)?;
                    if tag == 4 {
                        RoleChange::Grant { role, table, rights }
                    } else {
                        RoleChange::Revoke { role, table, rights }
                    }
                }
                _ => return Err(malformed("an unknown change to the roles")),
            }),
            4 => Part::Sealed(r.bytes()?.to_vec()),
            5 => Part::Reads,
            6 => {
                let bits = r.u8()?;
                match Part::decode(r.bytes()?)? {
                    Part::Of { .. } => return Err(malformed("a part for a shard of a part for a shard")),
                    part => Part::Of { bits, part: Box::new(part) },
                }
            }
            _ => return Err(malformed("an unknown kind of part")),
        };
        r.finish()?;
        Ok(part)
    }

    /// Whether the part changes what every statement rests on: the
    /// tables or the roles. It then runs with nothing else in flight.
    pub fn changes_all(&self) -> bool {
        matches!(self.inner(), Part::Tables { .. } | Part::Roles(_))
    }

    /// What the part asks, for whichever shard it is.
    pub fn inner(&self) -> &Part {
        match self {
            Part::Of { part, .. } => part,
            part => part,
        }
    }

    /// The part for shard `shard` of a database whose shards hold `bits`
    /// low bits each: `Of`, where the map says so.
    pub fn of(self, bits: &[u8], shard: u32) -> Part {
        match bits.get(shard as usize) {
            Some(bits) => Part::Of { bits: *bits, part: Box::new(self) },
            None => self,
        }
    }
}

/// What a shard answers when it is asked to run its part of an entry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Word {
    /// Its vote is no: this statement of its part failed, so.
    No { step: u32, error: DbError },
    /// Its vote is yes, and its statements answered this.
    Yes(Vec<Vec<Response>>),
    /// The entry has its outcome here already. Of one that committed,
    /// a shard says `Yes` instead, with what its part answered, which
    /// it keeps with the outcome; this only where it keeps none, as of
    /// an outcome in a catalog stored without them.
    Committed,
    Aborted,
    /// The entry had its outcome here, and on every shard it touched:
    /// which, this shard has since let go of.
    Settled,
    /// It has not run the entry before this one that touched it: the
    /// last it ran is at this position.
    Behind(u64),
    /// To a read at an entry's place: the shard is past that place, an
    /// entry after it having committed here.
    Passed,
}

impl Word {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        match self {
            Word::No { step, error } => {
                w.u8(0);
                w.varint(u64::from(*step));
                w.bytes(&encode_response(&Response::Error(error.clone())));
            }
            Word::Yes(answers) => {
                w.u8(1);
                w.varint(answers.len() as u64);
                for answer in answers {
                    w.varint(answer.len() as u64);
                    for response in answer {
                        w.bytes(&encode_response(response));
                    }
                }
            }
            Word::Committed => w.u8(2),
            Word::Aborted => w.u8(3),
            Word::Settled => w.u8(5),
            Word::Behind(ran) => {
                w.u8(4);
                w.varint(*ran);
            }
            Word::Passed => w.u8(6),
        }
        w.buf
    }

    pub fn decode(bytes: &[u8]) -> DbResult<Word> {
        let mut r = Reader::new(bytes);
        let word = match r.u8()? {
            0 => {
                let step = u32::try_from(r.varint()?).map_err(|_| malformed("a statement's number"))?;
                let Response::Error(error) = decode_response(r.bytes()?)? else { return Err(malformed("a refusal that is none")) };
                Word::No { step, error }
            }
            1 => {
                let mut answers = Vec::new();
                for _ in 0..r.count()? {
                    let mut answer = Vec::new();
                    for _ in 0..r.count()? {
                        answer.push(decode_response(r.bytes()?)?);
                    }
                    answers.push(answer);
                }
                Word::Yes(answers)
            }
            2 => Word::Committed,
            3 => Word::Aborted,
            4 => Word::Behind(r.varint()?),
            5 => Word::Settled,
            6 => Word::Passed,
            _ => return Err(malformed("an unknown answer to an entry")),
        };
        r.finish()?;
        Ok(word)
    }
}

/// The tables of an order: `entries`, a row for each transaction across
/// shards that some shard may not have the outcome of; and `ran`, a row
/// for each shard an entry touches, with the entry before it that
/// touched the shard.
pub(crate) fn order_tables() -> [TableDef; 2] {
    [
        TableDef::new("entries")
            .column(ColumnDef::new("position", Type::Int).auto_increment())
            .column(ColumnDef::new("at", Type::Timestamp).default_now())
            .column(ColumnDef::new("role", Type::Text))
            .column(ColumnDef::new("body", Type::Bytes))
            .primary_key(["position"]),
        TableDef::new("ran")
            .column(ColumnDef::new("shard", Type::Int))
            .column(ColumnDef::new("position", Type::Int))
            .column(ColumnDef::new("prev", Type::Int))
            .primary_key(["shard", "position"])
            .index(IndexDef::new("ran_position").on(["position"])),
    ]
}

/// The connections of this server to the databases of its cluster,
/// wherever they are: one client for each, as the administrator.
#[derive(Default)]
pub(crate) struct Peers {
    clients: Mutex<HashMap<String, (String, Client)>>,
    recent: crate::route::Recent,
    /// The shards this server read where they lie (`asleep.rs`).
    pub slept: crate::asleep::Slept,
}

/// How many times a request to a database of the cluster is sent again
/// when the database was not where it was looked for, or its server did
/// not answer: it is looked up again each time.
const ASKS: usize = 5;

impl Peers {
    /// A client of `name` at the server that has it, which is given it
    /// if none has.
    async fn client(&self, state: &Arc<State>, name: &str) -> DbResult<Client> {
        if let Some((_, client)) = self.clients.lock().unwrap().get(name) {
            return Ok(client.clone());
        }
        let cluster = state.cluster.as_ref().expect("a server in a cluster");
        let (catalog, wanted, work) = (cluster.catalog.clone(), name.to_string(), state.clone());
        let node = tokio::task::spawn_blocking(move || crate::route::placed(&catalog, &wanted, &[], &work.cluster.as_ref().unwrap().peers.recent))
            .await
            .map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?
            .map_err(|e| DbError::new(ErrorCode::Io, format!("the cluster's catalog: {e}")))?;
        // A shard that a merge made one with its sibling is answered by
        // any server, this one among them (`cluster::Admitted::Gone`).
        let node = match node {
            Some(node) => node,
            None if crate::cluster::gone_shard(state, name).await?.is_some() => cluster.node.clone(),
            None => return Err(DbError::new(ErrorCode::Unavailable, format!("no server of the cluster can take {name:?} now"))),
        };
        let (host, port) = node.rsplit_once(':').and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?))).ok_or_else(|| DbError::new(ErrorCode::Internal, format!("a server of the cluster gave {node:?} as its address")))?;
        let mut config = Config::new(host, port, name, &state.config.admin_password);
        config.name = format!("server {}", cluster.node);
        config.connect_timeout = Duration::from_secs(3);
        #[cfg(feature = "tls")]
        if let Some(tls) = &state.config.tls {
            config.tls = Some(database_client::Tls::certificate(&tls.certificate));
        }
        let client = Client::lazy(config);
        let mut clients = self.clients.lock().unwrap();
        let (_, client) = clients.entry(name.to_string()).or_insert((node, client));
        Ok(client.clone())
    }

    /// Asks `name` at the server this one last found it on, if it has
    /// a client of it there: `None` if it has none, or that server no
    /// longer has the database or did not answer, which is then
    /// forgotten. Nothing is looked up, and the database is given to
    /// no server. For a request that may be run twice.
    pub(crate) async fn ask_where_it_was(&self, name: &str, request: &Request, answers: usize) -> Option<DbResult<Vec<Response>>> {
        let client = self.clients.lock().unwrap().get(name).map(|(_, client)| client.clone())?;
        match client.answers(request.clone(), answers).await {
            Err(e) if matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection) => {
                self.forget(name);
                None
            }
            other => Some(other),
        }
    }

    pub(crate) fn forget(&self, name: &str) {
        if let Some((_, client)) = self.clients.lock().unwrap().remove(name) {
            client.close();
        }
    }

    /// Asks a database of the cluster, as the administrator, and gives
    /// its `answers` answers. A request that the database's server
    /// refused because the database is not there, or that never reached
    /// one, is sent again to wherever the catalog now says it is.
    ///
    /// For a request that may be run twice: one that only reads, or
    /// that leaves things as they are when it has been run already.
    /// Any other is asked with `ask_once`.
    pub async fn ask(&self, state: &Arc<State>, name: &str, request: &Request, answers: usize) -> DbResult<Vec<Response>> {
        let mut last = None;
        for attempt in 0..ASKS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
            }
            let client = self.client(state, name).await?;
            match client.answers(request.clone(), answers).await {
                // Not there: `Unavailable` is said before anything is
                // run. A connection that broke may have carried the
                // request, which is then run a second time.
                Err(e) if matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection) => {
                    self.forget(name);
                    last = Some(e);
                }
                other => return other,
            }
        }
        Err(last.expect("it was asked at least once"))
    }

    /// `ask`, for a request that must not be run twice: a write. It is
    /// sent again where it is known not to have been run, the database
    /// not being there or no connection to its server being made. Once
    /// it is on a connection that then breaks, whether it was run is
    /// not known: that is the answer, as it is a client's whose own
    /// connection breaks.
    pub async fn ask_once(&self, state: &Arc<State>, name: &str, request: &Request, answers: usize) -> DbResult<Vec<Response>> {
        let mut last = None;
        for attempt in 0..ASKS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
            }
            let client = self.client(state, name).await?;
            // The connection first: nothing has been sent on one that
            // could not be had.
            let mut kept = match client.keep().await {
                Ok(kept) => kept,
                Err(e) if matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection) => {
                    self.forget(name);
                    last = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            match kept.ask(request.clone(), answers).await {
                Err(e) if e.code == ErrorCode::Unavailable => {
                    self.forget(name);
                    last = Some(e);
                }
                Err(e) => {
                    if e.code == ErrorCode::Connection {
                        self.forget(name);
                    }
                    return Err(e);
                }
                Ok(answered) => {
                    kept.settled();
                    return Ok(answered);
                }
            }
        }
        Err(last.expect("it was asked at least once"))
    }
}

impl Peers {
    /// A connection of its own to a database of the cluster, as the
    /// administrator, for several requests in a row: looked for again
    /// where the database was not where the catalog had it.
    pub async fn keep(&self, state: &Arc<State>, name: &str) -> DbResult<database_client::Kept> {
        let mut last = None;
        for attempt in 0..ASKS {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(50 << attempt)).await;
            }
            let client = self.client(state, name).await?;
            let kept = async {
                let mut kept = client.keep().await?;
                // Asked something, so that it is known to be there.
                kept.ask(Request::Ping, 1).await?;
                Ok::<_, DbError>(kept)
            };
            match kept.await {
                Err(e) if matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection) => {
                    self.forget(name);
                    last = Some(e);
                }
                other => return other,
            }
        }
        Err(last.expect("it was asked at least once"))
    }
}

fn rows_of(response: &Response) -> DbResult<&RowSet> {
    match response {
        Response::Rows { set, .. } => Ok(set),
        other => Err(DbError::new(ErrorCode::Internal, format!("the order answered {other:?} where rows were expected"))),
    }
}

fn int(value: Option<&Value>) -> DbResult<i64> {
    match value {
        Some(Value::Int(n)) => Ok(*n),
        Some(Value::Timestamp(t)) => Ok(*t),
        Some(Value::Null) | None => Ok(0),
        Some(other) => Err(DbError::new(ErrorCode::Internal, format!("the order holds {other:?} where a number was expected"))),
    }
}

/// An entry as whoever carries it to its shards holds it.
pub(crate) struct Entry {
    pub position: u64,
    /// What `now()` reads on every shard as it runs its part.
    pub time: i64,
    /// The role its statements run as; empty for the database's owner.
    pub role: String,
    /// Every entry up to here has left the order: it has its outcome on
    /// every shard it touched, and nobody is to ask for it any more.
    pub settled: u64,
    /// Each shard it touches: its number, the position of the entry
    /// before this one that touched it, and its part.
    pub parts: Vec<(u32, u64, Vec<u8>)>,
}

fn encode_body(parts: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut w = Writer::new();
    w.varint(parts.len() as u64);
    for (shard, part) in parts {
        w.u32(*shard);
        w.bytes(part);
    }
    w.buf
}

fn decode_body(bytes: &[u8]) -> DbResult<Vec<(u32, Vec<u8>)>> {
    let mut r = Reader::new(bytes);
    let mut parts = Vec::new();
    for _ in 0..r.count()? {
        parts.push((r.u32()?, r.bytes()?.to_vec()));
    }
    r.finish()?;
    Ok(parts)
}

/// The oldest entry still in the order, as a query in a batch on it.
fn oldest() -> Query {
    Query::table("entries").planned().limit(1).columns(["position"])
}

/// Gives a transaction across shards its place in the order of
/// `database`: one commit of the order, which holds the entry and, for
/// each shard, which entry it follows there.
pub(crate) async fn append(state: &Arc<State>, database: &str, role: &str, parts: Vec<(u32, Vec<u8>)>) -> DbResult<Entry> {
    let newest = || scalar(Query::table("entries").planned().reverse().limit(1).columns(["position"]));
    let mut items = vec![BatchItem { statement: Request::Insert(Insert::into("entries").set("role", role).set("body", Value::Bytes(encode_body(&parts))).returning(["position", "at"])), expect: Some(1) }];
    for (shard, _) in &parts {
        let before = scalar(Query::table("ran").range(KeyRange::eq([i64::from(*shard)])).reverse().limit(1).columns(["position"]));
        items.push(BatchItem { statement: Request::Insert(Insert::into("ran").set("shard", i64::from(*shard)).set("position", newest()).set("prev", coalesce([before, val(0)])).returning(["prev"])), expect: Some(1) });
    }
    items.push(BatchItem { statement: Request::Query(oldest()), expect: None });
    let answers = items.len();
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    // Once: sent again after it was run, it would be a second entry,
    // and the transaction would be run for each.
    let answered = cluster.peers.ask_once(state, &order_name(database), &Request::Batch(items), answers).await?;
    let first = rows_of(&answered[0])?.rows.first().ok_or_else(|| DbError::new(ErrorCode::Internal, "the order gave an entry no position"))?;
    let (position, time) = (int(first.first())? as u64, int(first.get(1))?);
    let mut entry = Entry { position, time, role: role.to_string(), settled: 0, parts: Vec::new() };
    for (n, (shard, part)) in parts.into_iter().enumerate() {
        let prev = int(rows_of(&answered[n + 1])?.rows.first().and_then(|row| row.first()))? as u64;
        entry.parts.push((shard, prev, part));
    }
    let oldest = int(rows_of(&answered[answers - 1])?.rows.first().and_then(|row| row.first()))? as u64;
    entry.settled = oldest.min(position).saturating_sub(1);
    Ok(entry)
}

/// Reads the entry at `position` from the order of `database`, if it is
/// still there: one that is not has its outcome on every shard.
async fn read(state: &Arc<State>, peers: &Peers, database: &str, position: u64) -> DbResult<Option<Entry>> {
    let p = position as i64;
    let items = vec![
        BatchItem { statement: Request::Query(Query::table("entries").key([p]).columns(["at", "role", "body"])), expect: None },
        BatchItem { statement: Request::Query(Query::table("ran").index("ran_position", KeyRange::eq([p])).columns(["shard", "prev"])), expect: None },
        BatchItem { statement: Request::Query(oldest()), expect: None },
    ];
    let answered = peers.ask(state, &order_name(database), &Request::Batch(items), 3).await?;
    let Some(row) = rows_of(&answered[0])?.rows.first() else { return Ok(None) };
    let (time, role) = (int(row.first())?, match row.get(1) {
        Some(Value::Text(role)) => role.clone(),
        _ => String::new(),
    });
    let Some(Value::Bytes(body)) = row.get(2) else { return Err(DbError::new(ErrorCode::Internal, "an entry of the order has no body")) };
    let prevs: HashMap<u32, u64> = rows_of(&answered[1])?.rows.iter().map(|row| Ok((int(row.first())? as u32, int(row.get(1))? as u64))).collect::<DbResult<_>>()?;
    let oldest = int(rows_of(&answered[2])?.rows.first().and_then(|row| row.first()))? as u64;
    let parts = decode_body(body)?.into_iter().map(|(shard, part)| (shard, prevs.get(&shard).copied().unwrap_or(0), part)).collect();
    Ok(Some(Entry { position, time, role, settled: oldest.min(position).saturating_sub(1), parts }))
}

/// What `settle` returns: boxed, since it calls itself.
type Settling<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = DbResult<Option<(bool, Vec<Word>)>>> + Send + 'a>>;

/// Carries an entry to each of its shards, and tells each the outcome
/// their votes come to. Returns whether the entry committed and what
/// each shard answered, in the order of the entry's parts; or nothing,
/// if the entry had its outcome on every shard long since. Whatever of
/// this was done before is done again to no effect: a shard that has
/// voted gives its vote again, and one that has the outcome says so.
///
/// The entry stays in the order, for its author or `sweep` to take out
/// (`take_out`). It is brought to its shards over the connections of
/// `peers`, where it may wait at one for the outcome of another, and its
/// outcome is told over those kept for that (`Cluster::deciding`).
///
/// Boxed: an entry that finds a shard behind first settles the entries
/// that shard has missed, each by this same way.
fn settle<'a>(state: &'a Arc<State>, peers: &'a Arc<Peers>, database: &'a str, entry: &'a Entry) -> Settling<'a> {
    Box::pin(async move {
        // A place that queries read at has nothing to carry.
        if entry.parts.iter().all(|(_, _, part)| part.first() == Some(&5)) {
            return Ok(None);
        }
        let mut asked = tokio::task::JoinSet::new();
        for (n, (shard, prev, part)) in entry.parts.iter().enumerate() {
            let (state, peers, database, name) = (state.clone(), peers.clone(), database.to_string(), shard_name(database, *shard));
            let run = Request::Shard(Shard::Run { position: entry.position, prev: *prev, settled: entry.settled, time: entry.time, role: entry.role.clone(), part: part.clone() });
            let (shard, prev) = (*shard, *prev);
            asked.spawn(async move {
                loop {
                    let word = match peers.ask(&state, &name, &run, 1).await?.pop() {
                        Some(Response::Chunk(word)) => Word::decode(&word)?,
                        other => return Err(DbError::new(ErrorCode::Internal, format!("shard {name:?} answered {other:?} to an entry of the order"))),
                    };
                    let Word::Behind(ran) = word else { return Ok((n, word)) };
                    bring_missed(&state, &database, shard, ran, prev).await?;
                }
            });
        }
        let mut words: Vec<Option<Word>> = entry.parts.iter().map(|_| None).collect();
        while let Some(joined) = asked.join_next().await {
            let (n, word) = joined.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??;
            words[n] = Some(word);
        }
        let words: Vec<Word> = words.into_iter().map(|word| word.expect("every shard was asked")).collect();
        // A shard lets go of an outcome only once every shard has it:
        // there is nothing left to tell anyone.
        let settled = words.contains(&Word::Settled);
        // The outcome some shard already has is the entry's. Otherwise
        // it commits if every vote is yes and every count that was to
        // be checked on the sum is what it had to be.
        let commit = if words.contains(&Word::Committed) {
            true
        } else if words.contains(&Word::Aborted) {
            false
        } else {
            words.iter().all(|word| matches!(word, Word::Yes(_))) && sums_met(entry, &words)?.is_none()
        };
        let decide = Request::Shard(Shard::Decide { position: entry.position, commit });
        let mut told = tokio::task::JoinSet::new();
        for ((shard, _, _), word) in entry.parts.iter().zip(&words) {
            if settled || matches!(word, Word::Committed | Word::Aborted) {
                continue;
            }
            let (state, name, decide) = (state.clone(), shard_name(database, *shard), decide.clone());
            told.spawn(async move { state.cluster.as_ref().expect("a server in a cluster").deciding.ask(&state, &name, &decide, 1).await });
        }
        while let Some(joined) = told.join_next().await {
            joined.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??;
        }
        Ok((!settled).then_some((commit, words)))
    })
}

/// Takes an entry that is settled out of the order: once none before it
/// is left there, its shards let go of its outcome at their next vote.
/// An entry left there by a failure here is taken out by `sweep`.
async fn take_out(state: &Arc<State>, database: &str, entry: &Entry) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    let p = entry.position as i64;
    let mut items = vec![BatchItem { statement: Request::Delete(Delete::from("entries").key([p])), expect: None }];
    items.extend(entry.parts.iter().map(|(shard, _, _)| BatchItem { statement: Request::Delete(Delete::from("ran").key([i64::from(*shard), p])), expect: None }));
    let answers = items.len();
    cluster.peers.ask(state, &order_name(database), &Request::Batch(items), answers).await?;
    Ok(())
}

/// Carries to `shard` of `database`, in order, each entry that touched
/// it after the one at `ran`, the last it ran, up to `prev`: it missed
/// them, and is brought an entry that follows them. Each is left in the
/// order: its author is late with it, and asks its shards what came of
/// it yet.
pub(crate) async fn bring_missed(state: &Arc<State>, database: &str, shard: u32, ran: u64, prev: u64) -> DbResult<()> {
    let peers = &state.cluster.as_ref().expect("a server in a cluster").missed;
    let missed = Query::table("ran").range(KeyRange::within([i64::from(shard)], Bound::excluded([ran as i64]), Bound::included([prev as i64]))).columns(["position"]);
    let missed = match peers.ask(state, &order_name(database), &Request::Query(missed), 1).await?.pop() {
        Some(Response::Rows { set, .. }) => set.rows,
        other => return Err(DbError::new(ErrorCode::Internal, format!("the order answered {other:?}"))),
    };
    for row in missed {
        let position = int(row.first())? as u64;
        if let Some(earlier) = read(state, peers, database, position).await? {
            settle(state, peers, database, &earlier).await?;
        }
    }
    Ok(())
}

/// The statement whose count over every shard is not what it had to
/// be, if there is one: its number, the count, and what it had to be.
fn sums_met(entry: &Entry, words: &[Word]) -> DbResult<Option<(u32, u64, u64)>> {
    // By the statement's number: what it had to affect, and what it did.
    let mut sums: std::collections::BTreeMap<u32, (u64, u64)> = std::collections::BTreeMap::new();
    for ((_, _, part), word) in entry.parts.iter().zip(words) {
        let part = Part::decode(part)?;
        let (Part::Statements(steps), Word::Yes(answers)) = (part.inner(), word) else { continue };
        for (step, answer) in steps.iter().zip(answers) {
            let (true, Some(expected)) = (step.summed, step.expect) else { continue };
            let affected = match answer.first() {
                Some(Response::Rows { set, .. }) => set.affected,
                _ => 0,
            };
            sums.entry(step.n).or_insert((expected, 0)).1 += affected;
        }
    }
    Ok(sums.into_iter().find(|(_, (expected, affected))| expected != affected).map(|(n, (expected, affected))| (n, affected, expected)))
}

/// What a transaction across shards came to.
pub(crate) enum Outcome {
    /// It committed, and each shard's statements answered this, in the
    /// order of the parts given.
    Committed(Vec<Vec<Vec<Response>>>),
    /// It did not, and nothing of it took effect: for this.
    Refused(DbError),
}

/// Runs a transaction across the shards of `database` as `role`: gives
/// it a place in the order, has each shard run its part there, and
/// returns once every shard has recorded the one outcome.
pub(crate) async fn across(state: &Arc<State>, database: &str, role: &str, parts: Vec<(u32, Part)>) -> DbResult<Outcome> {
    let encoded: Vec<(u32, Vec<u8>)> = parts.iter().map(|(shard, part)| (*shard, part.encode())).collect();
    // What is run again where another server settled it first: anything
    // but a transaction sealed on its shards, which its client runs again.
    let again = !parts.iter().any(|(_, part)| matches!(part, Part::Sealed(_)));
    let mut runs = 0;
    loop {
        runs += 1;
        let entry = append(state, database, role, encoded.clone()).await?;
        // From here on the transaction is in the order, and is finished
        // by this server or by another: a failure here is not its
        // outcome.
        let unknown = |e: DbError| DbError::new(ErrorCode::Connection, format!("the transaction across shards was given its place in the database's order, and this server could not see it to its end ({}): whether it commits is not known here, and the server that has the order finishes it", e.message));
        let settled = settle(state, &state.cluster.as_ref().expect("a server in a cluster").peers, database, &entry).await.map_err(unknown)?;
        // What came of it is known by now, whether or not it leaves the
        // order: `sweep` takes out what is left there.
        if let Err(e) = take_out(state, database, &entry).await {
            eprintln!("database: cluster: a transaction across shards that is finished could not be taken out of the order of {database:?}, and is later: {}", e.message);
        }
        let Some((commit, words)) = settled else {
            // By the server that has the order, once the entry had been
            // there for `ClusterConfig::settle_after`, and so long since
            // that no shard keeps what came of it.
            return Err(unknown(DbError::new(ErrorCode::Unavailable, "another server saw it to its end first, and its shards have let go of the outcome")));
        };
        if commit {
            return Ok(Outcome::Committed(answered(words, &parts)?));
        }
        // The statement that failed first, by its number, says why.
        let refusal = words.iter().filter_map(|word| match word {
            Word::No { step, error } => Some((*step, error)),
            _ => None,
        });
        if let Some((step, error)) = refusal.min_by_key(|(step, _)| *step) {
            let mut error = error.clone();
            error.message = format!("statement {} of the transaction: {}", step + 1, error.message);
            return Ok(Outcome::Refused(error));
        }
        if let Some((n, affected, expected)) = sums_met(&entry, &words)? {
            return Ok(Outcome::Refused(DbError::new(ErrorCode::Unmet, format!("statement {} of the transaction affected {affected} rows over every shard where it had to affect {expected}: nothing of the transaction took effect", n + 1))));
        }
        // Another server recorded that it did not commit, as one that
        // settles a later entry settles those its shards missed, and
        // what the shards had answered went with their votes: why is
        // not known here. Nothing of it took effect, and it is run
        // again, as a new entry, as its client would run it.
        if !again || runs >= RUNS {
            return Ok(Outcome::Refused(DbError::new(ErrorCode::Conflict, "the transaction across shards did not commit: run it again")));
        }
    }
}

/// How many times a write across shards is run where another server
/// settled it first, and found it did not commit (`across`).
const RUNS: usize = 8;

/// Gives queries across shards a place in the order of `database`: an
/// entry that touches `shards` and that no later entry waits for, since
/// it writes nothing. One commit of the order. Returns its position, its
/// time, and for each shard the last entry before it that touched it.
async fn place(state: &Arc<State>, database: &str, role: &str, shards: &[u32]) -> DbResult<(u64, i64, Vec<u64>)> {
    let body = encode_body(&shards.iter().map(|shard| (*shard, Part::Reads.encode())).collect::<Vec<_>>());
    let mut items = vec![BatchItem { statement: Request::Insert(Insert::into("entries").set("role", role).set("body", Value::Bytes(body)).returning(["position", "at"])), expect: Some(1) }];
    for shard in shards {
        items.push(BatchItem { statement: Request::Query(Query::table("ran").range(KeyRange::eq([i64::from(*shard)])).reverse().limit(1).columns(["position"])), expect: None });
    }
    let answers = items.len();
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    let answered = cluster.peers.ask_once(state, &order_name(database), &Request::Batch(items), answers).await?;
    let first = rows_of(&answered[0])?.rows.first().ok_or_else(|| DbError::new(ErrorCode::Internal, "the order gave an entry no position"))?;
    let (position, time) = (int(first.first())? as u64, int(first.get(1))?);
    let prevs = answered[1..].iter().map(|answer| Ok(int(rows_of(answer)?.rows.first().and_then(|row| row.first()))? as u64)).collect::<DbResult<_>>()?;
    Ok((position, time, prevs))
}

/// Answers queries across the shards of `database` as `role`, each
/// shard read at one place in the order: after every entry before it,
/// and before every entry after it (`docs/SCALING.md`, section 5, "What
/// goes through the order"). No shard takes its turn or votes: each
/// reads a version of its own that is at that place. Returns what each
/// part's queries answered, in the order of the parts; or nothing, if
/// a shard was past the place each time it was given one, and the
/// queries are to be run as a batch of the order instead (`across`).
pub(crate) async fn moment(state: &Arc<State>, database: &str, role: &str, parts: &[(u32, Part)]) -> DbResult<Option<Vec<Vec<Vec<Response>>>>> {
    let shards: Vec<u32> = parts.iter().map(|(shard, _)| *shard).collect();
    let encoded: Vec<Vec<u8>> = parts.iter().map(|(_, part)| part.encode()).collect();
    for _ in 0..RUNS {
        let (position, time, prevs) = place(state, database, role, &shards).await?;
        let mut asked = tokio::task::JoinSet::new();
        for (n, ((shard, prev), part)) in shards.iter().zip(&prevs).zip(&encoded).enumerate() {
            let (state, database, name) = (state.clone(), database.to_string(), shard_name(database, *shard));
            let read = Request::Shard(Shard::Read { position, prev: *prev, time, role: role.to_string(), part: part.clone() });
            let (shard, prev) = (*shard, *prev);
            asked.spawn(async move {
                let cluster = state.cluster.as_ref().expect("a server in a cluster");
                loop {
                    let word = match cluster.peers.ask(&state, &name, &read, 1).await?.pop() {
                        Some(Response::Chunk(word)) => Word::decode(&word)?,
                        other => return Err(DbError::new(ErrorCode::Internal, format!("shard {name:?} answered {other:?} to a read at a place in the order"))),
                    };
                    let Word::Behind(ran) = word else { return Ok((n, word)) };
                    bring_missed(&state, &database, shard, ran, prev).await?;
                }
            });
        }
        let mut words: Vec<Option<Word>> = shards.iter().map(|_| None).collect();
        let mut failed = None;
        while let Some(joined) = asked.join_next().await {
            match joined.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))? {
                Ok((n, word)) => words[n] = Some(word),
                Err(e) => failed = Some(e),
            }
        }
        let_go(state, database, position);
        if let Some(e) = failed {
            return Err(e);
        }
        let words: Vec<Word> = words.into_iter().map(|word| word.expect("every shard was asked")).collect();
        if words.contains(&Word::Passed) {
            continue;
        }
        let refusal = words.iter().filter_map(|word| match word {
            Word::No { step, error } => Some((*step, error)),
            _ => None,
        });
        if let Some((step, error)) = refusal.min_by_key(|(step, _)| *step) {
            let mut error = error.clone();
            error.message = format!("statement {} of the batch: {}", step + 1, error.message);
            return Err(error);
        }
        let entry = Entry { position, time, role: role.to_string(), settled: 0, parts: shards.iter().zip(&encoded).map(|(shard, part)| (*shard, 0, part.clone())).collect() };
        if let Some((n, affected, expected)) = sums_met(&entry, &words)? {
            return Err(DbError::new(ErrorCode::Unmet, format!("statement {} of the batch returned {affected} rows over every shard where it had to return {expected}", n + 1)));
        }
        let mut answers = Vec::with_capacity(words.len());
        for word in words {
            match word {
                Word::Yes(answer) => answers.push(answer),
                other => return Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} to a read at a place in the order"))),
            }
        }
        return Ok(Some(answers));
    }
    Ok(None)
}

/// Has every shard of `shards` read at one place in the order of
/// `database`, as `moment` does, for queries that are asked one after
/// another: each shard in a reading transaction at that place, as
/// `role`, on a connection this server keeps.
pub(crate) async fn hold_moment(state: &Arc<State>, database: &str, role: &str, shards: &[u32]) -> DbResult<Vec<(u32, database_client::Kept)>> {
    let each = |asked: Vec<BoxFuture<DbResult<(u32, database_client::Kept, Word)>>>| async move {
        let mut asking: tokio::task::JoinSet<_> = asked.into_iter().collect();
        let mut answered = Vec::new();
        while let Some(joined) = asking.join_next().await {
            answered.push(joined.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??);
        }
        answered.sort_by_key(|(shard, _, _)| *shard);
        Ok::<_, DbError>(answered)
    };
    // The connections first, so that little passes between a place and
    // the reads at it.
    let mut kept = each(
        shards
            .iter()
            .map(|shard| {
                let (state, shard, name) = (state.clone(), *shard, shard_name(database, *shard));
                Box::pin(async move { Ok((shard, state.cluster.as_ref().expect("a server in a cluster").peers.keep(&state, &name).await?, Word::Passed)) }) as BoxFuture<_>
            })
            .collect(),
    )
    .await?;
    let sorted: Vec<u32> = kept.iter().map(|(shard, _, _)| *shard).collect();
    for _ in 0..RUNS {
        let (position, time, prevs) = place(state, database, role, &sorted).await?;
        let asked = kept.into_iter().zip(prevs).map(|((shard, mut kept, before), prev)| {
            let (state, database) = (state.clone(), database.to_string());
            let read = Request::Shard(Shard::Read { position, prev, time, role: role.to_string(), part: Part::Statements(Vec::new()).encode() });
            Box::pin(async move {
                // At a place that another shard had gone past.
                if before != Word::Passed {
                    kept.ask(Request::Rollback, 1).await?;
                }
                loop {
                    let word = match kept.ask(read.clone(), 1).await?.pop() {
                        Some(Response::Chunk(word)) => Word::decode(&word)?,
                        other => return Err(DbError::new(ErrorCode::Internal, format!("shard {shard} answered {other:?} to a read at a place in the order"))),
                    };
                    match word {
                        Word::Behind(ran) => bring_missed(&state, &database, shard, ran, prev).await?,
                        Word::Yes(_) | Word::Passed => return Ok((shard, kept, word)),
                        Word::No { error, .. } => return Err(error),
                        other => return Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} to a read at a place in the order"))),
                    }
                }
            }) as BoxFuture<_>
        });
        let answered = each(asked.collect()).await;
        let_go(state, database, position);
        kept = answered?;
        if kept.iter().all(|(_, _, word)| *word != Word::Passed) {
            return Ok(kept.into_iter().map(|(shard, kept, _)| (shard, kept)).collect());
        }
    }
    Err(DbError::new(ErrorCode::Conflict, "the shards were written past every place they were to be read at: run the batch again"))
}

type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// Lets go of a place that was read at: nothing waits for it, and the
/// reader does not wait for that.
fn let_go(state: &Arc<State>, database: &str, position: u64) {
    let (gone, name) = (state.clone(), order_name(database));
    tokio::spawn(async move {
        let delete = Request::Delete(Delete::from("entries").key([position as i64]));
        let _ = gone.cluster.as_ref().expect("a server in a cluster").peers.ask(&gone, &name, &delete, 1).await;
    });
}

/// What the statements of each part of an entry that committed
/// answered, from what each shard said when it was asked to run its
/// part.
fn answered(words: Vec<Word>, parts: &[(u32, Part)]) -> DbResult<Vec<Vec<Vec<Response>>>> {
    let mut answers = Vec::new();
    for (word, (_, part)) in words.into_iter().zip(parts) {
        match (word, part.inner()) {
            (Word::Yes(answer), _) => answers.push(answer),
            // A shard that kept nothing of what the part answered with
            // the outcome (`Word::Committed`). A part whose statements
            // answer nothing but that they were done has lost nothing by
            // it: a change of tables or roles, and a transaction whose
            // client was answered each statement as it ran.
            (Word::Committed, Part::Tables { .. } | Part::Roles(_)) => answers.push(vec![vec![Response::Ok]]),
            (Word::Committed, Part::Sealed(_)) => answers.push(Vec::new()),
            // What statements answered went with the shard's vote.
            _ => return Err(DbError::new(ErrorCode::Connection, "the transaction across shards committed, but what a shard answered was lost with the server that carried it")),
        }
    }
    Ok(answers)
}

/// Finishes the entry at `position`, whose outcome somebody on `shard`
/// waits for longer than its author takes: that one died, or is slow. It
/// stays in the order, as with `bring_missed`. Whoever waits hears of the
/// outcome as of any (`Turns::told`), and has it tried again if there is
/// none: a failure here is not said.
///
/// Over connections of its own: this server's others to a shard are few,
/// and those who wait there for this very outcome may hold every one.
pub(crate) fn finish(state: &Arc<State>, shard: &str, turns: &Arc<crate::cluster::Turns>, position: u64) {
    let Some(database) = database_engine::engine::sharded_of(shard).map(str::to_string) else { return };
    let (state, turns) = (state.clone(), turns.clone());
    tokio::spawn(async move {
        let peers = Arc::new(Peers::default());
        if let Ok(Some(entry)) = read(&state, &peers, &database, position).await {
            let _ = settle(&state, &peers, &database, &entry).await;
        }
        turns.tried(position);
    });
}

/// Finishes the entries that have been in the order of `database` for
/// a while: whoever put them there died, or could not reach a shard.
async fn sweep(state: &Arc<State>, database: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    let before = database_protocol::time::now_micros() - cluster.settle_after.as_micros() as i64;
    let old = Query::table("entries").planned().filter(col("at").lt(Value::Timestamp(before))).limit(64).columns(["position"]);
    let old = match cluster.peers.ask(state, &order_name(database), &Request::Query(old), 1).await?.pop() {
        Some(Response::Rows { set, .. }) => set.rows,
        other => return Err(DbError::new(ErrorCode::Internal, format!("the order answered {other:?}"))),
    };
    for row in &old {
        if let Some(entry) = read(state, &cluster.peers, database, int(row.first())? as u64).await? {
            settle(state, &cluster.peers, database, &entry).await?;
            take_out(state, database, &entry).await?;
        }
    }
    Ok(())
}

/// For as long as the server runs: looks, every little while, at each
/// order it has, and carries on with the entries that have been in it
/// longer than `ClusterConfig::settle_after` (`sweep`).
/// An order that holds an entry is in use, and is not let go for being
/// idle.
pub(crate) fn sweeping(state: &Arc<State>) -> tokio::task::JoinHandle<()> {
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        // Whether the last look found a transaction in an order. A
        // server that starts with an order on its disk is told of it
        // (`cluster::begin`), and looks.
        let mut left = false;
        loop {
            let Some((every, told)) = state.upgrade().and_then(|state| {
                let cluster = state.cluster.as_ref()?;
                Some(((cluster.settle_after / 4).clamp(Duration::from_millis(50), Duration::from_secs(2)), cluster.orders.clone()))
            }) else {
                return;
            };
            // With nothing left in any order here, nothing wakes until
            // an order is asked something: a transaction across shards
            // begins with a request to its order.
            if !left {
                told.notified().await;
            }
            tokio::time::sleep(every).await;
            let Some(state) = state.upgrade() else { return };
            let Some(cluster) = &state.cluster else { return };
            left = false;
            for name in state.engine.names() {
                let Some(database) = database_engine::engine::sharded_of(&name).filter(|database| name == order_name(database)) else { continue };
                let Ok(order) = state.engine.database(&name) else { continue };
                // Not one that is being taken up: what it holds is not
                // the order's until the record says it is here.
                if cluster.is_arriving(&name) {
                    continue;
                }
                // Read here, not asked for: a look that finds nothing
                // is no use of the order.
                let oldest = crate::session::in_place(|| order.begin_read().query(&Query::table("entries").planned().limit(1).columns(["at"]), None));
                let Ok(Some(Value::Timestamp(at))) = oldest.map(|set| set.rows.first().and_then(|row| row.first().cloned())) else { continue };
                left = true;
                cluster.activity(&state, &name);
                if at < database_protocol::time::now_micros() - cluster.settle_after.as_micros() as i64 {
                    if let Err(e) = sweep(&state, database).await {
                        eprintln!("database: cluster: the transactions across shards left in the order of {database:?} could not be finished, and are tried again: {}", e.message);
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_protocol::query::Update;

    #[test]
    fn an_entry_another_server_finished_has_lost_only_what_its_statements_answered() {
        let statements = || Part::Statements(vec![Step { n: 0, statement: Request::Update(Update::table("t").key([1]).set("a", 1)), expect: None, summed: false, seeded: false }]);
        let tables = || Part::Tables { ddl: Ddl::DropTable { name: "t".into(), if_exists: false }, key: None, map: 8 };
        let roles = || Part::Roles(RoleChange::Drop { name: "r".into(), if_exists: true });
        let sealed = || Part::Sealed(vec![7; 16]);
        let rows = vec![vec![Response::Ok, Response::Ok]];
        // Each shard's own word, where this server heard it.
        assert_eq!(answered(vec![Word::Yes(rows.clone()), Word::Yes(Vec::new())], &[(0, statements()), (1, sealed())]).unwrap(), vec![rows.clone(), Vec::new()]);
        // A shard that says only that the entry committed there: the
        // server that has the order finished it first. A change of
        // tables or roles answers that it was made, a transaction
        // whose client has its answers answers nothing more.
        assert_eq!(answered(vec![Word::Committed, Word::Committed, Word::Committed], &[(0, tables()), (1, roles()), (2, sealed())]).unwrap(), vec![vec![vec![Response::Ok]], vec![vec![Response::Ok]], Vec::new()]);
        // What statements answered is not made up.
        assert_eq!(answered(vec![Word::Yes(rows), Word::Committed], &[(0, statements()), (1, statements())]).unwrap_err().code, ErrorCode::Connection);
        // And a shard that has let go of the entry says nothing of how
        // it ended.
        assert_eq!(answered(vec![Word::Settled], &[(0, sealed())]).unwrap_err().code, ErrorCode::Connection);
    }

    #[test]
    fn parts_and_answers_are_read_back_as_they_were_written() {
        let statements = Part::Statements(vec![
            Step { n: 0, statement: Request::Update(Update::table("t").key([1]).set("a", col("a") - 1)), expect: Some(1), summed: false, seeded: true },
            Step { n: 4, statement: Request::Prepared { id: 0, statement: Some(Arc::new(Request::Query(Query::table("t").key([database_protocol::expr::param(0)])))), params: vec![Value::Int(3)] }, expect: None, summed: true, seeded: false },
        ]);
        let tables = Part::Tables { ddl: Ddl::CreateTable { def: order_tables()[0].clone(), if_not_exists: true }, key: Some(1), map: 7 };
        let dropped = Part::Tables { ddl: Ddl::DropTable { name: "t".into(), if_exists: false }, key: None, map: 8 };
        let roles = [
            RoleChange::Create { name: "reader".into(), secret: vec![1, 2], if_not_exists: false },
            RoleChange::Drop { name: "reader".into(), if_exists: true },
            RoleChange::Secret { name: "reader".into(), secret: vec![3] },
            RoleChange::Grant { role: "reader".into(), table: Some("t".into()), rights: Rights::READ | Rights::INSERT },
            RoleChange::Revoke { role: "reader".into(), table: None, rights: Rights::ALL },
        ];
        for part in [statements, tables, dropped, Part::Sealed(vec![7; 16]), Part::Reads].into_iter().chain(roles.map(Part::Roles)) {
            assert_eq!(Part::decode(&part.encode()).unwrap(), part);
        }
        // A part for a shard of so many bits: tag 6, the bits, the part.
        let of = Part::Reads.of(&[2, 3], 1);
        assert_eq!(of.encode(), [6, 3, 1, 5]);
        assert_eq!(Part::decode(&of.encode()).unwrap(), of);
        assert!(Part::decode(&[6, 3, 4, 6, 2, 1, 5]).is_err());
        assert!(Part::decode(&[9]).is_err());
        assert!(Part::decode(&[]).is_err());
        let rows = Response::Rows { set: RowSet { columns: vec!["a".into()], rows: vec![vec![Value::Int(1)]], affected: 1, total: None }, more: false };
        for word in [Word::No { step: 2, error: DbError::new(ErrorCode::UniqueViolation, "taken").with_constraint("t", "t_a") }, Word::Yes(vec![vec![rows.clone()], vec![], vec![rows.clone(), rows]]), Word::Committed, Word::Aborted, Word::Settled, Word::Behind(41), Word::Passed] {
            assert_eq!(Word::decode(&word.encode()).unwrap(), word);
        }
        assert!(Word::decode(&[7]).is_err());
        let body = vec![(3u32, vec![1, 2]), (0, Vec::new())];
        assert_eq!(decode_body(&encode_body(&body)).unwrap(), body);
    }
}
