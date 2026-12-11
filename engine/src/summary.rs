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
//! The tree has two parts, told apart by the first byte of a key:
//!
//! ```text
//! 00 <group key>                              -> the group: rows, keys, totals
//! 01 <total> <group key> <value key> <pk>     -> a member of a min or a max
//! ```
//!
//! A count and a sum are added to and taken from. A minimum or a maximum
//! is not something a value can be taken back from, so each keeps a
//! member per row of the group, ordered by the value (descending for a
//! maximum): when the row with the best value leaves, the next best is
//! the group's first member. A read of the groups never passes through
//! the members, which sort after them.

use std::cmp::Ordering;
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
use crate::eval::{self, eval, holds, Ctx, Frame, Scope};
use crate::keys;
use crate::page::PageId;

/// The first byte of a group's key.
pub const GROUPS: u8 = 0x00;
/// The first byte of a member's key.
const MEMBERS: u8 = 0x01;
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
#[derive(Debug)]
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
    // Two items alike to `same` but not to the key (an integer and a
    // decimal of equal value) would count the row twice in one group.
    groups.sort_by(|a, b| a.0.cmp(&b.0));
    groups.dedup_by(|a, b| a.0 == b.0);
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
    Ok(Some(Part { groups, values }))
}

// ------------------------------------------------------------ the state

/// A sum, exactly: the total at the largest scale of the decimals in it,
/// and how many decimals of each scale it holds, so that the scale it
/// answers with is the one a query adding the same values would give.
#[derive(Clone, Debug, PartialEq)]
struct SumState {
    n: u64,
    mantissa: i128,
    /// Scales of the decimals added, rising, each with how many.
    scales: Vec<(u8, u64)>,
}

fn pow10(n: u8) -> Result<i128> {
    10i128.checked_pow(u32::from(n)).ok_or_else(out_of_range)
}

impl SumState {
    fn scale(&self) -> u8 {
        self.scales.last().map_or(0, |s| s.0)
    }

    fn parts(value: &Value) -> Result<(i128, Option<u8>)> {
        match value {
            Value::Int(n) => Ok((i128::from(*n), None)),
            Value::Decimal(d) => Ok((d.mantissa(), Some(d.scale()))),
            other => Err(mismatch(format!("a sum of {}", other.type_name()))),
        }
    }

    fn add(&mut self, value: &Value) -> Result<()> {
        let (m, scale) = Self::parts(value)?;
        let s = scale.unwrap_or(0);
        let cur = self.scale();
        if s > cur {
            self.mantissa = self.mantissa.checked_mul(pow10(s - cur)?).ok_or_else(out_of_range)?;
        }
        let at = cur.max(s);
        let term = m.checked_mul(pow10(at - s)?).ok_or_else(out_of_range)?;
        self.mantissa = self.mantissa.checked_add(term).ok_or_else(out_of_range)?;
        self.n += 1;
        if let Some(s) = scale {
            match self.scales.binary_search_by_key(&s, |x| x.0) {
                Ok(i) => self.scales[i].1 += 1,
                Err(i) => self.scales.insert(i, (s, 1)),
            }
        }
        Ok(())
    }

    fn remove(&mut self, value: &Value) -> Result<()> {
        let (m, scale) = Self::parts(value)?;
        let s = scale.unwrap_or(0);
        let cur = self.scale();
        if s > cur || self.n == 0 {
            return Err(Error::corrupt("a summary index's sum lacks a value it is taken from"));
        }
        let term = m.checked_mul(pow10(cur - s)?).ok_or_else(out_of_range)?;
        self.mantissa = self.mantissa.checked_sub(term).ok_or_else(out_of_range)?;
        self.n -= 1;
        if let Some(s) = scale {
            let i = self.scales.binary_search_by_key(&s, |x| x.0).map_err(|_| Error::corrupt("a summary index's sum lacks a value it is taken from"))?;
            self.scales[i].1 -= 1;
            if self.scales[i].1 == 0 {
                self.scales.remove(i);
            }
        }
        let now = self.scale();
        if now < cur {
            let by = pow10(cur - now)?;
            if self.mantissa % by != 0 {
                return Err(Error::corrupt("a summary index's sum is not what its values add up to"));
            }
            self.mantissa /= by;
        }
        Ok(())
    }

