//! Summary indexes: totals per group, kept as rows change.
//!
//! A summary index is declared like an ordered index, with keys and an
//! optional filter, and with totals (`IndexKind::Summary`). Its tree
//! holds one entry per group, a distinct value of its keys, with what
//!
//! ```text
//! Query::table(t).filter(<the index's filter>).each(..).group_by(<keys>)
//!     .select(<totals>)
//! ```
//!
//! would give for that group, kept by every write in the transaction
//! that changes the rows. A query reads it by naming it, and gets one row
//! per group in key order: the keys, then the totals.
//!
//! The tree has three parts, told apart by the first byte of a key:
//!
//! ```text
//! 00 <group key>                              -> the group: rows, keys, counts, sums
//! 01 <total> <group key> <value key> <pk>     -> a member of a min or a max
//! 02 <total> <group key> <scale>              -> how many decimals of that scale a sum holds
//! ```
//!
//! A count and a sum are added to and taken from, in the group's entry.
//! A minimum or a maximum is not something a value can be taken back
//! from, and is not kept in the entry at all: each row of the group has a
//! member, ordered by its value (descending for a maximum), and the best
//! is the group's first member, read when the group is. A member holds
//! the value itself when it is short, so that a read rarely needs the row
//! it came from. So a group's entry never grows when a row leaves it, and
//! a write that takes rows away is never refused for the size of what is
//! left. A read of the groups never passes through the members, which
//! sort after them.

use std::collections::BTreeMap;

use database_protocol::codec::{self, Reader, Writer};
use database_protocol::decimal::Decimal;
use database_protocol::error::{DbError, ErrorCode};
use database_protocol::expr::{AggFunc, Expr};
use database_protocol::schema::{IndexKind, Total};
use database_protocol::value::Value;

use crate::btree::{self, Cursor, PagesMut};
use crate::catalog::Table;
use crate::error::{Error, Result};
use crate::eval::{eval, holds, Ctx, Frame, Scope};
use crate::keys;
use crate::page::PageId;

/// The first byte of a group's key.
pub const GROUPS: u8 = 0x00;
/// The first byte of a member's key.
const MEMBERS: u8 = 0x01;
/// The first byte of the key of a sum's count of decimals of a scale.
const SCALES: u8 = 0x02;
/// The most totals one summary index keeps: a member's key names its
/// total in one byte.
pub const MOST_TOTALS: usize = 32;

/// What a total keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Count,
    Sum,
    Min,
    Max,
}

/// A total, read off its expression.
#[derive(Clone, Copy, Debug)]
pub struct Spec<'e> {
    pub kind: Kind,
    /// `None` for `count()`, which counts rows.
    pub arg: Option<&'e Expr>,
    pub filter: Option<&'e Expr>,
}

fn invalid(message: impl Into<String>) -> Error {
    Error::Db(DbError::invalid(message))
}

fn mismatch(message: impl Into<String>) -> Error {
    Error::Db(DbError::type_mismatch(message))
}

fn out_of_range() -> Error {
    Error::db(ErrorCode::Arithmetic, "a sum kept by a summary index is out of range")
}

/// What a total's expression asks to be kept, or why it cannot be.
pub fn spec(total: &Total) -> Result<Spec<'_>> {
    let Expr::Agg { func, arg, filter, distinct } = &total.expr else {
        return Err(invalid(format!("total {:?} of a summary index must be count, sum, min or max", total.name)));
    };
    if *distinct {
        return Err(invalid(format!("total {:?}: a summary index keeps no distinct totals", total.name)));
    }
    let kind = match func {
        AggFunc::Count => Kind::Count,
        AggFunc::Sum => Kind::Sum,
        AggFunc::Min => Kind::Min,
        AggFunc::Max => Kind::Max,
        AggFunc::Avg => return Err(invalid(format!("total {:?}: keep a sum and a count, and divide", total.name))),
        _ => return Err(invalid(format!("total {:?} of a summary index must be count, sum, min or max", total.name))),
    };
    if kind != Kind::Count && arg.is_none() {
        return Err(invalid(format!("total {:?} needs a value", total.name)));
    }
    Ok(Spec { kind, arg: arg.as_deref(), filter: filter.as_deref() })
}

