//! What travels between a client and the server.
//!
//! A connection carries frames: a four-byte little-endian length, then
//! that many bytes. The client's first frame is `Request::Hello`. After
//! that each request gets one response, in order, except that a dump
//! answers with `Chunk` frames until `Ok`, a large result with several
//! `Rows` frames, all but the last marked `more`, and a batch with one
//! result for each of its statements.

use std::sync::Arc;

use crate::codec::*;
use crate::error::{DbError, DbResult, ErrorCode};
use crate::query::{Delete, Insert, Query, Update};
use crate::rights::Rights;
use crate::schema::{ColumnDef, IndexDef, TableDef};
use crate::value::Value;

/// What a client says it speaks, in its `Hello`: bumped when a frame's
/// meaning changes, or when the client comes to send something an older
/// server would not know (version 3: `Prepared`, `BeginWith`, `Batch`,
/// `Expr::Param`; version 4: `Explain`; version 5: see
/// `COLUMN_FLAGS_VERSION`; version 6: the requests about roles, see
/// `ROLES_VERSION`; version 7: see `CHOSEN_WAY_VERSION`; version 8: `Admin::Base`,
/// `Admin::Archive`, `Admin::Recover`; version 9: `Admin::Hold`,
/// `Admin::Attach`, `Admin::Detach`; version 10: see `SUMMARY_VERSION`;
/// version 11: see `SHARDED_VERSION`; version 12: `Shard::BeginWith`).
pub const PROTOCOL_VERSION: u32 = 12;

/// From this version an index may be a summary index
/// (`IndexKind::Summary`, kind 2 in `codec::put_index`). A server
/// describes its tables to an older client without their summary
/// indexes, which it could not decode. Any client can read one, by
/// naming it as a query's index: that needs nothing new on the wire.
pub const SUMMARY_VERSION: u32 = 10;

/// From this version a client may ask for a sharded database
/// (`Admin::CreateSharded`) and send what one is asked (`Request::Shard`).
/// Only a build with `cluster` has either; a client of any version
/// connects to a sharded database by its name, as to any other.
pub const SHARDED_VERSION: u32 = 11;

/// From this version a client may send the requests that make, change
/// and list roles (`Admin::CreateRole` to `Admin::ListRoles`). Greeting
/// as a role needs no version: the role is named in the greeting's
/// `database`, which every version has.
pub const ROLES_VERSION: u32 = 6;

/// What stands between a database's name and a role's in a greeting's
/// `database`: `shop/reader`. No database's name can hold it.
pub const ROLE_SEPARATOR: char = '/';

/// From this version a column's last byte is a byte of flags, and a
/// column may carry `keep_start` after it (`codec::put_column`). A
/// server describes its tables to an older client with `keep_start`
/// cleared, so that each column is the bytes that client has always
/// read: the setting changes where values are stored, never what a
/// query answers.
pub const COLUMN_FLAGS_VERSION: u32 = 5;

/// From this version a query can ask for the whole table
/// (`Access::Whole`), and an `Explain`'s answer has a fifth column,
/// `EXPLAIN_WAY`. A server answers an older client's `Explain` with the
/// four columns that client has always read.
pub const CHOSEN_WAY_VERSION: u32 = 7;

/// The oldest version a server still answers. Everything a client of
/// that version sends means what it meant, so a server is upgraded
/// before its clients and serves both meanwhile. A client newer than the
/// server is refused, in the answer to its `Hello`.
pub const OLDEST_PROTOCOL_VERSION: u32 = 2;

/// The largest frame either side accepts. A row holding a text of tens
/// of megabytes must fit.
pub const MAX_FRAME: usize = 256 * 1024 * 1024;

/// A result is cut into frames of about this size.
pub const ROWS_FRAME_TARGET: usize = 4 * 1024 * 1024;

/// How a transaction stands to the database's writers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnKind {
    /// It only reads: one moment of the database, and it holds up nobody.
    Read,
    /// It is the database's one writer from `Begin` to its end: every
    /// other writer waits for it.
    Exclusive,
    /// It may write, and runs beside other writers on a copy of its own.
    /// At `Commit` the server checks that nothing it was told has been
    /// changed by a commit made meanwhile; if something has, the
    /// transaction fails with `ErrorCode::Conflict`, having changed
    /// nothing, and may be run again.
    Optimistic,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// `database` may be empty for a connection that only administers.
    /// It may name a role of the database after a `ROLE_SEPARATOR`; the
    /// password is then the role's.
    Hello { version: u32, database: String, password: String, client: String },
    Ping,
    /// Starts a transaction. An exclusive one waits for the database's
    /// write lock, for at most `lock_wait_ms`; an optimistic one waits
    /// that long at most when it commits.
    Begin { kind: TxnKind, lock_wait_ms: u64 },
    Commit,
    Rollback,
    Savepoint(String),
    RollbackTo(String),
    Release(String),
    Query(Query),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    Ddl(Ddl),
    /// Every table's definition.
    Describe,
    /// Takes a named lock for this connection, shared by nobody: waits up
    /// to `wait_ms`, answers whether it was taken.
    Lock { name: String, wait_ms: u64 },
    Unlock { name: String },
    /// The server's clock.
    Now,
    Admin(Admin),
    /// Runs a statement the connection keeps, with `params` for its
    /// `Expr::Param`s: a query, an insert, an update or a delete.
    ///
    /// A connection is sent the statement the first time it is asked for
    /// an `id`, and keeps it under that number; after that the number
    /// alone names it, and the statement is neither sent nor decoded
    /// again. A connection keeps only so many (see `KEPT_STATEMENTS`), the
    /// ones used longest ago making way: asked for a number it does not
    /// keep, it answers `ErrorCode::NotPrepared`, having run nothing, and
    /// the client sends the statement again.
    Prepared { id: u64, statement: Option<Arc<Request>>, params: Vec<Value> },
    /// `Begin`, and the transaction's first statement run in it, as one
    /// request: answered as the statement is.
    ///
    /// Whatever the answer, a transaction is open afterwards and has to
    /// be ended. If it could not begin, or the statement was refused
    /// before it began, it is one that can only be rolled back, so that
    /// nothing sent after it runs outside the transaction it was meant
    /// for. A statement that fails once the transaction has begun leaves
    /// it as a failed statement leaves any transaction: one that writes
    /// can only be rolled back, one that reads carries on.
    /// There are two exceptions, both answered before anything begins:
    /// `NotPrepared`, after which the same request is sent again with the
    /// statement; and a connection that already has a transaction open,
    /// which keeps that one.
    BeginWith { kind: TxnKind, lock_wait_ms: u64, statement: Box<Request> },
    /// Statements run one after another as one transaction, sent whole:
    /// for a transaction whose statements do not depend on each other's
    /// answers. All of them take effect or none does; nothing else is
    /// written between them; it is durable when it is answered.
    ///
    /// The answer is one result for each statement, in order, or a single
    /// error if one failed: nothing of the batch then remains.
    Batch(Vec<BatchItem>),
    /// Runs a query, as it is or prepared, and answers with what it read
    /// instead of what it found: one row of `EXPLAIN_COLUMNS`, and of
    /// `EXPLAIN_WAY` after them. How much the query's way in made the
    /// server read, and which way that was where the query named none
    /// and the server chose.
    Explain(Box<Request>),
    /// A request of a sharded database, or between the servers of a
    /// cluster that hold its shards (`docs/SCALING.md`). From version
    /// 11, and only in a build with `cluster`.
    #[cfg(feature = "cluster")]
    Shard(Shard),
}

/// How the name a server gives in its welcome ends when the database
/// greeted is a sharded one: its client then asks for its shard map
/// (`Shard::Map`) and sends each statement to its shard.
#[cfg(feature = "cluster")]
pub const SHARDED: &str = " (sharded)";