    fn value(&self) -> Result<Value> {
        if self.n == 0 {
            return Ok(Value::Null);
        }
        if self.scales.is_empty() {
            return i64::try_from(self.mantissa).map(Value::Int).map_err(|_| out_of_range());
        }
        Ok(Value::Decimal(Decimal::new(self.mantissa, self.scale())))
    }
}

#[derive(Clone, Debug, PartialEq)]
enum TotalState {
    Count(u64),
    Sum(SumState),
    /// How many values, and the best of them (NULL when none).
    Best(u64, Value),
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
                Kind::Sum => TotalState::Sum(SumState { n: 0, mantissa: 0, scales: Vec::new() }),
                Kind::Min | Kind::Max => TotalState::Best(0, Value::Null),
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
                    w.varint(sum.scales.len() as u64);
                    for (scale, n) in &sum.scales {
                        w.u8(*scale);
                        w.varint(*n);
                    }
                }
                TotalState::Best(n, best) => {
                    w.varint(*n);
                    codec::put_value(&mut w, best);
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
                    let k = r.count().map_err(bad)?;
                    let scales = (0..k).map(|_| Ok((r.u8().map_err(bad)?, r.varint().map_err(bad)?))).collect::<Result<Vec<_>>>()?;
                    TotalState::Sum(SumState { n, mantissa: i128::from_be_bytes(m), scales })
                }
                Kind::Min | Kind::Max => TotalState::Best(r.varint().map_err(bad)?, codec::get_value(&mut r).map_err(bad)?),
            });
        }
        if !r.is_empty() {
            return Err(Error::corrupt("a summary index's group is malformed"));
        }
        Ok(State { rows, keys, totals })
    }
}

/// The values of a group's row: its keys, then each total.
pub fn group_values(bytes: &[u8], specs: &[Spec]) -> Result<Vec<Value>> {
    let state = State::decode(bytes, specs)?;
    let mut values = state.keys;
    for total in &state.totals {
        values.push(match total {
            TotalState::Count(n) => Value::Int(i64::try_from(*n).map_err(|_| out_of_range())?),
            TotalState::Sum(sum) => sum.value()?,
            TotalState::Best(_, best) => best.clone(),
        });
    }
    Ok(values)
}

// ------------------------------------------------------------ the tree

/// Where a summary index's entries are kept: its tree, or a map the
/// consistency check builds the index into from the rows.
pub trait Space {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
    fn delete(&mut self, key: &[u8]) -> Result<()>;
    /// The first entry whose key starts with `prefix`.
    fn first_under(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>>;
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

    fn first_under(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut cursor = Cursor::new(&*self.pages, self.root);
        cursor.seek(prefix)?;
        Ok(match (cursor.key(), cursor.value()) {
            (Some(key), Some(value)) if key.starts_with(prefix) => Some(value.to_vec()),
            _ => None,
        })
    }
}

impl Space for BTreeMap<Vec<u8>, Vec<u8>> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(BTreeMap::get(self, key).cloned())
    }

    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.insert(key.to_vec(), value.to_vec());
        Ok(())
    }

    fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.remove(key).map(|_| ()).ok_or_else(|| Error::corrupt("a summary index lacks an entry a row put there"))
    }

    fn first_under(&self, prefix: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.range(prefix.to_vec()..).next().filter(|(k, _)| k.starts_with(prefix)).map(|(_, v)| v.clone()))
    }
}