/// The totals of index `i`, read off their expressions.
pub fn specs(table: &Table, i: usize) -> Result<Vec<Spec<'_>>> {
    let IndexKind::Summary { totals, .. } = &table.indexes[i].def.kind else {
        return Err(Error::corrupt(format!("index {:?} is not a summary index", table.indexes[i].def.name)));
    };
    totals.iter().map(spec).collect()
}

/// What one row adds to a summary index: the groups it counts in, each
/// once (a row counts once under each distinct item of an `each` key),
/// and its value for each total (`None` where it does not count in it).
#[derive(Clone, Debug)]
pub struct Part {
    pub groups: Vec<(Vec<u8>, Vec<Value>)>,
    pub values: Vec<Option<Value>>,
}

impl Part {
    /// Whether the row adds the same to the same groups as `other` does.
    pub fn same_as(&self, other: &Part) -> bool {
        let bytes = |values: &[Option<Value>]| {
            let mut w = Writer::new();
            for value in values {
                codec::put_value(&mut w, value.as_ref().unwrap_or(&Value::Null));
                w.bool(value.is_some());
            }
            w.buf
        };
        self.groups.len() == other.groups.len()
            && self.groups.iter().zip(&other.groups).all(|(a, b)| a.0 == b.0)
            && bytes(&self.values) == bytes(&other.values)
    }
}

/// What `row` adds to summary index `i` of `table`: `None` if it is not
/// counted (its filter is not true, or a list key is NULL).
pub fn part_of(ctx: &Ctx, table: &Table, i: usize, specs: &[Spec], row: &crate::row::Row) -> Result<Option<Part>> {
    let def = &table.indexes[i].def;
    let frame = [Frame { alias: &table.name, table, row: Some(row) }];
    let scope = Scope { frames: &frame, ..Scope::default() };
    if let Some(filter) = &def.filter {
        if !holds(ctx, &scope, filter)? {
            return Ok(None);
        }
    }
    let parts = crate::exec::index_parts(table, i);
    let mut groups: Vec<(Vec<u8>, Vec<Value>)> = vec![(Vec::new(), Vec::new())];
    for (n, key) in def.keys.iter().enumerate() {
        let value = eval(ctx, &scope, &key.expr)?;
        let items = if key.each {
            match value {
                Value::Null => return Ok(None),
                Value::List(items) => {
                    let mut distinct: Vec<Value> = Vec::new();
                    for item in items {
                        if !distinct.iter().any(|d| d.same(&item)) {
                            distinct.push(item);
                        }
                    }
                    distinct
                }
                other => return Err(mismatch(format!("index {:?} expects a list, got {}", def.name, other.type_name()))),
            }
        } else {
            vec![value]
        };
        let mut next = Vec::with_capacity(groups.len() * items.len());
        for (bytes, values) in &groups {
            for item in &items {
                let item = match &parts[n].0 {
                    Some(ty) => item.clone().coerce(ty)?,
                    None => item.clone(),
                };
                let mut bytes = bytes.clone();
                keys::encode(&mut bytes, &item, parts[n].1);
                let mut values = values.clone();
                values.push(item);
                next.push((bytes, values));
            }
        }
        groups = next;
    }
    // Each item is distinct to `same`, which folds what is one key (two
    // NaNs, -0.0 and 0.0); and `change` takes each group once besides.
    groups.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(Some(Part { groups, values: values_of(ctx, table, i, specs, row)? }))
}

