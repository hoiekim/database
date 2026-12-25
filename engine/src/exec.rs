//! Running queries.
//!
//! A query is carried out as written: read the rows its access path names,
//! in key order; for each, run the joins; repeat it per item of `each`;
//! test the filter; then group, sort, cut and select. Nothing is
//! reordered. A query that names no access path is the one thing chosen
//! for: `plan.rs` gives it a range that answers the same, where there is
//! one, and the steps after the read are the same either way.

use std::cell::Cell;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use database_protocol::error::{DbError, ErrorCode};
use database_protocol::expr::{AggFunc, ArithOp, Expr, SubqueryKind};
use database_protocol::message::RowSet;
use database_protocol::query::*;
use database_protocol::schema::IndexKind;
use database_protocol::value::{Type, Value};

use crate::btree::{self, Cursor};
use crate::catalog::{Table, TableMeta};
use crate::error::{Error, Result};
use crate::eval::{self, eval, holds, AggValues, Ctx, Frame, Pick, Scope, Way};
use crate::keys;
use crate::plan::{self, Choice, Tree};
use crate::row::Row;

fn invalid(message: impl Into<String>) -> Error {
    Error::Db(DbError::invalid(message))
}

/// A row an access path produced.
pub struct Hit<'a> {
    /// The row's primary key, as stored: lent by whoever found the row,
    /// and copied only by who keeps it.
    pub pk: &'a [u8],
    pub row: Row,
    pub depth: Option<i64>,
    pub rank: Option<f64>,
}

/// The type and direction of each part of a key, for reading bounds.
pub type KeyParts = Vec<(Option<Type>, bool)>;

/// The type a key value or a bound is read as. A decimal is read as a
/// decimal but not rounded to its column's scale: a stored value is at
/// that scale already, and a bound must keep its digits, or `= 1.005`
/// would find the row that holds 1.01.
fn key_type(ty: &Type) -> Type {
    match ty {
        Type::Decimal(_) => Type::Decimal(None),
        other => other.clone(),
    }
}

pub fn pk_parts(table: &Table) -> &KeyParts {
    table.pk_parts.get_or_init(|| {
        table.pk.iter().map(|i| (Some(key_type(&table.cols[*i].def.ty)), false)).collect()
    })
}

/// An index's keys followed by the primary key, which every entry ends
/// with, so a bound may name a whole entry.
pub fn index_parts(table: &Table, index: usize) -> KeyParts {
    let mut parts: KeyParts = table.indexes[index]
        .def
        .keys
        .iter()
        .map(|key| {
            // A plain column's type is known; so is the type of each
            // item of a list column. An expression's is not, and its
            // bounds are taken as they are given.
            let ty = match &key.expr {
                Expr::Column(None, name) => table.by_name.get(name).and_then(|i| match (&table.cols[*i].def.ty, key.each) {
                    (Type::List(item), true) => Some(key_type(item)),
                    (_, true) => None,
                    (ty, false) => Some(key_type(ty)),
                }),
                _ => None,
            };
            (ty, key.desc)
        })
        .collect();
    parts.extend(pk_parts(table).iter().cloned());
    parts
}

/// The bytes of a key prefix from its values.
pub fn encode_prefix(values: Vec<Value>, parts: &KeyParts) -> Result<Vec<u8>> {
    if values.len() > parts.len() {
        return Err(invalid(format!("a bound of {} values for a key of {} parts", values.len(), parts.len())));
    }
    let mut out = Vec::with_capacity(48);
    for (value, (ty, desc)) in values.into_iter().zip(parts) {
        let value = match ty {
            Some(ty) => value.coerce(ty)?,
            None => value,
        };
        keys::encode(&mut out, &value, *desc);
    }
    Ok(out)
}

fn bound_prefix(ctx: &Ctx, scope: &Scope, exprs: &[Expr], parts: &KeyParts) -> Result<Vec<u8>> {
    encode_prefix(exprs.iter().map(|e| eval(ctx, scope, e)).collect::<Result<_>>()?, parts)
}

/// A range as the first key to read and the first key not to: `None` for
/// the tree's own ends. An empty range is `Ok(None)`.
pub(crate) fn range_bytes(ctx: &Ctx, scope: &Scope, range: &KeyRange, parts: &KeyParts) -> Result<Option<(Option<Vec<u8>>, Option<Vec<u8>>)>> {
    // The bytes of a bound, or `None` if it holds a NULL that is to
    // match nothing, as a comparison with NULL does.
    let prefix = |exprs: &[Expr]| -> Result<Option<Vec<u8>>> {
        let values = exprs.iter().map(|e| eval(ctx, scope, e)).collect::<Result<Vec<_>>>()?;
        if !range.nulls && values.iter().any(Value::is_null) {
            return Ok(None);
        }
        encode_prefix(values, parts).map(Some)
    };
    // One key, or every key that starts with the same values, is asked
    // for by giving them as both bounds: they are read and made into
    // bytes once, and the end is what follows them.
    if let (Bound::Included(lower), Bound::Included(upper)) = (&range.lower, &range.upper) {
        if lower == upper {
            return Ok(prefix(lower)?.map(|start| {
                let end = keys::successor(&start);
                (Some(start), end)
            }));
        }
    }
    let start = match &range.lower {
        Bound::Unbounded => None,
        Bound::Included(exprs) => match prefix(exprs)? {
            Some(bytes) => Some(bytes),
            None => return Ok(None),
        },
        Bound::Excluded(exprs) => match prefix(exprs)?.and_then(|bytes| keys::successor(&bytes)) {
            Some(next) => Some(next),
            None => return Ok(None),
        },
    };
    let end = match &range.upper {
        Bound::Unbounded => None,
        Bound::Included(exprs) => match prefix(exprs)? {
            Some(bytes) => keys::successor(&bytes),
            None => return Ok(None),
        },
        Bound::Excluded(exprs) => match prefix(exprs)? {
            Some(bytes) => Some(bytes),
            None => return Ok(None),
        },
    };
    if let (Some(s), Some(e)) = (&start, &end) {
        if s >= e {
            return Ok(None);
        }
    }
    Ok(Some((start, end)))
}

/// Walks a tree's entries between two keys, either way, until `f` says
/// stop. Returns whether it ran to the end.
fn walk_range(
    ctx: &Ctx,
    root: u32,
    start: Option<&[u8]>,
    end: Option<&[u8]>,
    reverse: bool,
    f: &mut dyn FnMut(&[u8], &[u8]) -> Result<bool>,
) -> Result<bool> {
    let mut cursor = Cursor::new(ctx.pages, root);
    if reverse {
        match end {
            Some(e) => cursor.seek_back(e, false)?,
            None => cursor.last()?,
        }
    } else {
        match start {
            Some(s) => cursor.seek(s)?,
            None => cursor.first()?,
        }
    }
    let mut n = 0u32;
    while let (Some(key), Some(value)) = (cursor.key(), cursor.value()) {
        let inside = if reverse { start.is_none_or(|s| key >= s) } else { end.is_none_or(|e| key < e) };
        if !inside {
            break;
        }
        if !f(key, value)? {
            return Ok(false);
        }
        n += 1;
        if n % 256 == 0 {
            ctx.check_deadline()?;
        }
        if reverse {
            cursor.prev()?;
        } else {
            cursor.next()?;
        }
    }
    Ok(true)
}

/// Where the primary key starts in an index entry's key.
pub fn entry_pk<'k>(key: &'k [u8], value: &[u8]) -> Result<&'k [u8]> {
    let mut pos = 0;
    let offset = crate::page::get_varint(value, &mut pos).ok_or_else(|| Error::corrupt("an index entry is malformed"))? as usize;
    key.get(offset..).ok_or_else(|| Error::corrupt("an index entry is malformed"))
}

pub fn fetch(ctx: &Ctx, table: &Table, pk: &[u8]) -> Result<Option<Row>> {
    #[cfg(feature = "cluster")]
    ctx.reads(|| crate::aside::Span::key(table.id, 0, pk))?;
    let found = btree::get(ctx.pages, table.root, pk)?;
    if found.is_some() {
        ctx.cost.row();
    }
    found.map(Row::parse).transpose()
}

