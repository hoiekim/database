//! Writing: inserts, updates, deletes and schema changes inside one
//! transaction.
//!
//! Every change goes through three small functions that touch the trees
//! (`apply_insert`, `apply_update`, `apply_delete`) and a handful for the
//! schema. Each also appends a record of what it did to the transaction's
//! log, in terms of rows and columns, not pages. After a crash those
//! records are fed to the same functions again: the result is the same
//! rows and the same indexes, wherever the pages land.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use database_protocol::codec::{self, Reader, Writer as Encoder};
use database_protocol::error::{DbError, ErrorCode};
use database_protocol::expr::{Expr, Func};
use database_protocol::message::{Ddl, RowSet};
use database_protocol::query::*;
use database_protocol::rights::Rights;
use database_protocol::schema::*;
use database_protocol::value::{Type, Value};

use crate::blob;
use crate::btree::{self, Cursor};
use crate::catalog::{self, plain_columns, Catalog, Role, Table, TableMeta};
use crate::error::{Error, Result};
use crate::eval::{eval, frame_value, holds, Assignments, Cost, Ctx, Frame, Scope, Tape};
use crate::exec::{self, encode_prefix, entry_pk, fetch, for_each_match, index_parts, pk_parts};
use crate::fts;
use crate::keys;
use crate::pack;
use crate::page::{put_varint, PageId, NO_PAGE};
use crate::row::{self, Row};
use crate::store::Writer;
use crate::summary;

const OP_INSERT: u8 = 1;
const OP_UPDATE: u8 = 2;
const OP_DELETE: u8 = 3;
const OP_CREATE_TABLE: u8 = 4;
const OP_DROP_TABLE: u8 = 5;
const OP_ADD_COLUMN: u8 = 6;
const OP_DROP_COLUMN: u8 = 7;
const OP_CREATE_INDEX: u8 = 8;
const OP_DROP_INDEX: u8 = 9;
/// A role as it now is, whole, or that it is no more.
const OP_ROLE: u8 = 10;
/// An insert, as `OP_INSERT`, of a row some of whose values the blob tree
/// keeps packed (`row.rs`): each of those is logged packed, as it is
/// stored, after `PACKED`.
const OP_INSERT_PACKED: u8 = 11;
/// A shard's vote on an entry of its database's order: the entry's
/// position, then the vote (`aside.rs`). Its writes are not made.
#[cfg(feature = "cluster")]
const OP_VOTE: u8 = 12;
/// The outcome of an entry the shard voted on: its position, and
/// whether it committed. If it did, the writes its vote holds are made.
#[cfg(feature = "cluster")]
const OP_OUTCOME: u8 = 13;
/// A change to what a shard is (`aside::Shard`): 1, its number and its
/// bits; 2, a table's id and how many columns its shard key has; 3, the
/// version of the map it is at.
#[cfg(feature = "cluster")]
const OP_SHARD: u8 = 14;

/// In an `OP_INSERT_PACKED`, in place of a value's own bytes: the value's
/// tag, its length, and its bytes packed (`pack.rs`). No value's bytes
/// begin with it.
const PACKED: u8 = 0x80;

/// A writing transaction's working state.
pub struct Tx {
    pub writer: Writer,
    /// The catalog as this transaction has changed it.
    pub catalog: Catalog,
    /// What the transaction did, for the log. Empty if it changed only
    /// tables that need not survive a crash.
    pub log: Encoder,
    pub now: i64,
    pub deadline: Option<Instant>,
    /// False while the log is being replayed: nothing is recorded twice.
    pub logging: bool,
    /// Commit though no page was written and nothing is in the log: what
    /// changed is in the catalog alone, and was not logged. A restore
    /// that made tables and had no rows for them is such a transaction.
    pub keep: bool,
    /// What its statements draw: random ids and counters' numbers.
    pub tape: Tape,
    /// The values the statement being run was given for its parameters.
    pub params: Vec<Value>,
    /// What its statements have read since it was last asked.
    pub cost: Cost,
    /// Whether its queries that name no way in have one chosen for
    /// them: the database's `Options::plan`.
    pub plan: bool,
    /// The tables it has made, which nobody else can see until it commits.
    created: Vec<u32>,
    /// The role its statements run as, which holds each of them to its
    /// rights. `None` for the database's own password, for replaying the
    /// log and for loading a dump: nothing is refused then.
    role: Option<Arc<Role>>,
    /// For a part of an entry of the order: what it has read and
    /// written, which its vote sets aside.
    #[cfg(feature = "cluster")]
    watch: Option<Box<crate::aside::Watch>>,
    /// Set while what another shard's log holds is replayed into this
    /// one, the half of it a split leaves here (`replay_held`): a row
    /// that is another shard's is passed over.
    #[cfg(feature = "cluster")]
    held_only: bool,
    /// Set while the logs of two shards are replayed into the one they
    /// are merged into (`docs/SCALING.md`, section 7): a change to the
    /// tables stops it, since the rows of the other shard were taken as
    /// the tables were before.
    #[cfg(feature = "cluster")]
    merging: bool,
    /// While the log of the shard merged into this one is replayed
    /// (`replay_other`): the writes of its votes whose outcomes are yet
    /// to come, by their positions. Only the rows of its tables split by
    /// a key are taken: everything else this shard has of its own.
    #[cfg(feature = "cluster")]
    other: Option<std::collections::BTreeMap<u64, Vec<u8>>>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Db(DbError::invalid(message))
}

/// What stops a merge of two shards that a change to the tables came to.
#[cfg(feature = "cluster")]
fn tables_changed() -> Error {
    Error::db(ErrorCode::Unavailable, "the tables changed while two shards were being merged: they are merged another time")
}

fn violation(code: ErrorCode, table: &str, constraint: &str, message: String) -> Error {
    Error::Db(DbError::new(code, message).with_constraint(table, constraint))
}

/// One entry a row has in an index.
struct Entry {
    key: Vec<u8>,
    value: Vec<u8>,
    /// For a unique index: the part of the key that must not repeat.
    /// `None` when a key value is NULL, which never conflicts.
    unique: Option<usize>,
}

fn row_scope<'a>(frame: &'a [Frame<'a>]) -> Scope<'a> {
    Scope { frames: frame, ..Scope::default() }
}

/// What a statement returns, with `ALL` spelled out as the table's
/// columns.
fn returned<'s>(table: &Table, items: &'s [Select]) -> Cow<'s, [Select]> {
    let is_all = |item: &Select| item.name == ALL && matches!(&item.expr, Expr::Column(None, name) if name == ALL);
    if !items.iter().any(is_all) {
        return Cow::Borrowed(items);
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if is_all(item) {
            out.extend(table.cols.iter().filter(|c| !c.dropped).map(|c| Select { name: c.def.name.clone(), expr: Expr::Column(None, c.def.name.clone()) }));
        } else {
            out.push(item.clone());
        }
    }
    Cow::Owned(out)
}

fn is_full_text(table: &Table, i: usize) -> bool {
    matches!(table.indexes[i].def.kind, IndexKind::FullText { .. })
}

fn is_summary(table: &Table, i: usize) -> bool {
    matches!(table.indexes[i].def.kind, IndexKind::Summary { .. })
}

/// What `row` adds to summary index `i` of `table`.
fn summary_part(ctx: &Ctx, table: &Table, i: usize, row: &Row) -> Result<Option<summary::Part>> {
    summary::part_of(ctx, table, i, &summary::specs(table, i)?, row)
}

/// The entries `row` has in index `i` of `table`.
fn index_entries(ctx: &Ctx, table: &Table, i: usize, row: &Row, pk: &[u8]) -> Result<Vec<Entry>> {
    let def = &table.indexes[i].def;
    // A summary index has no entry of a row's own (`summary`): its keys
    // and filter are worked out there, once.
    if is_summary(table, i) {
        return Ok(Vec::new());
    }
    let frame = [Frame { alias: &table.name, table, row: Some(row) }];
    let scope = row_scope(&frame);
    if let Some(filter) = &def.filter {
        if !holds(ctx, &scope, filter)? {
            return Ok(Vec::new());
        }
    }
    let parts = index_parts(table, i);
    // Each key's values: one, or for `each` one per distinct item.
    let mut prefixes: Vec<(Vec<u8>, bool)> = vec![(Vec::new(), false)];
    for (n, key) in def.keys.iter().enumerate() {
        let value = eval(ctx, &scope, &key.expr)?;
        let items = if key.each {
            match value {
                Value::Null => return Ok(Vec::new()),
                Value::List(items) => {
                    let mut distinct: Vec<Value> = Vec::new();
                    for item in items {
                        if !distinct.iter().any(|d| d.same(&item)) {
                            distinct.push(item);
                        }
                    }
                    distinct
                }
                other => return Err(Error::Db(DbError::type_mismatch(format!("index {:?} expects a list, got {}", def.name, other.type_name())))),
            }
        } else {
            vec![value]
        };
        let mut next = Vec::with_capacity(prefixes.len() * items.len());
        for (prefix, has_null) in &prefixes {
            for item in &items {
                let item = match &parts[n].0 {
                    Some(ty) => item.clone().coerce(ty)?,
                    None => item.clone(),
                };
                let mut key_bytes = prefix.clone();
                keys::encode(&mut key_bytes, &item, parts[n].1);
                next.push((key_bytes, *has_null || item.is_null()));
            }
        }
        prefixes = next;
    }
    let mut out = Vec::new();
    match &def.kind {
        IndexKind::Ordered => {
            for (mut key, has_null) in prefixes {
                let offset = key.len();
                key.extend_from_slice(pk);
                let mut value = Vec::new();
                put_varint(&mut value, offset as u64);
                out.push(Entry { key, value, unique: (def.unique && !has_null).then_some(offset) });
            }
        }
        // A full-text index is not a tree of entries: see `fts`. Nor is
        // a summary index one of a row's own: see `summary`.
        IndexKind::FullText { .. } | IndexKind::Summary { .. } => {}
    }
    Ok(out)
}

/// The keys of the entries `row` has in index `i`, for the consistency
/// check.
pub fn entry_keys(ctx: &Ctx, table: &Table, i: usize, row: &Row, pk: &[u8]) -> Result<Vec<Vec<u8>>> {
    Ok(index_entries(ctx, table, i, row, pk)?.into_iter().map(|e| e.key).collect())
}

/// The primary key of a row of `values`, each of its column's type: as
/// `encode_prefix` makes it, without copying a value that the key's type
/// takes as it is.
/// The rows of an insert, and how each row's values are had.
/// What was made of an insert before its turn to write, from the insert
/// alone: its texts cut into words (`fts::cut_ahead`), its documents made
/// ready to store (`documents_ahead`). Each must have been made from the
/// very insert it is given with.
#[derive(Clone, Copy, Default)]
pub struct Ahead<'a> {
    pub words: Option<&'a fts::Ahead>,
    pub documents: Option<&'a Documents>,
}

/// The large JSON documents an insert gives as they are, made ready to
/// store (`row::Ready`): by row, and by place among the row's values.
pub struct Documents {
    rows: Vec<Vec<Option<row::Ready>>>,
}

impl Documents {
    fn get(&self, n: usize, place: usize) -> Option<&row::Ready> {
        self.rows.get(n)?.get(place)?.as_ref()
    }
}

/// Puts each JSON document `ins` gives as it is into its stored order,
/// which storing it would otherwise do, and makes the large ones ready to
/// store: their bytes made and packed. `None` if none is large. Done
/// before the insert's turn to write, by whoever has the insert, it
/// leaves the turn to copy what took it most of its time to make. A
/// document nested deeper than may be stored is left for storing to
/// refuse.
pub fn documents_ahead(ins: &mut Insert) -> Option<Documents> {
    let InsertSource::Values(rows) = &mut ins.source else { return None };
    let mut any = false;
    let rows = rows
        .iter_mut()
        .map(|row| {
            row.iter_mut()
                .map(|e| match e {
                    Expr::Value(value @ Value::Json(_)) => {
                        let Value::Json(json) = value else { unreachable!() };
                        let ready = database_protocol::value::store_json(json).ok().and_then(|()| row::Ready::of(value));
                        any |= ready.is_some();
                        ready
                    }
                    _ => None,
                })
                .collect()
        })
        .collect();
    any.then_some(Documents { rows })
}

enum Given<'a> {
    /// The insert's own list of rows: each value evaluated.
    Listed(&'a [Vec<Expr>]),
    /// A list of rows that is the insert's owner's to take apart: each
    /// value evaluated, but for JSON given as it is, which is taken.
    Taken(&'a mut [Vec<Expr>]),
    /// The rows of the insert's query, each taken as it is.
    Queried(Vec<Vec<Value>>),
}

impl Given<'_> {
    fn len(&self) -> usize {
        match self {
            Given::Listed(rows) => rows.len(),
            Given::Taken(rows) => rows.len(),
            Given::Queried(rows) => rows.len(),
        }
    }

    /// The values row `n` gives, in the insert's order of columns. Each
    /// row is asked for once.
    fn row(&mut self, ctx: &Ctx, n: usize) -> Result<Vec<Value>> {
        match self {
            Given::Listed(rows) => rows[n].iter().map(|e| eval(ctx, &Scope::default(), e)).collect(),
            Given::Taken(rows) => rows[n]
                .iter_mut()
                .map(|e| match e {
                    Expr::Value(value @ Value::Json(_)) => Ok(std::mem::replace(value, Value::Null)),
                    e => eval(ctx, &Scope::default(), e),
                })
                .collect(),
            Given::Queried(rows) => Ok(std::mem::take(&mut rows[n])),
        }
    }

    /// Puts back into row `n` of a list being taken apart the JSON taken
    /// from it, once the row is done with: from `values`, the row's
    /// values by column, where they still are, or else from `stored`, the
    /// row made of them. Let go of here, a row's documents took about as
    /// long as storing them, while every other writer waited; let go of
    /// with the insert, they are let go of after the turn to write.
    fn give_back(&mut self, n: usize, targets: &[usize], values: &mut [Value], mut stored: Option<&mut Row>) {
        let Given::Taken(rows) = self else { return };
        for (e, &i) in rows[n].iter_mut().zip(targets) {
            if !matches!(e, Expr::Value(Value::Null)) {
                continue;
            }
            let value = match &mut values[i] {
                json @ Value::Json(_) => Some(std::mem::replace(json, Value::Null)),
                _ => stored.as_deref_mut().and_then(|row| row.take_made(i)),
            };
            if let Some(json @ Value::Json(_)) = value {
                *e = Expr::Value(json);
            }
        }
    }

    /// Row `n` as the insert lists it, if it lists its rows. Texts are
    /// never taken from it.
    fn listed(&self, n: usize) -> Option<&[Expr]> {
        match self {
            Given::Listed(rows) => rows.get(n).map(Vec::as_slice),
            Given::Taken(rows) => rows.get(n).map(Vec::as_slice),
            Given::Queried(_) => None,
        }
    }
}