/// What `row` gives each total of index `i`: `None` where it does not
/// count in it (the total's filter is not true, or its value is NULL).
pub fn values_of(ctx: &Ctx, table: &Table, i: usize, specs: &[Spec], row: &crate::row::Row) -> Result<Vec<Option<Value>>> {
    let def = &table.indexes[i].def;
    let frame = [Frame { alias: &table.name, table, row: Some(row) }];
    let scope = Scope { frames: &frame, ..Scope::default() };
    let mut values = Vec::with_capacity(specs.len());
    for spec in specs {
        if let Some(filter) = spec.filter {
            if !holds(ctx, &scope, filter)? {
                values.push(None);
                continue;
            }
        }
        let value = match spec.arg {
            None => Value::Bool(true),
            Some(arg) => eval(ctx, &scope, arg)?,
        };
        if value.is_null() {
            values.push(None);
            continue;
        }
        match spec.kind {
            Kind::Count => {}
            Kind::Sum => {
                if !matches!(value, Value::Int(_) | Value::Decimal(_)) {
                    return Err(mismatch(format!(
                        "index {:?} sums integers and decimals, not {}: a sum of floats depends on the order it is added in, and could not be kept exact",
                        def.name,
                        value.type_name()
                    )));
                }
            }
            Kind::Min | Kind::Max => match &value {
                Value::Json(_) | Value::List(_) => return Err(mismatch(format!("index {:?} keeps no minimum or maximum of {}", def.name, value.type_name()))),
                Value::Float(f) if f.is_nan() => return Err(mismatch(format!("index {:?} keeps no minimum or maximum of NaN", def.name))),
                _ => {}
            },
        }
        values.push(Some(value));
    }
    Ok(values)
}

// ------------------------------------------------------------ the state

/// A sum, exactly: the total at the largest scale of the decimals in it
/// (`top`), and how many of its values are decimals, so that it answers
/// as a query adding the same values would: an integer while it holds
/// no decimal, a decimal at the largest scale it holds otherwise. How
/// many decimals of each scale it holds is kept apart from the group's
/// entry, an entry each (`scale_key`), so that the entry has a fixed
/// most it can take whatever scales come.
#[derive(Clone, Debug, PartialEq)]
struct SumState {
    n: u64,
    mantissa: i128,
    top: u8,
    decimals: u64,
}

fn pow10(n: u8) -> Result<i128> {
    10i128.checked_pow(u32::from(n)).ok_or_else(out_of_range)
}

fn lacks() -> Error {
    Error::corrupt("a summary index's sum lacks a value it is taken from")
}

/// What reading a count kept in an entry gives.
fn count_in(bytes: &[u8]) -> Result<u64> {
    let mut at = 0;
    crate::page::get_varint(bytes, &mut at).filter(|_| at == bytes.len()).ok_or_else(|| Error::corrupt("a summary index's count of a scale is malformed"))
}

fn count_bytes(n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    crate::page::put_varint(&mut out, n);
    out
}

impl SumState {
    fn parts(value: &Value) -> Result<(i128, Option<u8>)> {
        match value {
            Value::Int(n) => Ok((i128::from(*n), None)),
            Value::Decimal(d) => Ok((d.mantissa(), Some(d.scale()))),
            other => Err(mismatch(format!("a sum of {}", other.type_name()))),
        }
    }

    /// Adds `value`, keeping the count of its scale under `scales`.
    fn add(&mut self, space: &mut dyn Space, scales: &[u8], value: &Value) -> Result<()> {
        let (m, scale) = Self::parts(value)?;
        if let Some(s) = scale {
            let key = scale_key(scales, s);
            let had = space.get(&key)?.map_or(Ok(0), |b| count_in(&b))?;
            space.put(&key, &count_bytes(had + 1))?;
            self.decimals += 1;
        }
        let s = scale.unwrap_or(0);
        if s > self.top {
            self.mantissa = self.mantissa.checked_mul(pow10(s - self.top)?).ok_or_else(out_of_range)?;
            self.top = s;
        }
        let term = m.checked_mul(pow10(self.top - s)?).ok_or_else(out_of_range)?;
        self.mantissa = self.mantissa.checked_add(term).ok_or_else(out_of_range)?;
        self.n += 1;
        Ok(())
    }

