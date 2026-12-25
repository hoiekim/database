//! Which shard of a sharded database a row is in: the hash of its shard
//! key, which the server, its shards and every client work out alike.
//!
//! A shard key is the leading columns of a table's primary key. Its
//! values are hashed as they are written on the wire, in the form their
//! columns store them in, and each shard holds the keys whose hash ends
//! in the bits of its number (`docs/SCALING.md`, section 1).

use std::collections::{BTreeSet, HashMap};

use crate::codec::{put_value, Writer};
use crate::error::{DbError, DbResult};
use crate::expr::{CmpOp, Expr};
use crate::message::Request;
use crate::query::{Access, Bound, Insert, InsertSource, KeyRange, OnConflict, Query, Select};
use crate::schema::{IndexKind, TableDef};
use crate::value::{Type, Value};

/// The hash of a shard key: FNV-1a over the bytes its values have on the
/// wire, then mixed, so that keys that differ only in their last byte
/// (numbers in a row) do not share their low bits.
pub fn hash(key: &[Value]) -> u32 {
    let mut w = Writer::new();
    for value in key {
        put_value(&mut w, value);
    }
    let mut h: u32 = 0x811c_9dc5;
    for byte in &w.buf {
        h = (h ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^ (h >> 16)
}

/// Whether the shard of this number, which holds the keys whose hash
/// ends in the low `bits` bits of its number, holds a key of this hash.
pub fn holds(number: u32, bits: u8, hash: u32) -> bool {
    hash & low(bits) == number & low(bits)
}

fn low(bits: u8) -> u32 {
    1u32.checked_shl(u32::from(bits)).map_or(u32::MAX, |bit| bit - 1)
}

/// The shard that holds a key of this hash, among shards that each hold
/// the low `bits[n]` bits of their number `n`.
pub fn shard_of(bits: &[u8], hash: u32) -> Option<u32> {
    (0..bits.len() as u32).find(|n| holds(*n, bits[*n as usize], hash))
}

/// The value a column of a shard key holds when it is given `value`, if
/// that can be said without the server: a value of the column's own
/// type. Any other is for the server to make of what it can, and no
/// client can say which shard it falls in.
pub fn stored(ty: &Type, value: &Value) -> Option<Value> {
    match (ty, value) {
        (Type::Bool, Value::Bool(_)) | (Type::Int, Value::Int(_)) | (Type::Text, Value::Text(_)) | (Type::Bytes, Value::Bytes(_)) | (Type::Uuid, Value::Uuid(_)) | (Type::Timestamp, Value::Timestamp(_)) | (Type::Date, Value::Date(_)) => Some(value.clone()),
        _ => None,
    }
}

/// Whether a column of this type may be part of a shard key: one whose
/// values have one form on the wire.
pub fn keys(ty: &Type) -> bool {
    matches!(ty, Type::Bool | Type::Int | Type::Text | Type::Bytes | Type::Uuid | Type::Timestamp | Type::Date)
}

/// How one table of a sharded database is split.
#[derive(Clone, Debug, PartialEq)]
pub struct Split {
    /// The columns of its shard key, the first of its primary key, with
    /// their types. None for a reference table, which every shard holds
    /// whole.
    pub key: Vec<(String, Type)>,
    /// Its indexes whose first columns are the shard key's.
    pub leading: Vec<String>,
    /// All its columns, with their types.
    pub columns: Vec<(String, Type)>,
}

/// A sharded database's shard map: its shards, and how each of its
/// tables is split.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Map {
    /// One more with each change of the tables' keys or of the shards.
    pub version: u64,
    /// For each shard, by its number: how many low bits of a key's hash
    /// say that the key is its own.
    pub bits: Vec<u8>,
    pub tables: HashMap<String, Split>,
}

/// Where a statement of a sharded database is to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// On any one shard: it reads reference tables alone, or no table.
    Any,
    /// On these shards, which hold every row it names.
    Shards(BTreeSet<u32>),
    /// On every shard: it does not say which rows it is for by their
    /// shard key, or it writes a reference table.
    Every,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect()
}

impl Map {
    /// The map as the answer to `Shard::Map` gives it: a line `map
    /// <version>`, a line `shards <bits>,<bits>,...`, and for each
    /// table a line `table <columns of its shard key> <its name, in
    /// hexadecimal>`.
    pub fn text(version: u64, bits: &[u8], keys: &[(String, u32)]) -> String {
        let bits: Vec<String> = bits.iter().map(u8::to_string).collect();
        let mut text = format!("map {version}\nshards {}\n", bits.join(","));
        for (table, key) in keys {
            text.push_str(&format!("table {key} {}\n", hex(table.as_bytes())));
        }
        text
    }