/// The places of rows, each given by its sort keys, in the order an
/// update's or a delete's `order_by` puts them: rows that tie keep the
/// order they were found in.
fn order_of(keys: &[&[Value]], order_by: &[Order]) -> Vec<usize> {
    let mut at: Vec<usize> = (0..keys.len()).collect();
    at.sort_unstable_by(|&a, &b| {
        for ((x, y), o) in keys[a].iter().zip(keys[b]).zip(order_by) {
            let c = x.sort_cmp(y);
            let c = if o.desc { c.reverse() } else { c };
            if c != std::cmp::Ordering::Equal {
                return c;
            }
        }
        a.cmp(&b)
    });
    at
}

fn pk_of(table: &Table, values: &[Value]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(48);
    for (i, (ty, desc)) in table.pk.iter().zip(pk_parts(table)) {
        let value = &values[*i];
        let same = matches!(
            (value, ty),
            (_, None)
                | (Value::Null, _)
                | (Value::Bool(_), Some(Type::Bool))
                | (Value::Int(_), Some(Type::Int))
                | (Value::Text(_), Some(Type::Text))
                | (Value::Bytes(_), Some(Type::Bytes))
                | (Value::Uuid(_), Some(Type::Uuid))
                | (Value::Timestamp(_), Some(Type::Timestamp))
                | (Value::Date(_), Some(Type::Date))
        );
        if same {
            keys::encode(&mut out, value, *desc);
        } else {
            let ty = ty.as_ref().expect("a key part without a type takes any value");
            keys::encode(&mut out, &value.clone().coerce(ty)?, *desc);
        }
    }
    Ok(out)
}

/// The primary key of another row that already holds this unique entry.
fn unique_holder(ctx: &Ctx, table: &Table, i: usize, entry: &Entry, own_pk: &[u8]) -> Result<Option<Vec<u8>>> {
    let Some(offset) = entry.unique else { return Ok(None) };
    let prefix = &entry.key[..offset];
    // The key is this row's if nobody else holds it: a claim on it.
    #[cfg(feature = "cluster")]
    ctx.writes(|| crate::aside::Span::prefix(table.id, i as u32 + 1, prefix))?;
    let mut cursor = Cursor::new(ctx.pages, table.index_roots[i]);
    cursor.seek(prefix)?;
    while let (Some(key), Some(value)) = (cursor.key(), cursor.value()) {
        if !key.starts_with(prefix) {
            break;
        }
        // A longer key may merely start with these bytes: only an entry
        // whose key part ends where this one's does is the same key.
        let pk = entry_pk(key, value)?;
        if key.len() - pk.len() == offset && pk != own_pk {
            return Ok(Some(pk.to_vec()));
        }
        cursor.next()?;
    }
    Ok(None)
}

impl Tx {
    pub fn new(writer: Writer, catalog: Catalog, now: i64) -> Tx {
        Tx { writer, catalog, log: Encoder::new(), now, deadline: None, logging: true, keep: false, tape: Tape::default(), params: Vec::new(), cost: Cost::default(), plan: true, created: Vec::new(), role: None, #[cfg(feature = "cluster")] watch: None, #[cfg(feature = "cluster")] held_only: false, #[cfg(feature = "cluster")] merging: false, #[cfg(feature = "cluster")] other: None }
    }

    pub fn ctx(&self) -> Ctx<'_> {
        Ctx {
            pages: &self.writer,
            catalog: &self.catalog,
            now: self.now,
            deadline: self.deadline,
            tape: Some(&self.tape),
            params: &self.params,
            cost: &self.cost,
            plan: self.plan,
            role: self.role.as_deref(),
            #[cfg(feature = "cluster")]
            watch: self.watch.as_deref(),
            #[cfg(feature = "cluster")]
            held: self.held(),
            #[cfg(feature = "cluster")]
            given: &[],
        }
    }

    /// What the entries of the order this shard has voted on have set
    /// aside, if this transaction is held to it: one that writes for
    /// itself, and is not a fork (which is run again at its commit, by a
    /// transaction that is held to it) nor the log being replayed, nor a
    /// shard being made (`is_made`).
    #[cfg(feature = "cluster")]
    fn held(&self) -> Option<&crate::aside::Shard> {
        (self.logging && !self.is_made() && !self.writer.is_fork() && !self.catalog.shard.votes.is_empty()).then_some(&*self.catalog.shard)
    }

    /// Whether this is the half of a split, or the shard two are merged
    /// into, being given what it is made of: a shard it is made from has
    /// let that through already, beside the votes it has of it.
    #[cfg(feature = "cluster")]
    fn is_made(&self) -> bool {
        self.held_only || self.merging
    }

    /// Told that a row's key, or an entry of an index, is about to be
    /// written: see `Ctx::writes`.
    #[cfg(feature = "cluster")]
    fn sets(&self, table: u32, tree: u32, key: &[u8]) -> Result<()> {
        if !self.logging || self.is_made() || self.writer.is_fork() {
            return Ok(());
        }
        self.ctx().writes(|| crate::aside::Span::key(table, tree, key))
    }

    /// Has the transaction note what it reads and writes from here on:
    /// it runs a part of an entry of the order.
    #[cfg(feature = "cluster")]
    pub fn watch(&mut self) {
        self.watch = Some(Box::default());
    }

    /// What the transaction has done since `watch`, as the vote of its
    /// shard keeps it: its writes as the log would record them, what it
    /// read, and the keys it wrote. The transaction is to be rolled
    /// back: the writes are made when the entry commits.
    #[cfg(feature = "cluster")]
    pub fn watched(&mut self) -> crate::aside::Vote {
        let watch = self.watch.take().unwrap_or_default();
        crate::aside::Vote { word: Vec::new(), writes: std::mem::take(&mut self.log.buf), all: false, read: watch.read.into_inner().unwrap(), wrote: watch.wrote.into_inner().unwrap() }
    }

    /// Makes the database the shard of this number that holds the keys
    /// whose hash ends in the low `bits` bits of it.
    #[cfg(feature = "cluster")]
    pub fn set_shard(&mut self, number: u32, bits: u8) {
        self.log_op(OP_SHARD, |w| {
            w.u8(1);
            w.u32(number);
            w.u8(bits);
        });
        let shard = Arc::make_mut(&mut self.catalog.shard);
        (shard.number, shard.bits) = (number, bits);
    }

    /// Says how a table of a shard is split: by the first `key` columns
    /// of its primary key, or not at all (0: a reference table).
    #[cfg(feature = "cluster")]
    pub fn set_shard_key(&mut self, name: &str, key: u32) -> Result<()> {
        let table = self.table(name)?;
        if key as usize > table.pk.len() {
            return Err(invalid(format!("the shard key of table {name:?} is the first {key} columns of a primary key that has {}", table.pk.len())));
        }
        if let Some(column) = table.pk.iter().take(key as usize).map(|i| &table.cols[*i].def).find(|column| !database_protocol::shard::keys(&column.ty)) {
            return Err(invalid(format!("column {:?} of table {name:?} is of type {}, which a shard key cannot be: a row's shard is worked out from its key by the client too, which needs one form for each value", column.name, column.ty.name())));
        }
        self.log_op(OP_SHARD, |w| {
            w.u8(2);
            w.u32(table.id);
            w.varint(u64::from(key));
        });
        Arc::make_mut(&mut self.catalog.shard).keys.insert(table.id, key);
        Ok(())
    }

    /// Fails if a table of the shard is something a table of a sharded
    /// database may not be (`docs/SCALING.md`, section 1): asked after a
    /// change to the tables.
    #[cfg(feature = "cluster")]
    pub fn check_shard_tables(&self) -> Result<()> {
        let key_of = |table: &Table| self.catalog.shard.keys.get(&table.id).map(|key| table.pk.iter().take(*key as usize).map(|i| table.cols[*i].def.name.clone()).collect::<Vec<String>>());
        for table in self.catalog.tables.values() {
            let Some(key) = key_of(table) else { return Err(invalid(format!("table {:?} of a sharded database says neither its shard key nor that it is a reference table", table.name))) };
            let refused = |why: String| Err(invalid(format!("table {:?} of a sharded database {why}", table.name)));
            if table.volatile {
                return refused("may not be volatile: what a transaction across shards writes is made from each shard's log".into());
            }
            let counted = table.cols.iter().filter(|column| !column.dropped && column.def.auto_increment).map(|column| &column.def.name);
            if key.is_empty() {
                if let Some(column) = counted.clone().next() {
                    return refused(format!("is a reference table, and its column {column:?} is dealt by a counter: each shard would deal its own numbers, and the table has to be the same on every shard"));
                }
            }
            if let Some(column) = counted.clone().find(|column| key.contains(column)) {
                return refused(format!("has column {column:?} of its shard key dealt by a counter: a row's shard has to be known to whoever sends the row, so its key is given with it"));
            }
            for index in table.indexes.iter().filter(|index| index.def.unique) {
                let columns = crate::catalog::plain_columns(&index.def).unwrap_or_default();
                if !key.iter().all(|column| columns.contains(column)) {
                    return refused(format!("has the unique index {:?} without its shard key: two rows that agree on it could be in two shards, and no shard would see both", index.def.name));
                }
            }
            for fk in &table.foreign_keys {
                let Some(parent) = self.catalog.tables.get(fk.ref_table.as_str()) else { continue };
                let Some(theirs) = key_of(parent) else { continue };
                // A reference table is on every shard. A table that is
                // split has the row a child points at on the child's
                // shard only if both are split by the same key, and the
                // foreign key holds it.
                let same = !key.is_empty() && theirs.len() == key.len() && theirs.iter().zip(&key).all(|(their, own)| fk.ref_columns.iter().position(|column| column == their).is_some_and(|at| fk.columns.get(at) == Some(own)));
                if !theirs.is_empty() && !same {
                    return refused(format!("has the foreign key {:?} to rows that may be in another shard: a table may point at a reference table, or at a table split by the same key with that key among the foreign key's columns", fk.name));
                }
            }
        }
        Ok(())
    }

    /// Says which version of its database's shard map the shard is at.
    #[cfg(feature = "cluster")]
    pub fn set_map(&mut self, version: u64) {
        self.log_op(OP_SHARD, |w| {
            w.u8(3);
            w.varint(version);
        });
        Arc::make_mut(&mut self.catalog.shard).map = version;
    }

    /// Fails if a row of this table with these values is another
    /// shard's: its shard key's hash does not end in this shard's bits.
    #[cfg(feature = "cluster")]
    fn own(&self, table: &Table, values: &[Value]) -> Result<()> {
        let shard = &self.catalog.shard;
        let Some(key) = shard.keys.get(&table.id).filter(|key| **key > 0 && self.logging) else { return Ok(()) };
        let key: Vec<Value> = table.pk.iter().take(*key as usize).map(|i| values[*i].clone()).collect();
        if !database_protocol::shard::holds(shard.number, shard.bits, database_protocol::shard::hash(&key)) {
            return Err(Error::db(ErrorCode::WrongShard, format!("a row of table {:?} with this shard key is not shard {}'s, by version {} of the map", table.name, shard.number, shard.map)));
        }
        Ok(())
    }

    /// Records the shard's vote on the entry at `position` of its
    /// database's order, which sets aside what the vote names. Every
    /// entry up to `settled` has its outcome on every shard it touched:
    /// what this one kept of theirs is let go of.
    #[cfg(feature = "cluster")]
    pub fn vote(&mut self, position: u64, settled: u64, vote: crate::aside::Vote) -> Result<()> {
        if position <= self.catalog.shard.ran {
            return Err(invalid(format!("the entry at {position} of the order was run already: the last was at {}", self.catalog.shard.ran)));
        }
        self.log_op(OP_VOTE, |w| {
            w.varint(position);
            w.varint(settled);
            vote.put(w);
        });
        Arc::make_mut(&mut self.catalog.shard).voted(position, settled, vote);
        Ok(())
    }

    /// Records the outcome of the entry at `position`, which the shard
    /// voted on, and returns the vote. If the entry committed, the
    /// writes the vote holds are made: on rows nobody has written since
    /// it was cast, since they were set aside.
    #[cfg(feature = "cluster")]
    pub fn outcome(&mut self, position: u64, commit: bool) -> Result<Arc<crate::aside::Vote>> {
        let Some(vote) = Arc::make_mut(&mut self.catalog.shard).decide(position, commit) else {
            return Err(invalid(format!("this shard has no vote on the entry at {position} of the order waiting for its outcome")));
        };
        self.log_op(OP_OUTCOME, |w| {
            w.varint(position);
            w.bool(commit);
        });
        if commit {
            let logging = std::mem::replace(&mut self.logging, false);
            let made = self.replay(&vote.writes);
            self.logging = logging;
            made?;
        }
        Ok(vote)
    }