fn fetch_indexed(ctx: &Ctx, table: &Table, pk: &[u8]) -> Result<Row> {
    fetch_indexed_into(ctx, table, pk, Vec::new())
}

/// `fetch_indexed`, with the row's bytes copied into `buf`.
fn fetch_indexed_into(ctx: &Ctx, table: &Table, pk: &[u8], mut buf: Vec<u8>) -> Result<Row> {
    buf.clear();
    if !btree::get_with(ctx.pages, table.root, pk, &mut |value| buf.extend_from_slice(value))? {
        return Err(Error::corrupt(format!("an index of table {:?} points at a row that is not there", table.name)));
    }
    ctx.cost.row();
    Row::parse(buf)
}

/// Hands each row of a scan to `on_hit` in one buffer, used again for
/// the next row once `on_hit` is done with it: `on_hit` sees a row only
/// by reference and keeps nothing of it but values made from it.
#[derive(Default)]
struct Spare(Vec<u8>);

impl Spare {
    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.0)
    }

    fn hand(&mut self, hit: Hit, on_hit: &mut dyn FnMut(&Hit) -> Result<bool>) -> Result<bool> {
        let go = on_hit(&hit)?;
        self.0 = hit.row.into_raw();
        Ok(go)
    }
}

/// Fails where `range`, a run of keys of `table`'s primary key or of an
/// index that begins with its shard key, gives each column of the shard
/// key one value at both its ends, and that key is another shard's: a
/// statement sent here by a map from before this shard was split, which
/// would find none of the rows it is for and say so as if there were
/// none. It is refused as an insert of another shard's row is
/// (`Tx::own`), and its sender reads the map again.
#[cfg(feature = "cluster")]
pub(crate) fn own_range(ctx: &Ctx, scope: &Scope, table: &Table, range: &KeyRange) -> Result<()> {
    let shard = &ctx.catalog.shard;
    let Some(key) = shard.keys.get(&table.id).map(|key| *key as usize).filter(|key| *key > 0) else { return Ok(()) };
    let (Bound::Included(lower) | Bound::Excluded(lower), Bound::Included(upper) | Bound::Excluded(upper)) = (&range.lower, &range.upper) else { return Ok(()) };
    if lower.len() < key || upper.len() < key {
        return Ok(());
    }
    let mut values = Vec::with_capacity(key);
    for ((i, lower), upper) in table.pk.iter().zip(lower).zip(upper).take(key) {
        let ty = &table.cols[*i].def.ty;
        let (Some(lower), Some(upper)) = (database_protocol::shard::stored(ty, &eval(ctx, scope, lower)?), database_protocol::shard::stored(ty, &eval(ctx, scope, upper)?)) else { return Ok(()) };
        if lower != upper {
            return Ok(());
        }
        values.push(lower);
    }
    if database_protocol::shard::holds(shard.number, shard.bits, database_protocol::shard::hash(&values)) {
        return Ok(());
    }
    Err(Error::db(ErrorCode::WrongShard, format!("rows of table {:?} with this shard key are not shard {}'s, by version {} of the map", table.name, shard.number, shard.map)))
}

/// Fails where a query that names no way in names one shard key by its
/// filter (`shard::keyed_by_filter`), and that key is another shard's:
/// as `own_range` does for one that names it by a run of keys.
#[cfg(feature = "cluster")]
fn own_filter(ctx: &Ctx, q: &Query, table: &Table) -> Result<()> {
    if q.filter.is_none() || !q.access.is_unnamed() {
        return Ok(());
    }
    let shard = &ctx.catalog.shard;
    let Some(key) = shard.keys.get(&table.id).map(|key| *key as usize).filter(|key| *key > 0) else { return Ok(()) };
    let columns: Vec<(String, Type)> = table.pk.iter().take(key).map(|i| (table.cols[*i].def.name.clone(), table.cols[*i].def.ty.clone())).collect();
    let type_of = |name: &str| table.cols.iter().find(|column| column.def.name == name).map(|column| column.def.ty.clone());
    let Some(values) = database_protocol::shard::keyed_by_filter(q, &columns, &type_of, ctx.params) else { return Ok(()) };
    if database_protocol::shard::holds(shard.number, shard.bits, database_protocol::shard::hash(&values)) {
        return Ok(());
    }
    Err(Error::db(ErrorCode::WrongShard, format!("rows of table {:?} with this shard key are not shard {}'s, by version {} of the map", table.name, shard.number, shard.map)))
}

/// Whether index `i` of `table` begins with the columns of its shard
/// key, as an index a shard map routes by does (`Split::leading`).
#[cfg(feature = "cluster")]
fn leads(ctx: &Ctx, table: &Table, i: usize) -> bool {
    let Some(key) = ctx.catalog.shard.keys.get(&table.id).map(|key| *key as usize).filter(|key| *key > 0) else { return false };
    let keys = &table.indexes[i].def.keys;
    keys.len() >= key && table.pk.iter().take(key).zip(keys).all(|(column, k)| !k.each && matches!(&k.expr, Expr::Column(None, name) if *name == table.cols[*column].def.name))
}