    /// Takes `value` out; where it was the last decimal of the largest
    /// scale, the sum comes down to the largest scale left.
    fn remove(&mut self, space: &mut dyn Space, scales: &[u8], value: &Value) -> Result<()> {
        let (m, scale) = Self::parts(value)?;
        let s = scale.unwrap_or(0);
        if s > self.top || self.n == 0 {
            return Err(lacks());
        }
        let term = m.checked_mul(pow10(self.top - s)?).ok_or_else(out_of_range)?;
        self.mantissa = self.mantissa.checked_sub(term).ok_or_else(out_of_range)?;
        self.n -= 1;
        let Some(s) = scale else { return Ok(()) };
        let key = scale_key(scales, s);
        let had = count_in(&space.get(&key)?.ok_or_else(lacks)?)?;
        self.decimals = self.decimals.checked_sub(1).ok_or_else(lacks)?;
        if had > 1 {
            return space.put(&key, &count_bytes(had - 1));
        }
        space.delete(&key)?;
        if s < self.top {
            return Ok(());
        }
        let now = match space.last_under(scales)? {
            Some(key) => *key.last().ok_or_else(lacks)?,
            None => 0,
        };
        if now < self.top {
            let by = pow10(self.top - now)?;
            if self.mantissa % by != 0 {
                return Err(Error::corrupt("a summary index's sum is not what its values add up to"));
            }
            self.mantissa /= by;
            self.top = now;
        }
        Ok(())
    }