    /// Reads `text`, and takes from the tables' definitions what the
    /// map needs of them.
    pub fn parse(text: &str, tables: &[TableDef]) -> DbResult<Map> {
        let bad = || DbError::invalid("the shard map is not one this client can read");
        let mut map = Map::default();
        for line in text.lines() {
            let (word, rest) = line.split_once(' ').ok_or_else(bad)?;
            match word {
                "map" => map.version = rest.parse().map_err(|_| bad())?,
                "shards" => map.bits = rest.split(',').map(|bits| bits.parse().ok()).collect::<Option<_>>().ok_or_else(bad)?,
                "table" => {
                    let (key, name) = rest.split_once(' ').ok_or_else(bad)?;
                    let key: usize = key.parse().map_err(|_| bad())?;
                    let name = String::from_utf8(unhex(name).ok_or_else(bad)?).map_err(|_| bad())?;
                    // A table the definitions do not hold was dropped,
                    // or made, between the two answers: it is found
                    // when the map is read again.
                    let Some(def) = tables.iter().find(|def| def.name == name) else { continue };
                    let columns: Vec<&String> = def.primary_key.iter().take(key).collect();
                    let typed = columns.iter().map(|column| def.columns.iter().find(|c| c.name == **column).map(|c| ((*column).clone(), c.ty.clone()))).collect::<Option<Vec<_>>>().ok_or_else(bad)?;
                    let leading = def
                        .indexes
                        .iter()
                        .filter(|index| matches!(index.kind, IndexKind::Ordered) && index.keys.len() >= key && index.keys.iter().zip(&columns).all(|(k, column)| !k.each && matches!(&k.expr, Expr::Column(None, name) if name == *column)))
                        .map(|index| index.name.clone())
                        .collect();
                    map.tables.insert(name, Split { key: typed, leading, columns: def.columns.iter().map(|column| (column.name.clone(), column.ty.clone())).collect() });
                }
                // What a later version says, and this one does not need.
                _ => {}
            }
        }
        if map.bits.is_empty() {
            return Err(bad());
        }
        Ok(map)
    }

    /// The shard that holds the rows whose shard key has these values.
    pub fn shard_of(&self, key: &[Value]) -> Option<u32> {
        shard_of(&self.bits, hash(key))
    }

    /// The shard a run of keys falls in, if the range says so: its
    /// bounds begin with the same values for every column of the shard
    /// key, each given as it is or as a parameter.
    fn fixed(&self, split: &Split, range: &KeyRange, params: &[Value]) -> Option<u32> {
        let (Bound::Included(lower) | Bound::Excluded(lower), Bound::Included(upper) | Bound::Excluded(upper)) = (&range.lower, &range.upper) else { return None };
        let key = self.given(split, lower, params)?;
        (self.given(split, upper, params)? == key).then(|| self.shard_of(&key)).flatten()
    }

    /// The values the first of `exprs` give the columns of a shard key.
    fn given(&self, split: &Split, exprs: &[Expr], params: &[Value]) -> Option<Vec<Value>> {
        if exprs.len() < split.key.len() {
            return None;
        }
        split.key.iter().zip(exprs).map(|((_, ty), expr)| stored(ty, known(expr, params)?)).collect()
    }

    /// Where the rows one query reads are, by its way in.
    fn of_query(&self, q: &Query, params: &[Value]) -> Route {
        if q.table.is_empty() {
            return Route::Any;
        }
        let Some(split) = self.tables.get(&q.table) else { return Route::Every };
        if split.key.is_empty() {
            return Route::Any;
        }
        if q.access.is_unnamed() {
            let type_of = |name: &str| split.columns.iter().find(|(column, _)| column == name).map(|(_, ty)| ty.clone());
            return match keyed_by_filter(q, &split.key, &type_of, params).and_then(|key| self.shard_of(&key)) {
                Some(shard) => Route::Shards(BTreeSet::from([shard])),
                None => Route::Every,
            };
        }
        let ranges = match &q.access {
            Access::Primary { ranges, .. } => ranges,
            Access::Index { index, ranges, .. } if split.leading.contains(index) => ranges,
            _ => return Route::Every,
        };
        match ranges.iter().map(|range| self.fixed(split, range, params)).collect::<Option<BTreeSet<u32>>>() {
            Some(shards) if !shards.is_empty() => Route::Shards(shards),
            _ => Route::Every,
        }
    }

    /// `q` as shard `shard` is to run it, where it names the rows of
    /// several shards by their keys: with its runs of keys that are that
    /// shard's alone. A shard refuses a run of another's keys, for it
    /// would find none of their rows and say so as if there were none.
    /// `None` where `q` does not name its rows' shards by their keys.
    pub fn of_shard(&self, q: &Query, params: &[Value], shard: u32) -> Option<Query> {
        let split = self.tables.get(&q.table).filter(|split| !split.key.is_empty())?;
        let mut mine = q.clone();
        let ranges = match &mut mine.access {
            Access::Primary { ranges, .. } => ranges,
            Access::Index { index, ranges, .. } if split.leading.contains(index) => ranges,
            _ => return None,
        };
        let shards = ranges.iter().map(|range| self.fixed(split, range, params)).collect::<Option<Vec<u32>>>()?;
        let mut shards = shards.into_iter();
        ranges.retain(|_| shards.next() == Some(shard));
        Some(mine)
    }

    /// Where a statement is to run. A statement that names its shard by
    /// the key of the rows it is for, with every query inside it either
    /// on a reference table or on the same shard by its own key, runs
    /// there and costs what it costs on any database. Anything else is
    /// for a server that answers for the whole database to take apart.
    pub fn route(&self, statement: &Request, params: &[Value]) -> Route {
        match statement {
            Request::Prepared { statement: Some(statement), params, .. } => self.route(statement, params),
            Request::Batch(items) => items.iter().fold(Route::Any, |route, item| route.with(self.route(&item.statement, &[]))),
            Request::Query(q) => self.with_inner(self.of_query(q, params), statement, params),
            Request::Update(u) => self.with_inner(self.written(&u.rows, params), statement, params),
            Request::Delete(d) => self.with_inner(self.written(&d.rows, params), statement, params),
            Request::Insert(ins) => self.with_inner(self.inserted(ins, params), statement, params),
            Request::Describe | Request::Now | Request::Ping => Route::Any,
            _ => Route::Every,
        }
    }