    fn table(&self, name: &str) -> Result<Arc<Table>> {
        Ok(self.catalog.table(name)?.clone())
    }

    /// Has the statements from here on run as a role of the database, or
    /// with `None` as its owner. The role is the one this transaction's
    /// catalog holds: its rights as of the version the transaction is on.
    /// A role the catalog does not hold is one that was dropped, and
    /// runs with no rights at all.
    pub fn set_role(&mut self, name: Option<&str>) {
        self.role = name.map(|name| catalog::role_in(&self.catalog, name));
    }

    /// The role the statements run as.
    pub fn role(&self) -> Option<&Arc<Role>> {
        self.role.as_ref()
    }

    /// Fails unless whoever the statement runs as may do this to the
    /// table.
    fn need(&self, table: &str, rights: Rights) -> Result<()> {
        match &self.role {
            Some(role) => role.need(table, rights),
            None => Ok(()),
        }
    }

    /// `need`, of a table that the statement did not name and its role
    /// may not know of: one that points at the statement's own. A role
    /// that holds no right on such a table is refused without its name,
    /// since a table's definition does not say which tables point at it.
    fn need_of_another(&self, table: &str, rights: Rights) -> Result<()> {
        match &self.role {
            Some(role) if role.rights_on(table).is_empty() => Err(Error::db(
                ErrorCode::AccessDenied,
                format!("role {:?} may not do this: it reaches another table, which the role has no right on", role.name),
            )),
            _ => self.need(table, rights),
        }
    }

    /// Fails unless the role may do what deleting rows of `table` can
    /// come to: delete the rows of tables that go with them, clear the
    /// pointers of those that stay, or be told that rows of a table
    /// forbid it. Asked of the tables as they are defined, before a row
    /// is looked at: whether a delete is allowed does not depend on
    /// which rows it finds.
    fn need_to_delete(&self, table: &str, seen: &mut Vec<String>) -> Result<()> {
        if self.role.is_none() || seen.iter().any(|t| t == table) {
            return Ok(());
        }
        // The first is the statement's own table; the rest are reached.
        if seen.is_empty() {
            self.need(table, Rights::DELETE)?;
        } else {
            self.need_of_another(table, Rights::DELETE)?;
        }
        seen.push(table.to_string());
        for (child, fks) in self.catalog.children_of(table) {
            for fk in &fks {
                match fk.on_delete {
                    OnDelete::Cascade => self.need_to_delete(&child.name, seen)?,
                    OnDelete::SetNull => self.need_of_another(&child.name, Rights::UPDATE)?,
                    // A refusal says the child holds rows that point here.
                    OnDelete::Restrict if child.name != table => self.need_of_another(&child.name, Rights::READ)?,
                    OnDelete::Restrict => {}
                }
            }
        }
        Ok(())
    }

    /// The table's entry in this transaction's catalog, to change.
    fn table_mut(&mut self, name: &str) -> &mut Table {
        Arc::make_mut(self.catalog.tables.get_mut(name).expect("the table was just read"))
    }

    /// Gives an index of a table another root: for whoever rebuilt the
    /// index's tree beside the writers and now takes its place.
    pub(crate) fn set_index_root(&mut self, name: &str, index: usize, root: PageId) -> Result<()> {
        self.table(name)?;
        self.table_mut(name).index_roots[index] = root;
        Ok(())
    }

    // ------------------------------------------------------ row changes

    /// Takes a row's part out of summary index `i`, whose tree is at
    /// `root`, and counts its new part in: returns where the tree is now.
    fn count_in_summary(&mut self, table: &Table, i: usize, root: PageId, was: Option<&summary::Part>, now: Option<&summary::Part>, pk: &[u8]) -> Result<PageId> {
        let specs = summary::specs(table, i)?;
        let mut space = summary::InTree { pages: &mut self.writer, root };
        summary::change(&mut space, &table.indexes[i].def.name, &specs, was, now, pk)?;
        Ok(space.root)
    }

    /// Stores a new row. `values` holds one value per stored column, of
    /// the column's type, and breaks no constraint.
    pub fn apply_insert(&mut self, name: &str, values: &[Value]) -> Result<Vec<u8>> {
        let stored = Row::from_values(values);
        let pk = pk_of(&*self.table(name)?, values)?;
        self.apply_insert_row(name, values, pk, &stored, None, &[])
    }

    /// Who merges the full-text segments this transaction leaves due.
    fn merging(&self) -> fts::Merging {
        if self.writer.leaves_beside() {
            fts::Merging::Beside
        } else {
            fts::Merging::AtOnce
        }
    }

    /// `apply_insert` for a row already made of its values, and its
    /// primary key. `stored` is what the log records of the row: the
    /// values it was made of, which `values` may no longer hold where it
    /// took them (`Row::from_values_taking`). `ahead` holds what was cut
    /// of the row's texts before the transaction began, if anything was.
    fn apply_insert_row(&mut self, name: &str, values: &[Value], pk: Vec<u8>, stored: &Row, ahead: Option<fts::RowAhead>, ready: &[Option<&row::Ready>]) -> Result<Vec<u8>> {
        let table = self.table(name)?;
        #[cfg(feature = "cluster")]
        {
            self.own(&table, values)?;
            self.sets(table.id, 0, &pk)?;
        }
        let (entries, words, parts) = {
            let ctx = self.ctx();
            let entries: Vec<Vec<Entry>> = (0..table.indexes.len()).map(|i| index_entries(&ctx, &table, i, stored, &pk)).collect::<Result<_>>()?;
            let mut words = Vec::new();
            for i in (0..table.indexes.len()).filter(|i| is_full_text(&table, *i)) {
                if let Some(w) = fts::words_of_cut(&ctx, &table, i, stored, ahead)? {
                    words.push((i, w));
                }
            }
            let mut parts = Vec::new();
            for i in (0..table.indexes.len()).filter(|i| is_summary(&table, *i)) {
                if let Some(part) = summary_part(&ctx, &table, i, stored)? {
                    parts.push((i, part));
                }
            }
            (entries, words, parts)
        };
        let (mut blobs, mut next_blob) = (table.blobs, table.next_blob);
        let moved = row::fitted(&mut self.writer, stored, btree::max_value(pk.len()), &mut blobs, &mut next_blob, &|i| table.keep_start(i), ready)?;
        let (root, existed) = btree::put(&mut self.writer, table.root, &pk, moved.raw.as_deref().unwrap_or(stored.raw()))?;
        if existed {
            return Err(Error::corrupt(format!("a row of table {name:?} was inserted over another")));
        }
        let mut index_roots = table.index_roots.clone();
        for (i, entries) in entries.iter().enumerate() {
            for entry in entries {
                index_roots[i] = btree::put(&mut self.writer, index_roots[i], &entry.key, &entry.value)?.0;
            }
        }
        for (i, part) in &parts {
            index_roots[*i] = self.count_in_summary(&table, *i, index_roots[*i], None, Some(part), &pk)?;
        }
        let merging = self.merging();
        for (i, words) in &words {
            let (root, left) = fts::add_merging(&mut self.writer, index_roots[*i], &pk, words, merging)?;
            index_roots[*i] = root;
            if left {
                self.writer.note_due();
            }
        }
        if self.logging && !table.volatile {
            self.log.u8(if moved.packed.is_empty() { OP_INSERT } else { OP_INSERT_PACKED });
            self.log.u32(table.id);
            self.log.varint(values.len() as u64);
            // Each column's bytes are its value's, as `codec::put_value`
            // writes it: copied, and not made again. A value packed to be
            // stored is logged packed: the log holds it once more, and
            // the archive once more again.
            debug_assert_eq!(stored.stored(), values.len());
            let mut packed = moved.packed.iter().peekable();
            for i in 0..values.len() {
                let raw = stored.raw_col(i).expect("a row has a column for each of its values");
                match packed.next_if(|(at, _)| *at == i) {
                    Some((_, bytes)) => {
                        let (tag, payload) = row::blob_payload(raw).expect("a packed value is of a kind the blob tree holds");
                        self.log.u8(PACKED);
                        self.log.u8(tag);
                        self.log.varint(payload.len() as u64);
                        self.log.bytes(bytes);
                    }
                    None => self.log.buf.extend_from_slice(raw),
                }
            }
        }
        let serial_cols: Vec<usize> = (0..table.cols.len()).filter(|i| table.cols[*i].def.auto_increment).collect();
        drop(table);
        let t = self.table_mut(name);
        t.root = root;
        t.blobs = blobs;
        t.next_blob = next_blob;
        t.rows += 1;
        t.index_roots = index_roots;
        for i in serial_cols {
            if let Value::Int(n) = values[i] {
                t.serials[i] = t.serials[i].max(n.saturating_add(1));
            }
        }
        Ok(pk)
    }

    /// The row `old` with `changes` made: the changed values, and the
    /// stored bytes of the rest, large values still where they were.
    fn changed_row(table: &Table, old: &Row, changes: &[(usize, Value)]) -> Row {
        Row::build(table.cols.len(), |i, out| {
            match changes.iter().rev().find(|(c, _)| *c == i) {
                Some((_, value)) => codec::put_value(out, value),
                None => match old.raw_col(i) {
                    Some(raw) => out.buf.extend_from_slice(raw),
                    None => codec::put_value(out, &table.cols[i].fill),
                },
            }
        })
    }

    /// Changes columns of the row with primary key `pk`.
    pub fn apply_update(&mut self, name: &str, pk: &[u8], changes: &[(usize, Value)]) -> Result<()> {
        let table = self.table(name)?;
        let old = fetch(&self.ctx(), &table, pk)?.ok_or_else(|| {
            Error::corrupt(format!(
                "a row of table {name:?} vanished before its update"
            ))
        })?;
        let new = Self::changed_row(&table, &old, changes);
        self.apply_update_rows(name, pk, changes, &old, &new)
    }

    /// `apply_update` for a row already read (`old`) and already made of
    /// its changes (`new`).
    fn apply_update_rows(
        &mut self,
        name: &str,
        pk: &[u8],
        changes: &[(usize, Value)],
        old: &Row,
        new: &Row,
    ) -> Result<()> {
        let table = self.table(name)?;
        #[cfg(feature = "cluster")]
        self.sets(table.id, 0, pk)?;
        // Only the indexes that read a changed column can change.
        let touched: Vec<usize> = (0..table.indexes.len()).filter(|i| table.indexes[*i].reads.iter().any(|c| changes.iter().any(|(ch, _)| ch == c))).collect();
        let (before, after, reworded, recounted) = {
            let ctx = self.ctx();
            let mut before = Vec::new();
            let mut after = Vec::new();
            let mut reworded = Vec::new();
            let mut recounted = Vec::new();
            for i in &touched {
                before.push(index_entries(&ctx, &table, *i, old, pk)?);
                after.push(index_entries(&ctx, &table, *i, new, pk)?);
                if is_summary(&table, *i) {
                    // A row that adds the same to the same groups as it
                    // did leaves the index as it is.
                    let was = summary_part(&ctx, &table, *i, old)?;
                    // Where no column its keys or filter read changed, the
                    // row is in the groups it was in: only what it gives
                    // the totals is made again.
                    let regrouped = table.indexes[*i].group_reads.iter().any(|c| changes.iter().any(|(ch, _)| ch == c));
                    let now = match &was {
                        Some(part) if !regrouped => Some(summary::Part { groups: part.groups.clone(), values: summary::values_of(&ctx, &table, *i, &summary::specs(&table, *i)?, new)? }),
                        None if !regrouped => None,
                        _ => summary_part(&ctx, &table, *i, new)?,
                    };
                    let same = match (&was, &now) {
                        (Some(a), Some(b)) => a.same_as(b),
                        (None, None) => true,
                        _ => false,
                    };
                    if !same {
                        recounted.push((*i, was, now));
                    }
                }
                if is_full_text(&table, *i) {
                    // Written again with the words it had, a row stays
                    // as it is in the index.
                    let was = fts::words_of(&ctx, &table, *i, old)?;
                    let now = fts::words_of(&ctx, &table, *i, new)?;
                    if was != now {
                        reworded.push((*i, now));
                    }
                }
            }
            (before, after, reworded, recounted)
        };
        let (mut blobs, mut next_blob) = (table.blobs, table.next_blob);
        for (i, _) in changes {
            if let Some(b) = old.blob(*i) {
                blobs = blob::free(&mut self.writer, blobs, b.id, b.stored())?;
            }
        }
        let moved = row::fitted(&mut self.writer, new, btree::max_value(pk.len()), &mut blobs, &mut next_blob, &|i| table.keep_start(i), &[])?;
        let root = btree::put(&mut self.writer, table.root, pk, moved.raw.as_deref().unwrap_or(new.raw()))?.0;
        let mut index_roots = table.index_roots.clone();
        for ((i, before), after) in touched.iter().zip(&before).zip(&after) {
            for entry in before {
                if !after.iter().any(|a| a.key == entry.key && a.value == entry.value) {
                    index_roots[*i] = btree::delete(&mut self.writer, index_roots[*i], &entry.key)?.0;
                }
            }
            for entry in after {
                if !before.iter().any(|b| b.key == entry.key && b.value == entry.value) {
                    index_roots[*i] = btree::put(&mut self.writer, index_roots[*i], &entry.key, &entry.value)?.0;
                }
            }
        }
        for (i, was, now) in &recounted {
            index_roots[*i] = self.count_in_summary(&table, *i, index_roots[*i], was.as_ref(), now.as_ref(), pk)?;
        }
        let merging = self.merging();
        for (i, words) in &reworded {
            let (mut root, mut left) = fts::remove_merging(&mut self.writer, index_roots[*i], pk, merging)?;
            if let Some(words) = words {
                let added = fts::add_merging(&mut self.writer, root, pk, words, merging)?;
                root = added.0;
                left |= added.1;
            }
            index_roots[*i] = root;
            if left {
                self.writer.note_due();
            }
        }
        if self.logging && !table.volatile {
            self.log.u8(OP_UPDATE);
            self.log.u32(table.id);
            self.log.bytes(pk);
            self.log.varint(changes.len() as u64);
            for (i, value) in changes {
                self.log.varint(*i as u64);
                codec::put_value(&mut self.log, value);
            }
        }
        let serials: Vec<(usize, i64)> = changes.iter().filter_map(|(i, v)| match v {
            Value::Int(n) if table.cols[*i].def.auto_increment => Some((*i, *n)),
            _ => None,
        }).collect();
        drop(table);
        let t = self.table_mut(name);
        t.root = root;
        t.blobs = blobs;
        t.next_blob = next_blob;
        t.index_roots = index_roots;
        for (i, n) in serials {
            t.serials[i] = t.serials[i].max(n.saturating_add(1));
        }
        Ok(())
    }