    fn value(&self) -> Result<Value> {
        if self.n == 0 {
            return Ok(Value::Null);
        }
        if self.decimals == 0 {
            return i64::try_from(self.mantissa).map(Value::Int).map_err(|_| out_of_range());
        }
        Ok(Value::Decimal(Decimal::new(self.mantissa, self.top)))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TotalState {
    Count(u64),
    Sum(SumState),
    /// How many values a minimum or maximum has, and their kind (see
    /// `class`; nothing while there are none). The best is the group's
    /// first member.
    Best(u64, Option<u8>),
}

/// A group as its entry holds it.
#[derive(Clone, Debug, PartialEq)]
struct State {
    /// The rows counted in the group: when none are left, it goes.
    rows: u64,
    keys: Vec<Value>,
    totals: Vec<TotalState>,
}

impl State {
    fn new(keys: Vec<Value>, specs: &[Spec]) -> State {
        let totals = specs
            .iter()
            .map(|s| match s.kind {
                Kind::Count => TotalState::Count(0),
                Kind::Sum => TotalState::Sum(SumState { n: 0, mantissa: 0, top: 0, decimals: 0 }),
                Kind::Min | Kind::Max => TotalState::Best(0, None),
            })
            .collect();
        State { rows: 0, keys, totals }
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.varint(self.rows);
        w.varint(self.keys.len() as u64);
        for key in &self.keys {
            codec::put_value(&mut w, key);
        }
        for total in &self.totals {
            match total {
                TotalState::Count(n) => w.varint(*n),
                TotalState::Sum(sum) => {
                    w.varint(sum.n);
                    w.buf.extend_from_slice(&sum.mantissa.to_be_bytes());
                    w.u8(sum.top);
                    w.varint(sum.decimals);
                }
                TotalState::Best(n, class) => {
                    w.varint(*n);
                    w.u8(class.unwrap_or(NO_CLASS));
                }
            }
        }
        w.buf
    }

    fn decode(bytes: &[u8], specs: &[Spec]) -> Result<State> {
        let bad = |_| Error::corrupt("a summary index's group is malformed");
        let mut r = Reader::new(bytes);
        let rows = r.varint().map_err(bad)?;
        let n = r.count().map_err(bad)?;
        let keys = (0..n).map(|_| codec::get_value(&mut r).map_err(bad)).collect::<Result<Vec<_>>>()?;
        let mut totals = Vec::with_capacity(specs.len());
        for spec in specs {
            totals.push(match spec.kind {
                Kind::Count => TotalState::Count(r.varint().map_err(bad)?),
                Kind::Sum => {
                    let n = r.varint().map_err(bad)?;
                    let mut m = [0u8; 16];
                    for b in &mut m {
                        *b = r.u8().map_err(bad)?;
                    }
                    let top = r.u8().map_err(bad)?;
                    let decimals = r.varint().map_err(bad)?;
                    TotalState::Sum(SumState { n, mantissa: i128::from_be_bytes(m), top, decimals })
                }
                Kind::Min | Kind::Max => {
                    let n = r.varint().map_err(bad)?;
                    let class = r.u8().map_err(bad)?;
                    TotalState::Best(n, (class != NO_CLASS).then_some(class))
                }
            });
        }
        if !r.is_empty() {
            return Err(Error::corrupt("a summary index's group is malformed"));
        }
        Ok(State { rows, keys, totals })
    }
}

/// The longest a varint is: what a count is given room for.
const VARINT: usize = 10;

/// The most a total can take in a group's entry: a count, its varint; a
/// sum, its count, its 16 bytes, its scale and its count of decimals; a
/// minimum or a maximum, its count and its kind.
const fn most_for(kind: Kind) -> usize {
    match kind {
        Kind::Count => VARINT,
        Kind::Sum => VARINT + 16 + 1 + VARINT,
        Kind::Min | Kind::Max => VARINT + 1,
    }
}

/// The most a group's entry can take, whatever rows come: its count of
/// rows, its keys, and each total at the most it can take. Its counts
/// are all that grows, and each is given the longest a varint is.
fn most_bytes(state: &State, specs: &[Spec]) -> usize {
    let mut w = Writer::new();
    w.varint(state.keys.len() as u64);
    for key in &state.keys {
        codec::put_value(&mut w, key);
    }
    VARINT + w.buf.len() + totals_room(specs)
}

/// The most the totals of an index can take in a group's entry.
fn totals_room(specs: &[Spec]) -> usize {
    specs.iter().map(|s| most_for(s.kind)).sum()
}

// A group with no keys always fits, whatever totals the index keeps: so
// any definition the catalog takes can count rows.
const _: () = assert!(VARINT + 1 + MOST_TOTALS * most_for(Kind::Sum) <= btree::max_value(1));

/// The kind a minimum or maximum has while it has no values.
const NO_CLASS: u8 = 0xFF;

/// The longest value a member holds itself; a longer one is read from
/// its row.
const KEPT_IN_MEMBER: usize = 64;

// ------------------------------------------------------------ the tree

/// Where a summary index's entries are kept: its tree, or, for the
/// consistency check, what the rows call for, compared with the tree.
pub trait Space {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    fn delete(&mut self, key: &[u8]) -> Result<()>;
    /// The key of the last entry whose key starts with `prefix`.
    fn last_under(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>>;
}

/// A summary index's tree, as a writer changes it.
pub struct InTree<'w, P: PagesMut> {
    pub pages: &'w mut P,
    pub root: PageId,
}

impl<P: PagesMut> Space for InTree<'_, P> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        btree::get(&*self.pages, self.root, key)
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.root = btree::put(self.pages, self.root, key, value)?.0;
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        let (root, found) = btree::delete(self.pages, self.root, key)?;
        if !found {
            return Err(Error::corrupt("a summary index lacks an entry a row put there"));
        }
        self.root = root;
        Ok(())
    }

    fn last_under(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut cursor = Cursor::new(&*self.pages, self.root);
        match keys::successor(prefix) {
            Some(after) => cursor.seek_back(&after, false)?,
            None => cursor.last()?,
        }
        Ok(cursor.key().filter(|key| key.starts_with(prefix)).map(<[u8]>::to_vec))
    }
}

fn group_key(group: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(group.len() + 1);
    key.push(GROUPS);
    key.extend_from_slice(group);
    key
}

/// The start of the counts of the scales of sum `t` in a group.
fn scales_of(t: usize, group: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(group.len() + 2);
    key.push(SCALES);
    key.push(t as u8);
    key.extend_from_slice(group);
    key
}

/// The key of the count of decimals of scale `scale`: the last byte,
/// so that the largest scale held is the last key under the group's.
fn scale_key(scales: &[u8], scale: u8) -> Vec<u8> {
    let mut key = scales.to_vec();
    key.push(scale);
    key
}