    /// Where the rows a statement is for are, whatever the queries
    /// inside it read: `route` without them.
    pub fn own(&self, statement: &Request, params: &[Value]) -> Route {
        match statement {
            Request::Prepared { statement: Some(statement), params, .. } => self.own(statement, params),
            Request::Query(q) => self.of_query(q, params),
            Request::Update(u) => self.written(&u.rows, params),
            Request::Delete(d) => self.written(&d.rows, params),
            Request::Insert(ins) => self.inserted(ins, params),
            other => self.route(other, params),
        }
    }

    /// Where an update or a delete of these rows runs: a reference
    /// table is written on every shard.
    fn written(&self, rows: &Query, params: &[Value]) -> Route {
        match self.of_query(rows, params) {
            Route::Any => Route::Every,
            route => route,
        }
    }

    fn inserted(&self, ins: &Insert, params: &[Value]) -> Route {
        match self.rows_of(ins, params) {
            Some(shards) if !shards.is_empty() => Route::Shards(shards.into_iter().collect()),
            _ => Route::Every,
        }
    }

    /// The shard each row of an insert into a table that is split falls
    /// in, if every row gives its shard key: each column of it as a
    /// value of the column's type, written out or as a parameter.
    pub fn rows_of(&self, ins: &Insert, params: &[Value]) -> Option<Vec<u32>> {
        let split = self.tables.get(&ins.table).filter(|split| !split.key.is_empty())?;
        let InsertSource::Values(rows) = &ins.source else { return None };
        let places = split.key.iter().map(|(column, _)| ins.columns.iter().position(|given| given == column)).collect::<Option<Vec<usize>>>()?;
        let shard = |row: &Vec<Expr>| {
            let key = places.iter().zip(&split.key).map(|(at, (_, ty))| stored(ty, known(row.get(*at)?, params)?)).collect::<Option<Vec<Value>>>()?;
            self.shard_of(&key)
        };
        rows.iter().map(shard).collect()
    }

    /// `route`, held to the queries inside the statement: each must be
    /// on a reference table, on the one shard the statement is for, or
    /// on the shard of the statement's own row, whichever that is.
    fn with_inner(&self, route: Route, statement: &Request, params: &[Value]) -> Route {
        let own = match statement {
            Request::Query(q) => Some(q),
            Request::Update(u) => Some(&u.rows),
            Request::Delete(d) => Some(&d.rows),
            _ => None,
        };
        // Every other table the statement reads: a column of the
        // statement's own table is known for one only if none of these
        // has a column of its name.
        let mut others = Vec::new();
        inner_queries(statement, &mut |q| others.push(q.table.clone()));
        let mut all = route;
        inner_queries(statement, &mut |q| {
            let inner = match self.of_query(q, params) {
                Route::Every if own.is_some_and(|own| self.follows(q, own, &others)) => Route::Any,
                inner => inner,
            };
            all = std::mem::replace(&mut all, Route::Any).with(inner);
        });
        all
    }

    /// Whether each shard can run the statement on its own rows without
    /// another shard: every query inside it reads a reference table, or
    /// the shard of the row it is read for. A statement for one shard
    /// alone needs no more than `route` says.
    pub fn apart(&self, statement: &Request, params: &[Value]) -> bool {
        let (statement, params) = match statement {
            Request::Prepared { statement: Some(statement), params, .. } => (&**statement, &params[..]),
            other => (other, params),
        };
        let own = match statement {
            Request::Query(q) => Some(q),
            Request::Update(u) => Some(&u.rows),
            Request::Delete(d) => Some(&d.rows),
            _ => None,
        };
        let mut others = Vec::new();
        inner_queries(statement, &mut |q| others.push(q.table.clone()));
        let mut apart = true;
        inner_queries(statement, &mut |q| {
            apart &= match self.of_query(q, params) {
                Route::Any => true,
                _ => own.is_some_and(|own| self.follows(q, own, &others)),
            }
        });
        apart
    }

    /// Whether the shard a row of `q` is on can answer `inner`, a query
    /// in an expression of `q`, for that row: as `apart` asks of every
    /// query inside a statement, of this one and those inside it.
    pub fn in_place(&self, q: &Query, inner: &Query, params: &[Value]) -> bool {
        let one = self.of_query(q, params).one();
        let mut others = Vec::new();
        inside(q, &mut |q| others.push(q.table.clone()));
        let here = |inner: &Query| match self.of_query(inner, params) {
            Route::Any => true,
            route => (one.is_some() && route.one() == one) || self.follows(inner, q, &others),
        };
        let mut all = here(inner);
        inside(inner, &mut |inner| all &= here(inner));
        all
    }

    /// Whether a query and those inside it read what every shard has.
    pub fn anywhere(&self, q: &Query, params: &[Value]) -> bool {
        let mut any = self.of_query(q, params) == Route::Any;
        inside(q, &mut |q| any &= self.of_query(q, params) == Route::Any);
        any
    }