/// Reads the rows an access path names, in its order.
fn scan(ctx: &Ctx, table: &Table, alias: &str, access: &Access, outer: &Scope, on_hit: &mut dyn FnMut(&Hit) -> Result<bool>) -> Result<bool> {
    // What a part of an entry of the order reads is noted: the runs of
    // primary keys it names, or the whole table for any other way in.
    #[cfg(feature = "cluster")]
    if !matches!(access, Access::Primary { .. }) {
        ctx.reads(|| crate::aside::Span::table(table.id))?;
    }
    match access {
        Access::Primary { ranges, reverse } => {
            let parts = pk_parts(table);
            let mut spare = Spare::default();
            for range in ranges {
                #[cfg(feature = "cluster")]
                own_range(ctx, outer, table, range)?;
                let Some((start, end)) = range_bytes(ctx, outer, range, parts)? else { continue };
                #[cfg(feature = "cluster")]
                ctx.reads(|| crate::aside::Span { table: table.id, tree: 0, start: start.clone().unwrap_or_default(), end: end.clone() })?;
                let done = walk_range(ctx, table.root, start.as_deref(), end.as_deref(), *reverse, &mut |key, value| {
                    ctx.cost.row();
                    let mut buf = spare.take();
                    buf.clear();
                    buf.extend_from_slice(value);
                    spare.hand(Hit { pk: key, row: Row::parse(buf)?, depth: None, rank: None }, on_hit)
                })?;
                if !done {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Access::Index { index, ranges, reverse } => {
            let i = table.index(index)?;
            if matches!(table.indexes[i].def.kind, IndexKind::Summary { .. }) {
                return scan_groups(ctx, table, i, ranges, *reverse, outer, on_hit);
            }
            if !matches!(table.indexes[i].def.kind, IndexKind::Ordered) {
                return Err(invalid(format!("index {index:?} is a full-text index: use search")));
            }
            let parts = index_parts(table, i);
            // An index over the items of a list holds a row once per
            // item: give each row once.
            let mut seen = table.indexes[i].def.keys.iter().any(|k| k.each).then(HashSet::new);
            let mut spare = Spare::default();
            #[cfg(feature = "cluster")]
            let leads = leads(ctx, table, i);
            for range in ranges {
                #[cfg(feature = "cluster")]
                if leads {
                    own_range(ctx, outer, table, range)?;
                }
                let Some((start, end)) = range_bytes(ctx, outer, range, &parts)? else { continue };
                let done = walk_range(ctx, table.index_roots[i], start.as_deref(), end.as_deref(), *reverse, &mut |key, value| {
                    ctx.cost.entry();
                    let pk = entry_pk(key, value)?;
                    if let Some(seen) = &mut seen {
                        if !seen.insert(pk.to_vec()) {
                            return Ok(true);
                        }
                    }
                    let row = fetch_indexed_into(ctx, table, pk, spare.take())?;
                    spare.hand(Hit { pk, row, depth: None, rank: None }, on_hit)
                })?;
                if !done {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Access::Walk { start, parent, direction, index, prune, stop, max_depth } => {
            walk_tree(ctx, table, alias, outer, start, parent, *direction, index.as_deref(), prune.as_ref(), stop.as_ref(), *max_depth, on_hit)
        }
        Access::Search { index, prefix, query, match_prefix } => search(ctx, table, outer, index, prefix, query, *match_prefix, on_hit),
        Access::Whole => scan_rows(ctx, table, None, None, false, on_hit),
    }
}

/// Reads the groups of summary index `i` in ranges of its keys, each as
/// a row of the index's view: its keys, then its totals.
fn scan_groups(ctx: &Ctx, table: &Table, i: usize, ranges: &[KeyRange], reverse: bool, outer: &Scope, on_hit: &mut dyn FnMut(&Hit) -> Result<bool>) -> Result<bool> {
    let specs = crate::summary::specs(table, i)?;
    let mut parts = index_parts(table, i);
    parts.truncate(table.indexes[i].def.keys.len());
    for range in ranges {
        let Some((start, end)) = range_bytes(ctx, outer, range, &parts)? else { continue };
        // The groups are the part of the tree whose keys begin with
        // `GROUPS`; the members, after them, are never read here.
        let within = |bytes: Option<Vec<u8>>, otherwise: u8| {
            let mut key = vec![if bytes.is_some() { crate::summary::GROUPS } else { otherwise }];
            key.extend(bytes.unwrap_or_default());
            key
        };
        let (start, end) = (within(start, crate::summary::GROUPS), within(end, crate::summary::GROUPS + 1));
        let done = walk_range(ctx, table.index_roots[i], Some(&start), Some(&end), reverse, &mut |key, value| {
            ctx.cost.entry();
            let values = crate::summary::group_row(ctx, table, &specs, table.index_roots[i], key, value)?;
            on_hit(&Hit { pk: key, row: Row::from_values(&values), depth: None, rank: None })
        })?;
        if !done {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The table a query's rows are of: the view of a summary index it
/// names, whose rows are groups, or else its own table.
pub fn rows_table<'a>(table: &'a Table, access: &Access) -> &'a Table {
    if let Access::Index { index, .. } = access {
        if let Some(view) = table.index(index).ok().and_then(|i| table.indexes[i].view.as_deref()) {
            return view;
        }
    }
    table
}

/// Reads the rows of a run of primary keys, in key order or backwards.
fn scan_rows(ctx: &Ctx, table: &Table, start: Option<&[u8]>, end: Option<&[u8]>, reverse: bool, on_hit: &mut dyn FnMut(&Hit) -> Result<bool>) -> Result<bool> {
    walk_range(ctx, table.root, start, end, reverse, &mut |key, value| {
        ctx.cost.row();
        on_hit(&Hit { pk: key, row: Row::parse(value.to_vec())?, depth: None, rank: None })
    })
}

/// Primary keys packed end to end, with where each starts and how long
/// it is.
struct Keys {
    bytes: Vec<u8>,
    at: Vec<(u32, u32)>,
}

/// The primary keys of the entries in runs of an index's keys, sorted,
/// each once; or `None` if there are more than `most`. Only entries are
/// read.
fn gather(ctx: &Ctx, table: &Table, index: usize, spans: &[plan::Span], most: u64) -> Result<Option<Keys>> {
    let mut bytes: Vec<u8> = Vec::new();
    let mut keys: Vec<(u32, u32)> = Vec::new();
    for (start, end) in spans {
        let done = walk_range(ctx, table.index_roots[index], Some(start), end.as_deref(), false, &mut |key, value| {
            ctx.cost.entry();
            let pk = entry_pk(key, value)?;
            keys.push((bytes.len() as u32, pk.len() as u32));
            bytes.extend_from_slice(pk);
            Ok(keys.len() as u64 <= most && bytes.len() < u32::MAX as usize / 2)
        })?;
        if !done {
            return Ok(None);
        }
    }
    let key = |at: &(u32, u32)| &bytes[at.0 as usize..(at.0 + at.1) as usize];
    keys.sort_unstable_by(|a, b| key(a).cmp(key(b)));
    keys.dedup_by(|a, b| key(a) == key(b));
    Ok(Some(Keys { bytes, at: keys }))
}

/// The most entries an index's range may hold and still be read through
/// the index: a quarter of the table's rows, where that is more than a
/// few, and never more than about a million. A larger range is given up
/// for the whole table, which reads in key order as cheaply and holds
/// no keys to be sorted.
fn most_gathered(table: &Table) -> u64 {
    (table.rows / 4).clamp(1024, 1 << 20)
}

/// Reads the rows of a way in that was chosen for a query that named
/// none (`plan::choose`), or the whole table if none was, and notes
/// which it was. The rows come in primary key order, as the whole table
/// gives them, except from a tree read in the query's own order.
fn scan_chosen(ctx: &Ctx, table: &Table, choice: Option<Choice>, on_hit: &mut dyn FnMut(&Hit) -> Result<bool>) -> Result<bool> {
    #[cfg(feature = "cluster")]
    ctx.reads(|| crate::aside::Span::table(table.id))?;
    let index_name = |tree: Tree| match tree {
        Tree::Primary => None,
        Tree::Index(i) => Some(table.indexes[i].def.name.clone()),
    };
    match choice {
        Some(Choice::Range { tree: Tree::Primary, spans }) => {
            ctx.cost.chose(&table.name, Way::Primary);
            for (start, end) in &spans {
                if !scan_rows(ctx, table, Some(start), end.as_deref(), false, on_hit)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Some(Choice::Range { tree: Tree::Index(i), spans }) => {
            // Entries first, all of them: the rows are then read in
            // primary key order, the order the whole table has.
            let Some(keys) = gather(ctx, table, i, &spans, most_gathered(table))? else {
                ctx.cost.chose(&table.name, Way::Whole);
                return scan_rows(ctx, table, None, None, false, on_hit);
            };
            ctx.cost.chose(&table.name, Way::Index(table.indexes[i].def.name.clone()));
            for (n, (at, len)) in keys.at.iter().enumerate() {
                if n % 256 == 255 {
                    ctx.check_deadline()?;
                }
                let pk = &keys.bytes[*at as usize..(*at + *len) as usize];
                if !on_hit(&Hit { pk, row: fetch_indexed(ctx, table, pk)?, depth: None, rank: None })? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Some(Choice::Ordered { tree, span: (start, end), reverse }) => {
            ctx.cost.chose(&table.name, Way::InOrder(index_name(tree)));
            match tree {
                Tree::Primary => scan_rows(ctx, table, Some(&start), end.as_deref(), reverse, on_hit),
                Tree::Index(i) => walk_range(ctx, table.index_roots[i], Some(&start), end.as_deref(), reverse, &mut |key, value| {
                    ctx.cost.entry();
                    let pk = entry_pk(key, value)?;
                    on_hit(&Hit { pk, row: fetch_indexed(ctx, table, pk)?, depth: None, rank: None })
                }),
            }
        }
        None => {
            ctx.cost.chose(&table.name, Way::Whole);
            scan_rows(ctx, table, None, None, false, on_hit)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_tree(
    ctx: &Ctx,
    table: &Table,
    alias: &str,
    outer: &Scope,
    start: &[Vec<Expr>],
    parent: &str,
    direction: Direction,
    index: Option<&str>,
    prune: Option<&Expr>,
    stop: Option<&Expr>,
    max_depth: u32,
    on_hit: &mut dyn FnMut(&Hit) -> Result<bool>,
) -> Result<bool> {
    let parent_col = table.col(parent)?;
    let [pk_col] = table.pk[..] else { return Err(invalid("a tree walk needs a table with a one-column primary key")) };
    let parts = pk_parts(table);
    let child_index = match (direction, index) {
        (Direction::Down, Some(name)) => {
            let i = table.index(name)?;
            if !matches!(table.indexes[i].def.kind, IndexKind::Ordered) {
                return Err(invalid(format!("index {name:?} is not an ordered index: a tree walk reads an entry per row")));
            }
            let first = table.indexes[i].def.keys.first();
            if !matches!(first, Some(key) if key.expr == Expr::Column(None, parent.to_string()) && !key.each && !key.desc) {
                return Err(invalid(format!("the first key of index {name:?} must be the column {parent:?}")));
            }
            Some(i)
        }
        (Direction::Down, None) => return Err(invalid("walking down a tree needs an index on the parent column")),
        (Direction::Up, _) => None,
    };
    // Whether a row passes `expr`, read in its own frame.
    let test = |row: &Row, expr: Option<&Expr>, default: bool| -> Result<bool> {
        let Some(expr) = expr else { return Ok(default) };
        let frame = [Frame { alias, table, row: Some(row) }];
        holds(ctx, &Scope { frames: &frame, outer: Some(outer), ..Scope::default() }, expr)
    };
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    // The rows of the depth being followed: each one's key, and the value
    // that leads on (its own key going down, its parent's going up).
    let mut level: Vec<Value> = Vec::new();
    let link = |row: &Row| -> Result<Value> {
        let col = if direction == Direction::Down { pk_col } else { parent_col };
        eval::frame_value(ctx, &Frame { alias, table, row: Some(row) }, col)
    };
    for key in start {
        let pk = bound_prefix(ctx, outer, key, parts)?;
        if !seen.insert(pk.clone()) {
            continue;
        }
        let Some(row) = fetch(ctx, table, &pk)? else { continue };
        let follow = !test(&row, stop, false)?;
        let next = link(&row)?;
        if !on_hit(&Hit { pk: &pk, row, depth: Some(0), rank: None })? {
            return Ok(false);
        }
        if follow {
            level.push(next);
        }
    }
    let mut depth = 0i64;
    while !level.is_empty() && depth < i64::from(max_depth) {
        depth += 1;
        ctx.check_deadline()?;
        let mut next_level = Vec::new();
        let mut reach = |pk: Vec<u8>, row: Row, next_level: &mut Vec<Value>| -> Result<bool> {
            if seen.contains(&pk) || !test(&row, prune, true)? {
                return Ok(true);
            }
            seen.insert(pk.clone());
            let follow = !test(&row, stop, false)?;
            let next = link(&row)?;
            if !on_hit(&Hit { pk: &pk, row, depth: Some(depth), rank: None })? {
                return Ok(false);
            }
            if follow {
                next_level.push(next);
            }
            Ok(true)
        };
        for value in level {
            if value.is_null() {
                continue;
            }
            match child_index {
                Some(i) => {
                    let prefix = encode_prefix(vec![value], &index_parts(table, i))?;
                    let end = keys::successor(&prefix);
                    let done = walk_range(ctx, table.index_roots[i], Some(&prefix), end.as_deref(), false, &mut |key, entry| {
                        ctx.cost.entry();
                        let pk = entry_pk(key, entry)?;
                        reach(pk.to_vec(), fetch_indexed(ctx, table, pk)?, &mut next_level)
                    })?;
                    if !done {
                        return Ok(false);
                    }
                }
                None => {
                    let pk = encode_prefix(vec![value], parts)?;
                    if let Some(row) = fetch(ctx, table, &pk)? {
                        if !reach(pk, row, &mut next_level)? {
                            return Ok(false);
                        }
                    }
                }
            }
        }
        level = next_level;
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn search(ctx: &Ctx, table: &Table, outer: &Scope, index: &str, prefix: &[Expr], query: &Expr, match_prefix: bool, on_hit: &mut dyn FnMut(&Hit) -> Result<bool>) -> Result<bool> {
    let i = table.index(index)?;
    let def = &table.indexes[i].def;
    if !matches!(def.kind, IndexKind::FullText { .. }) {
        return Err(invalid(format!("index {index:?} is not a full-text index")));
    }
    if prefix.len() != def.keys.len() {
        return Err(invalid(format!("a search of {index:?} must give its {} leading keys", def.keys.len())));
    }
    let query = match eval(ctx, outer, query)? {
        Value::Null => return Ok(true),
        Value::Text(s) => s,
        other => return Err(Error::Db(DbError::type_mismatch(format!("a search query is text, not {}", other.type_name())))),
    };
    // A leading key that is NULL equals no row's.
    let lead = prefix.iter().map(|e| eval(ctx, outer, e)).collect::<Result<Vec<_>>>()?;
    if lead.iter().any(Value::is_null) {
        return Ok(true);
    }
    let lead = encode_prefix(lead, &index_parts(table, i))?;
    let hits = crate::fts::search(ctx, table, i, &lead, &query, match_prefix)?;
    ctx.cost.entries(hits.len() as u64);
    for (n, (pk, rank)) in hits.into_iter().enumerate() {
        if n % 256 == 255 {
            ctx.check_deadline()?;
        }
        let row = fetch_indexed(ctx, table, &pk)?;
        if !on_hit(&Hit { pk: &pk, row, depth: None, rank: Some(rank) })? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The table a query reads. A query of no table reads one that has no
/// columns and a single row, so that what it selects is computed once.
///
/// The table is lent for as long as the catalog is, and no share in it
/// is taken: every thread that reads a table would be counted in and out
/// of it for each query, in memory they all write to.
fn table_of<'a>(ctx: &Ctx<'a>, name: &str) -> Result<&'a Table> {
    static NONE: OnceLock<Table> = OnceLock::new();
    if !name.is_empty() {
        // What the statement brought with it is nobody's to be refused.
        #[cfg(feature = "cluster")]
        if let Some(given) = ctx.given(name) {
            return Ok(given.table());
        }
        // Every read of a table by a statement begins here: the table a
        // query names, each it joins, and those of the queries inside its
        // expressions. Asked before the table is looked for, so that the
        // answer does not say whether there is one.
        if let Some(role) = ctx.role {
            role.need(name, database_protocol::rights::Rights::READ)?;
        }
        return Ok(ctx.catalog.table(name)?);
    }
    Ok(NONE.get_or_init(|| {
        let meta = TableMeta { id: 0, name: String::new(), cols: Vec::new(), by_name: Default::default(), pk: Vec::new(), indexes: Vec::new(), foreign_keys: Vec::new(), checks: Vec::new(), volatile: true, pk_parts: Default::default() };
        Table::empty(meta)
    }))
}

/// Calls `f` for each row of `q` that survives its joins and its filter,
/// with the scope the row is read in and the hit on the query's own
/// table. `f` returns false to stop; `stopped` is then set, to tell that
/// apart from a join that merely reached its limit.
pub fn for_each_match(ctx: &Ctx, q: &Query, outer: &Scope, stopped: &Cell<bool>, f: &mut dyn FnMut(&Scope, &Hit) -> Result<bool>) -> Result<()> {
    let table = table_of(ctx, &q.table)?;
    let alias = q.alias.as_deref().unwrap_or(&table.name);
    #[cfg(feature = "cluster")]
    own_filter(ctx, q, table)?;
    let chosen = chooses(ctx, q).then(|| plan::choose(ctx, q, table, alias, outer, false));
    matches_through(ctx, q, table, alias, chosen, outer, stopped, f)
}

/// Whether a query's way in is the server's to choose: it names none,
/// it reads a table, and choosing is not turned off.
fn chooses(ctx: &Ctx, q: &Query) -> bool {
    ctx.plan && q.access.is_unnamed() && !q.table.is_empty()
}

/// `for_each_match`, reading the query's table by the access path it
/// names (`chosen` is `None`) or by what was chosen for it.
#[allow(clippy::too_many_arguments)]
fn matches_through(ctx: &Ctx, q: &Query, table: &Table, alias: &str, chosen: Option<Option<Choice>>, outer: &Scope, stopped: &Cell<bool>, f: &mut dyn FnMut(&Scope, &Hit) -> Result<bool>) -> Result<()> {
    if q.table.is_empty() {
        let hit = Hit { pk: &[], row: Row::from_values(&[]), depth: None, rank: None };
        let frame = [Frame { alias, table, row: Some(&hit.row) }];
        let scope = Scope { frames: &frame, outer: Some(outer), ..Scope::default() };
        return join_level(ctx, q, 0, &scope, &hit, stopped, f);
    }
    #[cfg(feature = "cluster")]
    if let Some(given) = ctx.given(&q.table) {
        let Some(row) = given.row(ctx, q, outer)? else { return Ok(()) };
        let hit = Hit { pk: &[], row: Row::from_values(&[]), depth: None, rank: None };
        let frame = [Frame { alias, table, row: Some(row) }];
        let scope = Scope { frames: &frame, outer: Some(outer), ..Scope::default() };
        return join_level(ctx, q, 0, &scope, &hit, stopped, f);
    }
    // What the rows are read as: the table's own, or the groups of a
    // summary index the query names.
    let shown = if chosen.is_none() { rows_table(table, &q.access) } else { table };
    let mut on_hit = |hit: &Hit| {
        let frame = [Frame { alias, table: shown, row: Some(&hit.row) }];
        let scope = Scope { frames: &frame, depth: hit.depth, rank: hit.rank, outer: Some(outer), ..Scope::default() };
        join_level(ctx, q, 0, &scope, hit, stopped, f)?;
        Ok(!stopped.get())
    };
    match chosen {
        None => scan(ctx, table, alias, &q.access, outer, &mut on_hit)?,
        Some(choice) => scan_chosen(ctx, table, choice, &mut on_hit)?,
    };
    Ok(())
}

fn join_level(ctx: &Ctx, q: &Query, level: usize, scope: &Scope, base: &Hit, stopped: &Cell<bool>, f: &mut dyn FnMut(&Scope, &Hit) -> Result<bool>) -> Result<()> {
    let Some(join) = q.joins.get(level) else { return finish_row(ctx, q, scope, base, stopped, f) };
    let inner = &join.query;
    if inner.is_aggregate() || !inner.order_by.is_empty() || inner.offset != 0 || inner.unnest.is_some() {
        return Err(invalid("a join reads rows in key order: it cannot group, sort, skip or repeat them"));
    }
    let mut matches = 0u64;
    let full = Cell::new(false);
    // A join limited to no rows matches none: nothing is read for it.
    if inner.limit != Some(0) {
        for_each_match(ctx, inner, scope, &full, &mut |joined, _| {
            matches += 1;
            join_level(ctx, q, level + 1, joined, base, stopped, f)?;
            // Stop this join's read when the whole query is done, or when
            // the join has given as many rows as it was asked for.
            Ok(!stopped.get() && inner.limit.is_none_or(|limit| matches < limit))
        })?;
    }
    if matches == 0 && join.kind == JoinKind::Left && !stopped.get() {
        let table = table_of(ctx, &inner.table)?;
        // Padded as the rows it would have given: a summary index's are
        // its groups.
        let shown = rows_table(table, &inner.access);
        let frame = [Frame { alias: inner.alias.as_deref().unwrap_or(&table.name), table: shown, row: None }];
        let padded = Scope { frames: &frame, outer: Some(scope), ..Scope::default() };
        join_level(ctx, q, level + 1, &padded, base, stopped, f)?;
    }
    Ok(())
}

fn finish_row(ctx: &Ctx, q: &Query, scope: &Scope, base: &Hit, stopped: &Cell<bool>, f: &mut dyn FnMut(&Scope, &Hit) -> Result<bool>) -> Result<()> {
    let mut pass = |scope: &Scope| -> Result<()> {
        if let Some(filter) = &q.filter {
            if !holds(ctx, scope, filter)? {
                return Ok(());
            }
        }
        if !f(scope, base)? {
            stopped.set(true);
        }
        Ok(())
    };
    match &q.unnest {
        None => pass(scope),
        Some(each) => {
            let items = match eval(ctx, scope, &each.expr)? {
                Value::Null => return Ok(()),
                Value::List(items) => items,
                other => return Err(Error::Db(DbError::type_mismatch(format!("each expects a list, got {}", other.type_name())))),
            };
            #[cfg(feature = "cluster")]
            let (items, once) = each_once(items);
            let mut seen: Vec<&Value> = Vec::new();
            for item in &items {
                #[cfg(feature = "cluster")]
                if once {
                    ctx.check_deadline()?;
                    pass(&Scope { item: Some((&each.name, item)), outer: Some(scope), ..Scope::default() })?;
                    if stopped.get() {
                        break;
                    }
                    continue;
                }
                if seen.iter().any(|s| s.same(item)) {
                    continue;
                }
                seen.push(item);
                pass(&Scope { item: Some((&each.name, item)), outer: Some(scope), ..Scope::default() })?;
                if stopped.get() {
                    break;
                }
            }
            Ok(())
        }
    }
}

/// A list for `each`, with its repeated items left out if it is a long
/// one of plain values of one kind, and whether they were: of such
/// values the bytes tell which are the same, where comparing each with
/// every other takes the square of a list's length. The rows of a query
/// over many shards come as such a list (`docs/SCALING.md`, section 6).
#[cfg(feature = "cluster")]
fn each_once(mut items: Vec<Value>) -> (Vec<Value>, bool) {
    const MANY: usize = 64;
    let plain = |item: &Value| match item {
        Value::Float(f) => f.is_finite(),
        Value::Json(_) | Value::List(_) => false,
        _ => true,
    };
    let kind = items.first().map(std::mem::discriminant);
    if items.len() < MANY || !items.iter().all(|item| Some(std::mem::discriminant(item)) == kind && plain(item)) {
        return (items, false);
    }
    let mut seen = HashSet::with_capacity(items.len());
    items.retain(|item| seen.insert(row_key(std::slice::from_ref(item))));
    (items, true)
}

/// A row's values as bytes that are equal exactly when the rows are the
/// same, for grouping and for DISTINCT.
pub fn row_key(values: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for value in values {
        // Numbers of different kinds that are equal must agree.
        match value {
            Value::Int(n) => keys::encode(&mut out, &Value::Decimal((*n).into()), false),
            Value::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => keys::encode(&mut out, &Value::Decimal((*f as i64).into()), false),
            other => keys::encode(&mut out, other, false),
        }
    }
    out
}

/// Rows, each after its sort keys, sorted by those keys: the one sort of
/// rows there is, so that it is compiled once.
fn sort_rows(rows: &mut [(Vec<Value>, Vec<Value>)], order: &[Order]) {
    rows.sort_by(|a, b| order_cmp(&a.0, &b.0, order));
}

pub fn order_cmp(a: &[Value], b: &[Value], order: &[Order]) -> Ordering {
    for ((x, y), o) in a.iter().zip(b).zip(order) {
        let nulls_last = o.nulls_last.unwrap_or(!o.desc);
        let c = match (x.is_null(), y.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => {
                if nulls_last {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            (false, true) => {
                if nulls_last {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (false, false) => {
                let c = x.sort_cmp(y);
                if o.desc {
                    c.reverse()
                } else {
                    c
                }
            }
        };
        if c != Ordering::Equal {
            return c;
        }
    }
    Ordering::Equal
}

/// What a query returns for each row: the names, and how each is found.
fn outputs(q: &Query, table: &Table) -> (Vec<String>, Option<Vec<usize>>) {
    if q.select.is_empty() {
        let live: Vec<usize> = (0..table.cols.len()).filter(|i| !table.cols[*i].dropped).collect();
        (live.iter().map(|i| table.cols[*i].def.name.clone()).collect(), Some(live))
    } else {
        (q.select.iter().map(|s| s.name.clone()).collect(), None)
    }
}

/// How each selected item is evaluated, where the query reads one table
/// and nothing but its row can be named by the items: its columns are
/// then found once, not for every row. `None` where they cannot be.
fn picks<'q>(q: &'q Query, table: &Table) -> Option<Vec<Pick<'q>>> {
    if q.table.is_empty() || !q.joins.is_empty() || q.unnest.is_some() || q.select.is_empty() {
        return None;
    }
    let alias = q.alias.as_deref().unwrap_or(&table.name);
    Some(q.select.iter().map(|item| Pick::new(table, alias, &item.expr)).collect())
}

fn project(ctx: &Ctx, q: &Query, scope: &Scope, table: &Table, all: &Option<Vec<usize>>, picks: Option<&[Pick]>, hit: &Hit) -> Result<Vec<Value>> {
    if let Some(picks) = picks {
        let mut row = Vec::with_capacity(picks.len());
        for pick in picks {
            row.push(pick.eval(ctx, scope)?);
        }
        return Ok(row);
    }
    match all {
        Some(cols) => {
            let frame = Frame { alias: "", table, row: Some(&hit.row) };
            let mut row = Vec::with_capacity(cols.len());
            for i in cols {
                row.push(eval::frame_value(ctx, &frame, *i)?);
            }
            Ok(row)
        }
        None => {
            // Collected by hand: through `collect` a fallible iterator
            // gives no size, and the row is grown a step at a time.
            let mut row = Vec::with_capacity(q.select.len());
            for item in &q.select {
                row.push(eval(ctx, scope, &item.expr)?);
            }
            Ok(row)
        }
    }
}

/// Runs a query to its rows.
pub fn query(ctx: &Ctx, q: &Query, outer: &Scope) -> Result<RowSet> {
    let table = table_of(ctx, &q.table)?;
    if q.is_aggregate() {
        return aggregate(ctx, q, outer);
    }
    let shown = rows_table(table, &q.access);
    let (columns, all) = outputs(q, shown);
    let picks = picks(q, shown);
    let stopped = Cell::new(false);
    let wanted = q.limit.map(|limit| q.offset.saturating_add(limit));
    let mut total = 0u64;
    let mut distinct: Option<HashSet<Vec<u8>>> = q.distinct.then(HashSet::new);
    let alias = q.alias.as_deref().unwrap_or(&table.name);
    // A sorted page of a table's own rows may be read from a tree that
    // is in that order, and then needs no sort: it stops when it is
    // full (R-Q24).
    let page = !q.order_by.is_empty() && wanted.is_some() && !q.with_total && !q.distinct && q.joins.is_empty();
    #[cfg(feature = "cluster")]
    own_filter(ctx, q, table)?;
    let chosen = chooses(ctx, q).then(|| plan::choose(ctx, q, table, alias, outer, page));
    let in_order = matches!(chosen, Some(Some(Choice::Ordered { .. })));

    if q.order_by.is_empty() || in_order {
        // Room for the rows a limit asks for, within reason, at once.
        let mut rows = Vec::with_capacity(q.limit.map_or(0, |limit| limit.min(1024) as usize));
        matches_through(ctx, q, table, alias, chosen, outer, &stopped, &mut |scope, hit| {
            let row = project(ctx, q, scope, shown, &all, picks.as_deref(), hit)?;
            if let Some(seen) = &mut distinct {
                if !seen.insert(row_key(&row)) {
                    return Ok(true);
                }
            }
            total += 1;
            if total > q.offset && wanted.is_none_or(|w| total <= w) {
                rows.push(row);
            }
            // With nothing to sort and no total asked for, stop reading
            // as soon as the page is full.
            Ok(q.with_total || wanted.is_none_or(|w| total < w))
        })?;
        let affected = rows.len() as u64;
        return Ok(RowSet { columns, rows, affected, total: q.with_total.then_some(total) });
    }

    // Sorted: gather each row with its sort keys. With a limit, only the
    // best rows so far are kept.
    let mut rows: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    let sort = |rows: &mut Vec<(Vec<Value>, Vec<Value>)>| sort_rows(rows, &q.order_by);
    matches_through(ctx, q, table, alias, chosen, outer, &stopped, &mut |scope, hit| {
        let row = project(ctx, q, scope, shown, &all, picks.as_deref(), hit)?;
        if let Some(seen) = &mut distinct {
            if !seen.insert(row_key(&row)) {
                return Ok(true);
            }
        }
        total += 1;
        let named = Scope { named: Some((&columns, &row)), outer: Some(scope), ..Scope::default() };
        let keys = q.order_by.iter().map(|o| eval(ctx, &named, &o.expr)).collect::<Result<Vec<_>>>()?;
        rows.push((keys, row));
        if let Some(w) = wanted {
            if rows.len() as u64 > w.saturating_mul(2).saturating_add(64) {
                sort(&mut rows);
                rows.truncate(w as usize);
            }
        }
        Ok(true)
    })?;
    sort(&mut rows);
    let rows: Vec<Vec<Value>> = rows.into_iter().skip(q.offset as usize).take(q.limit.unwrap_or(u64::MAX) as usize).map(|(_, row)| row).collect();
    let affected = rows.len() as u64;
    Ok(RowSet { columns, rows, affected, total: q.with_total.then_some(total) })
}

// ------------------------------------------------------------ aggregates

fn children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::Not(a) | Expr::IsNull(a, _) | Expr::Neg(a) | Expr::Cast(a, _, _) => vec![a],
        Expr::And(parts) | Expr::Or(parts) | Expr::List(parts) | Expr::Call(_, parts) => parts.iter().collect(),
        Expr::Cmp(_, a, b) | Expr::Arith(_, a, b) | Expr::In(a, b, _) => vec![a, b],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        Expr::Case(branches, otherwise) => branches.iter().flat_map(|(c, v)| [c, v]).chain(otherwise.as_deref()).collect(),
        _ => Vec::new(),
    }
}

/// Whether an expression names one of the query's selected items.
fn names_output(e: &Expr, outputs: &[&str]) -> bool {
    let mut found = false;
    e.visit(&mut |part| found |= matches!(part, Expr::Column(None, name) if outputs.contains(&name.as_str())));
    found
}

/// Splits an expression into its aggregates and the largest parts that
/// hold none: the latter are the same for every row of a group, and are
/// computed from its first. A part that names a selected item (`outputs`,
/// for sort keys and `having`) is left to be read from the group's output.
fn split<'q>(e: &'q Expr, outputs: &[&str], plain: &mut Vec<&'q Expr>, aggs: &mut Vec<&'q Expr>) {
    if matches!(e, Expr::Agg { .. }) {
        aggs.push(e);
    } else if !e.has_aggregate() && !names_output(e, outputs) {
        plain.push(e);
    } else if !matches!(e, Expr::Column(..)) {
        for child in children(e) {
            split(child, outputs, plain, aggs);
        }
    }
}

pub(crate) enum Acc {
    Count(u64),
    Sum(Value),
    Best(Value),
    Avg(Value, u64),
    Collect(Vec<Value>),
    Bool(Option<bool>),
}

pub(crate) struct Group {
    pub(crate) known: AggValues,
    pub(crate) accs: Vec<Acc>,
    pub(crate) seen: Vec<HashSet<Vec<u8>>>,
}

fn add(a: &Value, b: &Value) -> Result<Value> {
    if a.is_null() {
        return Ok(b.clone());
    }
    eval::arith(ArithOp::Add, a, b)
}

/// The parts of a query that groups: the largest parts of what it
/// selects, tests and sorts by that hold no aggregate, and its
/// aggregates, each where it stands in the query.
fn parts_of(q: &Query) -> Result<(Vec<&Expr>, Vec<&Expr>)> {
    if q.select.is_empty() {
        return Err(invalid("a query that groups must say what to select"));
    }
    if q.distinct {
        return Err(invalid("distinct applies to rows, not to groups: group by the columns instead"));
    }
    let (mut plain, mut agg_nodes) = (Vec::new(), Vec::new());
    for item in &q.select {
        split(&item.expr, &[], &mut plain, &mut agg_nodes);
    }
    // A sort key or a `having` may name a selected item instead of
    // repeating its expression.
    let outputs: Vec<&str> = q.select.iter().map(|s| s.name.as_str()).collect();
    for e in q.having.iter().chain(q.order_by.iter().map(|o| &o.expr)) {
        split(e, &outputs, &mut plain, &mut agg_nodes);
    }
    for e in &q.group_by {
        if e.has_aggregate() {
            return Err(invalid("a group key cannot hold an aggregate"));
        }
    }
    Ok((plain, agg_nodes))
}

/// A group of no rows yet.
fn new_group(agg_nodes: &[&Expr], known: AggValues) -> Group {
    Group {
        known,
        accs: agg_nodes
            .iter()
            .map(|node| match node {
                Expr::Agg { func: AggFunc::Count, .. } => Acc::Count(0),
                Expr::Agg { func: AggFunc::Sum, .. } => Acc::Sum(Value::Null),
                Expr::Agg { func: AggFunc::Min | AggFunc::Max, .. } => Acc::Best(Value::Null),
                Expr::Agg { func: AggFunc::Avg, .. } => Acc::Avg(Value::Null, 0),
                Expr::Agg { func: AggFunc::Collect, .. } => Acc::Collect(Vec::new()),
                _ => Acc::Bool(None),
            })
            .collect(),
        seen: agg_nodes.iter().map(|_| HashSet::new()).collect(),
    }
}

/// Whether `value` takes the place of `best`, the least or the greatest
/// so far.
fn betters(func: AggFunc, value: &Value, best: &Value) -> Result<bool> {
    if best.is_null() {
        return Ok(true);
    }
    let o = eval::compare(value, best)?.unwrap_or(Ordering::Equal);
    Ok(if func == AggFunc::Min { o == Ordering::Less } else { o == Ordering::Greater })
}

fn aggregate(ctx: &Ctx, q: &Query, outer: &Scope) -> Result<RowSet> {
    let (plain, agg_nodes) = parts_of(q)?;

    let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    let stopped = Cell::new(false);
    let mut row = |scope: &Scope, _: &Hit| {
        let key = row_key(&q.group_by.iter().map(|e| eval(ctx, scope, e)).collect::<Result<Vec<_>>>()?);
        let g = match index.get(&key) {
            Some(g) => *g,
            None => {
                let mut known = AggValues::new();
                for e in &plain {
                    known.insert(*e as *const Expr, eval(ctx, scope, e)?);
                }
                groups.push(new_group(&agg_nodes, known));
                index.insert(key, groups.len() - 1);
                groups.len() - 1
            }
        };
        let group = &mut groups[g];
        for (n, node) in agg_nodes.iter().enumerate() {
            let Expr::Agg { func, arg, filter, distinct } = node else { unreachable!() };
            if let Some(filter) = filter {
                if !holds(ctx, scope, filter)? {
                    continue;
                }
            }
            let value = match arg {
                Some(arg) => eval(ctx, scope, arg)?,
                None => Value::Bool(true),
            };
            if value.is_null() && *func != AggFunc::Collect {
                continue;
            }
            if *distinct && !group.seen[n].insert(row_key(std::slice::from_ref(&value))) {
                continue;
            }
            match &mut group.accs[n] {
                Acc::Count(count) => *count += 1,
                Acc::Sum(sum) => *sum = add(sum, &value)?,
                Acc::Best(best) => {
                    if betters(*func, &value, best)? {
                        *best = value;
                    }
                }
                Acc::Avg(sum, count) => {
                    *sum = add(sum, &value)?;
                    *count += 1;
                }
                Acc::Collect(items) => items.push(value),
                Acc::Bool(state) => {
                    let b = eval::truth(&value)?.unwrap_or(false);
                    *state = Some(match (*state, func) {
                        (None, _) => b,
                        (Some(s), AggFunc::BoolAnd) => s && b,
                        (Some(s), _) => s || b,
                    });
                }
            }
        }
        Ok(true)
    };
    #[cfg(not(feature = "cluster"))]
    for_each_match(ctx, q, outer, &stopped, &mut row)?;
    // In a cluster's build the rows are read where they lie, if the
    // query is one that can be (`fast.rs`): else as here, by the way in
    // that was found for it.
    #[cfg(feature = "cluster")]
    {
        let table = table_of(ctx, &q.table)?;
        let alias = q.alias.as_deref().unwrap_or(&table.name);
        own_filter(ctx, q, table)?;
        let chosen = chooses(ctx, q).then(|| plan::choose(ctx, q, table, alias, outer, false));
        match crate::fast::groups(ctx, q, table, alias, chosen.as_ref(), outer, &plain, &agg_nodes)? {
            Some(found) => groups = found,
            None => matches_through(ctx, q, table, alias, chosen, outer, &stopped, &mut row)?,
        }
    }

    // With no group keys there is always one group, even of no rows.
    if groups.is_empty() && q.group_by.is_empty() {
        let mut known = AggValues::new();
        for e in &plain {
            known.insert(*e as *const Expr, eval(ctx, outer, e).unwrap_or(Value::Null));
        }
        groups.push(new_group(&agg_nodes, known));
    }
    groups_out(ctx, q, outer, &agg_nodes, groups)
}

/// The rows a grouping query gives for its groups, each with what its
/// aggregates came to: tested, sorted and cut as the query says.
fn groups_out(ctx: &Ctx, q: &Query, outer: &Scope, agg_nodes: &[&Expr], groups: Vec<Group>) -> Result<RowSet> {
    let columns: Vec<String> = q.select.iter().map(|s| s.name.clone()).collect();
    let mut out: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();
    for mut group in groups {
        for (node, acc) in agg_nodes.iter().zip(group.accs.drain(..)) {
            let value = match acc {
                Acc::Count(n) => Value::Int(n as i64),
                Acc::Sum(v) | Acc::Best(v) => v,
                Acc::Avg(_, 0) => Value::Null,
                Acc::Avg(sum, n) => match sum {
                    Value::Decimal(d) => d.checked_div(&(n as i64).into()).map_or(Value::Null, Value::Decimal),
                    other => Value::Float(other.as_f64().unwrap_or(f64::NAN) / n as f64),
                },
                Acc::Collect(items) => Value::List(items),
                Acc::Bool(state) => state.map_or(Value::Null, Value::Bool),
            };
            group.known.insert(*node as *const Expr, value);
        }
        let scope = Scope { aggs: Some(&group.known), outer: Some(outer), ..Scope::default() };
        let row = q.select.iter().map(|s| eval(ctx, &scope, &s.expr)).collect::<Result<Vec<_>>>()?;
        let named = Scope { aggs: Some(&group.known), named: Some((&columns, &row)), outer: Some(outer), ..Scope::default() };
        if let Some(having) = &q.having {
            if !holds(ctx, &named, having)? {
                continue;
            }
        }
        let keys = q.order_by.iter().map(|o| eval(ctx, &named, &o.expr)).collect::<Result<Vec<_>>>()?;
        out.push((keys, row));
    }
    if !q.order_by.is_empty() {
        sort_rows(&mut out, &q.order_by);
    }
    let total = out.len() as u64;
    let rows: Vec<Vec<Value>> = out.into_iter().skip(q.offset as usize).take(q.limit.unwrap_or(u64::MAX) as usize).map(|(_, row)| row).collect();
    let affected = rows.len() as u64;
    Ok(RowSet { columns, rows, affected, total: q.with_total.then_some(total) })
}

/// Which key of a grouping query a part of it is, where the part is a
/// column that the query groups by: a shard says it once, as the key.
#[cfg(feature = "cluster")]
fn key_of(q: &Query, part: &Expr) -> Option<usize> {
    q.group_by.iter().position(|key| matches!(key, Expr::Column(..)) && key == part)
}

/// Whether a shard says how many rows it had of a group: where that
/// tells whose word to take for a part of the query that is no key, or
/// whether a group that is always there had any.
#[cfg(feature = "cluster")]
fn says_rows(q: &Query, plain: &[&Expr]) -> bool {
    q.group_by.is_empty() || plain.iter().any(|e| key_of(q, e).is_none())
}

/// A query that groups or aggregates, as each shard of a sharded
/// database is asked it when it reads several: the shard's groups,
/// each with its group keys, the other parts of the query that hold no
/// aggregate, how many rows the shard had of it, and what each
/// aggregate came to there. An average is asked for as its sum and its
/// count. `of_shards` makes the query's answer of what they give
/// (`docs/SCALING.md`, section 6).
#[cfg(feature = "cluster")]
pub fn asked_of_each_shard(q: &Query) -> Result<Query> {
    let (plain, agg_nodes) = parts_of(q)?;
    let mut each = q.clone();
    (each.having, each.offset, each.limit, each.with_total) = (None, 0, None, false);
    each.order_by.clear();
    let item = |name: String, expr: Expr| Select { name, expr };
    each.select = q.group_by.iter().enumerate().map(|(n, e)| item(format!("key {n}"), e.clone())).collect();
    each.select.extend(plain.iter().enumerate().filter(|(_, e)| key_of(q, e).is_none()).map(|(n, e)| item(format!("part {n}"), (*e).clone())));
    if says_rows(q, &plain) {
        each.select.push(item("rows".to_string(), database_protocol::expr::count()));
    }
    for (n, node) in agg_nodes.iter().enumerate() {
        let Expr::Agg { func, arg, filter, distinct } = node else { unreachable!() };
        if *distinct {
            // Each shard would count a value the others have too.
            return Err(invalid("an aggregate over distinct values is not answered over several shards: give the shard key, or group by the values and count the groups"));
        }
        if *func == AggFunc::Avg {
            for (part, func) in [("sum", AggFunc::Sum), ("count", AggFunc::Count)] {
                each.select.push(item(format!("{part} {n}"), Expr::Agg { func, arg: arg.clone(), filter: filter.clone(), distinct: false }));
            }
        } else {
            each.select.push(item(format!("agg {n}"), (*node).clone()));
        }
    }
    Ok(each)
}

/// The answer to `q`, a query that groups or aggregates over several
/// shards, from what each shard answered `asked_of_each_shard(q)`, in
/// the order of the shards. Counts and sums are added, the least and
/// the greatest taken, lists joined, and an average divided once the
/// sums and counts of all are together; then the query's own `having`,
/// order and cut are applied, as on one database.
#[cfg(feature = "cluster")]
pub fn of_shards(q: &Query, params: &[Value], now: i64, shards: Vec<RowSet>) -> Result<RowSet> {
    struct Nothing;
    impl btree::Pages for Nothing {
        fn page(&self, _: crate::page::PageId) -> Result<crate::page::Page> {
            Err(invalid("a query over several shards reads no table where their answers are put together"))
        }
    }
    let (plain, agg_nodes) = parts_of(q)?;
    let short = || Error::db(ErrorCode::Internal, "a shard answered fewer columns than it was asked for");
    let counted = |value: Option<Value>| match value {
        Some(Value::Int(n)) if n >= 0 => Ok(n as u64),
        _ => Err(Error::db(ErrorCode::Internal, "a shard answered a count that is none")),
    };
    let says_rows = says_rows(q, &plain);
    let mut index: HashMap<Vec<u8>, usize> = HashMap::new();
    // Each group, and whether a shard that had rows of it has said
    // what its parts without aggregates are.
    let mut groups: Vec<(Group, bool)> = Vec::new();
    for set in shards {
        for row in set.rows {
            let mut cells = row.into_iter();
            let keys: Vec<Value> = cells.by_ref().take(q.group_by.len()).collect();
            if keys.len() < q.group_by.len() {
                return Err(short());
            }
            let parts = plain
                .iter()
                .map(|e| match key_of(q, e) {
                    Some(key) => Ok(keys[key].clone()),
                    None => cells.next().ok_or_else(short),
                })
                .collect::<Result<Vec<Value>>>()?;
            let rows = if says_rows { counted(cells.next())? } else { 1 };
            let key = row_key(&keys);
            let g = *index.entry(key).or_insert_with(|| {
                groups.push((new_group(&agg_nodes, AggValues::new()), false));
                groups.len() - 1
            });
            let (group, said) = &mut groups[g];
            // From the first shard that had rows of the group: on one
            // with none, they were worked out with no row to read.
            if !*said && (rows > 0 || group.known.is_empty()) {
                group.known = plain.iter().zip(parts).map(|(e, value)| (*e as *const Expr, value)).collect();
                *said = rows > 0;
            }
            for (node, acc) in agg_nodes.iter().zip(&mut group.accs) {
                let Expr::Agg { func, .. } = node else { unreachable!() };
                let value = cells.next().ok_or_else(short)?;
                match acc {
                    Acc::Count(count) => *count += counted(Some(value))?,
                    Acc::Sum(sum) => {
                        if !value.is_null() {
                            *sum = add(sum, &value)?;
                        }
                    }
                    Acc::Best(best) => {
                        if !value.is_null() && betters(*func, &value, best)? {
                            *best = value;
                        }
                    }
                    Acc::Avg(sum, count) => {
                        if !value.is_null() {
                            *sum = add(sum, &value)?;
                        }
                        *count += counted(cells.next())?;
                    }
                    Acc::Collect(items) => {
                        if let Value::List(more) = value {
                            items.extend(more);
                        }
                    }
                    Acc::Bool(state) => {
                        if let Value::Bool(b) = value {
                            *state = Some(match (*state, func) {
                                (None, _) => b,
                                (Some(s), AggFunc::BoolAnd) => s && b,
                                (Some(s), _) => s || b,
                            });
                        }
                    }
                }
            }
        }
    }
    let groups = groups.into_iter().map(|(group, _)| group).collect();
    let (catalog, cost) = (crate::catalog::Catalog::default(), eval::Cost::default());
    let ctx = Ctx { pages: &Nothing, catalog: &catalog, now, deadline: None, tape: None, params, cost: &cost, plan: false, role: None, watch: None, held: None, given: &[] };
    groups_out(&ctx, q, &Scope::default(), &agg_nodes, groups)
}

/// The first column of each row of a query inside an expression.
pub fn subquery(ctx: &Ctx, scope: &Scope, q: &Query, kind: SubqueryKind) -> Result<Vec<Value>> {
    if kind == SubqueryKind::Exists && !q.is_aggregate() {
        // One row answers the question.
        let mut found = Vec::new();
        let stopped = Cell::new(false);
        for_each_match(ctx, q, scope, &stopped, &mut |_, _| {
            found.push(Value::Bool(true));
            Ok(false)
        })?;
        return Ok(found);
    }
    let set = query(ctx, q, scope)?;
    if set.columns.is_empty() {
        return Err(Error::db(ErrorCode::InvalidRequest, "a subquery must select a column"));
    }
    Ok(set.rows.into_iter().map(|mut row| row.swap_remove(0)).collect())
}

#[cfg(all(test, feature = "cluster"))]
mod tests {
    use super::*;

    #[test]
    fn a_long_list_has_each_item_once_as_a_short_one_does() {
        let by_comparing = |items: &[Value]| {
            let mut seen: Vec<Value> = Vec::new();
            for item in items {
                if !seen.iter().any(|s| s.same(item)) {
                    seen.push(item.clone());
                }
            }
            seen
        };
        let lists: Vec<Vec<Value>> = vec![
            (0..500i64).map(|n| Value::Int(n * n % 97)).collect(),
            (0..500i64).map(|n| Value::Float([0.0, -0.0, 0.5, 1e15, 1e300, 3.0][n as usize % 6] * (n % 7) as f64)).collect(),
            (0..500i64).map(|n| Value::Text(format!("{}", n % 41))).collect(),
            (0..500i64).map(|n| Value::Date(n as i32 % 30)).collect(),
        ];
        for list in lists {
            let (once, told) = each_once(list.clone());
            assert!(told);
            assert_eq!(once, by_comparing(&list));
        }
        // Numbers of two kinds may be equal and have other bytes: such a
        // list is left as it is, to be compared.
        let mixed: Vec<Value> = (0..100i64).map(|n| if n % 2 == 0 { Value::Int(n % 10) } else { Value::Float((n % 10) as f64 / 2.0) }).collect();
        assert_eq!(each_once(mixed.clone()), (mixed, false));
        assert!(!each_once(vec![Value::Int(1); 3]).1, "a short one too");
    }
}