/// The start of the members of total `t` in a group.
fn members_of(t: usize, group: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(group.len() + 2);
    key.push(MEMBERS);
    key.push(t as u8);
    key.extend_from_slice(group);
    key
}

/// A member's key: numbers that compare by value must sort by value
/// too, so an integer is written as the decimal it equals.
fn member_key(t: usize, group: &[u8], kind: Kind, value: &Value, pk: &[u8]) -> Vec<u8> {
    let mut key = members_of(t, group);
    match value {
        Value::Int(n) => keys::encode(&mut key, &Value::Decimal((*n).into()), kind == Kind::Max),
        other => keys::encode(&mut key, other, kind == Kind::Max),
    }
    key.extend_from_slice(pk);
    key
}

/// A member's value: where its primary key starts in its key, and the
/// value itself if it is short.
fn member_value(key: &[u8], pk: &[u8], value: &Value) -> Vec<u8> {
    let mut w = Writer::new();
    w.varint((key.len() - pk.len()) as u64);
    let mut kept = Writer::new();
    codec::put_value(&mut kept, value);
    if kept.buf.len() <= KEPT_IN_MEMBER {
        w.buf.extend_from_slice(&kept.buf);
    }
    w.buf
}

/// The kinds a minimum or a maximum may mix: numbers that are exact,
/// and each other kind by itself, as their members sort.
fn class(value: &Value) -> u8 {
    match value {
        Value::Int(_) | Value::Decimal(_) => 0,
        other => keys::encoded(other)[0],
    }
}

/// Takes `was`, the row `pk`'s part before a write, out of its groups,
/// and counts `now`, its part after, in: either may be `None`. A group
/// in both is read and written once, and a member that stays the same
/// is left as it is. Refused with `KeyTooLong` where a group's entry or
/// a member would not fit in the tree; never where a row leaves.
pub fn change(space: &mut dyn Space, name: &str, specs: &[Spec], was: Option<&Part>, now: Option<&Part>, pk: &[u8]) -> Result<()> {
    let none: [(Vec<u8>, Vec<Value>); 0] = [];
    let old = was.map_or(&none[..], |p| &p.groups[..]);
    let new = now.map_or(&none[..], |p| &p.groups[..]);
    let mut groups: Vec<&(Vec<u8>, Vec<Value>)> = old.iter().chain(new.iter()).collect();
    // A group the row was in and is in still is one group.
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups.dedup_by(|a, b| a.0 == b.0);
    for (group, keys) in groups {
        let leaves = old.iter().any(|(g, _)| g == group);
        let comes = new.iter().any(|(g, _)| g == group);
        let key = group_key(group);
        let before = space.get(&key)?;
        let mut state = match &before {
            Some(bytes) => State::decode(bytes, specs)?,
            None if leaves => return Err(Error::corrupt("a summary index lacks a group a row is counted in")),
            None => State::new(keys.clone(), specs),
        };
        for (t, spec) in specs.iter().enumerate() {
            let out = if leaves { was.and_then(|p| p.values[t].as_ref()) } else { None };
            let into = if comes { now.and_then(|p| p.values[t].as_ref()) } else { None };
            match &mut state.totals[t] {
                TotalState::Count(n) => {
                    if out.is_some() {
                        *n = n.checked_sub(1).ok_or_else(|| Error::corrupt("a summary index's count is below its rows"))?;
                    }
                    if into.is_some() {
                        *n += 1;
                    }
                }
                TotalState::Sum(sum) => {
                    let scales = scales_of(t, group);
                    if let Some(value) = out {
                        sum.remove(space, &scales, value)?;
                    }
                    if let Some(value) = into {
                        sum.add(space, &scales, value)?;
                    }
                }
                TotalState::Best(n, kind) => {
                    let out_key = out.map(|v| member_key(t, group, spec.kind, v, pk));
                    let into_key = into.map(|v| member_key(t, group, spec.kind, v, pk));
                    if let Some(value) = out {
                        *n = n.checked_sub(1).ok_or_else(|| Error::corrupt("a summary index's count is below its rows"))?;
                        if *n == 0 {
                            *kind = None;
                        }
                        if out_key != into_key || into.is_some_and(|v| member_value(into_key.as_ref().unwrap(), pk, v) != member_value(out_key.as_ref().unwrap(), pk, value)) {
                            space.delete(out_key.as_ref().unwrap())?;
                        }
                    }
                    if let (Some(value), Some(key)) = (into, &into_key) {
                        let c = class(value);
                        if kind.is_some_and(|k| k != c) {
                            return Err(mismatch(format!("index {name:?} keeps the minimum or maximum of values of one kind, and {} is not of the kind it holds", value.type_name())));
                        }
                        *kind = Some(c);
                        *n += 1;
                        let same = out_key.as_ref() == Some(key) && out.is_some_and(|v| member_value(key, pk, v) == member_value(key, pk, value));
                        if !same {
                            space.put(key, &member_value(key, pk, value))?;
                        }
                    }
                }
            }
        }
        if leaves {
            state.rows = state.rows.checked_sub(1).ok_or_else(|| Error::corrupt("a summary index's group counts no rows"))?;
        }
        if comes {
            state.rows += 1;
        }
        if state.rows == 0 {
            space.delete(&key)?;
            continue;
        }
        let bytes = state.encode();
        if before.as_ref() == Some(&bytes) {
            continue;
        }
        // A group holds its keys twice, in its key and beside it, and its
        // counts and sums grow as rows come. Whether it fits is decided
        // once, when it is made, against the most its entry can ever take:
        // after that no write is refused for its size.
        if before.is_none() && key.len() <= btree::MAX_KEY {
            let most = most_bytes(&state, specs);
            if most > btree::max_value(key.len()) {
                return Err(Error::db(
                    ErrorCode::KeyTooLong,
                    format!(
                        "a group of summary index {name:?} would take up to {} bytes with its keys and totals, where {} fit: its keys are held twice, beside room for its totals ({} bytes), so a lone text key can take (2,020 - {}) / 2 bytes, and each other key takes about its own length from that",
                        key.len() + most,
                        key.len() + btree::max_value(key.len()),
                        totals_room(specs),
                        totals_room(specs)
                    ),
                ));
            }
        }
        space.put(&key, &bytes)?;
    }
    Ok(())
}