    /// Whether the rows `inner` reads are in the shard of the row of
    /// `own` it is read for: both tables are split by keys of the same
    /// types, and `inner` names its shard key by the columns of `own`'s
    /// shard key, in order. A join on the shard key is this.
    fn follows(&self, inner: &Query, own: &Query, others: &[String]) -> bool {
        let (Some(theirs), Some(ours)) = (self.tables.get(&inner.table), self.tables.get(&own.table)) else { return false };
        if theirs.key.is_empty() || theirs.key.len() != ours.key.len() || theirs.key.iter().zip(&ours.key).any(|(their, our)| their.1 != our.1) {
            return false;
        }
        let ranges = match &inner.access {
            Access::Primary { ranges, .. } => ranges,
            Access::Index { index, ranges, .. } if theirs.leading.contains(index) => ranges,
            _ => return false,
        };
        // A column of the statement's own table, and of no other it
        // reads: the bounds of a query inside it are worked out for
        // each of its rows, before any row of the query's own is read.
        let of_own = |expr: &Expr, column: &String| match expr {
            Expr::Column(table, name) if name == column => match table {
                Some(table) => table == own.alias.as_ref().unwrap_or(&own.table),
                None => !others.iter().filter(|other| **other != inner.table).any(|other| self.tables.get(other).is_none_or(|split| split.columns.iter().any(|(column, _)| column == name))),
            },
            _ => false,
        };
        let begins = |exprs: &[Expr]| exprs.len() >= ours.key.len() && exprs.iter().zip(&ours.key).all(|(expr, (column, _))| of_own(expr, column));
        !ranges.is_empty() && ranges.iter().all(|range| matches!((&range.lower, &range.upper), (Bound::Included(lower) | Bound::Excluded(lower), Bound::Included(upper) | Bound::Excluded(upper)) if begins(lower) && begins(upper)))
    }
}

impl Route {
    /// Where two statements of one transaction run together, or a
    /// statement and a query inside it.
    pub fn with(self, other: Route) -> Route {
        match (self, other) {
            (Route::Any, other) | (other, Route::Any) => other,
            (Route::Shards(mut a), Route::Shards(b)) => {
                a.extend(b);
                Route::Shards(a)
            }
            _ => Route::Every,
        }
    }

    /// The one shard a statement is for, if it is for one.
    pub fn one(&self) -> Option<u32> {
        match self {
            Route::Shards(shards) if shards.len() == 1 => shards.first().copied(),
            _ => None,
        }
    }
}

/// The shard key a query names by its filter alone, where it names no
/// way in (`Access::is_unnamed`): its filter is a comparison, or an
/// `and` of comparisons, each of a column of its table with a value of
/// that column's own type, written out or given as a parameter, and
/// some say each column of the shard key `=` one value. `type_of` gives
/// the types of the table's columns. Such a filter fails on no row, so
/// the rows of other shards, which it would leave out, are not read
/// for it (`docs/SCALING.md`, section 6). A query that joins is left
/// to every shard.
pub fn keyed_by_filter<'q>(q: &'q Query, key: &[(String, Type)], type_of: &dyn Fn(&str) -> Option<Type>, params: &[Value]) -> Option<Vec<Value>> {
    if key.is_empty() || !q.access.is_unnamed() || !q.joins.is_empty() || q.unnest.is_some() {
        return None;
    }
    let mut conds = Vec::new();
    let mut all = vec![q.filter.as_ref()?];
    while let Some(expr) = all.pop() {
        match expr {
            Expr::And(parts) => all.extend(parts),
            other => conds.push(other),
        }
    }
    // Each condition, as the column it compares, how, and with what:
    // a column of this table only, not one of a query it is inside.
    let own = |expr: &'q Expr| match expr {
        Expr::Column(table, name) if table.as_ref().is_none_or(|table| *table == q.table || q.alias.as_ref() == Some(table)) => Some(name.as_str()),
        _ => None,
    };
    let mut compared = Vec::with_capacity(conds.len());
    for cond in conds {
        let (op, column, value) = match cond {
            Expr::Cmp(op, a, b) => match (own(a), own(b)) {
                (Some(column), None) => (Some(*op), column, known(b, params)?),
                (None, Some(column)) => (Some(*op), column, known(a, params)?),
                _ => return None,
            },
            Expr::IsNull(a, _) => (None, own(a)?, &Value::Null),
            _ => return None,
        };
        let ty = type_of(column)?;
        if !matches!(value, Value::Null) && stored(&ty, value).is_none() && !matches!((&ty, value), (Type::Float, Value::Float(_))) {
            return None;
        }
        compared.push((op, column, value));
    }
    key.iter()
        .map(|(column, ty)| compared.iter().find(|(op, name, _)| matches!(op, Some(CmpOp::Eq | CmpOp::IsNotDistinctFrom)) && name == column).and_then(|(_, _, value)| stored(ty, value)))
        .collect()
}

/// The value an expression gives without a row: one written in the
/// statement, or the one given for a parameter.
fn known<'a>(expr: &'a Expr, params: &'a [Value]) -> Option<&'a Value> {
    match expr {
        Expr::Value(value) => Some(value),
        Expr::Param(n) => params.get(*n as usize),
        _ => None,
    }
}

/// Calls `f` with every query inside a statement beside the one that
/// names its rows: those it joins, and those in its expressions, at any
/// depth.
pub fn inner_queries(statement: &Request, f: &mut dyn FnMut(&Query)) {
    let selects = |selects: &[Select], f: &mut dyn FnMut(&Query)| selects.iter().for_each(|select| in_expr(&select.expr, f));
    match statement {
        Request::Query(q) => inside(q, f),
        Request::Update(u) => {
            inside(&u.rows, f);
            u.set.iter().for_each(|assign| in_expr(&assign.value, f));
            selects(&u.returning, f);
        }
        Request::Delete(d) => {
            inside(&d.rows, f);
            selects(&d.returning, f);
        }
        Request::Insert(ins) => {
            match &ins.source {
                InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| in_expr(e, f)),
                InsertSource::Query(q) => {
                    f(q);
                    inside(q, f);
                }
            }
            if let OnConflict::DoUpdate { set, filter, .. } = &ins.on_conflict {
                set.iter().for_each(|assign| in_expr(&assign.value, f));
                filter.iter().for_each(|e| in_expr(e, f));
            }
            selects(&ins.returning, f);
        }
        _ => {}
    }
}