/// What a sharded database is asked beyond what any database is, and
/// what the servers that hold its shards ask one another.
#[cfg(feature = "cluster")]
#[derive(Clone, Debug, PartialEq)]
pub enum Shard {
    /// To a sharded database or one of its shards: its shard map, as
    /// text (`docs/PROTOCOL.md`, "A sharded database").
    Map,
    /// To a sharded database: makes a table whose rows are split by the
    /// first `key` columns of its primary key or, with `key` 0, a
    /// reference table, copied whole into every shard.
    CreateTable { def: TableDef, key: u32, if_not_exists: bool },
    /// To a shard, from a server of its cluster: run this part of the
    /// order's entry at `position`, at the entry's `time` and as `role`
    /// (empty: as the database's owner), and answer the shard's vote.
    /// `prev` is the position of the entry before it that touched this
    /// shard, and every entry up to `settled` has its outcome on every
    /// shard it touched.
    Run { position: u64, prev: u64, settled: u64, time: i64, role: String, part: Vec<u8> },
    /// To a shard, from a server of its cluster: the outcome of the
    /// entry at `position`, which the shard has voted on.
    Decide { position: u64, commit: bool },
    /// To a shard, from a server of its cluster: answer this statement
    /// as `role` would be answered (empty: as the database's owner).
    /// How a server that answers for the sharded database sends a
    /// shard what one of its own connections asked.
    As { role: String, request: Box<Request> },
    /// To a shard: begin an optimistic transaction that may come to
    /// span shards, and answer the time its `now()` reads. `at` is that
    /// time, where the transaction has begun on another shard already:
    /// its clock then reads the same on every shard.
    Begin { at: Option<i64> },
    /// To a shard: `Begin`, which also gives the transaction the ticket
    /// its part will be sealed under, and the transaction's first
    /// statement there, if there is one, in the same round trip.
    /// Answered with the time, the ticket, then the statement's answer;
    /// or with one error, after which the connection holds a
    /// transaction all the same, which can only be ended. Its seal can
    /// then be sent with the commit that names the ticket. From version
    /// 12.
    BeginWith { at: Option<i64>, statement: Option<Box<Request>> },
    /// To a shard, in a transaction begun by `Begin`: end it here
    /// without committing it, keeping its requests to be run again as
    /// the shard's part of a transaction across shards, and answer the
    /// ticket they are kept under.
    Seal,
    /// To a sharded database: commit the transaction whose parts the
    /// shards sealed, each under the ticket given here with its shard's
    /// number, on all of those shards or on none.
    Commit { parts: Vec<(u32, Vec<u8>)> },
    /// To a server, from a server of its cluster, about the database
    /// `name` whose log the server asked keeps a copy of: what its
    /// primary of `term` sends it, and what a server that would take
    /// the database over asks. `history` is the history whose log is
    /// meant (`docs/PROTOCOL.md`, "Copies of a log").
    Follow { name: String, term: u64, history: String, ask: Follow },
    /// To a database of a cluster that is not sharded, from a server of
    /// its cluster: makes it a sharded database of one shard where it
    /// is, under its name, each table split by the columns `tables`
    /// gives it, the first of its primary key, or a reference table
    /// where it gives none (`docs/SCALING.md`, section 7).
    Make { tables: Vec<(String, Vec<String>)> },
    /// To a shard, from a server of its cluster: split it in two where
    /// it is, `number` and `number + 2^bits`, if it holds `bits` bits
    /// still; if it holds more, it was split already, and is not split
    /// again (section 7).
    Split { number: u32, bits: u8 },
    /// To a shard, from a server of its cluster: answer the queries of
    /// this part, a batch of queries across shards, as of the place of
    /// the order's entry at `position`,
    /// with every earlier entry's outcome and no later one's, at the
    /// entry's `time` and as `role`. `prev` is the position of the last
    /// entry before it that touched this shard. Nothing is written,
    /// and the shard gives no vote. A part of no query begins a reading
    /// transaction at that place, which the connection then holds.
    Read { position: u64, prev: u64, time: i64, role: String, part: Vec<u8> },
    /// To a shard, from a server of its cluster, in a reading
    /// transaction: `As` for a query that reads, beside the shard's own
    /// tables, the ones given with it: what earlier steps of a query
    /// over every shard came to (`docs/SCALING.md`, section 6). An
    /// answer whose rows would take more than `most` bytes of memory
    /// is refused where it is made.
    With { role: String, most: u64, given: Vec<Given>, request: Box<Request> },
}

/// A table given with a query (`Shard::With`): its name, which begins
/// with a zero byte as no table's of a database does, how many of its
/// first columns are its key, and its rows, each of the key's values
/// and one value more or none.
#[cfg(feature = "cluster")]
#[derive(Clone, Debug, PartialEq)]
pub struct Given {
    pub name: String,
    pub keys: u32,
    pub rows: Vec<Vec<Value>>,
}

/// What a server that keeps a copy of a database's log is asked.
#[cfg(feature = "cluster")]
#[derive(Clone, Debug, PartialEq)]
pub enum Follow {
    /// By the primary: it is that, and nothing more.
    Lead,
    /// By the primary: these bytes of log file `generation`, at
    /// `offset`.
    Append { generation: u64, offset: u64, bytes: Vec<u8> },
    /// By a server that would be the primary in `term`: take nothing
    /// more from a primary of an earlier term.
    Promise,
    /// By the same: up to `most` bytes of log file `generation`, from
    /// `offset`.
    Fetch { generation: u64, offset: u64, most: u32 },
    /// By the primary: the log files before `generation` are needed no
    /// more.
    Forget { generation: u64 },
}

/// The columns of an `Explain`'s answer, all integers: entries read from
/// indexes, rows read from tables, rows the query returned, and the
/// microseconds it took.
pub const EXPLAIN_COLUMNS: [&str; 4] = ["index_entries", "rows_read", "rows_returned", "micros"];

/// The column of an `Explain`'s answer after `EXPLAIN_COLUMNS`, a text:
/// the way into each table the query read, and whether the query named
/// it or the server chose it. From `CHOSEN_WAY_VERSION`.
pub const EXPLAIN_WAY: &str = "way";

/// One statement of a `Request::Batch`.
#[derive(Clone, Debug, PartialEq)]
pub struct BatchItem {
    /// A query, an insert, an update or a delete, as it is or prepared.
    pub statement: Request,
    /// How many rows it must affect (a query: return) for the batch to
    /// go on. Any other number ends the batch with `ErrorCode::Unmet`,
    /// undone: the way to make a later statement depend on an earlier
    /// one, as in "debit this account if it holds enough, and only then
    /// credit that one".
    pub expect: Option<u64>,
}

/// How many prepared statements a connection keeps.
pub const KEPT_STATEMENTS: usize = 256;

/// The largest statement a connection keeps, as it is encoded. A larger
/// one is refused: it is sent as an ordinary request each time.
pub const KEPT_STATEMENT_BYTES: usize = 64 * 1024;