fn group_key(group: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(group.len() + 1);
    key.push(GROUPS);
    key.extend_from_slice(group);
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

/// Numbers that compare by value must sort by value too: an integer is
/// written as the decimal it equals, as a group key is.
fn member_key(t: usize, group: &[u8], kind: Kind, value: &Value, pk: &[u8]) -> Vec<u8> {
    let mut key = members_of(t, group);
    match value {
        Value::Int(n) => keys::encode(&mut key, &Value::Decimal((*n).into()), kind == Kind::Max),
        other => keys::encode(&mut key, other, kind == Kind::Max),
    }
    key.extend_from_slice(pk);
    key
}

/// The kinds a minimum or a maximum may mix: numbers that are exact,
/// and each other kind by itself.
fn class(value: &Value) -> u8 {
    match value {
        Value::Int(_) | Value::Decimal(_) => 0,
        other => keys::encoded(other)[0],
    }
}

fn better(kind: Kind, value: &Value, best: &Value) -> Result<bool> {
    if class(value) != class(best) {
        return Err(mismatch(format!("a summary index keeps the minimum or maximum of values of one kind, not of {} and {}", value.type_name(), best.type_name())));
    }
    let order = eval::compare(value, best)?.unwrap_or(Ordering::Equal);
    Ok(match kind {
        Kind::Min => order == Ordering::Less,
        _ => order == Ordering::Greater,
    })
}

/// Counts `part`, the row `pk`'s, in its groups.
pub fn add(space: &mut dyn Space, specs: &[Spec], part: &Part, pk: &[u8]) -> Result<()> {
    for (group, keys) in &part.groups {
        let key = group_key(group);
        let mut state = match space.get(&key)? {
            Some(bytes) => State::decode(&bytes, specs)?,
            None => State::new(keys.clone(), specs),
        };
        state.rows += 1;
        for (t, (spec, value)) in specs.iter().zip(&part.values).enumerate() {
            let Some(value) = value else { continue };
            match &mut state.totals[t] {
                TotalState::Count(n) => *n += 1,
                TotalState::Sum(sum) => sum.add(value)?,
                TotalState::Best(n, best) => {
                    if *n == 0 || better(spec.kind, value, best)? {
                        *best = value.clone();
                    }
                    *n += 1;
                    let mut w = Writer::new();
                    codec::put_value(&mut w, value);
                    space.put(&member_key(t, group, spec.kind, value, pk), &w.buf)?;
                }
            }
        }
        space.put(&key, &state.encode())?;
    }
    Ok(())
}

/// Takes `part`, the row `pk`'s, out of its groups.
pub fn remove(space: &mut dyn Space, specs: &[Spec], part: &Part, pk: &[u8]) -> Result<()> {
    for (group, _) in &part.groups {
        let key = group_key(group);
        let bytes = space.get(&key)?.ok_or_else(|| Error::corrupt("a summary index lacks a group a row is counted in"))?;
        let mut state = State::decode(&bytes, specs)?;
        state.rows = state.rows.checked_sub(1).ok_or_else(|| Error::corrupt("a summary index's group counts no rows"))?;
        for (t, (spec, value)) in specs.iter().zip(&part.values).enumerate() {
            let Some(value) = value else { continue };
            match &mut state.totals[t] {
                TotalState::Count(n) => *n = n.checked_sub(1).ok_or_else(|| Error::corrupt("a summary index's count is below its rows"))?,
                TotalState::Sum(sum) => sum.remove(value)?,
                TotalState::Best(n, best) => {
                    space.delete(&member_key(t, group, spec.kind, value, pk))?;
                    *n = n.checked_sub(1).ok_or_else(|| Error::corrupt("a summary index's count is below its rows"))?;
                    if *n == 0 {
                        *best = Value::Null;
                    } else if eval::compare(value, best)?.unwrap_or(Ordering::Equal) == Ordering::Equal {
                        // The best was this row's, or the same as it:
                        // the next best is the first member left.
                        let first = space.first_under(&members_of(t, group))?.ok_or_else(|| Error::corrupt("a summary index's minimum or maximum has no members"))?;
                        *best = codec::get_value(&mut Reader::new(&first)).map_err(|_| Error::corrupt("a summary index's member is malformed"))?;
                    }
                }
            }
        }
        if state.rows == 0 {
            space.delete(&key)?;
        } else {
            space.put(&key, &state.encode())?;
        }
    }
    Ok(())
}

/// Whether two entries of the groups' part hold the same group: the
/// same rows and keys, and totals equal as a query compares them (a
/// minimum of 3.0 and one of 3.00 are the same minimum).
pub fn same_group(a: &[u8], b: &[u8], specs: &[Spec]) -> Result<bool> {
    let (a, b) = (State::decode(a, specs)?, State::decode(b, specs)?);
    if a.rows != b.rows || a.keys.len() != b.keys.len() || a.keys.iter().zip(&b.keys).any(|(x, y)| keys::encoded(x) != keys::encoded(y)) {
        return Ok(false);
    }
    for (x, y) in a.totals.iter().zip(&b.totals) {
        let same = match (x, y) {
            (TotalState::Best(n, p), TotalState::Best(m, q)) => n == m && (p.is_null() && q.is_null() || !p.is_null() && !q.is_null() && eval::compare(p, q)? == Some(Ordering::Equal)),
            _ => x == y,
        };
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a key of a summary index's tree is a group's.
pub fn is_group(key: &[u8]) -> bool {
    key.first() == Some(&GROUPS)
}