    /// Removes the row with primary key `pk`, its index entries and its
    /// large values.
    pub fn apply_delete(&mut self, name: &str, pk: &[u8]) -> Result<()> {
        let table = self.table(name)?;
        #[cfg(feature = "cluster")]
        self.sets(table.id, 0, pk)?;
        let old = fetch(&self.ctx(), &table, pk)?.ok_or_else(|| Error::corrupt(format!("a row of table {name:?} vanished before its delete")))?;
        let (entries, parts) = {
            let ctx = self.ctx();
            let entries: Vec<Vec<Entry>> = (0..table.indexes.len()).map(|i| index_entries(&ctx, &table, i, &old, pk)).collect::<Result<_>>()?;
            let mut parts = Vec::new();
            for i in (0..table.indexes.len()).filter(|i| is_summary(&table, *i)) {
                if let Some(part) = summary_part(&ctx, &table, i, &old)? {
                    parts.push((i, part));
                }
            }
            (entries, parts)
        };
        let mut index_roots = table.index_roots.clone();
        for (i, part) in &parts {
            index_roots[*i] = self.count_in_summary(&table, *i, index_roots[*i], Some(part), None, pk)?;
        }
        for (i, entries) in entries.iter().enumerate() {
            for entry in entries {
                index_roots[i] = btree::delete(&mut self.writer, index_roots[i], &entry.key)?.0;
            }
            if is_full_text(&table, i) {
                let merging = self.merging();
                let (root, left) = fts::remove_merging(&mut self.writer, index_roots[i], pk, merging)?;
                index_roots[i] = root;
                if left {
                    self.writer.note_due();
                }
            }
        }
        let mut blobs = table.blobs;
        for b in old.blobs() {
            blobs = blob::free(&mut self.writer, blobs, b.id, b.stored())?;
        }
        let root = btree::delete(&mut self.writer, table.root, pk)?.0;
        if self.logging && !table.volatile {
            self.log.u8(OP_DELETE);
            self.log.u32(table.id);
            self.log.bytes(pk);
        }
        drop(table);
        let t = self.table_mut(name);
        t.root = root;
        t.blobs = blobs;
        t.rows = t.rows.saturating_sub(1);
        t.index_roots = index_roots;
        Ok(())
    }

    // ------------------------------------------------------ constraints

    /// Coerces a value to its column and names the column if it does not
    /// fit.
    fn fit_column(table: &Table, i: usize, value: Value) -> Result<Value> {
        let col = &table.cols[i].def;
        value.coerce(&col.ty).map_err(|e| Error::Db(DbError::new(e.code, format!("column {:?} of {:?}: {}", col.name, table.name, e.message))))
    }

    /// Checks NOT NULL and the table's checks against a row about to be
    /// stored. `changed` limits the checks to those reading these columns.
    fn check_row(&self, table: &Table, values: &Row, changed: Option<&[usize]>) -> Result<()> {
        // The columns checked are those just made of values (all of a new
        // row, the changed ones of an update), so their bytes are whole
        // values and NULL is told from them alone.
        Self::check_not_null(table, changed, |i| match values.is_null(i) {
            Some(null) => null,
            None => table.cols[i].fill.is_null(),
        })?;
        self.check_checks(table, values, changed)
    }

    /// Checks NOT NULL, told by `is_null` whether a column of the row is.
    fn check_not_null(table: &Table, changed: Option<&[usize]>, is_null: impl Fn(usize) -> bool) -> Result<()> {
        for (i, col) in table.cols.iter().enumerate() {
            if col.dropped || col.def.nullable || changed.is_some_and(|c| !c.contains(&i)) {
                continue;
            }
            if is_null(i) {
                return Err(violation(ErrorCode::NotNullViolation, &table.name, &col.def.name, format!("column {:?} of {:?} cannot be null", col.def.name, table.name)));
            }
        }
        Ok(())
    }

    /// Checks the table's checks: `check_row` after NOT NULL.
    fn check_checks(&self, table: &Table, values: &Row, changed: Option<&[usize]>) -> Result<()> {
        if table.checks.is_empty() {
            return Ok(());
        }
        let ctx = self.ctx();
        let frame = [Frame { alias: &table.name, table, row: Some(values) }];
        let scope = row_scope(&frame);
        for check in &table.checks {
            if let Some(changed) = changed {
                let reads = crate::catalog::columns_read(&check.expr);
                if !reads.iter().any(|name| table.by_name.get(name).is_some_and(|i| changed.contains(i))) {
                    continue;
                }
            }
            // A check fails only when it is false: NULL passes, as in SQL.
            if crate::eval::truth(&eval(&ctx, &scope, &check.expr)?)? == Some(false) {
                return Err(violation(ErrorCode::CheckViolation, &table.name, &check.name, format!("a row of {:?} fails the check {:?}", table.name, check.name)));
            }
        }
        Ok(())
    }

    /// Checks that the parents a row's foreign keys name exist.
    fn check_parents(&self, table: &Table, values: &Row, changed: Option<&[usize]>) -> Result<()> {
        let ctx = self.ctx();
        let frame = Frame { alias: &table.name, table, row: Some(values) };
        for fk in &table.foreign_keys {
            let cols: Vec<usize> = fk.columns.iter().map(|c| table.col(c)).collect::<Result<_>>()?;
            if changed.is_some_and(|c| !cols.iter().any(|i| c.contains(i))) {
                continue;
            }
            let key: Vec<Value> = cols.iter().map(|i| frame_value(&ctx, &frame, *i)).collect::<Result<_>>()?;
            if key.iter().any(Value::is_null) {
                continue;
            }
            // Whether the parent holds the key is something the statement
            // is told: its own table apart, that takes the right to read.
            if fk.ref_table != table.name {
                self.need(&fk.ref_table, Rights::READ)?;
            }
            let parent = self.table(&fk.ref_table)?;
            let found = match parent.unique_key(&fk.ref_columns) {
                Some(None) => fetch(&ctx, &parent, &encode_prefix(key.clone(), pk_parts(&parent))?)?.is_some(),
                Some(Some(i)) => {
                    let prefix = encode_prefix(key.clone(), &index_parts(&parent, i))?;
                    #[cfg(feature = "cluster")]
                    ctx.reads(|| crate::aside::Span::table(parent.id))?;
                    let mut cursor = Cursor::new(ctx.pages, parent.index_roots[i]);
                    cursor.seek(&prefix)?;
                    cursor.key().is_some_and(|k| k.starts_with(&prefix))
                }
                None => return Err(Error::corrupt(format!("foreign key {:?} points at no unique key", fk.name))),
            };
            // A row may point at itself.
            let own = fk.ref_table == table.name && {
                let refs: Vec<Value> = fk.ref_columns.iter().map(|c| table.col(c).and_then(|i| frame_value(&ctx, &frame, i))).collect::<Result<_>>()?;
                refs.iter().zip(&key).all(|(a, b)| a.same(b))
            };
            if !found && !own {
                return Err(violation(ErrorCode::ForeignKeyViolation, &table.name, &fk.name, format!("a row of {:?} points at a row of {:?} that does not exist", table.name, fk.ref_table)));
            }
        }
        Ok(())
    }

    /// Refuses a change to a key that rows of another table point at. A
    /// foreign key may name a unique index instead of the primary key, and
    /// those columns, unlike a primary key's, can be updated: not while
    /// something depends on the value they had.
    fn check_children_keep_their_parent(&self, table: &Table, old: &Row, new: &Row, changed: &[usize]) -> Result<()> {
        if changed.is_empty() {
            return Ok(());
        }
        // The tables are looked through where they are, not gathered
        // first: nearly always none points here.
        for child in self.catalog.tables.values() {
            for fk in child.foreign_keys.iter().filter(|fk| fk.ref_table == table.name) {
                let refs: Vec<usize> = fk.ref_columns.iter().map(|c| table.col(c)).collect::<Result<_>>()?;
                if !refs.iter().any(|i| changed.contains(i)) {
                    continue;
                }
                let ctx = self.ctx();
                let values = |row: &Row| -> Result<Vec<Value>> {
                    let frame = Frame { alias: &table.name, table, row: Some(row) };
                    refs.iter().map(|i| frame_value(&ctx, &frame, *i)).collect()
                };
                let (was, now) = (values(old)?, values(new)?);
                if was.iter().any(Value::is_null) || was.iter().zip(&now).all(|(a, b)| a.same(b)) {
                    continue;
                }
                // A refusal says the child holds rows that point here.
                if child.name != table.name {
                    self.need_of_another(&child.name, Rights::READ)?;
                }
                if !self.children_pointing_at(child, fk, &[was])?.is_empty() {
                    return Err(violation(
                        ErrorCode::ForeignKeyViolation,
                        &table.name,
                        &fk.name,
                        format!("a row of {:?} is still pointed at by rows of {:?}, so its key cannot change", table.name, child.name),
                    ));
                }
            }
        }
        Ok(())
    }