/// The values of a group's row, from its entry (`key`, `bytes`) in the
/// tree at `root`: its keys, then each total, a minimum or a maximum
/// read from its first member (and that member's row, for a long value).
pub fn group_row(ctx: &Ctx, table: &Table, specs: &[Spec], root: PageId, key: &[u8], bytes: &[u8]) -> Result<Vec<Value>> {
    let state = State::decode(bytes, specs)?;
    let group = &key[1..];
    let mut values = state.keys;
    for (t, (spec, total)) in specs.iter().zip(&state.totals).enumerate() {
        values.push(match total {
            TotalState::Count(n) => Value::Int(i64::try_from(*n).map_err(|_| out_of_range())?),
            TotalState::Sum(sum) => sum.value()?,
            TotalState::Best(0, _) => Value::Null,
            TotalState::Best(..) => best(ctx, table, spec, root, &members_of(t, group))?,
        });
    }
    Ok(values)
}

/// The value of the first member under `prefix`.
fn best(ctx: &Ctx, table: &Table, spec: &Spec, root: PageId, prefix: &[u8]) -> Result<Value> {
    let bad = || Error::corrupt("a summary index's member is malformed");
    let mut cursor = Cursor::new(ctx.pages, root);
    cursor.seek(prefix)?;
    let (Some(key), Some(value)) = (cursor.key(), cursor.value()) else { return Err(Error::corrupt("a summary index's minimum or maximum has no members")) };
    if !key.starts_with(prefix) {
        return Err(Error::corrupt("a summary index's minimum or maximum has no members"));
    }
    let mut at = 0;
    let offset = crate::page::get_varint(value, &mut at).ok_or_else(bad)? as usize;
    if at < value.len() {
        let mut r = Reader::new(&value[at..]);
        return codec::get_value(&mut r).map_err(|_| bad());
    }
    // Too long to keep: made again from the row it came from.
    let pk = key.get(offset..).ok_or_else(bad)?;
    let row = crate::exec::fetch(ctx, table, pk)?.ok_or_else(|| Error::corrupt("a summary index's member names a row that is not there"))?;
    let frame = [Frame { alias: &table.name, table, row: Some(&row) }];
    let scope = Scope { frames: &frame, ..Scope::default() };
    eval(ctx, &scope, spec.arg.ok_or_else(bad)?)
}