/// The queries inside a query: see `inner_queries`.
pub fn inside(q: &Query, f: &mut dyn FnMut(&Query)) {
    let bounds = |ranges: &[KeyRange], f: &mut dyn FnMut(&Query)| {
        for range in ranges {
            for bound in [&range.lower, &range.upper] {
                if let Bound::Included(exprs) | Bound::Excluded(exprs) = bound {
                    exprs.iter().for_each(|e| in_expr(e, f));
                }
            }
        }
    };
    match &q.access {
        Access::Primary { ranges, .. } | Access::Index { ranges, .. } => bounds(ranges, f),
        Access::Walk { start, prune, stop, .. } => {
            start.iter().flatten().chain(prune).chain(stop).for_each(|e| in_expr(e, f));
        }
        Access::Search { prefix, query, .. } => prefix.iter().chain([query]).for_each(|e| in_expr(e, f)),
        Access::Whole => {}
    }
    for join in &q.joins {
        f(&join.query);
        inside(&join.query, f);
    }
    q.unnest.iter().map(|select| &select.expr).chain(&q.filter).chain(&q.group_by).chain(&q.having).chain(q.order_by.iter().map(|order| &order.expr)).chain(q.select.iter().map(|select| &select.expr)).for_each(|e| in_expr(e, f));
}