/// How much a connection keeps in all, as encoded: beyond this too the
/// statements used longest ago make way.
pub const KEPT_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum Ddl {
    CreateTable { def: TableDef, if_not_exists: bool },
    DropTable { name: String, if_exists: bool },
    AddColumn { table: String, column: ColumnDef, if_not_exists: bool },
    DropColumn { table: String, column: String, if_exists: bool },
    CreateIndex { table: String, index: IndexDef, if_not_exists: bool },
    DropIndex { table: String, index: String, if_exists: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Admin {
    CreateDatabase { name: String, password: String, if_not_exists: bool },
    DropDatabase { name: String, if_exists: bool },
    SetPassword { name: String, password: String },
    ListDatabases,
    /// Writes everything in memory to the data file and trims the log.
    Checkpoint,
    /// Reads every page of the connection's database and checks that the
    /// trees, the indexes and the free list agree. Answers with a report.
    Check,
    /// Counters, as text.
    Stats,
    /// Streams a dump of the named databases, or of all when none is
    /// named, as `Chunk` frames.
    Dump { databases: Vec<String> },
    /// Starts loading a dump. `Chunk` requests follow, then `RestoreEnd`.
    /// With `replace`, databases in the dump replace existing ones of the
    /// same name; without it they must not exist.
    RestoreBegin { replace: bool },
    RestoreChunk(Vec<u8>),
    RestoreEnd,
    /// Makes a role of the connection's database: a name with a password
    /// of its own, which may do nothing until it is granted rights. This
    /// and the five requests after it are for a connection that greeted
    /// with the database's own password or the administrator's, never
    /// for a role.
    CreateRole { name: String, password: String, if_not_exists: bool },
    /// Removes a role and every right it held. Its open connections are
    /// refused from their next statement on.
    DropRole { name: String, if_exists: bool },
    SetRolePassword { name: String, password: String },
    /// Gives a role rights on a table, or with no table on every table
    /// of the database, those made later included. `Rights::SCHEMA` on
    /// every table is also the right to create tables.
    Grant { role: String, table: Option<String>, rights: Rights },
    /// Takes rights from a role: on one table, or with no table on every
    /// table, whichever way they were granted. Rights held on every table
    /// cannot be taken from one table alone: that is refused, not ignored.
    Revoke { role: String, table: Option<String>, rights: Rights },
    /// The database's roles and what each may do: answered as rows of
    /// `ROLES_COLUMNS`.
    ListRoles,
    /// Writes a base of the named databases, or of all when none is
    /// named, to the server's archive of its log: the data file as of a
    /// checkpoint, from which the log after it restores any later
    /// moment. Answers with a line for each.
    Base { databases: Vec<String> },
    /// Reads the archive and reports what it holds of the histories
    /// `history` names: a database's name, the name of one history, or
    /// nothing for all. An error if one of them is not whole. With
    /// `commits`, the report lists every commit: where its record ends
    /// in the log, and when it was made.
    Archive { history: String, commits: bool },
    /// Makes the database `target` what the history `from` held at the
    /// moment `to`, from the archive. `target` must not exist unless
    /// `replace` is given. `password` is the database's if it has none
    /// yet; a database that is replaced keeps its own.
    Recover { from: String, to: Moment, target: String, replace: bool, password: String },
    /// Holds the named database for a move to another server: once this
    /// is answered the database takes no write, and every commit it
    /// ever acknowledged is on disk and in any dump taken from then on.
    /// The hold is this connection's: it ends when the connection
    /// closes, and the database then takes writes again, unless the
    /// connection dropped it meanwhile.
    Hold { name: String },
    /// To a server that is one of a cluster: have the named database
    /// here, restored from the archive the cluster shares if it is not.
    /// With `force`, also when the cluster's record says another server
    /// has it: for a server that is gone for good, at the price of the
    /// commits its archive was not yet handed.
    Attach { name: String, force: bool },
    /// To a server that is one of a cluster: let the named database go
    /// from here, with all of it in the archive, for whichever server
    /// is next asked for it.
    Detach { name: String },
    /// To a server that is one of a cluster: makes a database split into
    /// `shards` shards, a power of two, each a database of its own with
    /// the database's password, and the order its transactions across
    /// shards go through (`docs/SCALING.md`). From version 11, and only
    /// in a build with `cluster`.
    #[cfg(feature = "cluster")]
    CreateSharded { name: String, password: String, shards: u32, if_not_exists: bool },
    /// To a server that is one of a cluster: makes database `name` a
    /// sharded database of at least `shards` shards where it is. One that
    /// is not sharded is first made one of one shard, each of its tables
    /// split by the columns `tables` gives it, the first of its primary
    /// key, or a reference table where it gives none; every table is
    /// named. A shard is then split until there are `shards`, one at a
    /// time, the one of fewest bits first. Of a sharded database, only
    /// that: `tables` is then empty. From version 11, and only in a build
    /// with `cluster`.
    #[cfg(feature = "cluster")]
    Shard { name: String, shards: u32, tables: Vec<(String, Vec<String>)> },
}

/// A moment of a database's history: what `Admin::Recover` restores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moment {
    /// Every commit the archive holds.
    End,
    /// Every commit made at or before this time, in microseconds since
    /// the epoch.
    Time(i64),
    /// Every commit up to the one whose record ends here: byte `offset`
    /// of log file `generation`. `Admin::Archive` lists these.
    Position { generation: u64, offset: u64 },
}

/// The columns of a `ListRoles` answer: a role's name; a table's name, or
/// NULL for what the role holds on every table; and the rights it holds
/// there, as a list of their names. A role is listed once with a NULL
/// table, whatever it holds on every table, so that a role with nothing
/// is listed too, and once for each table it has rights on.
pub const ROLES_COLUMNS: [&str; 3] = ["role", "table", "rights"];

#[derive(Clone, Debug, PartialEq, Default)]
pub struct RowSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    /// Rows inserted, updated or deleted by a write; rows returned by a
    /// read.
    pub affected: u64,
    /// For a query `with_total`: rows before offset and limit.
    pub total: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Response {
    Ok,
    Hello { version: u32, server: String },
    Rows { set: RowSet, more: bool },
    Tables(Vec<TableDef>),
    Flag(bool),
    Time(i64),
    Names(Vec<String>),
    Text(String),
    Chunk(Vec<u8>),
    Error(DbError),
}

// ---------------------------------------------------------------- encoding

/// A request and how long the server may spend on it, in milliseconds
/// (0 for no limit beyond the server's own).
pub fn encode_request(request: &Request, timeout_ms: u64) -> Vec<u8> {
    encode_request_onto(Vec::new(), request, timeout_ms)
}

/// Encodes a request after whatever `buf` already holds, so that a
/// connection can keep one buffer for all it sends.
pub fn encode_request_onto(buf: Vec<u8>, request: &Request, timeout_ms: u64) -> Vec<u8> {
    let mut w = Writer { buf };
    w.varint(timeout_ms);
    put_request(&mut w, request);
    w.buf
}

fn put_kind(w: &mut Writer, kind: TxnKind) {
    w.u8(match kind {
        TxnKind::Read => 0,
        TxnKind::Exclusive => 1,
        TxnKind::Optimistic => 2,
    });
}

fn get_kind(r: &mut Reader) -> DbResult<TxnKind> {
    Ok(match r.u8()? {
        0 => TxnKind::Read,
        1 => TxnKind::Exclusive,
        2 => TxnKind::Optimistic,
        other => return Err(DbError::invalid(format!("no kind of transaction is numbered {other}"))),
    })
}

fn put_request(w: &mut Writer, request: &Request) {
    match request {
        Request::Hello { version, database, password, client } => {
            w.u8(1);
            w.u32(*version);
            w.str(database);
            w.str(password);
            w.str(client);
        }
        Request::Ping => w.u8(2),
        Request::Begin { kind, lock_wait_ms } => {
            w.u8(3);
            put_kind(w, *kind);
            w.varint(*lock_wait_ms);
        }
        Request::Commit => w.u8(4),
        Request::Rollback => w.u8(5),
        Request::Savepoint(name) => {
            w.u8(6);
            w.str(name);
        }
        Request::RollbackTo(name) => {
            w.u8(7);
            w.str(name);
        }
        Request::Release(name) => {
            w.u8(8);
            w.str(name);
        }
        Request::Query(q) => {
            w.u8(9);
            put_query(w, q);
        }
        Request::Insert(i) => {
            w.u8(10);
            put_insert(w, i);
        }
        Request::Update(u) => {
            w.u8(11);
            put_update(w, u);
        }
        Request::Delete(d) => {
            w.u8(12);
            put_delete(w, d);
        }
        Request::Ddl(ddl) => {
            w.u8(13);
            put_ddl(w, ddl);
        }
        Request::Describe => w.u8(14),
        Request::Lock { name, wait_ms } => {
            w.u8(15);
            w.str(name);
            w.varint(*wait_ms);
        }
        Request::Unlock { name } => {
            w.u8(16);
            w.str(name);
        }
        Request::Now => w.u8(17),
        Request::Admin(admin) => {
            w.u8(18);
            put_admin(w, admin);
        }
        Request::Prepared { id, statement, params } => {
            w.u8(19);
            w.varint(*id);
            match statement {
                Some(statement) => {
                    w.u8(1);
                    put_request(w, statement);
                }
                None => w.u8(0),
            }
            w.varint(params.len() as u64);
            for value in params {
                put_value(w, value);
            }
        }
        Request::BeginWith { kind, lock_wait_ms, statement } => {
            w.u8(20);
            put_kind(w, *kind);
            w.varint(*lock_wait_ms);
            put_request(w, statement);
        }
        Request::Batch(items) => {
            w.u8(21);
            w.varint(items.len() as u64);
            for item in items {
                put_request(w, &item.statement);
                match item.expect {
                    Some(rows) => {
                        w.u8(1);
                        w.varint(rows);
                    }
                    None => w.u8(0),
                }
            }
        }
        Request::Explain(statement) => {
            w.u8(22);
            put_request(w, statement);
        }
        #[cfg(feature = "cluster")]
        Request::Shard(shard) => {
            w.u8(23);
            match shard {
                Shard::Map => w.u8(1),
                Shard::CreateTable { def, key, if_not_exists } => {
                    w.u8(2);
                    put_table(w, def);
                    w.varint(u64::from(*key));
                    w.bool(*if_not_exists);
                }
                Shard::Run { position, prev, settled, time, role, part } => {
                    w.u8(3);
                    w.varint(*position);
                    w.varint(*prev);
                    w.varint(*settled);
                    w.zigzag(*time);
                    w.str(role);
                    w.bytes(part);
                }
                Shard::Decide { position, commit } => {
                    w.u8(4);
                    w.varint(*position);
                    w.bool(*commit);
                }
                Shard::As { role, request } => {
                    w.u8(5);
                    w.str(role);
                    put_request(w, request);
                }
                Shard::Begin { at } => {
                    w.u8(6);
                    match at {
                        Some(at) => {
                            w.u8(1);
                            w.zigzag(*at);
                        }
                        None => w.u8(0),
                    }
                }
                Shard::Seal => w.u8(7),
                Shard::Commit { parts } => {
                    w.u8(8);
                    w.varint(parts.len() as u64);
                    for (shard, ticket) in parts {
                        w.varint(u64::from(*shard));
                        w.bytes(ticket);
                    }
                }
                Shard::Follow { name, term, history, ask } => {
                    w.u8(9);
                    w.str(name);
                    w.varint(*term);
                    w.str(history);
                    match ask {
                        Follow::Lead => w.u8(1),
                        Follow::Append { generation, offset, bytes } => {
                            w.u8(2);
                            w.varint(*generation);
                            w.varint(*offset);
                            w.bytes(bytes);
                        }
                        Follow::Promise => w.u8(3),
                        Follow::Fetch { generation, offset, most } => {
                            w.u8(4);
                            w.varint(*generation);
                            w.varint(*offset);
                            w.varint(u64::from(*most));
                        }
                        Follow::Forget { generation } => {
                            w.u8(5);
                            w.varint(*generation);
                        }
                    }
                }
                Shard::Make { tables } => {
                    w.u8(10);
                    put_keys(w, tables);
                }
                Shard::Split { number, bits } => {
                    w.u8(11);
                    w.varint(u64::from(*number));
                    w.u8(*bits);
                }
                Shard::Read { position, prev, time, role, part } => {
                    w.u8(12);
                    w.varint(*position);
                    w.varint(*prev);
                    w.zigzag(*time);
                    w.str(role);
                    w.bytes(part);
                }
                Shard::With { role, most, given, request } => {
                    w.u8(14);
                    w.str(role);
                    w.varint(*most);
                    w.varint(given.len() as u64);
                    for given in given {
                        w.str(&given.name);
                        w.varint(u64::from(given.keys));
                        w.varint(given.rows.first().map_or(0, Vec::len) as u64);
                        w.varint(given.rows.len() as u64);
                        given.rows.iter().flatten().for_each(|value| put_value(w, value));
                    }
                    put_request(w, request);
                }
                Shard::BeginWith { at, statement } => {
                    w.u8(13);
                    match at {
                        Some(at) => {
                            w.u8(1);
                            w.zigzag(*at);
                        }
                        None => w.u8(0),
                    }
                    match statement {
                        Some(statement) => {
                            w.u8(1);
                            put_request(w, statement);
                        }
                        None => w.u8(0),
                    }
                }
            }
        }
    }
}

pub fn decode_request(frame: &[u8]) -> DbResult<(Request, u64)> {
    let mut r = Reader::new(frame);
    let timeout_ms = r.varint()?;
    let request = get_request(&mut r, 0)?;
    r.finish()?;
    Ok((request, timeout_ms))
}

/// How deep requests may hold requests: a batch or a `BeginWith` holds
/// statements, one of which may be an `Explain` of a prepared statement,
/// which holds the statement itself.
const MAX_REQUEST_DEPTH: u32 = 3;

/// Reads one request, `depth` requests inside the frame's own. What may
/// hold what, beyond how deep, is the server's to say.
fn get_request(r: &mut Reader, depth: u32) -> DbResult<Request> {
    if depth > MAX_REQUEST_DEPTH {
        return Err(DbError::invalid("malformed message: requests nested too deeply"));
    }
    let request = match r.u8()? {
        1 => Request::Hello { version: r.u32()?, database: r.str()?, password: r.str()?, client: r.str()? },
        2 => Request::Ping,
        3 => Request::Begin { kind: get_kind(r)?, lock_wait_ms: r.varint()? },
        4 => Request::Commit,
        5 => Request::Rollback,
        6 => Request::Savepoint(r.str()?),
        7 => Request::RollbackTo(r.str()?),
        8 => Request::Release(r.str()?),
        9 => Request::Query(get_query(r)?),
        10 => Request::Insert(get_insert(r)?),
        11 => Request::Update(get_update(r)?),
        12 => Request::Delete(get_delete(r)?),
        13 => Request::Ddl(get_ddl(r)?),
        14 => Request::Describe,
        15 => Request::Lock { name: r.str()?, wait_ms: r.varint()? },
        16 => Request::Unlock { name: r.str()? },
        17 => Request::Now,
        18 => Request::Admin(get_admin(r)?),
        19 => {
            let id = r.varint()?;
            let statement = if r.bool()? { Some(Arc::new(get_request(r, depth + 1)?)) } else { None };
            let n = r.count()?;
            let params = (0..n).map(|_| get_value(r)).collect::<DbResult<_>>()?;
            Request::Prepared { id, statement, params }
        }
        20 => Request::BeginWith { kind: get_kind(r)?, lock_wait_ms: r.varint()?, statement: Box::new(get_request(r, depth + 1)?) },
        21 => {
            let n = r.count()?;
            let mut items = Vec::with_capacity(n.min(RESERVE));
            for _ in 0..n {
                let statement = get_request(r, depth + 1)?;
                let expect = if r.bool()? { Some(r.varint()?) } else { None };
                items.push(BatchItem { statement, expect });
            }
            Request::Batch(items)
        }
        22 => Request::Explain(Box::new(get_request(r, depth + 1)?)),
        #[cfg(feature = "cluster")]
        23 => Request::Shard(match r.u8()? {
            1 => Shard::Map,
            2 => Shard::CreateTable {
                def: get_table(r)?,
                key: u32::try_from(r.varint()?).map_err(|_| DbError::invalid("a shard key of more columns than a u32 counts"))?,
                if_not_exists: r.bool()?,
            },
            3 => Shard::Run { position: r.varint()?, prev: r.varint()?, settled: r.varint()?, time: r.zigzag()?, role: r.str()?, part: r.bytes()?.to_vec() },
            4 => Shard::Decide { position: r.varint()?, commit: r.bool()? },
            5 => Shard::As { role: r.str()?, request: Box::new(get_request(r, depth + 1)?) },
            6 => Shard::Begin { at: if r.bool()? { Some(r.zigzag()?) } else { None } },
            7 => Shard::Seal,
            8 => {
                let n = r.count()?;
                let mut parts = Vec::with_capacity(n.min(RESERVE));
                for _ in 0..n {
                    let shard = u32::try_from(r.varint()?).map_err(|_| DbError::invalid("a shard's number past what a u32 counts"))?;
                    parts.push((shard, r.bytes()?.to_vec()));
                }
                Shard::Commit { parts }
            }
            9 => Shard::Follow {
                name: r.str()?,
                term: r.varint()?,
                history: r.str()?,
                ask: match r.u8()? {
                    1 => Follow::Lead,
                    2 => Follow::Append { generation: r.varint()?, offset: r.varint()?, bytes: r.bytes()?.to_vec() },
                    3 => Follow::Promise,
                    4 => Follow::Fetch { generation: r.varint()?, offset: r.varint()?, most: u32::try_from(r.varint()?).map_err(|_| DbError::invalid("more bytes than a u32 counts"))? },
                    5 => Follow::Forget { generation: r.varint()? },
                    other => return Err(DbError::invalid(format!("no request to a copy of a log is numbered {other}"))),
                },
            },
            10 => Shard::Make { tables: get_keys(r)? },
            11 => Shard::Split { number: u32::try_from(r.varint()?).map_err(|_| DbError::invalid("a shard numbered past what a u32 counts"))?, bits: r.u8()? },
            12 => Shard::Read { position: r.varint()?, prev: r.varint()?, time: r.zigzag()?, role: r.str()?, part: r.bytes()?.to_vec() },
            13 => Shard::BeginWith {
                at: if r.bool()? { Some(r.zigzag()?) } else { None },
                statement: if r.bool()? { Some(Box::new(get_request(r, depth + 1)?)) } else { None },
            },
            14 => Shard::With {
                role: r.str()?,
                most: r.varint()?,
                given: {
                    let n = r.count()?;
                    let mut given = Vec::with_capacity(n.min(RESERVE));
                    for _ in 0..n {
                        let name = r.str()?;
                        let keys = u32::try_from(r.varint()?).map_err(|_| DbError::invalid("a key of more columns than a u32 counts"))?;
                        let (width, count) = (r.count()?, r.count()?);
                        // A row takes a byte at least, as `count` has it.
                        if width == 0 && count > 0 {
                            return Err(DbError::invalid("malformed message: rows of no columns"));
                        }
                        let mut rows = Vec::with_capacity(count.min(RESERVE));
                        for _ in 0..count {
                            rows.push((0..width).map(|_| get_value(r)).collect::<DbResult<Vec<Value>>>()?);
                        }
                        given.push(Given { name, keys, rows });
                    }
                    given
                },
                request: Box::new(get_request(r, depth + 1)?),
            },
            other => return Err(DbError::invalid(format!("no request of a sharded database is numbered {other}"))),
        }),
        _ => return Err(DbError::new(ErrorCode::InvalidRequest, "unknown request")),
    };
    Ok(request)
}

fn put_ddl(w: &mut Writer, ddl: &Ddl) {
    match ddl {
        Ddl::CreateTable { def, if_not_exists } => {
            w.u8(1);
            put_table(w, def);
            w.bool(*if_not_exists);
        }
        Ddl::DropTable { name, if_exists } => {
            w.u8(2);
            w.str(name);
            w.bool(*if_exists);
        }
        Ddl::AddColumn { table, column, if_not_exists } => {
            w.u8(3);
            w.str(table);
            put_column(w, column);
            w.bool(*if_not_exists);
        }
        Ddl::DropColumn { table, column, if_exists } => {
            w.u8(4);
            w.str(table);
            w.str(column);
            w.bool(*if_exists);
        }
        Ddl::CreateIndex { table, index, if_not_exists } => {
            w.u8(5);
            w.str(table);
            put_index(w, index);
            w.bool(*if_not_exists);
        }
        Ddl::DropIndex { table, index, if_exists } => {
            w.u8(6);
            w.str(table);
            w.str(index);
            w.bool(*if_exists);
        }
    }
}

fn get_ddl(r: &mut Reader) -> DbResult<Ddl> {
    Ok(match r.u8()? {
        1 => Ddl::CreateTable { def: get_table(r)?, if_not_exists: r.bool()? },
        2 => Ddl::DropTable { name: r.str()?, if_exists: r.bool()? },
        3 => Ddl::AddColumn { table: r.str()?, column: get_column(r)?, if_not_exists: r.bool()? },
        4 => Ddl::DropColumn { table: r.str()?, column: r.str()?, if_exists: r.bool()? },
        5 => Ddl::CreateIndex { table: r.str()?, index: get_index(r)?, if_not_exists: r.bool()? },
        6 => Ddl::DropIndex { table: r.str()?, index: r.str()?, if_exists: r.bool()? },
        _ => return Err(DbError::new(ErrorCode::InvalidRequest, "unknown schema change")),
    })
}

fn put_admin(w: &mut Writer, admin: &Admin) {
    match admin {
        Admin::CreateDatabase { name, password, if_not_exists } => {
            w.u8(1);
            w.str(name);
            w.str(password);
            w.bool(*if_not_exists);
        }
        Admin::DropDatabase { name, if_exists } => {
            w.u8(2);
            w.str(name);
            w.bool(*if_exists);
        }
        Admin::SetPassword { name, password } => {
            w.u8(3);
            w.str(name);
            w.str(password);
        }
        Admin::ListDatabases => w.u8(4),
        Admin::Checkpoint => w.u8(5),
        Admin::Check => w.u8(6),
        Admin::Stats => w.u8(7),
        Admin::Dump { databases } => {
            w.u8(8);
            w.strs(databases);
        }
        Admin::RestoreBegin { replace } => {
            w.u8(9);
            w.bool(*replace);
        }
        Admin::RestoreChunk(bytes) => {
            w.u8(10);
            w.bytes(bytes);
        }
        Admin::RestoreEnd => w.u8(11),
        Admin::CreateRole { name, password, if_not_exists } => {
            w.u8(12);
            w.str(name);
            w.str(password);
            w.bool(*if_not_exists);
        }
        Admin::DropRole { name, if_exists } => {
            w.u8(13);
            w.str(name);
            w.bool(*if_exists);
        }
        Admin::SetRolePassword { name, password } => {
            w.u8(14);
            w.str(name);
            w.str(password);
        }
        Admin::Grant { role, table, rights } | Admin::Revoke { role, table, rights } => {
            w.u8(if matches!(admin, Admin::Grant { .. }) { 15 } else { 16 });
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
        Admin::ListRoles => w.u8(17),
        Admin::Base { databases } => {
            w.u8(18);
            w.strs(databases);
        }
        Admin::Archive { history, commits } => {
            w.u8(19);
            w.str(history);
            w.bool(*commits);
        }
        Admin::Recover { from, to, target, replace, password } => {
            w.u8(20);
            w.str(from);
            match to {
                Moment::End => w.u8(0),
                Moment::Time(micros) => {
                    w.u8(1);
                    w.zigzag(*micros);
                }
                Moment::Position { generation, offset } => {
                    w.u8(2);
                    w.varint(*generation);
                    w.varint(*offset);
                }
            }
            w.str(target);
            w.bool(*replace);
            w.str(password);
        }
        Admin::Hold { name } => {
            w.u8(21);
            w.str(name);
        }
        Admin::Attach { name, force } => {
            w.u8(22);
            w.str(name);
            w.bool(*force);
        }
        Admin::Detach { name } => {
            w.u8(23);
            w.str(name);
        }
        #[cfg(feature = "cluster")]
        Admin::CreateSharded { name, password, shards, if_not_exists } => {
            w.u8(24);
            w.str(name);
            w.str(password);
            w.varint(u64::from(*shards));
            w.bool(*if_not_exists);
        }
        #[cfg(feature = "cluster")]
        Admin::Shard { name, shards, tables } => {
            w.u8(25);
            w.str(name);
            w.varint(u64::from(*shards));
            put_keys(w, tables);
        }
    }
}

/// Tables and the columns each is split by: a count, then for each its
/// name and a count of column names, then those.
#[cfg(feature = "cluster")]
fn put_keys(w: &mut Writer, tables: &[(String, Vec<String>)]) {
    w.varint(tables.len() as u64);
    for (table, columns) in tables {
        w.str(table);
        w.varint(columns.len() as u64);
        for column in columns {
            w.str(column);
        }
    }
}

#[cfg(feature = "cluster")]
fn get_keys(r: &mut Reader) -> DbResult<Vec<(String, Vec<String>)>> {
    let n = r.count()?;
    let mut tables = Vec::with_capacity(n.min(1024));
    for _ in 0..n {
        let table = r.str()?;
        let m = r.count()?;
        let mut columns = Vec::with_capacity(m.min(64));
        for _ in 0..m {
            columns.push(r.str()?);
        }
        tables.push((table, columns));
    }
    Ok(tables)
}

fn get_admin(r: &mut Reader) -> DbResult<Admin> {
    Ok(match r.u8()? {
        1 => Admin::CreateDatabase { name: r.str()?, password: r.str()?, if_not_exists: r.bool()? },
        2 => Admin::DropDatabase { name: r.str()?, if_exists: r.bool()? },
        3 => Admin::SetPassword { name: r.str()?, password: r.str()? },
        4 => Admin::ListDatabases,
        5 => Admin::Checkpoint,
        6 => Admin::Check,
        7 => Admin::Stats,
        8 => Admin::Dump { databases: r.strs()? },
        9 => Admin::RestoreBegin { replace: r.bool()? },
        10 => Admin::RestoreChunk(r.bytes()?.to_vec()),
        11 => Admin::RestoreEnd,
        12 => Admin::CreateRole { name: r.str()?, password: r.str()?, if_not_exists: r.bool()? },
        13 => Admin::DropRole { name: r.str()?, if_exists: r.bool()? },
        14 => Admin::SetRolePassword { name: r.str()?, password: r.str()? },
        tag @ (15 | 16) => {
            let role = r.str()?;
            let table = if r.bool()? { Some(r.str()?) } else { None };
            let rights = Rights::from_bits(r.u8()?)?;
            if tag == 15 {
                Admin::Grant { role, table, rights }
            } else {
                Admin::Revoke { role, table, rights }
            }
        }
        17 => Admin::ListRoles,
        18 => Admin::Base { databases: r.strs()? },
        19 => Admin::Archive { history: r.str()?, commits: r.bool()? },
        20 => {
            let from = r.str()?;
            let to = match r.u8()? {
                0 => Moment::End,
                1 => Moment::Time(r.zigzag()?),
                2 => Moment::Position { generation: r.varint()?, offset: r.varint()? },
                _ => return Err(DbError::new(ErrorCode::InvalidRequest, "unknown moment")),
            };
            Admin::Recover { from, to, target: r.str()?, replace: r.bool()?, password: r.str()? }
        }
        21 => Admin::Hold { name: r.str()? },
        22 => Admin::Attach { name: r.str()?, force: r.bool()? },
        23 => Admin::Detach { name: r.str()? },
        #[cfg(feature = "cluster")]
        24 => Admin::CreateSharded {
            name: r.str()?,
            password: r.str()?,
            shards: u32::try_from(r.varint()?).map_err(|_| DbError::invalid("a sharded database of more shards than a u32 counts"))?,
            if_not_exists: r.bool()?,
        },
        #[cfg(feature = "cluster")]
        25 => Admin::Shard {
            name: r.str()?,
            shards: u32::try_from(r.varint()?).map_err(|_| DbError::invalid("a sharded database of more shards than a u32 counts"))?,
            tables: get_keys(r)?,
        },
        _ => return Err(DbError::new(ErrorCode::InvalidRequest, "unknown admin request")),
    })
}

pub fn encode_response(response: &Response) -> Vec<u8> {
    encode_response_onto(Vec::new(), response)
}

/// Encodes a response after whatever `buf` already holds, so that a
/// connection can keep one buffer for all it sends.
pub fn encode_response_onto(buf: Vec<u8>, response: &Response) -> Vec<u8> {
    let mut w = Writer { buf };
    match response {
        Response::Ok => w.u8(1),
        Response::Hello { version, server } => {
            w.u8(2);
            w.u32(*version);
            w.str(server);
        }
        Response::Rows { set, more } => {
            w.u8(3);
            w.bool(*more);
            w.strs(&set.columns);
            w.varint(set.affected);
            match set.total {
                Some(n) => {
                    w.u8(1);
                    w.varint(n);
                }
                None => w.u8(0),
            }
            w.varint(set.rows.len() as u64);
            for row in &set.rows {
                for value in row {
                    put_value(&mut w, value);
                }
            }
        }
        Response::Tables(tables) => {
            w.u8(4);
            w.varint(tables.len() as u64);
            for t in tables {
                put_table(&mut w, t);
            }
        }
        Response::Flag(b) => {
            w.u8(5);
            w.bool(*b);
        }
        Response::Time(t) => {
            w.u8(6);
            w.zigzag(*t);
        }
        Response::Names(names) => {
            w.u8(7);
            w.strs(names);
        }
        Response::Text(text) => {
            w.u8(8);
            w.str(text);
        }
        Response::Chunk(bytes) => {
            w.u8(9);
            w.bytes(bytes);
        }
        Response::Error(e) => {
            w.u8(10);
            put_error(&mut w, e);
        }
    }
    w.buf
}

pub fn decode_response(frame: &[u8]) -> DbResult<Response> {
    let mut r = Reader::new(frame);
    let response = match r.u8()? {
        1 => Response::Ok,
        2 => Response::Hello { version: r.u32()?, server: r.str()? },
        3 => {
            let more = r.bool()?;
            let columns = r.strs()?;
            let affected = r.varint()?;
            let total = if r.bool()? { Some(r.varint()?) } else { None };
            let n = r.varint()? as usize;
            // A row of no columns takes no bytes, so the count cannot be
            // checked against the frame; cap what is reserved up front.
            let mut rows = Vec::with_capacity(n.min(crate::codec::RESERVE));
            for _ in 0..n {
                let mut row = Vec::with_capacity(columns.len());
                for _ in 0..columns.len() {
                    row.push(get_value(&mut r)?);
                }
                rows.push(row);
                if columns.is_empty() && rows.len() > 1_000_000 {
                    return Err(DbError::new(ErrorCode::InvalidRequest, "too many empty rows"));
                }
            }
            Response::Rows { set: RowSet { columns, rows, affected, total }, more }
        }
        4 => {
            let n = r.count()?;
            Response::Tables((0..n).map(|_| get_table(&mut r)).collect::<DbResult<_>>()?)
        }
        5 => Response::Flag(r.bool()?),
        6 => Response::Time(r.zigzag()?),
        7 => Response::Names(r.strs()?),
        8 => Response::Text(r.str()?),
        9 => Response::Chunk(r.bytes()?.to_vec()),
        10 => Response::Error(get_error(&mut r)?),
        _ => return Err(DbError::new(ErrorCode::Connection, "unknown response")),
    };
    r.finish()?;
    Ok(response)
}

/// Cuts a result into responses of about `ROWS_FRAME_TARGET` bytes.
pub fn rows_responses(set: RowSet) -> Vec<Response> {
    // A result smaller than one response, which most are, is sent as it
    // is, without moving its rows.
    let mut size = 0usize;
    if set.rows.iter().all(|row| {
        size += row.iter().map(approx_size).sum::<usize>();
        size < ROWS_FRAME_TARGET
    }) {
        return vec![Response::Rows { set, more: false }];
    }
    let RowSet { columns, rows, affected, total } = set;
    let mut out = Vec::new();
    let mut batch = Vec::new();
    let mut size = 0usize;
    for row in rows {
        size += row.iter().map(approx_size).sum::<usize>();
        batch.push(row);
        if size >= ROWS_FRAME_TARGET {
            let set = RowSet { columns: columns.clone(), rows: std::mem::take(&mut batch), affected, total };
            out.push(Response::Rows { set, more: true });
            size = 0;
        }
    }
    out.push(Response::Rows { set: RowSet { columns, rows: batch, affected, total }, more: false });
    out
}

fn approx_size(v: &Value) -> usize {
    match v {
        Value::Text(s) => s.len() + 4,
        Value::Bytes(b) => b.len() + 4,
        Value::Json(j) => match j {
            crate::value::Json::String(s) => s.len() + 4,
            crate::value::Json::Array(a) => 16 * a.len() + 16,
            crate::value::Json::Object(o) => 32 * o.len() + 16,
            _ => 9,
        },
        Value::List(items) => items.iter().map(approx_size).sum::<usize>() + 4,
        _ => 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::*;
    use crate::query::*;
    use crate::schema::*;
    use crate::value::Type;
    use crate::json;

    fn sample_values() -> Vec<Value> {
        vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Int(0),
            Value::Int(-1),
            Value::Int(i64::MAX),
            Value::Int(i64::MIN),
            Value::Float(-0.5),
            Value::Float(f64::INFINITY),
            Value::Decimal("-12345.67".parse().unwrap()),
            Value::Text("héllo".into()),
            Value::Text(String::new()),
            Value::Bytes(vec![0, 255, 7]),
            Value::Uuid([9; 16]),
            Value::Timestamp(-5),
            Value::Date(20_000),
            Value::Json(json!({"a": [1, 2.5, null, {"b": "c"}]})),
            Value::List(vec![Value::Int(1), Value::Null, Value::List(vec![Value::Text("x".into())])]),
        ]
    }

    fn sample_query() -> Query {
        Query::table("mails")
            .alias("m")
            .index("mails_user_date", KeyRange::within([val(Value::Uuid([1; 16]))], Bound::Unbounded, Bound::excluded([val(5)])))
            .reverse()
            .join(Query::table("map").alias("x").key([col("m.user_id"), val("INBOX"), col("m.mail_id")]))
            .left_join(Query::table("users").alias("u").key([col("m.user_id")]).limit(1))
            .each("address", col("to").json_pluck("address"))
            .filter(col("expunged").eq(false).and(col("subject").ilike("%hi%")).and(col("cc").is_null().not()))
            .filter(any([col("a").in_list(vec![1i64, 2]), exists(Query::table("t").key([col("m.id")]))]))
            .group_by([col("user_id")])
            .having(count().gt(1))
            .order_by(col("date").desc().nulls_last())
            .order_by(max(col("date")).filter(col("read").eq(false)))
            .offset(3)
            .limit(10)
            .select("n", count().distinct())
            .select("score", when(col("x").gt(1), col("x") * 2 + 1, null()).cast(Type::Float))
            .select("j", col("doc").json_text([val("a"), val(0)]))
            .select("s", scalar(Query::table("t").planned().select("m", max(col("v")))))
            .distinct()
            .with_total()
    }

    #[test]
    fn requests_round_trip() {
        let table = TableDef::new("users")
            .column(ColumnDef::new("id", Type::Uuid).default_random_uuid())
            .column(ColumnDef::new("email", Type::Text).nullable())
            .column(ColumnDef::new("n", Type::Int).auto_increment())
            .column(ColumnDef::new("amount", Type::decimal(15, 2)).default(0))
            .column(ColumnDef::new("tags", Type::list(Type::Text)).default(Vec::<String>::new()))
            .column(ColumnDef::new("at", Type::Timestamp).default_now())
            .column(ColumnDef::new("about", Type::Text).nullable().keep_start(256))
            .primary_key(["id"])
            .unique("users_n", ["n"])
            .index(IndexDef::new("users_email").on_expr(col("email").lower()).unique().filter(col("email").is_not_null()))
            .index(IndexDef::new("users_tags").on(["id"]).on_each(col("tags")).on_desc("at"))
            .index(IndexDef::new("users_text").on(["id"]).full_text(TextConfig::English, [(col("email"), 1.0)]))
            .foreign_key(["id"], "accounts", OnDelete::Cascade)
            .check("positive", col("n").ge(0))
            .volatile();
        let requests = vec![
            Request::Hello { version: PROTOCOL_VERSION, database: "shop".into(), password: "pw".into(), client: "test".into() },
            Request::Ping,
            Request::Begin { kind: TxnKind::Exclusive, lock_wait_ms: 30_000 },
            Request::Begin { kind: TxnKind::Optimistic, lock_wait_ms: 0 },
            Request::Begin { kind: TxnKind::Read, lock_wait_ms: 0 },
            Request::Commit,
            Request::Rollback,
            Request::Savepoint("a".into()),
            Request::RollbackTo("a".into()),
            Request::Release("a".into()),
            Request::Query(sample_query()),
            Request::Query(Query::table("pages").descendants([[val(1)]], "parent_id", "pages_parent").prune(col("deleted_at").is_null()).stop_at(col("id").eq(9)).max_depth(5).select("d", Expr::Depth)),
            Request::Query(Query::table("mails").search("mails_search", [val(1)], "hello world").match_prefix().order_by(Expr::Rank.desc())),
            Request::Insert(
                Insert::into("t")
                    .columns(["a", "b"])
                    .values([val(1), now() + seconds(5)])
                    .values([val(2), null()])
                    .on_conflict_update(PRIMARY)
                    .update("b", excluded("b"))
                    .update_excluded(["a"])
                    .update_where(col("b").lt(excluded("b")))
                    .returning(["a"])
                    .returning_expr("old_b", old("b")),
            ),
            Request::Insert(Insert::into("t").columns(["a"]).from_query(Query::table("s").planned().columns(["a"])).on_conflict_do_nothing()),
            Request::Insert(Insert::into("t").set("a", 1).on_conflict_do_nothing_on("t_a")),
            Request::Update(Update::rows(sample_query()).set("hits", col("hits") + 1).returning(["hits"]).returning_expr("was", old("hits"))),
            Request::Delete(Delete::from("t").index("t_a", KeyRange::eq([1])).filter(col("b").lt(now())).returning(["a"])),
            Request::Ddl(Ddl::CreateTable { def: table.clone(), if_not_exists: true }),
            Request::Ddl(Ddl::DropTable { name: "t".into(), if_exists: false }),
            Request::Ddl(Ddl::AddColumn { table: "t".into(), column: ColumnDef::new("c", Type::Json).nullable(), if_not_exists: true }),
            Request::Ddl(Ddl::DropColumn { table: "t".into(), column: "c".into(), if_exists: true }),
            Request::Ddl(Ddl::CreateIndex { table: "t".into(), index: IndexDef::new("i").on(["a"]), if_not_exists: false }),
            Request::Ddl(Ddl::DropIndex { table: "t".into(), index: "i".into(), if_exists: true }),
            Request::Describe,
            Request::Lock { name: "migrate".into(), wait_ms: 0 },
            Request::Unlock { name: "migrate".into() },
            Request::Now,
            Request::Admin(Admin::CreateDatabase { name: "d".into(), password: "p".into(), if_not_exists: true }),
            Request::Admin(Admin::DropDatabase { name: "d".into(), if_exists: true }),
            Request::Admin(Admin::SetPassword { name: "d".into(), password: "q".into() }),
            Request::Admin(Admin::ListDatabases),
            Request::Admin(Admin::Checkpoint),
            Request::Admin(Admin::Check),
            Request::Admin(Admin::Stats),
            Request::Admin(Admin::Dump { databases: vec!["a".into()] }),
            Request::Admin(Admin::RestoreBegin { replace: true }),
            Request::Admin(Admin::RestoreChunk(vec![1, 2, 3])),
            Request::Admin(Admin::RestoreEnd),
            Request::Admin(Admin::CreateRole { name: "reader".into(), password: "p".into(), if_not_exists: true }),
            Request::Admin(Admin::DropRole { name: "reader".into(), if_exists: false }),
            Request::Admin(Admin::SetRolePassword { name: "reader".into(), password: "q".into() }),
            Request::Admin(Admin::Grant { role: "reader".into(), table: Some("orders".into()), rights: Rights::READ | Rights::INSERT }),
            Request::Admin(Admin::Grant { role: "owner".into(), table: None, rights: Rights::ALL }),
            Request::Admin(Admin::Revoke { role: "reader".into(), table: None, rights: Rights::WRITE }),
            Request::Admin(Admin::Revoke { role: "reader".into(), table: Some("orders".into()), rights: Rights::NONE }),
            Request::Admin(Admin::ListRoles),
            Request::Admin(Admin::Base { databases: vec!["shop".into()] }),
            Request::Admin(Admin::Archive { history: "shop".into(), commits: true }),
            Request::Admin(Admin::Recover { from: "shop".into(), to: Moment::End, target: "shop".into(), replace: true, password: String::new() }),
            Request::Admin(Admin::Recover { from: "shop".into(), to: Moment::Time(-1_700_000_000_000_000), target: "then".into(), replace: false, password: "pw".into() }),
            Request::Admin(Admin::Recover { from: "shop".into(), to: Moment::Position { generation: 12, offset: 4096 }, target: "then".into(), replace: false, password: "pw".into() }),
            Request::Admin(Admin::Hold { name: "shop".into() }),
            Request::Admin(Admin::Attach { name: "shop".into(), force: true }),
            Request::Admin(Admin::Detach { name: "shop".into() }),
            Request::Prepared { id: 7, statement: Some(Arc::new(Request::Query(Query::table("t").key([param(0)]).filter(col("a").lt(param(1)))))), params: vec![Value::Int(1), Value::Text("x".into())] },
            Request::Prepared { id: u64::MAX, statement: None, params: Vec::new() },
            Request::BeginWith { kind: TxnKind::Optimistic, lock_wait_ms: 30_000, statement: Box::new(Request::Query(sample_query())) },
            Request::BeginWith { kind: TxnKind::Read, lock_wait_ms: 0, statement: Box::new(Request::Prepared { id: 7, statement: None, params: vec![Value::Null] }) },
            Request::Batch(vec![
                BatchItem { statement: Request::Update(Update::table("t").key([1]).set("a", col("a") - 1)), expect: Some(1) },
                BatchItem { statement: Request::Prepared { id: 9, statement: None, params: vec![Value::Int(3)] }, expect: None },
                BatchItem { statement: Request::Insert(Insert::into("t").set("a", 1)), expect: Some(0) },
            ]),
            Request::Batch(Vec::new()),
            Request::Explain(Box::new(Request::Query(sample_query()))),
            Request::Explain(Box::new(Request::Prepared { id: 7, statement: None, params: vec![Value::Int(1)] })),
        ];
        #[cfg(feature = "cluster")]
        let requests: Vec<Request> = requests
            .into_iter()
            .chain([
                Request::Admin(Admin::CreateSharded { name: "shop".into(), password: "pw".into(), shards: 64, if_not_exists: true }),
                Request::Shard(Shard::Map),
                Request::Shard(Shard::CreateTable { def: table.clone(), key: 1, if_not_exists: true }),
                Request::Shard(Shard::CreateTable { def: table.clone(), key: 0, if_not_exists: false }),
                Request::Shard(Shard::Run { position: 7, prev: 5, settled: 3, time: -1_700_000_000_000_000, role: "reader".into(), part: vec![1, 2, 3] }),
                Request::Shard(Shard::Run { position: u64::MAX, prev: 0, settled: 0, time: 0, role: String::new(), part: Vec::new() }),
                Request::Shard(Shard::Decide { position: 7, commit: true }),
                Request::Shard(Shard::As { role: "reader".into(), request: Box::new(Request::Query(sample_query())) }),
                Request::Shard(Shard::As { role: String::new(), request: Box::new(Request::Batch(vec![BatchItem { statement: Request::Insert(Insert::into("t").set("a", 1)), expect: Some(1) }])) }),
                Request::Shard(Shard::With { role: "reader".into(), most: 1 << 26, given: vec![Given { name: "\0given 0".into(), keys: 2, rows: vec![vec![Value::Int(1), Value::Text("a".into()), Value::Float(0.5)], vec![Value::Int(2), Value::Null, Value::Null]] }, Given { name: "\0given 1".into(), keys: 1, rows: Vec::new() }], request: Box::new(Request::Query(sample_query())) }),
                Request::Shard(Shard::Begin { at: None }),
                Request::Shard(Shard::Begin { at: Some(-5) }),
                Request::Shard(Shard::BeginWith { at: None, statement: Some(Box::new(Request::Insert(Insert::into("t").set("a", 1)))) }),
                Request::Shard(Shard::BeginWith { at: Some(1_700_000_000_000_000), statement: Some(Box::new(Request::Prepared { id: 7, statement: None, params: vec![Value::Int(1)] })) }),
                Request::Shard(Shard::BeginWith { at: Some(-5), statement: None }),
                Request::Shard(Shard::Seal),
                Request::Shard(Shard::Commit { parts: vec![(0, vec![1; 16]), (63, vec![2; 16])] }),
                Request::Shard(Shard::Commit { parts: Vec::new() }),
                Request::Shard(Shard::Follow { name: "shop--0".into(), term: 3, history: "shop--0.00112233445566778899aabbccddeeff".into(), ask: Follow::Lead }),
                Request::Shard(Shard::Follow { name: "shop--0".into(), term: u64::MAX, history: String::new(), ask: Follow::Append { generation: 7, offset: 4096, bytes: vec![1, 2, 3] } }),
                Request::Shard(Shard::Follow { name: "shop--order".into(), term: 4, history: "h".into(), ask: Follow::Promise }),
                Request::Shard(Shard::Follow { name: "a".into(), term: 0, history: "h".into(), ask: Follow::Fetch { generation: 7, offset: 0, most: 1 << 20 } }),
                Request::Shard(Shard::Follow { name: "a".into(), term: 1, history: "h".into(), ask: Follow::Forget { generation: 9 } }),
                Request::Admin(Admin::Shard { name: "shop".into(), shards: 4, tables: vec![("accounts".into(), vec!["id".into()]), ("items".into(), Vec::new())] }),
                Request::Admin(Admin::Shard { name: "shop".into(), shards: u32::MAX, tables: Vec::new() }),
                Request::Shard(Shard::Make { tables: vec![("orders".into(), vec!["customer".into(), "n".into()])] }),
                Request::Shard(Shard::Split { number: 1023, bits: 9 }),
                Request::Shard(Shard::Read { position: 9, prev: 4, time: -3, role: "reader".into(), part: vec![1, 0] }),
            ])
            .collect();
        for request in requests {
            let frame = encode_request(&request, 1500);
            assert_eq!(decode_request(&frame).unwrap(), (request, 1500));
        }
    }

    #[test]
    fn a_grant_is_the_bytes_the_specification_gives() {
        // docs/PROTOCOL.md, "A request of version 6, byte by byte".
        let grant = Request::Admin(Admin::Grant { role: "reader".into(), table: Some("orders".into()), rights: Rights::READ | Rights::INSERT });
        let bytes = [0xe8, 0x07, 0x12, 0x0f, 0x06, b'r', b'e', b'a', b'd', b'e', b'r', 0x01, 0x06, b'o', b'r', b'd', b'e', b'r', b's', 0x03];
        assert_eq!(encode_request(&grant, 1000), bytes);
        // A bit that is no right is refused, not dropped.
        let mut bad = bytes;
        *bad.last_mut().unwrap() = 0x23;
        assert!(decode_request(&bad).is_err());
    }

    #[cfg(feature = "cluster")]
    #[test]
    fn a_sharded_database_is_asked_for_in_the_bytes_the_specification_gives() {
        // docs/PROTOCOL.md, "Requests of version 11, byte by byte".
        let create = Request::Admin(Admin::CreateSharded { name: "shop".into(), password: "pw".into(), shards: 64, if_not_exists: true });
        let bytes = [0xe8, 0x07, 0x12, 0x18, 0x04, b's', b'h', b'o', b'p', 0x02, b'p', b'w', 0x40, 0x01];
        assert_eq!(encode_request(&create, 1000), bytes);
        // A count of shards past what a u32 holds is refused, not cut.
        let mut large = bytes[..12].to_vec();
        large.extend([0xff, 0xff, 0xff, 0xff, 0x7f, 0x01]);
        assert!(decode_request(&large).is_err());
        // Made sharded where it is.
        let tables = vec![("accounts".to_string(), vec!["id".to_string()]), ("items".to_string(), Vec::new())];
        let keys = [&[0x02, 0x08][..], b"accounts", &[0x01, 0x02, b'i', b'd', 0x05], b"items", &[0x00]].concat();
        let shard = Request::Admin(Admin::Shard { name: "shop".into(), shards: 4, tables: tables.clone() });
        let bytes = [&[0xe8, 0x07, 0x12, 0x19, 0x04][..], b"shop", &[0x04], &keys].concat();
        assert_eq!(encode_request(&shard, 1000), bytes);
        let make = Request::Shard(Shard::Make { tables });
        assert_eq!(encode_request(&make, 1000), [&[0xe8, 0x07, 0x17, 0x0a][..], &keys].concat());
        let split = Request::Shard(Shard::Split { number: 3, bits: 2 });
        assert_eq!(encode_request(&split, 1000), [0xe8, 0x07, 0x17, 0x0b, 0x03, 0x02]);
        // A shard numbered past what a u32 holds is refused, not cut.
        assert!(decode_request(&[0xe8, 0x07, 0x17, 0x0b, 0xff, 0xff, 0xff, 0xff, 0x7f, 0x02]).is_err());
    }

    #[cfg(feature = "cluster")]
    #[test]
    fn a_shard_is_begun_with_a_statement_in_the_bytes_the_specification_gives() {
        // docs/PROTOCOL.md, "Requests of version 12, byte by byte".
        let statement = Some(Box::new(Request::Prepared { id: 7, statement: None, params: vec![Value::Int(1)] }));
        let first = Request::Shard(Shard::BeginWith { at: None, statement: statement.clone() });
        assert_eq!(encode_request(&first, 1000), [0xe8, 0x07, 0x17, 0x0d, 0x00, 0x01, 0x13, 0x07, 0x00, 0x01, 0x03, 0x02]);
        let later = Request::Shard(Shard::BeginWith { at: Some(1_700_000_000_000_000), statement });
        let bytes = [0xe8, 0x07, 0x17, 0x0d, 0x01, 0x80, 0x80, 0xf2, 0x81, 0x83, 0x89, 0x85, 0x06, 0x01, 0x13, 0x07, 0x00, 0x01, 0x03, 0x02];
        assert_eq!(encode_request(&later, 1000), bytes);
        assert_eq!(decode_request(&bytes).unwrap(), (later, 1000));
        // Said to have a statement, it is cut short without one.
        assert!(decode_request(&bytes[..14]).is_err());
        // With none, it begins alone.
        let alone = Request::Shard(Shard::BeginWith { at: None, statement: None });
        assert_eq!(encode_request(&alone, 1000), [0xe8, 0x07, 0x17, 0x0d, 0x00, 0x00]);
    }

    #[cfg(feature = "cluster")]
    #[test]
    fn a_copy_of_a_log_is_asked_in_the_bytes_the_specification_gives() {
        // docs/PROTOCOL.md, "Copies of a log".
        let follow = |term: u64, ask: Follow| Request::Shard(Shard::Follow { name: "shop--0".into(), term, history: "h".into(), ask });
        let head = |term: u8| [&[0xe8, 0x07, 0x17, 0x09, 0x07][..], b"shop--0", &[term, 0x01, b'h']].concat();
        let cases = [
            (follow(3, Follow::Append { generation: 7, offset: 4096, bytes: vec![1, 2, 3] }), [head(3), vec![0x02, 0x07, 0x80, 0x20, 0x03, 0x01, 0x02, 0x03]].concat()),
            (follow(3, Follow::Lead), [head(3), vec![0x01]].concat()),
            (follow(4, Follow::Promise), [head(4), vec![0x03]].concat()),
            (follow(4, Follow::Fetch { generation: 7, offset: 0, most: 1 << 20 }), [head(4), vec![0x04, 0x07, 0x00, 0x80, 0x80, 0x40]].concat()),
            (follow(3, Follow::Forget { generation: 9 }), [head(3), vec![0x05, 0x09]].concat()),
        ];
        for (request, bytes) in cases {
            assert_eq!(encode_request(&request, 1000), bytes);
            assert_eq!(decode_request(&bytes).unwrap(), (request, 1000));
        }
        // An ask that has no number is refused.
        assert!(decode_request(&[head(3), vec![0x06]].concat()).is_err());
    }

    #[test]
    fn responses_round_trip() {
        let set = RowSet { columns: vec!["a".into(), "b".into()], rows: sample_values().chunks(2).map(<[Value]>::to_vec).collect(), affected: 9, total: Some(100) };
        let responses = vec![
            Response::Ok,
            Response::Hello { version: 1, server: "database 0.1.0".into() },
            Response::Rows { set, more: true },
            Response::Rows { set: RowSet::default(), more: false },
            Response::Tables(vec![TableDef::new("t").column(ColumnDef::new("a", Type::Int)).primary_key(["a"])]),
            Response::Flag(true),
            Response::Time(1_700_000_000_000_000),
            Response::Names(vec!["a".into(), "b".into()]),
            Response::Text("ok".into()),
            Response::Chunk(vec![0; 1000]),
            Response::Error(DbError::new(ErrorCode::UniqueViolation, "duplicate key").with_constraint("users", "users_email")),
        ];
        for response in responses {
            // NaN aside, what is decoded equals what was encoded.
            assert_eq!(decode_response(&encode_response(&response)).unwrap(), response);
        }
    }

    #[test]
    fn a_damaged_frame_is_an_error_never_a_panic() {
        let frame = encode_request(&Request::Query(sample_query()), 0);
        for cut in 0..frame.len() {
            assert!(decode_request(&frame[..cut]).is_err(), "cut at {cut}");
        }
        let mut rng = 0x1234_5678_9abc_def0u64;
        for _ in 0..20_000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let mut bad = frame.clone();
            let at = (rng % bad.len() as u64) as usize;
            bad[at] ^= (rng >> 32) as u8 | 1;
            let _ = decode_request(&bad);
            let _ = decode_response(&bad);
        }
    }

    #[test]
    fn a_count_alone_never_sizes_an_allocation() {
        // Find where a query's count of joins is written: the first byte
        // that differs between no join and one.
        let plain = encode_request(&Request::Query(Query::table("t").planned()), 0);
        let joined = encode_request(&Request::Query(Query::table("t").planned().join(Query::table("u").planned())), 0);
        let at = plain.iter().zip(&joined).position(|(a, b)| a != b).unwrap();
        assert_eq!((plain[at], joined[at]), (0, 1));
        // Claim two million joins, each of which would take 700 bytes in
        // memory, over two megabytes of nothing. The count passes the
        // check against the bytes left; the first join does not decode.
        let mut frame = plain[..at].to_vec();
        let mut count = crate::codec::Writer::new();
        count.varint(2_000_000);
        frame.extend_from_slice(&count.buf);
        frame.extend(std::iter::repeat_n(0xEEu8, 2_100_000));
        assert!(decode_request(&frame).is_err());
        // Likewise rows that take no bytes at all.
        let empty = encode_response(&Response::Rows { set: RowSet { columns: Vec::new(), rows: vec![Vec::new(); 3], affected: 3, total: None }, more: false });
        assert!(matches!(decode_response(&empty), Ok(Response::Rows { set, .. }) if set.rows.len() == 3));
    }

    #[test]
    fn nesting_beyond_the_limit_is_refused() {
        let mut e = col("a");
        for _ in 0..300 {
            e = e.not();
        }
        let frame = encode_request(&Request::Query(Query::table("t").planned().filter(e)), 0);
        assert!(decode_request(&frame).is_err());
        // Requests hold requests only as deep as a transaction that
        // begins by explaining a prepared statement needs.
        let nested = |levels: usize| {
            let mut request = Request::Ping;
            for _ in 0..levels {
                request = Request::Batch(vec![BatchItem { statement: request, expect: None }]);
            }
            decode_request(&encode_request(&request, 0))
        };
        assert!(nested(3).is_ok());
        assert!(nested(4).is_err());
        let mut request = Request::Ping;
        for _ in 0..4 {
            request = Request::BeginWith { kind: TxnKind::Read, lock_wait_ms: 0, statement: Box::new(request) };
        }
        assert!(decode_request(&encode_request(&request, 0)).is_err());
    }

    #[test]
    fn large_results_are_cut_into_frames() {
        let rows: Vec<Vec<Value>> = (0..100).map(|_| vec![Value::Text("x".repeat(200_000))]).collect();
        let responses = rows_responses(RowSet { columns: vec!["body".into()], rows, affected: 100, total: None });
        assert!(responses.len() > 3);
        let mut seen = 0;
        for (i, response) in responses.iter().enumerate() {
            let Response::Rows { set, more } = response else { panic!() };
            assert_eq!(*more, i + 1 < responses.len());
            seen += set.rows.len();
        }
        assert_eq!(seen, 100);
    }
}