/// What is called with each entry of a tree, key and value.
pub type OnEntry<'f> = dyn FnMut(&[u8], &[u8]) -> Result<()> + 'f;

/// What the consistency check builds a summary index into from the rows:
/// the groups, kept to be compared with the tree's; and each member,
/// looked up in the tree as it is made and counted, never kept.
pub struct Checking<'p> {
    name: &'p str,
    pages: &'p dyn btree::Pages,
    root: PageId,
    groups: BTreeMap<Vec<u8>, Vec<u8>>,
    members: u64,
}

impl<'p> Checking<'p> {
    /// For summary index `name`, whose tree is at `root`.
    pub fn new(name: &'p str, pages: &'p dyn btree::Pages, root: PageId) -> Checking<'p> {
        Checking { name, pages, root, groups: BTreeMap::new(), members: 0 }
    }

    /// Compares the tree's entries with what the rows called for: call
    /// once the rows have all been counted in, with the tree's entries.
    pub fn compare(mut self, specs: &[Spec], entries: &mut dyn FnMut(&mut OnEntry) -> Result<()>) -> Result<()> {
        let mut members = 0u64;
        let name = self.name;
        let groups = &mut self.groups;
        entries(&mut |key, value| {
            if key.first() == Some(&MEMBERS) {
                members += 1;
                return Ok(());
            }
            let want = groups.remove(key).ok_or_else(|| Error::corrupt(format!("summary index {name:?} holds a group or a count of a scale the rows do not call for")))?;
            let same = if key.first() == Some(&GROUPS) {
                same_group(value, &want, specs).map_err(|_| Error::corrupt(format!("summary index {name:?} holds a group that is malformed")))?
            } else {
                value == want.as_slice()
            };
            if !same {
                return Err(Error::corrupt(format!("summary index {name:?} holds a group whose totals are not its rows'")));
            }
            Ok(())
        })?;
        if !groups.is_empty() {
            return Err(Error::corrupt(format!("summary index {name:?} lacks {} groups or counts of scales the rows call for", groups.len())));
        }
        if members != self.members {
            return Err(Error::corrupt(format!("summary index {name:?} holds {members} members where the rows call for {}", self.members)));
        }
        Ok(())
    }
}

impl Space for Checking<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.groups.get(key).cloned())
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        if key.first() != Some(&MEMBERS) {
            self.groups.insert(key.to_vec(), value.to_vec());
            return Ok(());
        }
        if btree::get(self.pages, self.root, key)?.as_deref() != Some(value) {
            return Err(Error::corrupt(format!("summary index {:?} lacks a member a row calls for", self.name)));
        }
        self.members += 1;
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        // Only counting in is done here: a group goes only when its
        // last row does.
        Err(Error::corrupt(format!("the check of summary index {:?} took out an entry of {} bytes", self.name, key.len())))
    }

    fn last_under(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.groups.range(prefix.to_vec()..).take_while(|(key, _)| key.starts_with(prefix)).last().map(|(key, _)| key.clone()))
    }
}

/// Whether two entries of the groups' part hold the same group: the
/// same rows, counts, sums and kinds, and keys that are the same key.
fn same_group(a: &[u8], b: &[u8], specs: &[Spec]) -> Result<bool> {
    let (a, b) = (State::decode(a, specs)?, State::decode(b, specs)?);
    Ok(a.rows == b.rows && a.totals == b.totals && a.keys.len() == b.keys.len() && a.keys.iter().zip(&b.keys).all(|(x, y)| keys::encoded(x) == keys::encoded(y)))
}