    /// The unique index a row would break, and the row that holds the
    /// key. `only` limits the search to some indexes.
    fn find_conflict<'t>(&self, table: &'t Table, values: &Row, pk: &[u8], only: Option<&[usize]>) -> Result<Option<(&'t str, Vec<u8>)>> {
        let ctx = self.ctx();
        for i in 0..table.indexes.len() {
            if !table.indexes[i].def.unique || only.is_some_and(|o| !o.contains(&i)) {
                continue;
            }
            for entry in index_entries(&ctx, table, i, values, pk)? {
                if let Some(holder) = unique_holder(&ctx, table, i, &entry, pk)? {
                    return Ok(Some((&table.indexes[i].def.name, holder)));
                }
            }
        }
        Ok(None)
    }

    fn unique_error(table: &Table, index: &str) -> Error {
        violation(ErrorCode::UniqueViolation, &table.name, index, format!("a row of {:?} with this key already exists", table.name))
    }

    /// Validates and applies a change to one row, and returns the row as
    /// it now is. `old` is the row as it was, if the caller has it at
    /// hand: it is read otherwise.
    fn update_row(&mut self, name: &str, pk: &[u8], changes: Vec<(usize, Value)>, old: Option<&Row>) -> Result<Row> {
        let table = self.table(name)?;
        let read;
        let old = match old {
            Some(old) => old,
            None => {
                read = fetch(&self.ctx(), &table, pk)?.ok_or_else(|| {
                    Error::corrupt(format!(
                        "a row of table {name:?} vanished before its update"
                    ))
                })?;
                &read
            }
        };
        let mut fitted = Vec::with_capacity(changes.len());
        for (i, value) in changes {
            let value = Self::fit_column(&table, i, value)?;
            if table.pk.contains(&i) {
                let current = frame_value(&self.ctx(), &Frame { alias: name, table: &table, row: Some(old) }, i)?;
                if !current.same(&value) {
                    return Err(invalid(format!("column {:?} is part of the primary key of {name:?} and cannot be changed: delete the row and insert it again", table.cols[i].def.name)));
                }
                continue;
            }
            fitted.push((i, value));
        }
        let changed: Vec<usize> = fitted.iter().map(|(i, _)| *i).collect();
        let new = Self::changed_row(&table, old, &fitted);
        self.check_row(&table, &new, Some(&changed))?;
        let touched: Vec<usize> = (0..table.indexes.len()).filter(|i| table.indexes[*i].reads.iter().any(|c| changed.contains(c))).collect();
        if let Some((index, _)) = self.find_conflict(&table, &new, pk, Some(&touched))? {
            return Err(Self::unique_error(&table, index));
        }
        self.check_parents(&table, &new, Some(&changed))?;
        self.check_children_keep_their_parent(&table, old, &new, &changed)?;
        self.apply_update_rows(name, pk, &fitted, old, &new)?;
        Ok(new)
    }

    /// Deletes rows and then deals with the rows that pointed at them:
    /// deleting them too, clearing their pointers, or refusing.
    fn delete_rows(&mut self, name: &str, pks: &[Vec<u8>]) -> Result<u64> {
        let table = self.table(name)?;
        let children = self.catalog.children_of(name);
        // Per foreign key pointing here: the key values of each deleted row.
        let mut orphaned: Vec<Vec<Vec<Value>>> = children.iter().flat_map(|(_, fks)| fks.iter().map(|_| Vec::new())).collect();
        let mut deleted = 0;
        for pk in pks {
            let Some(old) = fetch(&self.ctx(), &table, pk)? else { continue };
            {
                let ctx = self.ctx();
                let frame = Frame { alias: name, table: &table, row: Some(&old) };
                let mut n = 0;
                for (_, fks) in &children {
                    for fk in fks {
                        let key: Vec<Value> = fk.ref_columns.iter().map(|c| table.col(c).and_then(|i| frame_value(&ctx, &frame, i))).collect::<Result<_>>()?;
                        if !key.iter().any(Value::is_null) {
                            orphaned[n].push(key);
                        }
                        n += 1;
                    }
                }
            }
            self.apply_delete(name, pk)?;
            deleted += 1;
        }
        let mut n = 0;
        for (child, fks) in &children {
            for fk in fks {
                let keys = std::mem::take(&mut orphaned[n]);
                n += 1;
                if keys.is_empty() {
                    continue;
                }
                // The child's table may have changed above: read it anew.
                let child = self.table(&child.name)?;
                let found = self.children_pointing_at(&child, fk, &keys)?;
                if found.is_empty() {
                    continue;
                }
                match fk.on_delete {
                    OnDelete::Restrict => {
                        return Err(violation(ErrorCode::ForeignKeyViolation, name, &fk.name, format!("a row of {name:?} is still pointed at by rows of {:?}", child.name)));
                    }
                    OnDelete::Cascade => {
                        self.delete_rows(&child.name, &found)?;
                    }
                    OnDelete::SetNull => {
                        let cols: Vec<usize> = fk.columns.iter().map(|c| child.col(c)).collect::<Result<_>>()?;
                        for pk in found {
                            let current = self.table(&child.name)?;
                            if fetch(&self.ctx(), &current, &pk)?.is_some() {
                                self.apply_update(&child.name, &pk, &cols.iter().map(|i| (*i, Value::Null)).collect::<Vec<_>>())?;
                            }
                        }
                    }
                }
            }
        }
        Ok(deleted)
    }

    /// The primary keys of `child`'s rows whose foreign key holds one of
    /// `keys`: through an index that starts with the key's columns if
    /// there is one, by reading the whole table otherwise.
    fn children_pointing_at(&self, child: &Table, fk: &ForeignKey, keys: &[Vec<Value>]) -> Result<Vec<Vec<u8>>> {
        let ctx = self.ctx();
        #[cfg(feature = "cluster")]
        ctx.reads(|| crate::aside::Span::table(child.id))?;
        let mut found = Vec::new();
        let index = (0..child.indexes.len()).find(|i| {
            let def = &child.indexes[*i].def;
            matches!(def.kind, IndexKind::Ordered) && def.filter.is_none() && def.keys.len() >= fk.columns.len() && plain_columns(&IndexDef { keys: def.keys[..fk.columns.len()].to_vec(), ..def.clone() }).is_some_and(|c| c == fk.columns) && def.keys[..fk.columns.len()].iter().all(|k| !k.desc)
        });
        let pk_prefix = fk.columns.len() <= child.pk.len() && fk.columns.iter().zip(&child.pk).all(|(c, i)| child.cols[*i].def.name == *c);
        if pk_prefix {
            for key in keys {
                let prefix = encode_prefix(key.clone(), pk_parts(child))?;
                let mut cursor = Cursor::new(ctx.pages, child.root);
                cursor.seek(&prefix)?;
                while let Some(k) = cursor.key() {
                    if !k.starts_with(&prefix) {
                        break;
                    }
                    found.push(k.to_vec());
                    cursor.next()?;
                }
            }
        } else if let Some(i) = index {
            for key in keys {
                let prefix = encode_prefix(key.clone(), &index_parts(child, i))?;
                let mut cursor = Cursor::new(ctx.pages, child.index_roots[i]);
                cursor.seek(&prefix)?;
                while let (Some(k), Some(v)) = (cursor.key(), cursor.value()) {
                    if !k.starts_with(&prefix) {
                        break;
                    }
                    found.push(entry_pk(k, v)?.to_vec());
                    cursor.next()?;
                }
            }
        } else {
            let cols: Vec<usize> = fk.columns.iter().map(|c| child.col(c)).collect::<Result<_>>()?;
            let mut cursor = Cursor::new(ctx.pages, child.root);
            cursor.first()?;
            let mut n = 0u32;
            while let (Some(k), Some(v)) = (cursor.key(), cursor.value()) {
                let row = Row::parse(v.to_vec())?;
                let frame = Frame { alias: &child.name, table: child, row: Some(&row) };
                let values: Vec<Value> = cols.iter().map(|i| frame_value(&ctx, &frame, *i)).collect::<Result<_>>()?;
                if keys.iter().any(|key| key.iter().zip(&values).all(|(a, b)| a.same(b))) {
                    found.push(k.to_vec());
                }
                n += 1;
                if n % 256 == 0 {
                    ctx.check_deadline()?;
                }
                cursor.next()?;
            }
        }
        found.sort_unstable();
        found.dedup();
        Ok(found)
    }

    // ------------------------------------------------------- statements

    pub fn insert(&mut self, ins: &Insert) -> Result<RowSet> {
        self.insert_ahead(ins, Ahead::default())
    }

    /// `insert`, for an insert of which some was made before the
    /// transaction began: see `Ahead`.
    pub fn insert_ahead(&mut self, ins: &Insert, ahead: Ahead) -> Result<RowSet> {
        match &ins.source {
            InsertSource::Values(rows) => self.insert_rows(ins, Given::Listed(rows), ahead),
            InsertSource::Query(q) => {
                let rows = exec::query(&self.ctx(), q, &Scope::default())?.rows;
                self.insert_rows(ins, Given::Queried(rows), ahead)
            }
        }
    }

    /// `insert_ahead`, for an insert that is the caller's to take apart:
    /// the JSON values its rows give as they are, by far the costliest
    /// values to copy, are moved into the rows stored and not copied, and
    /// put back in their stored form once each row is done with, for the
    /// insert's owner to let go of when it likes (after its turn to
    /// write). Should the insert fail, some may be left NULL: the insert
    /// is not for running again.
    pub fn insert_taking(&mut self, ins: &mut Insert, ahead: Ahead) -> Result<RowSet> {
        let InsertSource::Values(rows) = &mut ins.source else { return self.insert_ahead(ins, ahead) };
        let mut rows = std::mem::take(rows);
        let outcome = self.insert_rows(ins, Given::Taken(&mut rows), ahead);
        ins.source = InsertSource::Values(rows);
        outcome
    }

    /// `insert_ahead`, with the insert's rows as `given` holds them: the
    /// insert's own source is not read.
    fn insert_rows(&mut self, ins: &Insert, mut given: Given, ahead: Ahead) -> Result<RowSet> {
        // An insert that turns into an update changes a row there is, by
        // what that row holds; one that returns the row shows what the
        // table gave it. Each takes the right for what it does.
        let mut needed = Rights::INSERT;
        if matches!(ins.on_conflict, OnConflict::DoUpdate { .. }) {
            needed = needed | Rights::UPDATE | Rights::READ;
        }
        if !ins.returning.is_empty() {
            needed = needed | Rights::READ;
        }
        self.need(&ins.table, needed)?;
        let table = self.table(&ins.table)?;
        let mut targets = Vec::with_capacity(ins.columns.len());
        for name in &ins.columns {
            let i = table.col(name)?;
            if targets.contains(&i) {
                return Err(invalid(format!("column {name:?} is given twice")));
            }
            targets.push(i);
        }
        let count = given.len();
        let returning = returned(&table, &ins.returning);
        // Whether a row's values are read once the row is made of them:
        // by an upsert's update, and by what the insert returns. Where
        // not, the row takes the costly ones instead of a copy of each.
        let keep_values = matches!(ins.on_conflict, OnConflict::DoUpdate { .. }) || !returning.is_empty();
        let columns: Vec<String> = returning.iter().map(|s| s.name.clone()).collect();
        let mut out = Vec::new();
        let mut affected = 0;
        for n in 0..count {
            if n % 64 == 63 {
                self.ctx().check_deadline()?;
            }
            // Re-read the table: each row changes its counters and roots.
            let table = self.table(&ins.table)?;
            let row_given = given.row(&self.ctx(), n)?;
            if row_given.len() != targets.len() {
                return Err(invalid(format!("a row of {} values for {} columns", row_given.len(), targets.len())));
            }
            let mut values = vec![Value::Null; table.cols.len()];
            let mut set = vec![false; table.cols.len()];
            for (i, value) in targets.iter().zip(row_given) {
                values[*i] = Self::fit_column(&table, *i, value)?;
                set[*i] = true;
            }
            for (i, col) in table.cols.iter().enumerate() {
                if set[i] || col.dropped {
                    continue;
                }
                values[i] = if col.def.auto_increment {
                    let own = self.created.contains(&table.id);
                    #[cfg(feature = "cluster")]
                    let shard = self.catalog.shard.clone();
                    Value::Int(self.tape.serial(table.serials[i], |floor| {
                        #[cfg(not(feature = "cluster"))]
                        let number = self.writer.next_serial(table.id, i, floor, own);
                        // A shard deals the numbers of its own stride:
                        // the counter is asked again from the next of
                        // them for as long as it gives another.
                        #[cfg(feature = "cluster")]
                        let number = {
                            let mut number = self.writer.next_serial(table.id, i, shard.dealt_from(floor), own);
                            while shard.dealt_from(number) != number {
                                number = self.writer.next_serial(table.id, i, shard.dealt_from(number), own);
                            }
                            number
                        };
                        number
                    }))
                } else if let Some(default) = &col.def.default {
                    Self::fit_column(&table, i, eval(&self.ctx(), &Scope::default(), default)?)?
                } else {
                    Value::Null
                };
            }
            // What was made ready of the documents the row gives, by the
            // column each is the value of.
            let mut ready: Vec<Option<&row::Ready>> = Vec::new();
            if let Some(documents) = ahead.documents.filter(|_| given.listed(n).is_some()) {
                ready = vec![None; table.cols.len()];
                for (place, &i) in targets.iter().enumerate() {
                    if matches!(values[i], Value::Json(_)) {
                        ready[i] = documents.get(n, place);
                    }
                }
            }
            // The row as it would be stored, made when something needs
            // it: an upsert that finds its row checks the values alone
            // where the table has no checks, and stores something else.
            // Made once: unless the values are kept, it takes some.
            let mut proposed = None;
            let made = |proposed: &mut Option<Row>, values: &mut Vec<Value>| -> Row {
                proposed.take().unwrap_or_else(|| Row::from_values_ready(values, &ready, !keep_values))
            };
            // Done with the row, stored or not, what was taken of the
            // insert goes back to it (`Given::give_back`).
            'row: {
                // NOT NULL as `check_row` checks it: a value is NULL exactly
                // where its stored bytes are.
                Self::check_not_null(&table, None, |i| values[i].is_null())?;
                // Before the row is made, which may take a key's value. Of
                // values fitted to their columns, as these are, it fails for
                // none.
                let pk = pk_of(&table, &values)?;
                if !table.checks.is_empty() {
                    let row = made(&mut proposed, &mut values);
                    self.check_checks(&table, &row, None)?;
                    proposed = Some(row);
                }

                // Which unique key, if any, the row would break. The row
                // that holds its primary key is kept: an upsert reads it.
                let mut held = fetch(&self.ctx(), &table, &pk)?;
                let conflict = if held.is_some() {
                    Some((PRIMARY, pk.clone()))
                } else {
                    let row = made(&mut proposed, &mut values);
                    let conflict = self.find_conflict(&table, &row, &pk, None)?;
                    proposed = Some(row);
                    conflict
                };
                let existing = match (&ins.on_conflict, conflict) {
                    (_, None) => None,
                    (OnConflict::Error, Some((index, _))) => return Err(Self::unique_error(&table, index)),
                    (OnConflict::DoNothing { target: None }, Some(_)) => break 'row,
                    (OnConflict::DoNothing { target: Some(target) }, Some((index, _))) | (OnConflict::DoUpdate { target, .. }, Some((index, _))) if *target != index => {
                        // It breaks another key. Does it break the named one
                        // too? That one decides.
                        let row = made(&mut proposed, &mut values);
                        let named = self.conflict_on(&table, &row, &pk, target)?;
                        proposed = Some(row);
                        match (named, &ins.on_conflict) {
                            (None, _) => return Err(Self::unique_error(&table, index)),
                            (Some(_), OnConflict::DoNothing { .. }) => break 'row,
                            (Some(holder), _) => Some(holder),
                        }
                    }
                    (OnConflict::DoNothing { .. }, Some(_)) => break 'row,
                    (OnConflict::DoUpdate { .. }, Some((_, holder))) => Some(holder),
                };

                // The row as written, and as it was before if it was there.
                let (stored, old) = match existing {
                    None => {
                        let proposed = made(&mut proposed, &mut values);
                        self.check_parents(&table, &proposed, None)?;
                        self.apply_insert_row(&ins.table, &values, pk, &proposed, ahead.words.zip(given.listed(n)).and_then(|(words, row)| words.row(row, n)), &ready)?;
                        (proposed, None)
                    }
                    Some(holder) => {
                        let OnConflict::DoUpdate { set, filter, .. } = &ins.on_conflict else { unreachable!() };
                        let current = match held.take() {
                            Some(row) if holder == pk => row,
                            _ => fetch(&self.ctx(), &table, &holder)?.ok_or_else(|| {
                                Error::corrupt("a unique index points at a row that is not there")
                            })?,
                        };
                        let changes = {
                            let ctx = self.ctx();
                            let frame = [Frame { alias: &table.name, table: &table, row: Some(&current) }];
                            let scope = Scope { frames: &frame, excluded: Some(&values), ..Scope::default() };
                            if let Some(filter) = filter {
                                if !holds(&ctx, &scope, filter)? {
                                    break 'row;
                                }
                            }
                            let mut assignments = Assignments::new();
                            set.iter().map(|a| Ok((table.col(&a.column)?, assignments.eval(&ctx, &scope, &a.value)?))).collect::<Result<Vec<_>>>()?
                        };
                        let new = self.update_row(&ins.table, &holder, changes, Some(&current))?;
                        (new, Some(current))
                    }
                };
                affected += 1;
                if !returning.is_empty() {
                    // Read from the row as it was made, not from the tree
                    // again. The table is read anew: its large values moved.
                    let table = self.table(&ins.table)?;
                    let ctx = self.ctx();
                    let frame = [Frame { alias: &table.name, table: &table, row: Some(&stored) }];
                    let scope = Scope { frames: &frame, old: old.as_ref(), excluded: Some(&values), ..Scope::default() };
                    out.push(returning.iter().map(|s| eval(&ctx, &scope, &s.expr)).collect::<Result<Vec<_>>>()?);
                }
                proposed = Some(stored);
            }
            given.give_back(n, &targets, &mut values, proposed.as_mut());
        }
        Ok(RowSet { columns, rows: out, affected, total: None })
    }

    /// The row holding `values`' key in the named unique index.
    fn conflict_on(&self, table: &Table, proposed: &Row, pk: &[u8], target: &str) -> Result<Option<Vec<u8>>> {
        if target == PRIMARY {
            return Ok(fetch(&self.ctx(), table, pk)?.map(|_| pk.to_vec()));
        }
        let i = table.index(target)?;
        if !table.indexes[i].def.unique {
            return Err(invalid(format!("index {target:?} is not unique, so nothing can conflict with it")));
        }
        // The proposed row is not stored, so whoever holds its key is in
        // its way, the row with its own primary key included.
        let _ = pk;
        Ok(self.find_conflict(table, proposed, &[], Some(&[i]))?.map(|(_, holder)| holder))
    }

    /// The rows a query names for an update or delete, each once, in the
    /// query's order and within its limit, with whatever `per_row`
    /// computes from the scope the row was found in.
    fn targets<T>(&self, q: &Query, per_row: &mut dyn FnMut(&Ctx, &Scope, &exec::Hit) -> Result<T>) -> Result<Vec<(Vec<u8>, T)>> {
        if q.is_aggregate() || q.unnest.is_some() || q.distinct {
            return Err(invalid("the rows of an update or delete cannot be grouped or repeated"));
        }
        if let Access::Index { index, .. } = &q.access {
            let table = self.table(&q.table)?;
            if table.index(index).is_ok_and(|i| is_summary(&table, i)) {
                return Err(invalid(format!("index {index:?} is a summary index: its rows are groups, and an update or delete finds rows")));
            }
        }
        let ctx = self.ctx();
        let wanted = q.limit.map(|l| q.offset.saturating_add(l));
        let mut seen: HashSet<Vec<u8>> = HashSet::new();
        let mut found: Vec<(Vec<Value>, Vec<u8>, T)> = Vec::new();
        let stopped = Cell::new(false);
        for_each_match(&ctx, q, &Scope::default(), &stopped, &mut |scope, hit| {
            if !seen.insert(hit.pk.to_vec()) {
                return Ok(true);
            }
            let keys = q.order_by.iter().map(|o| eval(&ctx, scope, &o.expr)).collect::<Result<Vec<_>>>()?;
            found.push((keys, hit.pk.to_vec(), per_row(&ctx, scope, hit)?));
            Ok(!q.order_by.is_empty() || wanted.is_none_or(|w| (found.len() as u64) < w))
        })?;
        let (offset, limit) = (q.offset as usize, q.limit.unwrap_or(u64::MAX) as usize);
        if q.order_by.is_empty() {
            return Ok(found.into_iter().skip(offset).take(limit).map(|(_, pk, t)| (pk, t)).collect());
        }
        // Sorted by place, so that the sort is compiled once and not once
        // for each kind of `T`.
        let order = order_of(&found.iter().map(|f| &f.0[..]).collect::<Vec<_>>(), &q.order_by);
        let mut found: Vec<_> = found.into_iter().map(Some).collect();
        Ok(order.into_iter().skip(offset).take(limit).filter_map(|i| found[i].take()).map(|(_, pk, t)| (pk, t)).collect())
    }

    pub fn update(&mut self, upd: &Update) -> Result<RowSet> {
        let name = upd.rows.table.clone();
        // The rows are found by a query, and how many it found is the
        // statement's answer: an update reads what it changes.
        self.need(&name, Rights::UPDATE | Rights::READ)?;
        let table = self.table(&name)?;
        let cols: Vec<usize> = upd.set.iter().map(|a| table.col(&a.column)).collect::<Result<_>>()?;
        let returning = returned(&table, &upd.returning);
        let columns: Vec<String> = returning.iter().map(|s| s.name.clone()).collect();
        // First find every row and work out its new values and what to
        // return, all read from the rows as they are now; then write.
        let targets = self.targets(&upd.rows, &mut |ctx, scope, hit| {
            let mut assignments = Assignments::new();
            let changes: Vec<(usize, Value)> =
                cols.iter().zip(&upd.set).map(|(i, a)| Ok((*i, Self::fit_column(&table, *i, assignments.eval(ctx, scope, &a.value)?)?))).collect::<Result<_>>()?;
            let returned = if returning.is_empty() {
                Vec::new()
            } else {
                // The row as it will be, in front of the scope it was
                // found in, so that joined columns can be returned too.
                let raw: Vec<Vec<u8>> = (0..table.cols.len())
                    .map(|i| match changes.iter().rev().find(|(c, _)| *c == i) {
                        Some((_, value)) => row::encode_value(value),
                        None => hit.row.raw_col(i).map_or_else(|| row::encode_value(&table.cols[i].fill), <[u8]>::to_vec),
                    })
                    .collect();
                let new = Row::parse(row::assemble(&raw))?;
                let alias = upd.rows.alias.as_deref().unwrap_or(&table.name);
                let frame = [Frame { alias, table: &table, row: Some(&new) }];
                let after = Scope { frames: &frame, old: Some(&hit.row), outer: Some(scope), ..Scope::default() };
                returning.iter().map(|s| eval(ctx, &after, &s.expr)).collect::<Result<Vec<_>>>()?
            };
            Ok((changes, returned))
        })?;
        let mut out = Vec::new();
        let mut affected = 0;
        for (n, (pk, (changes, returned))) in targets.into_iter().enumerate() {
            if n % 64 == 63 {
                self.ctx().check_deadline()?;
            }
            self.update_row(&name, &pk, changes, None)?;
            affected += 1;
            if !returning.is_empty() {
                out.push(returned);
            }
        }
        Ok(RowSet { columns, rows: out, affected, total: None })
    }

    pub fn delete(&mut self, del: &Delete) -> Result<RowSet> {
        let name = del.rows.table.clone();
        self.need(&name, Rights::READ)?;
        self.need_to_delete(&name, &mut Vec::new())?;
        let returning = returned(&*self.table(&name)?, &del.returning);
        let columns: Vec<String> = returning.iter().map(|s| s.name.clone()).collect();
        let targets = self.targets(&del.rows, &mut |ctx, scope, _| returning.iter().map(|s| eval(ctx, scope, &s.expr)).collect::<Result<Vec<_>>>())?;
        let (pks, rows): (Vec<Vec<u8>>, Vec<Vec<Value>>) = targets.into_iter().unzip();
        let affected = self.delete_rows(&name, &pks)?;
        Ok(RowSet { columns, rows: if returning.is_empty() { Vec::new() } else { rows }, affected, total: None })
    }

    // ----------------------------------------------------------- schema

    fn log_op(&mut self, op: u8, write: impl FnOnce(&mut Encoder)) {
        if self.logging {
            self.log.u8(op);
            write(&mut self.log);
        }
    }

    /// Runs a schema change as a statement: one the role it runs as must
    /// hold the right to.
    pub fn ddl(&mut self, ddl: &Ddl) -> Result<()> {
        if let Some(role) = &self.role {
            match ddl {
                // A table that is not there yet is no table to hold a
                // right on. And a foreign key is a way to ask a parent
                // which keys it holds.
                Ddl::CreateTable { def, .. } => {
                    role.need_everywhere(Rights::SCHEMA, "create a table")?;
                    for fk in def.foreign_keys.iter().filter(|fk| fk.ref_table != def.name) {
                        role.need(&fk.ref_table, Rights::READ)?;
                    }
                }
                Ddl::DropTable { name: table, .. } | Ddl::AddColumn { table, .. } | Ddl::DropColumn { table, .. } | Ddl::CreateIndex { table, .. } | Ddl::DropIndex { table, .. } => role.need(table, Rights::SCHEMA)?,
            }
        }
        match ddl {
            Ddl::CreateTable { def, if_not_exists } => self.create_table(def, *if_not_exists),
            Ddl::DropTable { name, if_exists } => self.drop_table(name, *if_exists),
            Ddl::AddColumn { table, column, if_not_exists } => self.add_column(table, column, *if_not_exists),
            Ddl::DropColumn { table, column, if_exists } => self.drop_column(table, column, *if_exists),
            Ddl::CreateIndex { table, index, if_not_exists } => self.create_index(table, index, *if_not_exists),
            Ddl::DropIndex { table, index, if_exists } => self.drop_index(table, index, *if_exists),
        }
    }

    // ------------------------------------------------------------ roles

    /// Puts a role in the catalog as it now is, or takes it out, and
    /// logs that. The log holds the role whole, so replaying it needs
    /// nothing but the record.
    fn set_role_entry(&mut self, name: &str, role: Option<Role>) {
        let roles = Arc::make_mut(&mut self.catalog.roles);
        match &role {
            Some(role) => roles.insert(name.to_string(), Arc::new(role.clone())),
            None => roles.remove(name),
        };
        self.log_op(OP_ROLE, |w| {
            w.str(name);
            match &role {
                Some(role) => {
                    w.u8(1);
                    catalog::put_role(w, role);
                }
                None => w.u8(0),
            }
        });
    }

    fn role_named(&self, name: &str) -> Result<Role> {
        self.catalog.roles.get(name).map(|role| (**role).clone()).ok_or_else(|| Error::Db(DbError::not_found(format!("no role {name:?}"))))
    }

    /// Makes a role that may do nothing yet. `secret` is what the caller
    /// will know its password by.
    pub fn create_role(&mut self, name: &str, secret: &[u8], if_not_exists: bool) -> Result<()> {
        if self.catalog.roles.contains_key(name) {
            return if if_not_exists { Ok(()) } else { Err(Error::db(ErrorCode::AlreadyExists, format!("role {name:?} already exists"))) };
        }
        catalog::check_role_name(name)?;
        self.set_role_entry(name, Some(Role { name: name.to_string(), secret: secret.to_vec(), everywhere: Rights::NONE, tables: Default::default() }));
        Ok(())
    }

    pub fn drop_role(&mut self, name: &str, if_exists: bool) -> Result<()> {
        if !self.catalog.roles.contains_key(name) {
            return if if_exists { Ok(()) } else { Err(Error::Db(DbError::not_found(format!("no role {name:?}")))) };
        }
        self.set_role_entry(name, None);
        Ok(())
    }

    pub fn set_role_secret(&mut self, name: &str, secret: &[u8]) -> Result<()> {
        let mut role = self.role_named(name)?;
        role.secret = secret.to_vec();
        self.set_role_entry(name, Some(role));
        Ok(())
    }

    /// Gives a role rights on a table, or with no table on every table.
    pub fn grant(&mut self, name: &str, table: Option<&str>, rights: Rights) -> Result<()> {
        let mut role = self.role_named(name)?;
        match table {
            Some(table) => {
                self.table(table)?;
                let held = role.tables.get(table).copied().unwrap_or_default() | rights;
                if !held.is_empty() {
                    role.tables.insert(table.to_string(), held);
                }
            }
            None => role.everywhere = role.everywhere | rights,
        }
        self.set_role_entry(name, Some(role));
        Ok(())
    }

    /// Takes rights from a role. Once this has succeeded the role does
    /// not hold them where it says: on the table, or with no table on
    /// any table. Rights the role holds on every table cannot be taken
    /// from one table alone, and that is an error, not something done in
    /// part.
    pub fn revoke(&mut self, name: &str, table: Option<&str>, rights: Rights) -> Result<()> {
        let mut role = self.role_named(name)?;
        match table {
            Some(table) => {
                self.table(table)?;
                let everywhere = role.everywhere;
                if everywhere.intersects(rights) {
                    let held: Vec<&str> = rights.names().into_iter().filter(|n| everywhere.names().contains(n)).collect();
                    return Err(invalid(format!(
                        "role {name:?} holds the right to {} on every table, so it cannot be taken from {table:?} alone: revoke it from every table and grant it on the tables the role is to keep",
                        held.join(" and ")
                    )));
                }
                let left = role.tables.get(table).copied().unwrap_or_default().without(rights);
                if left.is_empty() {
                    role.tables.remove(table);
                } else {
                    role.tables.insert(table.to_string(), left);
                }
            }
            None => {
                role.everywhere = role.everywhere.without(rights);
                role.tables.retain(|_, held| {
                    *held = held.without(rights);
                    !held.is_empty()
                });
            }
        }
        self.set_role_entry(name, Some(role));
        Ok(())
    }

    /// Puts a role in place as a dump holds it.
    pub fn restore_role(&mut self, role: Role) {
        let name = role.name.clone();
        self.set_role_entry(&name, Some(role));
    }

    pub fn create_table(&mut self, def: &TableDef, if_not_exists: bool) -> Result<()> {
        if self.catalog.tables.contains_key(def.name.as_str()) {
            return if if_not_exists { Ok(()) } else { Err(Error::db(ErrorCode::AlreadyExists, format!("table {:?} already exists", def.name))) };
        }
        let id = self.catalog.next_table_id.max(1);
        let table = Table::create(def, id, &self.catalog)?;
        self.catalog.next_table_id = id + 1;
        self.created.push(id);
        self.catalog.tables.insert(Arc::from(def.name.as_str()), Arc::new(table));
        self.log_op(OP_CREATE_TABLE, |w| codec::put_table(w, def));
        Ok(())
    }

    /// Frees every page of a tree.
    fn destroy_tree(&mut self, root: PageId) -> Result<()> {
        btree::destroy(&mut self.writer, root, &mut |_, _| Ok(()))
    }

    /// Frees every page of a table's indexes.
    fn destroy_indexes(&mut self, table: &Table) -> Result<()> {
        for (i, root) in table.index_roots.iter().enumerate() {
            if is_full_text(table, i) {
                fts::destroy(&mut self.writer, *root)?;
            } else {
                self.destroy_tree(*root)?;
            }
        }
        Ok(())
    }

    pub fn drop_table(&mut self, name: &str, if_exists: bool) -> Result<()> {
        let Some(table) = self.catalog.tables.get(name).cloned() else {
            return if if_exists { Ok(()) } else { Err(Error::Db(DbError::not_found(format!("no table {name:?}")))) };
        };
        let children: Vec<_> = self.catalog.children_of(name).into_iter().filter(|(child, _)| child.name != name).collect();
        // A role is not told the name of a table it holds no right on,
        // here or anywhere: it is told of one it does hold a right on,
        // if there is one.
        let shown = match &self.role {
            Some(role) => children.iter().find(|(child, _)| !role.rights_on(&child.name).is_empty()).or(children.first()),
            None => children.first(),
        };
        if let Some((child, _)) = shown {
            if self.role.as_ref().is_some_and(|role| role.rights_on(&child.name).is_empty()) {
                return Err(Error::db(ErrorCode::ForeignKeyViolation, format!("table {name:?} is pointed at by another table: that one is dropped first")));
            }
            return Err(violation(ErrorCode::ForeignKeyViolation, name, &child.name, format!("table {name:?} is pointed at by table {:?}: drop that one first", child.name)));
        }
        self.destroy_tree(table.root)?;
        self.destroy_tree(table.blobs)?;
        self.destroy_indexes(&table)?;
        self.catalog.tables.remove(name);
        #[cfg(feature = "cluster")]
        if self.catalog.shard.keys.contains_key(&table.id) {
            Arc::make_mut(&mut self.catalog.shard).keys.remove(&table.id);
        }
        // The rights held on the table go with it: a table made later
        // under the same name is another table, which nobody was granted.
        // Replaying the log does the same from the same record.
        if self.catalog.roles.values().any(|role| role.tables.contains_key(name)) {
            for role in Arc::make_mut(&mut self.catalog.roles).values_mut() {
                if role.tables.contains_key(name) {
                    Arc::make_mut(role).tables.remove(name);
                }
            }
        }
        self.log_op(OP_DROP_TABLE, |w| w.str(name));
        Ok(())
    }

    /// Empties a table that need not survive a restart.
    pub fn truncate(&mut self, name: &str) -> Result<()> {
        let table = self.table(name)?;
        self.destroy_tree(table.root)?;
        self.destroy_tree(table.blobs)?;
        self.destroy_indexes(&table)?;
        drop(table);
        let t = self.table_mut(name);
        t.root = NO_PAGE;
        t.blobs = NO_PAGE;
        t.rows = 0;
        t.index_roots.iter_mut().for_each(|r| *r = NO_PAGE);
        Ok(())
    }

    fn change_meta(&mut self, name: &str, change: impl FnOnce(&mut TableMeta, &Catalog) -> Result<()>) -> Result<()> {
        let mut meta = (*self.table(name)?.meta).clone();
        change(&mut meta, &self.catalog)?;
        self.table_mut(name).meta = Arc::new(meta);
        Ok(())
    }

    /// Every row's primary key.
    fn all_keys(&self, table: &Table) -> Result<Vec<Vec<u8>>> {
        let mut keys = Vec::with_capacity(table.rows as usize);
        let mut cursor = Cursor::new(&self.writer, table.root);
        cursor.first()?;
        while let Some(key) = cursor.key() {
            keys.push(key.to_vec());
            cursor.next()?;
        }
        Ok(keys)
    }

    pub fn add_column(&mut self, name: &str, column: &ColumnDef, if_not_exists: bool) -> Result<()> {
        let table = self.table(name)?;
        if table.by_name.contains_key(&column.name) {
            return if if_not_exists { Ok(()) } else { Err(Error::db(ErrorCode::AlreadyExists, format!("table {name:?} already has a column {:?}", column.name))) };
        }
        // A default that differs per row is given to each row in turn;
        // any other is computed once and read by every existing row.
        let mut per_row = false;
        if let Some(default) = &column.default {
            default.visit(&mut |e| per_row |= matches!(e, Expr::Call(Func::RandomUuid, _)));
        }
        let fill = match &column.default {
            Some(default) if !per_row => eval(&self.ctx(), &Scope::default(), default)?.coerce(&column.ty)?,
            _ => Value::Null,
        };
        let needs_value = !column.nullable && fill.is_null() && !per_row;
        if table.rows > 0 && (needs_value || column.auto_increment) {
            return Err(violation(ErrorCode::NotNullViolation, name, &column.name, format!("column {:?} cannot be null and has no default for the rows already in {name:?}", column.name)));
        }
        self.add_column_filled(name, column, fill)?;
        if per_row && table.rows > 0 {
            let table = self.table(name)?;
            let i = table.col(&column.name)?;
            for pk in self.all_keys(&table)? {
                let value = eval(&self.ctx(), &Scope::default(), column.default.as_ref().unwrap())?.coerce(&column.ty)?;
                self.apply_update(name, &pk, &[(i, value)])?;
            }
        }
        Ok(())
    }

    fn add_column_filled(&mut self, name: &str, column: &ColumnDef, fill: Value) -> Result<()> {
        self.change_meta(name, |meta, _| meta.add_column(column.clone(), fill.clone()).map(|_| ()))?;
        self.table_mut(name).serials.push(1);
        self.log_op(OP_ADD_COLUMN, |w| {
            w.str(name);
            codec::put_column(w, column);
            codec::put_value(w, &fill);
        });
        Ok(())
    }

    pub fn drop_column(&mut self, name: &str, column: &str, if_exists: bool) -> Result<()> {
        let table = self.table(name)?;
        let Some(&i) = table.by_name.get(column) else {
            return if if_exists { Ok(()) } else { Err(Error::Db(DbError::not_found(format!("table {name:?} has no column {column:?}")))) };
        };
        if table.pk.contains(&i) {
            return Err(invalid(format!("column {column:?} is part of the primary key of {name:?}")));
        }
        if let Some(index) = table.indexes.iter().find(|index| index.reads.contains(&i)) {
            return Err(invalid(format!("column {column:?} is read by index {:?}: drop that first", index.def.name)));
        }
        let in_check = table.checks.iter().any(|c| crate::catalog::columns_read(&c.expr).iter().any(|n| n == column));
        let in_fk = table.foreign_keys.iter().any(|fk| fk.columns.iter().any(|c| c == column));
        if in_check || in_fk {
            return Err(invalid(format!("column {column:?} is used by a check or a foreign key of {name:?}")));
        }
        self.change_meta(name, |meta, _| {
            meta.cols[i].dropped = true;
            meta.by_name.remove(column);
            Ok(())
        })?;
        self.log_op(OP_DROP_COLUMN, |w| {
            w.str(name);
            w.str(column);
        });
        Ok(())
    }

    pub fn create_index(&mut self, name: &str, index: &IndexDef, if_not_exists: bool) -> Result<()> {
        let table = self.table(name)?;
        if table.indexes.iter().any(|i| i.def.name == index.name) {
            return if if_not_exists { Ok(()) } else { Err(Error::db(ErrorCode::AlreadyExists, format!("table {name:?} already has an index {:?}", index.name))) };
        }
        self.change_meta(name, |meta, _| meta.add_index(index.clone()).map(|_| ()))?;
        self.table_mut(name).index_roots.push(NO_PAGE);
        // Fill it from the rows already there.
        let table = self.table(name)?;
        let i = table.indexes.len() - 1;
        let mut root = NO_PAGE;
        for (n, pk) in self.all_keys(&table)?.into_iter().enumerate() {
            if n % 256 == 255 {
                self.ctx().check_deadline()?;
            }
            let (entries, words, part) = {
                let ctx = self.ctx();
                let stored = fetch(&ctx, &table, &pk)?.ok_or_else(|| Error::corrupt("a row vanished while its table was indexed"))?;
                let words = if is_full_text(&table, i) { fts::words_of(&ctx, &table, i, &stored)? } else { None };
                let part = if is_summary(&table, i) { summary_part(&ctx, &table, i, &stored)? } else { None };
                (index_entries(&ctx, &table, i, &stored, &pk)?, words, part)
            };
            if let Some(part) = part {
                root = self.count_in_summary(&table, i, root, None, Some(&part), &pk)?;
            }
            if let Some(words) = words {
                root = fts::add(&mut self.writer, root, &pk, &words)?;
            }
            for entry in entries {
                if let Some(offset) = entry.unique {
                    // The tree under construction is the index so far.
                    let mut cursor = Cursor::new(&self.writer, root);
                    cursor.seek(&entry.key[..offset])?;
                    let taken = match (cursor.key(), cursor.value()) {
                        (Some(k), Some(v)) => k.starts_with(&entry.key[..offset]) && k.len() - entry_pk(k, v)?.len() == offset,
                        _ => false,
                    };
                    if taken {
                        return Err(violation(ErrorCode::UniqueViolation, name, &index.name, format!("rows of {name:?} already repeat the key of unique index {:?}", index.name)));
                    }
                }
                root = btree::put(&mut self.writer, root, &entry.key, &entry.value)?.0;
            }
        }
        self.table_mut(name).index_roots[i] = root;
        self.log_op(OP_CREATE_INDEX, |w| {
            w.str(name);
            codec::put_index(w, index);
        });
        Ok(())
    }

    pub fn drop_index(&mut self, name: &str, index: &str, if_exists: bool) -> Result<()> {
        let table = self.table(name)?;
        let Some(i) = table.indexes.iter().position(|x| x.def.name == index) else {
            return if if_exists { Ok(()) } else { Err(Error::Db(DbError::not_found(format!("table {name:?} has no index {index:?}")))) };
        };
        if is_full_text(&table, i) {
            fts::destroy(&mut self.writer, table.index_roots[i])?;
        } else {
            self.destroy_tree(table.index_roots[i])?;
        }
        self.change_meta(name, |meta, _| {
            meta.indexes.remove(i);
            Ok(())
        })?;
        self.table_mut(name).index_roots.remove(i);
        self.log_op(OP_DROP_INDEX, |w| {
            w.str(name);
            w.str(index);
        });
        Ok(())
    }

    // ------------------------------------------------- loading a dump

    /// Sets where a numbering column goes on from, never backwards.
    pub fn set_serial(&mut self, name: &str, column: &str, next: i64) -> Result<()> {
        let i = self.table(name)?.col(column)?;
        let t = self.table_mut(name);
        t.serials[i] = t.serials[i].max(next);
        Ok(())
    }

    /// Attaches foreign keys to a table created without them.
    pub fn set_foreign_keys(&mut self, name: &str, fks: &[ForeignKey]) -> Result<()> {
        self.change_meta(name, |meta, catalog| {
            for fk in fks {
                let fk = meta.resolve_foreign_key(fk, catalog)?;
                meta.foreign_keys.push(fk);
            }
            Ok(())
        })
    }

    // ----------------------------------------------------------- replay

    /// A value an `OP_INSERT_PACKED` logged packed, from its `PACKED` on:
    /// what `codec::get_value` reads of it unpacked.
    fn unpacked(r: &mut Reader) -> Result<Value> {
        let bad = |e: DbError| Error::corrupt(format!("a log record is damaged: {}", e.message));
        r.u8().map_err(bad)?;
        let tag = r.u8().map_err(bad)?;
        let len = r.varint().map_err(bad)?;
        let packed = r.bytes().map_err(bad)?;
        let payload = usize::try_from(len).ok().and_then(|len| pack::unpack(packed, len)).ok_or_else(|| Error::corrupt("a value packed in a log record does not unpack to its length"))?;
        codec::get_value(&mut Reader::new(&row::column_of(tag, &payload))).map_err(bad)
    }

    /// Applies one transaction's log record. The record was written by
    /// this code from changes that had passed every check, so nothing is
    /// checked again.
    /// `replay`, of what another shard's log holds, keeping only what is
    /// this shard's: the rows whose shard key it holds, and everything
    /// that is not a row. For the halves of a shard that is split
    /// (`docs/SCALING.md`, section 7), each of which is given what the
    /// shard committed after the checkpoint it was made from.
    #[cfg(feature = "cluster")]
    pub fn replay_held(&mut self, record: &[u8]) -> Result<()> {
        // A vote, and an outcome that writes no row of this half, change
        // the shard's state alone: a commit all the same.
        self.keep = true;
        self.held_only = true;
        let replayed = self.replay(record);
        self.held_only = false;
        replayed
    }

    /// `replay_held`, of the log of one of two shards that are merged into
    /// this one: as a half of a split is given it, but stopped by a change
    /// to the tables.
    #[cfg(feature = "cluster")]
    pub fn replay_merged(&mut self, record: &[u8]) -> Result<()> {
        self.keep = true;
        (self.held_only, self.merging) = (true, true);
        let replayed = self.replay(record);
        (self.held_only, self.merging) = (false, false);
        replayed
    }

    /// Replays what the log of the shard merged into this one holds,
    /// of the rows of its tables split by a key, and nothing else: the
    /// tables, the roles and the reference tables are this shard's own,
    /// and the same. A vote's writes are kept in `votes` until its
    /// outcome, and made if it committed. Stopped by a change to the
    /// tables.
    #[cfg(feature = "cluster")]
    pub fn replay_other(&mut self, record: &[u8], votes: &mut std::collections::BTreeMap<u64, Vec<u8>>) -> Result<()> {
        self.other = Some(std::mem::take(votes));
        self.merging = true;
        let replayed = self.replay(record);
        self.merging = false;
        *votes = self.other.take().unwrap_or_default();
        replayed
    }

    /// Whether table `name` is split by a key here: not a reference table.
    #[cfg(feature = "cluster")]
    fn is_split(&self, name: &str) -> Result<bool> {
        let id = self.table(name)?.id;
        Ok(self.catalog.shard.keys.get(&id).is_some_and(|key| *key > 0))
    }

    /// Takes into this shard up to `most` rows of the tables split by a
    /// key that `other` holds, another shard with the same tables, from
    /// where `from` says the last call stopped in each: what a shard
    /// that two are merged into holds of the one it was not made from.
    /// The counters of those tables go on from the higher of the two.
    /// Returns how many it took; none once there are none.
    #[cfg(feature = "cluster")]
    pub fn take_rows(&mut self, other: &crate::db::ReadTxn, most: usize, from: &mut std::collections::HashMap<u32, Vec<u8>>) -> Result<usize> {
        let ids: Vec<u32> = self.catalog.shard.keys.iter().filter(|(_, key)| **key > 0).map(|(id, _)| *id).collect();
        let theirs = other.catalog();
        let ctx = other.ctx(None);
        let mut taken = 0;
        for id in ids {
            let Some(name) = self.catalog.table_by_id(id).map(|table| table.name.clone()) else { continue };
            let mine = self.table(&name)?;
            let Some(table) = theirs.table_by_id(id).filter(|table| table.name == name && table.cols.len() == mine.cols.len() && table.pk == mine.pk && theirs.shard.keys.get(&id) == self.catalog.shard.keys.get(&id)) else {
                return Err(invalid(format!("table {name:?} is not the same on the two shards that are merged")));
            };
            let table = table.clone();
            {
                let t = self.table_mut(&name);
                for (kept, given) in t.serials.iter_mut().zip(&table.serials) {
                    *kept = (*kept).max(*given);
                }
            }
            let mut rows = Vec::new();
            {
                let mut cursor = Cursor::new(ctx.pages, table.root);
                match from.get(&id) {
                    Some(after) => cursor.seek(after)?,
                    None => cursor.first()?,
                }
                let mut seen = None;
                while let (Some(pk), Some(value)) = (cursor.key(), cursor.value()) {
                    if taken + rows.len() >= most {
                        break;
                    }
                    if from.get(&id).is_none_or(|after| pk != after.as_slice()) {
                        let row = Row::parse(value.to_vec())?;
                        let frame = Frame { alias: &name, table: &table, row: Some(&row) };
                        rows.push((0..table.cols.len()).map(|i| frame_value(&ctx, &frame, i)).collect::<Result<Vec<_>>>()?);
                    }
                    seen = Some(pk.to_vec());
                    cursor.next()?;
                }
                if let Some(seen) = seen {
                    from.insert(id, seen);
                }
            }
            self.merging = true;
            let inserted = rows.iter().try_for_each(|values| self.apply_insert(&name, values).map(|_| ()));
            self.merging = false;
            inserted?;
            taken += rows.len();
            if taken >= most {
                break;
            }
        }
        Ok(taken)
    }

    /// Whether this shard holds a row of table `name` with these values:
    /// one of a reference table it does.
    #[cfg(feature = "cluster")]
    fn holds_row(&self, name: &str, values: &[Value]) -> Result<bool> {
        let table = self.table(name)?;
        let shard = &self.catalog.shard;
        let Some(key) = shard.keys.get(&table.id).filter(|key| **key > 0) else { return Ok(true) };
        let key: Vec<Value> = table.pk.iter().take(*key as usize).map(|i| values[*i].clone()).collect();
        Ok(database_protocol::shard::holds(shard.number, shard.bits, database_protocol::shard::hash(&key)))
    }

    /// `holds_row`, of the row with primary key `pk` here: false where
    /// there is none, as there is none of another shard's once it has
    /// been removed (`remove_foreign`).
    #[cfg(feature = "cluster")]
    fn holds_pk(&self, name: &str, pk: &[u8]) -> Result<bool> {
        let table = self.table(name)?;
        let Some(row) = fetch(&self.ctx(), &table, pk)? else { return Ok(false) };
        let values = {
            let ctx = self.ctx();
            let frame = Frame { alias: name, table: &table, row: Some(&row) };
            (0..table.cols.len()).map(|i| if table.pk.contains(&i) { frame_value(&ctx, &frame, i) } else { Ok(Value::Null) }).collect::<Result<Vec<_>>>()?
        };
        self.holds_row(name, &values)
    }

    /// Removes up to `most` rows that are not this shard's, of the tables
    /// split by a key, from where `from` says the last call stopped in
    /// each: what a half of a split shard holds of the other's. Returns
    /// how many it removed; none once there are none.
    #[cfg(feature = "cluster")]
    pub fn remove_foreign(&mut self, most: usize, from: &mut std::collections::HashMap<u32, Vec<u8>>) -> Result<usize> {
        let ids: Vec<u32> = self.catalog.shard.keys.iter().filter(|(_, key)| **key > 0).map(|(id, _)| *id).collect();
        let mut removed = 0;
        for id in ids {
            let Some(name) = self.catalog.table_by_id(id).map(|table| table.name.clone()) else { continue };
            let mut foreign = Vec::new();
            {
                let table = self.table(&name)?;
                let ctx = self.ctx();
                let mut cursor = Cursor::new(ctx.pages, table.root);
                match from.get(&id) {
                    Some(after) => cursor.seek(after)?,
                    None => cursor.first()?,
                }
                // The last row looked at, which a later call goes on after.
                let mut seen = None;
                while let (Some(pk), Some(value)) = (cursor.key(), cursor.value()) {
                    if removed + foreign.len() >= most {
                        break;
                    }
                    if from.get(&id).is_none_or(|after| pk != after.as_slice()) {
                        let row = Row::parse(value.to_vec())?;
                        let frame = Frame { alias: &name, table: &table, row: Some(&row) };
                        let values = (0..table.cols.len()).map(|i| if table.pk.contains(&i) { frame_value(&ctx, &frame, i) } else { Ok(Value::Null) }).collect::<Result<Vec<_>>>()?;
                        if !self.holds_row(&name, &values)? {
                            foreign.push(pk.to_vec());
                        }
                    }
                    seen = Some(pk.to_vec());
                    cursor.next()?;
                }
                if let Some(seen) = seen {
                    from.insert(id, seen);
                }
            }
            self.held_only = true;
            let deleted = foreign.iter().try_for_each(|pk| self.apply_delete(&name, pk).map(|_| ()));
            self.held_only = false;
            deleted?;
            removed += foreign.len();
            if removed >= most {
                break;
            }
        }
        Ok(removed)
    }

    pub fn replay(&mut self, record: &[u8]) -> Result<()> {
        let bad = |e: DbError| Error::corrupt(format!("a log record is damaged: {}", e.message));
        let mut r = Reader::new(record);
        let table_name = |tx: &Tx, id: u32| tx.catalog.table_by_id(id).map(|t| t.name.clone()).ok_or_else(|| Error::corrupt(format!("the log names table {id}, which does not exist")));
        while !r.is_empty() {
            let op = r.u8().map_err(bad)?;
            #[cfg(feature = "cluster")]
            if self.merging && (OP_CREATE_TABLE..=OP_DROP_INDEX).contains(&op) {
                return Err(tables_changed());
            }
            match op {
                op @ (OP_INSERT | OP_INSERT_PACKED) => {
                    let name = table_name(self, r.u32().map_err(bad)?)?;
                    let n = r.count().map_err(bad)?;
                    let mut values = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        values.push(match r.peek() {
                            Some(PACKED) if op == OP_INSERT_PACKED => Self::unpacked(&mut r)?,
                            _ => codec::get_value(&mut r).map_err(bad)?,
                        });
                    }
                    #[cfg(feature = "cluster")]
                    if (self.held_only && !self.holds_row(&name, &values)?) || (self.other.is_some() && !self.is_split(&name)?) {
                        continue;
                    }
                    self.apply_insert(&name, &values)?;
                }
                OP_UPDATE => {
                    let name = table_name(self, r.u32().map_err(bad)?)?;
                    let pk = r.bytes().map_err(bad)?.to_vec();
                    let n = r.count().map_err(bad)?;
                    let mut changes = Vec::with_capacity(n);
                    for _ in 0..n {
                        changes.push((r.varint().map_err(bad)? as usize, codec::get_value(&mut r).map_err(bad)?));
                    }
                    #[cfg(feature = "cluster")]
                    if (self.held_only && !self.holds_pk(&name, &pk)?) || (self.other.is_some() && !self.is_split(&name)?) {
                        continue;
                    }
                    self.apply_update(&name, &pk, &changes)?;
                }
                OP_DELETE => {
                    let name = table_name(self, r.u32().map_err(bad)?)?;
                    let pk = r.bytes().map_err(bad)?.to_vec();
                    #[cfg(feature = "cluster")]
                    if (self.held_only && !self.holds_pk(&name, &pk)?) || (self.other.is_some() && !self.is_split(&name)?) {
                        continue;
                    }
                    self.apply_delete(&name, &pk)?;
                }
                OP_CREATE_TABLE => self.create_table(&codec::get_table(&mut r).map_err(bad)?, false)?,
                OP_DROP_TABLE => self.drop_table(&r.str().map_err(bad)?, false)?,
                OP_ADD_COLUMN => {
                    let name = r.str().map_err(bad)?;
                    let column = codec::get_column(&mut r).map_err(bad)?;
                    let fill = codec::get_value(&mut r).map_err(bad)?;
                    self.add_column_filled(&name, &column, fill)?;
                }
                OP_DROP_COLUMN => {
                    let name = r.str().map_err(bad)?;
                    self.drop_column(&name, &r.str().map_err(bad)?, false)?;
                }
                OP_CREATE_INDEX => {
                    let name = r.str().map_err(bad)?;
                    self.create_index(&name, &codec::get_index(&mut r).map_err(bad)?, false)?;
                }
                OP_DROP_INDEX => {
                    let name = r.str().map_err(bad)?;
                    self.drop_index(&name, &r.str().map_err(bad)?, false)?;
                }
                OP_ROLE => {
                    let name = r.str().map_err(bad)?;
                    let role = if r.bool().map_err(bad)? { Some(catalog::get_role(&mut r).map_err(bad)?) } else { None };
                    #[cfg(feature = "cluster")]
                    if self.other.is_some() {
                        continue;
                    }
                    let logging = std::mem::replace(&mut self.logging, false);
                    self.set_role_entry(&name, role);
                    self.logging = logging;
                }
                #[cfg(feature = "cluster")]
                OP_VOTE => {
                    let position = r.varint().map_err(bad)?;
                    let settled = r.varint().map_err(bad)?;
                    let vote = crate::aside::Vote::get(&mut r).map_err(bad)?;
                    if let Some(other) = &mut self.other {
                        other.insert(position, vote.writes);
                        continue;
                    }
                    Arc::make_mut(&mut self.catalog.shard).voted(position, settled, vote);
                }
                #[cfg(feature = "cluster")]
                OP_SHARD => {
                    let merging = self.merging;
                    let shard = Arc::make_mut(&mut self.catalog.shard);
                    match r.u8().map_err(bad)? {
                        // Merged, a shard is the one it is made, and a new
                        // key or map is a change to the tables.
                        1 if merging => (_, _) = (r.u32().map_err(bad)?, r.u8().map_err(bad)?),
                        2 | 3 if merging => return Err(tables_changed()),
                        // A half of a split is the shard it is, whatever
                        // the shard it was split from said it was.
                        1 if self.held_only => (_, _) = (r.u32().map_err(bad)?, r.u8().map_err(bad)?),
                        1 => (shard.number, shard.bits) = (r.u32().map_err(bad)?, r.u8().map_err(bad)?),
                        2 => {
                            let table = r.u32().map_err(bad)?;
                            shard.keys.insert(table, r.varint().map_err(bad)? as u32);
                        }
                        3 if self.held_only => _ = r.varint().map_err(bad)?,
                        3 => shard.map = r.varint().map_err(bad)?,
                        other => return Err(Error::corrupt(format!("a log record holds an unknown change {other} to a shard"))),
                    }
                }
                #[cfg(feature = "cluster")]
                OP_OUTCOME => {
                    let position = r.varint().map_err(bad)?;
                    let commit = r.bool().map_err(bad)?;
                    if let Some(other) = &mut self.other {
                        let writes = other.remove(&position).ok_or_else(|| Error::corrupt(format!("the log of the shard being merged records the outcome of the entry at {position} of the order, which it had no vote on")))?;
                        if commit {
                            self.replay(&writes)?;
                        }
                        continue;
                    }
                    let vote = Arc::make_mut(&mut self.catalog.shard).decide(position, commit).ok_or_else(|| Error::corrupt(format!("the log records the outcome of the entry at {position} of the order, which the shard had no vote on")))?;
                    if commit {
                        self.replay(&vote.writes)?;
                    }
                }
                other => return Err(Error::corrupt(format!("a log record holds an unknown operation {other}"))),
            }
        }
        Ok(())
    }
}