fn in_expr(expr: &Expr, f: &mut dyn FnMut(&Query)) {
    expr.visit(&mut |e| {
        if let Expr::Subquery(q, _) = e {
            f(q);
            inside(q, f);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_is_the_one_the_specification_gives() {
        // docs/PROTOCOL.md, "A sharded database": every client is held
        // to these.
        assert_eq!(hash(&[Value::Int(1)]), 0xff53_86ce);
        assert_eq!(hash(&[Value::Int(2)]), 0x6258_b25d);
        assert_eq!(hash(&[Value::Text("ann".into())]), 0xa23f_0cc3);
        assert_eq!(hash(&[Value::Int(1), Value::Text("ann".into())]), 0x1bbe_63a2);
        assert_eq!(hash(&[]), 0xab3e_7c0b);
    }

    #[test]
    fn numbers_in_a_row_are_spread_over_the_shards() {
        for bits in [1u8, 3, 6] {
            let shards = 1usize << bits;
            let mut held = vec![0u32; shards];
            for n in 0..(shards as i64 * 1000) {
                held[(hash(&[Value::Int(n)]) & low(bits)) as usize] += 1;
            }
            assert!(held.iter().all(|count| (800..1200).contains(count)), "{bits} bits: {held:?}");
        }
    }

    #[test]
    fn each_key_is_held_by_one_shard_before_a_split_and_after() {
        // Four shards of two bits; then shard 1 splits into 1 and 5,
        // each of three bits.
        let before = [2u8, 2, 2, 2];
        let after = [2u8, 3, 2, 2, 0, 3];
        for n in 0..4096i64 {
            let h = hash(&[Value::Int(n)]);
            let was = shard_of(&before, h).unwrap();
            assert_eq!((0..4).filter(|s| holds(*s, 2, h)).count(), 1);
            // Number 4 is no shard's: it holds nothing.
            let holders: Vec<u32> = [0u32, 1, 2, 3, 5].into_iter().filter(|s| holds(*s, after[*s as usize], h)).collect();
            assert_eq!(holders.len(), 1, "{n}");
            assert!(if was == 1 { holders[0] == 1 || holders[0] == 5 } else { holders[0] == was });
        }
        assert!(holds(0, 0, 0xdead_beef), "a database of one shard holds every key");
        assert!(holds(7, 32, 7) && !holds(7, 32, 8));
    }

    #[test]
    fn a_key_falls_in_a_shard_only_as_a_value_of_its_column_s_own_type() {
        assert_eq!(stored(&Type::Int, &Value::Int(5)), Some(Value::Int(5)));
        assert_eq!(stored(&Type::Int, &Value::Text("5".into())), None);
        assert_eq!(stored(&Type::Timestamp, &Value::Int(5)), None);
        assert_eq!(stored(&Type::Text, &Value::Null), None);
        assert!(keys(&Type::Uuid) && !keys(&Type::Float) && !keys(&Type::Decimal(None)) && !keys(&Type::Json) && !keys(&Type::list(Type::Int)));
    }

    use crate::expr::{all, col, param, scalar, val};
    use crate::message::BatchItem;
    use crate::query::{Delete, Update};
    use crate::schema::{ColumnDef, IndexDef};

    fn map() -> Map {
        let orders = TableDef::new("orders")
            .column(ColumnDef::new("customer", Type::Int))
            .column(ColumnDef::new("n", Type::Int))
            .column(ColumnDef::new("item", Type::Int))
            .primary_key(["customer", "n"])
            .index(IndexDef::new("orders_by_item").on(["customer", "item"]))
            .index(IndexDef::new("orders_item").on(["item"]));
        let items = TableDef::new("items").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("price", Type::Int)).primary_key(["id"]);
        let text = Map::text(9, &[2, 2, 2, 2], &[("orders".into(), 1), ("items".into(), 0), ("gone".into(), 1)]);
        assert_eq!(text, "map 9\nshards 2,2,2,2\ntable 1 6f7264657273\ntable 0 6974656d73\ntable 1 676f6e65\n");
        // And three more: split as the orders are, split by a key of
        // another type, and a reference table with a column `customer`.
        let returns = TableDef::new("returns").column(ColumnDef::new("customer", Type::Int)).column(ColumnDef::new("n", Type::Int)).primary_key(["customer", "n"]);
        let named = TableDef::new("named").column(ColumnDef::new("name", Type::Text)).primary_key(["name"]);
        let customers = TableDef::new("customers").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("customer", Type::Int)).primary_key(["id"]);
        let text = format!("{text}{}", Map::text(9, &[2, 2, 2, 2], &[("returns".into(), 1), ("named".into(), 1), ("customers".into(), 0)]).lines().skip(2).map(|line| format!("{line}\n")).collect::<String>());
        Map::parse(&text, &[orders, items, returns, named, customers]).unwrap()
    }

    fn on(map: &Map, customer: i64) -> Route {
        Route::Shards(BTreeSet::from([map.shard_of(&[Value::Int(customer)]).unwrap()]))
    }

    #[test]
    fn the_map_is_read_as_it_was_written() {
        let map = map();
        assert_eq!((map.version, &map.bits), (9, &vec![2, 2, 2, 2]));
        assert_eq!(map.tables["orders"], Split { key: vec![("customer".into(), Type::Int)], leading: vec!["orders_by_item".into()], columns: vec![("customer".into(), Type::Int), ("n".into(), Type::Int), ("item".into(), Type::Int)] });
        assert_eq!(map.tables["items"], Split { key: Vec::new(), leading: Vec::new(), columns: vec![("id".into(), Type::Int), ("price".into(), Type::Int)] });
        assert!(!map.tables.contains_key("gone"));
        assert!(Map::parse("map 1\n", &[]).is_err());
        assert!(Map::parse("shards 1,x\n", &[]).is_err());
        assert!(Map::parse("map 1\nshards 0\nlater 5\n", &[]).is_ok());
    }

    #[test]
    fn a_statement_that_names_its_shard_key_runs_on_that_shard() {
        let map = map();
        let route = |statement: Request| map.route(&statement, &[]);
        // By the key, by a run of keys under one customer, and by an
        // index that begins with the shard key.
        assert_eq!(route(Request::Query(Query::table("orders").key([7, 1]))), on(&map, 7));
        assert_eq!(route(Request::Query(Query::table("orders").range(KeyRange::eq([7])))), on(&map, 7));
        assert_eq!(route(Request::Query(Query::table("orders").index("orders_by_item", KeyRange::eq([7, 3])))), on(&map, 7));
        assert_eq!(route(Request::Update(Update::table("orders").key([7, 1]).set("item", 4))), on(&map, 7));
        assert_eq!(route(Request::Delete(Delete::from("orders").key([7, 1]))), on(&map, 7));
        assert_eq!(route(Request::Insert(Insert::into("orders").set("customer", 7).set("n", 2).set("item", 1))), on(&map, 7));
        // With the key given as a parameter.
        let prepared = Request::Prepared { id: 1, statement: Some(std::sync::Arc::new(Request::Query(Query::table("orders").key([param(0), param(1)])))), params: vec![Value::Int(7), Value::Int(1)] };
        assert_eq!(route(prepared), on(&map, 7));
        // Several keys are for the shards that hold them.
        let both = route(Request::Query(Query::table("orders").keys([[7, 1], [8, 1], [7, 2]])));
        assert_eq!(both, on(&map, 7).with(on(&map, 8)));
        // Nothing that fixes the shard key: every shard.
        for every in [
            Query::table("orders").planned(),
            Query::table("orders").index("orders_item", KeyRange::eq([3])),
            Query::table("orders").range(KeyRange::new(Bound::included([7]), Bound::included([9]))),
            Query::table("orders").key([col("n"), col("n")]),
            Query::table("orders").key([Value::Text("7".into()), Value::Int(1)]),
            Query::table("unknown").key([7]),
        ] {
            assert_eq!(route(Request::Query(every.clone())), Route::Every, "{every:?}");
        }
        // A reference table is read anywhere and written everywhere.
        assert_eq!(route(Request::Query(Query::table("items").key([3]))), Route::Any);
        assert_eq!(route(Request::Update(Update::table("items").key([3]).set("price", 4))), Route::Every);
        assert_eq!(route(Request::Insert(Insert::into("items").set("id", 3).set("price", 4))), Route::Every);
        assert_eq!(route(Request::Query(Query::row().select("one", 1))), Route::Any);
    }

    // A query that names no way in, whose filter gives the shard key
    // one value and fails on no row, is for that key's shard: the rows
    // of the others are rows it leaves out.
    #[test]
    fn a_statement_whose_filter_names_its_shard_key_runs_on_that_shard() {
        let map = map();
        let route = |statement: Request| map.route(&statement, &[]);
        let seven = || col("customer").eq(7);
        let own = |column: &str| Expr::Column(Some("o".into()), column.into());
        for one in [
            Query::table("orders").planned().filter(seven()),
            Query::table("orders").planned().filter(val(7).eq(col("customer"))),
            Query::table("orders").planned().filter(col("customer").is_not_distinct_from(7)),
            Query::table("orders").planned().filter(col("item").gt(3).and(seven()).and(col("n").is_null())),
            Query::table("orders").planned().filter(col("n").ne(1).and(all([col("item").le(Value::Null), seven()]))),
            Query::table("orders").alias("o").planned().filter(own("customer").eq(7)),
            Query::table("orders").planned().filter(seven()).select("n", crate::expr::count()),
        ] {
            assert_eq!(route(Request::Query(one.clone())), on(&map, 7), "{one:?}");
        }
        assert_eq!(route(Request::Update(Update::table("orders").planned().filter(seven()).set("item", 4))), on(&map, 7));
        assert_eq!(route(Request::Delete(Delete::from("orders").planned().filter(seven()))), on(&map, 7));
        let prepared = Request::Prepared { id: 1, statement: Some(std::sync::Arc::new(Request::Query(Query::table("orders").planned().filter(col("customer").eq(param(0)))))), params: vec![Value::Int(7)] };
        assert_eq!(route(prepared), on(&map, 7));
        // Not one value, a filter that may fail on a row another shard
        // has, a way in asked for, a join, or another query's column:
        // every shard.
        for every in [
            Query::table("orders").planned().filter(col("customer").in_list(Value::List(vec![Value::Int(7), Value::Int(8)]))),
            Query::table("orders").planned().filter(seven().or(col("customer").eq(8))),
            Query::table("orders").planned().filter(col("customer").ge(7)),
            Query::table("orders").planned().filter(col("customer").eq(col("n"))),
            Query::table("orders").planned().filter(col("customer").eq(Value::Text("7".into()))),
            Query::table("orders").planned().filter(col("customer").eq(Value::Null)),
            Query::table("orders").planned().filter(seven().and(col("item").div(col("n")).eq(1))),
            Query::table("orders").planned().filter(seven().and(col("item").eq("x"))),
            Query::table("orders").planned().filter(seven().and(col("price").eq(1))),
            Query::table("orders").planned().filter(seven().and(seven().not())),
            Query::table("orders").planned().filter(Expr::Column(Some("x".into()), "customer".into()).eq(7)),
            Query::table("orders").whole().filter(seven()),
            Query::table("orders").planned().filter(seven()).join(Query::table("items").key([col("item")])),
        ] {
            assert_eq!(route(Request::Query(every.clone())), Route::Every, "{every:?}");
        }
        // A query inside a statement, by its filter, as by its key.
        let other = (8..).find(|c| on(&map, *c) != on(&map, 7)).unwrap();
        let theirs = scalar(Query::table("orders").planned().filter(col("customer").eq(other)).select("n", crate::expr::count()));
        assert_eq!(route(Request::Query(Query::table("items").key([3]).select("x", theirs.clone()))), on(&map, other));
        assert_eq!(route(Request::Update(Update::table("orders").key([7, 1]).set("item", theirs))), on(&map, 7).with(on(&map, other)));
    }

    // A statement that names the rows of several shards by their keys
    // is asked of each with its own keys alone, in the order given.
    #[test]
    fn each_shard_is_asked_for_its_own_keys() {
        let map = map();
        let other = (8..).find(|c| on(&map, *c) != on(&map, 7)).unwrap();
        let (seven, theirs) = (map.shard_of(&[Value::Int(7)]).unwrap(), map.shard_of(&[Value::Int(other)]).unwrap());
        let both = Query::table("orders").keys([[7, 2], [other, 1], [7, 1]]);
        assert_eq!(map.of_shard(&both, &[], seven), Some(Query::table("orders").keys([[7, 2], [7, 1]])));
        assert_eq!(map.of_shard(&both, &[], theirs), Some(Query::table("orders").keys([[other, 1]])));
        let indexed = Query::table("orders").index("orders_by_item", KeyRange::eq([param(0)]));
        let indexed = Query { access: Access::Index { index: "orders_by_item".into(), ranges: vec![KeyRange::eq([param(0)]), KeyRange::eq([param(1)])], reverse: false }, ..indexed };
        let Some(Query { access: Access::Index { ranges, .. }, .. }) = map.of_shard(&indexed, &[Value::Int(7), Value::Int(other)], theirs) else { panic!("by an index that begins with the key") };
        assert_eq!(ranges, [KeyRange::eq([param(1)])]);
        // Nothing to take apart where the keys do not say.
        for whole in [Query::table("orders").planned(), Query::table("orders").index("orders_item", KeyRange::eq([3])), Query::table("items").keys([[1], [2]]), Query::table("orders").keys([[col("n"), col("n")]])] {
            assert_eq!(map.of_shard(&whole, &[], seven), None, "{whole:?}");
        }
    }

    #[test]
    fn the_queries_inside_a_statement_hold_it_to_their_shards_too() {
        let map = map();
        let route = |statement: Request| map.route(&statement, &[]);
        let price = scalar(Query::table("items").key([3]).columns(["price"]));
        let theirs = |customer: i64| scalar(Query::table("orders").key([customer, 1]).columns(["item"]));
        // A reference table inside, and the same shard inside: no matter.
        assert_eq!(route(Request::Insert(Insert::into("orders").set("customer", 7).set("n", 2).set("item", price.clone()))), on(&map, 7));
        assert_eq!(route(Request::Update(Update::table("orders").key([7, 1]).set("item", theirs(7)))), on(&map, 7));
        // Another customer's row inside: both shards, wherever it is.
        let other = (8..).find(|c| on(&map, *c) != on(&map, 7)).unwrap();
        for statement in [
            Request::Update(Update::table("orders").key([7, 1]).set("item", theirs(other))),
            Request::Query(Query::table("orders").key([7, 1]).filter(col("item").eq(theirs(other)))),
            Request::Query(Query::table("orders").key([7, 1]).join(Query::table("orders").alias("o").key([other, 1]))),
            Request::Query(Query::table("orders").key([crate::expr::val(7), theirs(other)])),
            Request::Delete(Delete::from("orders").key([7, 1]).returning_expr("x", theirs(other))),
            Request::Query(Query::table("items").key([theirs(7)]).select("x", theirs(other))),
        ] {
            assert_eq!(route(statement.clone()), on(&map, 7).with(on(&map, other)), "{statement:?}");
        }
        // A table split by the same key and joined on it is read in
        // the shard of each row it is joined to: the statement's own.
        let joined = |inner: Query| Request::Query(Query::table("orders").key([7, 1]).join(inner));
        assert_eq!(route(joined(Query::table("returns").key([col("customer"), col("n")]))), on(&map, 7));
        assert_eq!(route(joined(Query::table("returns").range(KeyRange::eq([col("customer")])))), on(&map, 7));
        assert_eq!(route(Request::Query(Query::table("orders").alias("o").planned().join(Query::table("returns").key([Expr::Column(Some("o".into()), "customer".into()), col("n")])))), Route::Every);
        assert_eq!(route(Request::Update(Update::table("orders").key([7, 1]).set("item", scalar(Query::table("returns").key([col("customer"), col("n")]).columns(["n"]))))), on(&map, 7));
        // Not on the key, on another table's column of its name, or on
        // a key of another type: wherever the rows may be.
        for inner in [
            Query::table("returns").key([col("n"), col("n")]),
            Query::table("returns").key([Expr::Column(Some("x".into()), "customer".into()), col("n")]),
            Query::table("returns").planned().filter(col("customer").eq(col("n"))),
            Query::table("named").key([col("customer")]),
        ] {
            assert_eq!(route(joined(inner.clone())), Route::Every, "{inner:?}");
        }
        assert_eq!(route(Request::Query(Query::table("orders").key([7, 1]).join(Query::table("items").key([col("item")])).join(Query::table("returns").key([col("customer"), col("n")])))), on(&map, 7));
        assert_eq!(route(Request::Query(Query::table("orders").key([7, 1]).join(Query::table("customers").key([col("item")])).join(Query::table("returns").key([col("customer"), col("n")])))), Route::Every, "the customers have a column of that name too");
        // A query inside that names no shard: every shard.
        assert_eq!(route(Request::Update(Update::table("orders").key([7, 1]).set("item", scalar(Query::table("orders").planned().filter(col("n").eq(1)).columns(["item"]))))), Route::Every);
        // A batch runs where its statements do.
        let item = |statement: Request| BatchItem { statement, expect: None };
        let batch = Request::Batch(vec![item(Request::Query(Query::table("items").key([3]))), item(Request::Update(Update::table("orders").key([7, 1]).set("item", 4))), item(Request::Delete(Delete::from("orders").key([7, 2])))]);
        assert_eq!(route(batch), on(&map, 7));
        assert_eq!(route(Request::Batch(vec![item(Request::Query(Query::table("items").key([3])))])), Route::Any);
        assert_eq!(route(Request::Batch(vec![item(Request::Delete(Delete::from("orders").key([7, 2]))), item(Request::Delete(Delete::from("orders").key([other, 2])))])), on(&map, 7).with(on(&map, other)));
    }

    // A statement for several shards is run by each on its own rows: it
    // may read a reference table, or a table split by the same key at
    // the key of each of its rows, and nothing else of another shard.
    #[test]
    fn each_shard_runs_a_statement_for_several_only_if_it_reads_no_other_shard() {
        let map = map();
        let all = |inner: Query| Request::Query(Query::table("orders").planned().join(inner));
        let price = scalar(Query::table("items").key([3]).columns(["price"]));
        for statement in [
            Request::Query(Query::table("orders").planned()),
            all(Query::table("items").key([col("item")])),
            all(Query::table("returns").key([col("customer"), col("n")])),
            Request::Query(Query::table("orders").planned().filter(col("item").eq(price.clone()))),
            Request::Update(Update::table("orders").planned().filter(col("n").eq(1)).set("item", price)),
            Request::Delete(Delete::from("orders").planned().filter(col("n").eq(1))),
            Request::Prepared { id: 0, statement: Some(std::sync::Arc::new(all(Query::table("returns").range(KeyRange::eq([col("customer")]))))), params: vec![Value::Int(1)] },
        ] {
            assert!(map.apart(&statement, &[]), "{statement:?}");
        }
        let another = scalar(Query::table("orders").key([7, 1]).columns(["item"]));
        let anywhere = scalar(Query::table("orders").planned().filter(col("n").eq(2)).columns(["item"]));
        for statement in [
            all(Query::table("returns").key([col("n"), col("n")])),
            all(Query::table("returns").planned().filter(col("customer").eq(col("n")))),
            all(Query::table("orders").alias("o").key([7, 1])),
            Request::Query(Query::table("orders").planned().filter(col("item").eq(another.clone()))),
            Request::Query(Query::table("orders").planned().filter(col("item").eq(anywhere.clone()))),
            Request::Update(Update::table("orders").planned().filter(col("n").eq(1)).set("item", another)),
            Request::Delete(Delete::from("orders").planned().filter(col("item").eq(anywhere))),
        ] {
            assert!(!map.apart(&statement, &[]), "{statement:?}");
        }
    }
}
