//! A query over a sharded database answered in steps
//! (`docs/SCALING.md`, section 6).
//!
//! A shard answers for its own rows, so a query may hold another that
//! reads rows of every shard only if that one is answered first. Two
//! kinds are:
//!
//! - One that reads nothing of the query it is in is a query of its
//!   own: it is answered over every shard, and its rows, as a list or a
//!   value, stand in its place.
//! - One that finds rows by keys the query it is in gives it, and counts
//!   or adds them up, or asks whether there are any, is asked once for
//!   all of those keys: the keys are read first, then each shard says
//!   what it has of each, which is put together here as the groups of
//!   any query are, and goes back to the shards with the query, as a
//!   table it looks each key up in (`Shard::With`).
//!
//! What crosses the servers is keys, and one row for each; never the
//! rows of a table. A query that would need those is refused.
//!
//! Every step reads a shard in the one reading transaction that this
//! server holds there, so all of them find it at the same version.

use std::collections::HashMap;

use database_client::Kept;
use database_engine::given::{key_column, weight, GIVEN, VALUE};
use database_protocol::expr::{exists, scalar, CmpOp, Expr, Func, SubqueryKind};
use database_protocol::message::Given;
use database_protocol::query::{Access, Bound, JoinKind, KeyRange, Query, Select};
use database_protocol::schema::IndexKind;
use database_protocol::shard::{inside, Map, Route, Split};
use database_protocol::value::Type;

use super::across::{asked_of_each, bare, read_of, reads_another_shard};
use super::*;
use database_engine::engine::shard_name;
use crate::shards::Sharded;

/// How deep queries inside queries may each need steps of their own.
const DEEPEST: u32 = 8;

/// How many times a query is begun, where a shard moves, is split or is
/// merged between two steps of it, or its server goes away.
const TRIES: u32 = 8;

// ------------------------------------------------- what names stand for

/// What one part of a query lets expressions name.
enum Names<'k> {
    Table(&'k str, &'k [(String, Type)]),
    /// The item of `each`.
    Item(&'k str),
    /// The selected items, to `having` and the sort keys.
    Outputs(&'k [Select]),
    /// How a row of a walk or of a search was come to.
    Reached,
}

impl Names<'_> {
    fn has(&self, table: Option<&str>, name: &str) -> bool {
        match self {
            Names::Table(alias, columns) => table.is_none_or(|table| table == *alias) && columns.iter().any(|(column, _)| column == name),
            Names::Item(item) => table.is_none() && *item == name,
            Names::Outputs(selects) => table.is_none() && selects.iter().any(|select| select.name == name),
            Names::Reached => false,
        }
    }
}

type Scopes<'k> = Vec<Names<'k>>;

/// Told each name an expression reads, and whether the scopes it is
/// read in have it: a name they have not is of a query further out.
type Told<'t> = &'t mut dyn FnMut(&Expr, bool);

fn names_of<'k>(map: &'k Map, e: &'k Expr, scopes: &mut Scopes<'k>, told: Told) {
    match e {
        Expr::Column(table, name) => told(e, scopes.iter().any(|names| names.has(table.as_deref(), name))),
        Expr::Depth | Expr::Rank => told(e, scopes.iter().any(|names| matches!(names, Names::Reached))),
        // Of a write: never one that is taken apart.
        Expr::Excluded(_) | Expr::Old(_) => told(e, false),
        Expr::Subquery(q, _) => names_of_query(map, q, scopes, told),
        _ => children(e).into_iter().for_each(|child| names_of(map, child, scopes, told)),
    }
}

/// The names of a query's way in, which is worked out before a row of
/// it is read; then those of its joins and its filter, with what it
/// reads left in `scopes`.
fn enter<'k>(map: &'k Map, q: &'k Query, scopes: &mut Scopes<'k>, told: Told) {
    let mut inner = Vec::new();
    match &q.access {
        Access::Primary { ranges, .. } | Access::Index { ranges, .. } => ranges.iter().flat_map(bounds_of).for_each(|e| names_of(map, e, scopes, told)),
        Access::Walk { start, prune, stop, .. } => {
            start.iter().flatten().for_each(|e| names_of(map, e, scopes, told));
            inner.extend(prune.iter().chain(stop));
        }
        Access::Search { prefix, query, .. } => prefix.iter().chain([query]).for_each(|e| names_of(map, e, scopes, told)),
        Access::Whole => {}
    }
    if let Some(split) = map.tables.get(&q.table) {
        scopes.push(Names::Table(q.alias.as_ref().unwrap_or(&q.table), &split.columns));
    }
    if matches!(q.access, Access::Walk { .. } | Access::Search { .. }) {
        scopes.push(Names::Reached);
    }
    inner.into_iter().for_each(|e| names_of(map, e, scopes, told));
    q.joins.iter().for_each(|join| enter(map, &join.query, scopes, told));
    if let Some(each) = &q.unnest {
        names_of(map, &each.expr, scopes, told);
        scopes.push(Names::Item(&each.name));
    }
    q.filter.iter().for_each(|e| names_of(map, e, scopes, told));
}

fn names_of_query<'k>(map: &'k Map, q: &'k Query, scopes: &mut Scopes<'k>, told: Told) {
    let outside = scopes.len();
    enter(map, q, scopes, told);
    q.group_by.iter().chain(q.select.iter().map(|select| &select.expr)).for_each(|e| names_of(map, e, scopes, told));
    scopes.push(Names::Outputs(&q.select));
    q.having.iter().chain(q.order_by.iter().map(|order| &order.expr)).for_each(|e| names_of(map, e, scopes, told));
    scopes.truncate(outside);
}

/// Whether a query reads nothing of a query it is in.
fn stands_alone(map: &Map, q: &Query) -> bool {
    let mut alone = true;
    names_of_query(map, q, &mut Vec::new(), &mut |_, here| alone &= here);
    alone
}

fn bounds_of(range: &KeyRange) -> impl Iterator<Item = &Expr> {
    [&range.lower, &range.upper].into_iter().flat_map(|bound| match bound {
        Bound::Included(exprs) | Bound::Excluded(exprs) => &exprs[..],
        Bound::Unbounded => &[],
    })
}

/// The parts an expression is made of, but for a query inside it.
fn children(e: &Expr) -> Vec<&Expr> {
    match e {
        Expr::Not(a) | Expr::IsNull(a, _) | Expr::Neg(a) | Expr::Cast(a, _, _) => vec![a],
        Expr::And(parts) | Expr::Or(parts) | Expr::List(parts) | Expr::Call(_, parts) => parts.iter().collect(),
        Expr::Cmp(_, a, b) | Expr::Arith(_, a, b) | Expr::In(a, b, _) => vec![a, b],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        Expr::Case(branches, otherwise) => branches.iter().flat_map(|(c, v)| [c, v]).chain(otherwise.as_deref()).collect(),
        Expr::Agg { arg, filter, .. } => arg.as_deref().into_iter().chain(filter.as_deref()).collect(),
        Expr::Value(_) | Expr::Column(..) | Expr::Excluded(_) | Expr::Old(_) | Expr::Depth | Expr::Rank | Expr::Subquery(..) | Expr::Param(_) => Vec::new(),
    }
}

fn children_mut(e: &mut Expr) -> Vec<&mut Expr> {
    match e {
        Expr::Not(a) | Expr::IsNull(a, _) | Expr::Neg(a) | Expr::Cast(a, _, _) => vec![a],
        Expr::And(parts) | Expr::Or(parts) | Expr::List(parts) | Expr::Call(_, parts) => parts.iter_mut().collect(),
        Expr::Cmp(_, a, b) | Expr::Arith(_, a, b) | Expr::In(a, b, _) => vec![a, b],
        Expr::Like { expr, pattern, .. } => vec![expr, pattern],
        Expr::Case(branches, otherwise) => branches.iter_mut().flat_map(|(c, v)| [c, v]).chain(otherwise.as_deref_mut()).collect(),
        Expr::Agg { arg, filter, .. } => arg.as_deref_mut().into_iter().chain(filter.as_deref_mut()).collect(),
        Expr::Value(_) | Expr::Column(..) | Expr::Excluded(_) | Expr::Old(_) | Expr::Depth | Expr::Rank | Expr::Subquery(..) | Expr::Param(_) => Vec::new(),
    }
}

// ------------------------------------------- queries taken out and put back

/// What stands in a query where the query numbered `n` was taken out
/// of it, until that one is answered. No expression a client can send
/// to be run holds it outside an upsert.
fn hole(n: usize) -> Expr {
    Expr::Excluded(format!("{GIVEN}step {n}"))
}

fn is_hole(e: &Expr) -> bool {
    matches!(e, Expr::Excluded(name) if name.starts_with(GIVEN))
}

fn has_hole(e: &Expr) -> bool {
    is_hole(e) || children(e).into_iter().any(has_hole)
}

/// Every expression of a query and of those it joins, not of those in
/// its expressions. With each, whether it may name the selected items.
/// What a joined query selects is read by nothing.
fn each_expr(q: &mut Query, joined: bool, f: &mut dyn FnMut(&mut Expr, bool)) {
    before_rows(q, f);
    q.joins.iter_mut().for_each(|join| each_expr(&mut join.query, true, f));
    q.unnest.iter_mut().map(|each| &mut each.expr).chain(&mut q.filter).for_each(|e| f(e, false));
    if !joined {
        q.group_by.iter_mut().chain(q.select.iter_mut().map(|select| &mut select.expr)).for_each(|e| f(e, false));
        q.having.iter_mut().chain(q.order_by.iter_mut().map(|order| &mut order.expr)).for_each(|e| f(e, true));
    }
}

/// The expressions of a query's own way in.
fn before_rows(q: &mut Query, f: &mut dyn FnMut(&mut Expr, bool)) {
    match &mut q.access {
        Access::Primary { ranges, .. } | Access::Index { ranges, .. } => {
            for range in ranges {
                for bound in [&mut range.lower, &mut range.upper] {
                    if let Bound::Included(exprs) | Bound::Excluded(exprs) = bound {
                        exprs.iter_mut().for_each(|e| f(e, false));
                    }
                }
            }
        }
        Access::Walk { start, prune, stop, .. } => start.iter_mut().flatten().chain(prune).chain(stop).for_each(|e| f(e, false)),
        Access::Search { prefix, query, .. } => prefix.iter_mut().chain([query]).for_each(|e| f(e, false)),
        Access::Whole => {}
    }
}

/// Calls `f` with each query inside an expression, and each hole.
fn each_inner(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    if matches!(e, Expr::Subquery(..)) || is_hole(e) {
        return f(e);
    }
    children_mut(e).into_iter().for_each(|child| each_inner(child, f));
}

fn fill(q: &mut Query, n: usize, with: &Expr) {
    let hole = hole(n);
    each_expr(q, false, &mut |e, _| {
        each_inner(e, &mut |inner| {
            if *inner == hole {
                *inner = with.clone();
            }
        })
    });
}

/// Whether a query draws a value that differs each time it is run.
fn draws(q: &Query) -> bool {
    fn drawn(e: &Expr) -> bool {
        match e {
            Expr::Call(Func::RandomUuid, _) => true,
            Expr::Subquery(q, _) => draws(q),
            _ => children(e).into_iter().any(drawn),
        }
    }
    let mut any = false;
    each_expr(&mut q.clone(), false, &mut |e, _| any |= drawn(e));
    any
}

/// The parts of a condition that must all hold, in the order they are
/// tested.
fn conditions(e: Expr) -> Vec<Expr> {
    match e {
        Expr::And(parts) => parts.into_iter().flat_map(conditions).collect(),
        other => vec![other],
    }
}

fn all_of(mut parts: Vec<Expr>) -> Option<Expr> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(Expr::And(parts)),
    }
}

/// Whether testing a condition can fail on no row: a column compared
/// with values of a type that compares with its own, and such
/// conditions joined.
fn cannot_fail(e: &Expr, scopes: &Scopes, params: &[Value]) -> bool {
    /// What compares with what: `None` for a NULL, which does with all.
    fn kind(ty: &Type) -> u8 {
        match ty {
            Type::Int | Type::Float | Type::Decimal(_) => 0,
            Type::Text => 1,
            Type::Bool => 2,
            Type::Date => 3,
            Type::Timestamp => 4,
            Type::Uuid => 5,
            _ => u8::MAX,
        }
    }
    let of_value = |value: &Value| match value {
        Value::Null => Some(None),
        Value::Int(_) | Value::Float(_) | Value::Decimal(_) => Some(Some(0)),
        Value::Text(_) => Some(Some(1)),
        Value::Bool(_) => Some(Some(2)),
        Value::Date(_) => Some(Some(3)),
        Value::Timestamp(_) => Some(Some(4)),
        Value::Uuid(_) => Some(Some(5)),
        _ => None,
    };
    let known = |e: &Expr| match e {
        Expr::Value(value) => of_value(value),
        Expr::Param(n) => of_value(params.get(*n as usize)?),
        Expr::Column(table, name) => {
            // One table that has it, so that it is known which.
            let mut found = scopes.iter().filter(|names| names.has(table.as_deref(), name));
            match (found.next(), found.next()) {
                (Some(Names::Table(_, columns)), None) => columns.iter().find(|(column, _)| column == name).map(|(_, ty)| Some(kind(ty))).filter(|kind| *kind != Some(u8::MAX)),
                _ => None,
            }
        }
        _ => None,
    };
    let compares = |a: Option<Option<u8>>, b: Option<Option<u8>>| matches!((a, b), (Some(a), Some(b)) if a.is_none() || b.is_none() || a == b);
    match e {
        Expr::And(parts) | Expr::Or(parts) => parts.iter().all(|part| cannot_fail(part, scopes, params)),
        Expr::Not(inner) => cannot_fail(inner, scopes, params),
        Expr::IsNull(inner, _) => known(inner).is_some(),
        Expr::Cmp(_, a, b) => compares(known(a), known(b)),
        Expr::Like { expr, pattern, .. } => known(expr) == Some(Some(1)) && known(pattern) == Some(Some(1)),
        Expr::In(value, list, _) => match &**list {
            Expr::Value(Value::List(items)) => items.iter().all(|item| compares(known(value), of_value(item))),
            _ => false,
        },
        _ => false,
    }
}

/// The rows a query with holes may come to test them for, and maybe
/// more: without the conditions that hold one, nor any after such a
/// one that could fail on a row it would have kept from it. `None` if
/// that cannot be said: a hole decides which rows are joined to none,
/// or what is read at all.
fn loosened(map: &Map, q: &Query, params: &[Value]) -> Option<Query> {
    // In the order the executor tests them: `after` says that a hole
    // has been passed.
    fn loosen(q: &mut Query, scopes: &Scopes, params: &[Value], matters: bool, after: &mut bool) -> Option<()> {
        let mut sound = true;
        before_rows(q, &mut |e, _| sound &= !has_hole(e));
        for join in &mut q.joins {
            let matters = matters || join.kind == JoinKind::Left || join.query.limit.is_some();
            loosen(&mut join.query, scopes, params, matters, after)?;
        }
        sound &= q.unnest.iter().all(|each| !has_hole(&each.expr));
        if let Some(filter) = q.filter.take() {
            let mut left_out = false;
            let kept = conditions(filter)
                .into_iter()
                .filter(|part| {
                    let hole = has_hole(part);
                    *after |= hole;
                    let kept = !hole && (!*after || cannot_fail(part, scopes, params));
                    left_out |= !kept;
                    kept
                })
                .collect();
            sound &= !(left_out && matters);
            q.filter = all_of(kept);
        }
        sound.then_some(())
    }
    let mut scopes = Vec::new();
    enter(map, q, &mut scopes, &mut |_, _| {});
    let mut loose = q.clone();
    loosen(&mut loose, &scopes, params, false, &mut false)?;
    (loose.having, loose.offset, loose.limit, loose.distinct, loose.with_total) = (None, 0, None, false, false);
    loose.order_by.clear();
    loose.group_by.clear();
    loose.select.clear();
    Some(loose)
}

// ------------------------------------------- a query asked for every key

/// A query that reads, of the query it is in, only the values its rows
/// are found by: what it is asked for all of those at once.
#[derive(Debug)]
struct Keyed {
    /// What finds its rows: of each, the expression of its own rows and
    /// the one of the query it is in that it is to equal.
    keys: Vec<(Expr, Expr)>,
    /// The first of them, where they stand in the run of keys that is
    /// its way in.
    places: Vec<usize>,
    /// The query without them.
    rest: Query,
    /// Where among the conditions of its filter the rest of them stood.
    at: Option<usize>,
}

/// Takes a query apart into its keys and what is left. `None` if it
/// reads its outer query in any other way.
fn keyed(known: &Sharded, map: &Map, q: &Query) -> Option<Keyed> {
    // The rows of a summary index are its groups, whose columns the map
    // does not have: which names are theirs is not known here.
    let mut groups = reads_groups(known, q);
    inside(q, &mut |q| groups |= reads_groups(known, q));
    if groups {
        return None;
    }
    let (mut keys, mut places, mut rest) = (Vec::new(), Vec::new(), q.clone());
    let alone = |e: &Expr| {
        let mut alone = true;
        names_of(map, e, &mut Vec::new(), &mut |_, here| alone &= here);
        alone
    };
    // A run of keys that begins with values of the outer query.
    if let Access::Primary { ranges, .. } | Access::Index { ranges, .. } = &mut rest.access {
        if ranges.iter().flat_map(bounds_of).any(|e| !alone(e)) {
            let [KeyRange { lower: Bound::Included(lower) | Bound::Excluded(lower), upper: Bound::Included(upper) | Bound::Excluded(upper), nulls: false }] = &mut ranges[..] else { return None };
            let columns = key_columns(known, q)?;
            let last = lower.iter().chain(upper.iter()).enumerate().filter(|(_, e)| !alone(e)).map(|(i, _)| if i < lower.len() { i } else { i - lower.len() }).max()?;
            for place in 0..=last {
                let outer = lower.get(place).filter(|outer| upper.get(place) == Some(outer))?.clone();
                if !alone(&outer) {
                    keys.push((Expr::Column(Some(q.alias.as_ref().unwrap_or(&q.table).clone()), columns.get(place)?.clone()), outer));
                    places.push(place);
                    (lower[place], upper[place]) = (Expr::Value(Value::Null), Expr::Value(Value::Null));
                }
            }
        }
    }
    // Conditions that a value of its rows equals one of the outer query.
    let mut scopes = Vec::new();
    enter(map, q, &mut scopes, &mut |_, _| {});
    let reads = |e: &Expr| {
        let (mut own, mut outer) = (false, false);
        names_in(map, e, &scopes, &mut |here| if here { own = true } else { outer = true });
        (own, outer)
    };
    let (mut kept, mut at) = (Vec::new(), None);
    for part in rest.filter.take().map(conditions).unwrap_or_default() {
        let key = match &part {
            Expr::Cmp(CmpOp::Eq, a, b) => match (reads(a), reads(b)) {
                ((true, false), (false, true)) => Some(((**a).clone(), (**b).clone())),
                ((false, true), (true, false)) => Some(((**b).clone(), (**a).clone())),
                _ => None,
            },
            _ => None,
        };
        match key {
            Some(key) => {
                at.get_or_insert(kept.len());
                keys.push(key);
            }
            None => kept.push(part),
        }
    }
    drop(scopes);
    rest.filter = all_of(kept);
    (!keys.is_empty() && stands_alone(map, &rest)).then_some(Keyed { keys, places, rest, at })
}

fn reads_groups(known: &Sharded, q: &Query) -> bool {
    let Access::Index { index, .. } = &q.access else { return false };
    known.tables.iter().any(|table| table.name == q.table && table.indexes.iter().any(|def| def.name == *index && matches!(def.kind, IndexKind::Summary { .. })))
}

/// `names_of`, in scopes of another query's life.
fn names_in(map: &Map, e: &Expr, scopes: &Scopes, told: &mut dyn FnMut(bool)) {
    let mut within: Scopes = scopes
        .iter()
        .map(|names| match names {
            Names::Table(alias, columns) => Names::Table(alias, columns),
            Names::Item(item) => Names::Item(item),
            Names::Outputs(selects) => Names::Outputs(selects),
            Names::Reached => Names::Reached,
        })
        .collect();
    names_of(map, e, &mut within, &mut |_, here| told(here));
}

/// The columns, in order, of the key that a query's way in reads runs
/// of: `None` for a key that is not of columns, or holds a row more
/// than once.
fn key_columns(known: &Sharded, q: &Query) -> Option<Vec<String>> {
    let table = known.tables.iter().find(|table| table.name == q.table)?;
    let mut columns = Vec::new();
    if let Access::Index { index, .. } = &q.access {
        let index = table.indexes.iter().find(|def| def.name == *index && matches!(def.kind, IndexKind::Ordered))?;
        for key in &index.keys {
            match &key.expr {
                Expr::Column(None, name) if !key.each => columns.push(name.clone()),
                _ => return None,
            }
        }
    }
    columns.extend(table.primary_key.iter().cloned());
    Some(columns)
}

/// Whether the outer query's side of a key can be worked out in a query
/// of that one's rows alone: of columns that each one table of it has.
fn lifts(map: &Map, q: &Query, e: &Expr, output: bool) -> bool {
    let mut scopes = Vec::new();
    enter(map, q, &mut scopes, &mut |_, _| {});
    fn plain(e: &Expr, one: &dyn Fn(Option<&str>, &str) -> bool) -> bool {
        match e {
            Expr::Column(table, name) => one(table.as_deref(), name),
            Expr::Excluded(_) | Expr::Old(_) | Expr::Depth | Expr::Rank | Expr::Agg { .. } | Expr::Subquery(..) | Expr::Call(Func::RandomUuid, _) => false,
            _ => children(e).into_iter().all(|child| plain(child, one)),
        }
    }
    plain(e, &|table, name| scopes.iter().filter(|names| names.has(table, name)).count() == 1 && !(output && table.is_none() && q.select.iter().any(|select| select.name == name)))
}

// ---------------------------------------------------------------- the steps

/// A query taken out of another, to be answered before it.
struct Taken {
    q: Query,
    kind: SubqueryKind,
    /// Whether it stood where the selected items can be named.
    output: bool,
    /// Whether the query it is in cannot be asked without it being
    /// answered first. Another is answered first only to be answered
    /// once, and stays where it stood if it fails.
    needed: bool,
}

struct Steps {
    state: Arc<State>,
    name: String,
    role: String,
    known: Arc<Sharded>,
    /// The database's map, with the tables given so far.
    map: Map,
    params: Vec<Value>,
    given: Vec<Given>,
    /// How many tables have been given: their names are never used again.
    named: usize,
    /// The bytes of memory that the given tables and the lists written
    /// into the query take, and how many they and what the shards
    /// answer a step may.
    held: u64,
    limit: u64,
    /// This server's reading transaction on each shard it has asked.
    open: HashMap<u32, Kept>,
    /// The shard asked for what every shard has.
    any: u32,
    /// When the statement must give up, whatever step it is at.
    deadline: Option<Instant>,
}

/// Whether an error says that a shard was not where it was looked for.
fn went_away(e: &DbError) -> bool {
    matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection)
}

/// What an application is told of a query that would hold more than one
/// may (`ClusterConfig::steps`).
pub(super) fn too_much() -> DbError {
    DbError::invalid("the queries inside this one come to more rows than the server may hold for one query (DATABASE_STEPS_MB): have the outer query's own conditions leave fewer rows that ask for them, or the inner ones give fewer")
}

/// What is answered in steps: a query on its own, with its values, or
/// a batch of them.
enum Asked<'a> {
    Alone(&'a Query, &'a [Value]),
    Batch(&'a [(Request, Option<u64>)]),
}

impl Session {
    fn steps(&self, known: &Arc<Sharded>, params: &[Value], deadline: Option<Instant>) -> Steps {
        Steps {
            state: self.state.clone(),
            name: self.name.clone(),
            role: self.role.as_deref().unwrap_or("").to_string(),
            known: known.clone(),
            map: known.map.clone(),
            params: params.to_vec(),
            given: Vec::new(),
            named: 0,
            held: 0,
            limit: self.state.config.cluster.as_ref().map_or(0, |cluster| cluster.steps),
            open: HashMap::new(),
            any: self.id as u32 % known.map.bits.len() as u32,
            deadline,
        }
    }

    /// Answers a query that a shard cannot, for a query inside it reads
    /// rows of every shard.
    pub(super) async fn in_steps(&self, known: &Arc<Sharded>, q: &Query, params: &[Value], deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        self.until_the_map_holds(known, Asked::Alone(q, params), deadline).await
    }

    /// Answers a batch of queries, some of which a shard cannot: every
    /// step of every one of them finds the shards at one place in the
    /// order, as any batch of queries does (`order::moment`).
    pub(super) async fn batch_in_steps(&self, known: &Arc<Sharded>, statements: Vec<(Request, Option<u64>)>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        self.until_the_map_holds(known, Asked::Batch(&statements), deadline).await
    }

    /// Answers what is asked, which only reads, by the database's map:
    /// from its first step again where a shard went away or the map
    /// changed before its last. No step's answer is kept from one try
    /// to the next, so none is by another map than the rest.
    async fn until_the_map_holds(&self, known: &Arc<Sharded>, asked: Asked<'_>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let (mut known, mut tried) = (known.clone(), 0);
        loop {
            let answer = match &asked {
                Asked::Alone(q, params) => self.at_newest(&known, q, params, deadline).await,
                Asked::Batch(statements) => self.at_one_moment(&known, statements, deadline).await,
            };
            tried += 1;
            match answer {
                Err(e) if tried < TRIES && (went_away(&e) || e.code == ErrorCode::WrongShard) => {
                    tokio::time::sleep(Duration::from_millis(20 << tried.min(5))).await;
                    // Shards may be split several times in a row: the
                    // map is read anew for each try.
                    match self.known(true).await {
                        Ok(now) => known = now,
                        Err(e) if went_away(&e) => {}
                        Err(e) => return Err(e),
                    }
                }
                other => return other,
            }
        }
    }

    async fn at_newest(&self, known: &Arc<Sharded>, q: &Query, params: &[Value], deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let mut steps = self.steps(known, params, deadline);
        let set = steps.answer(q.clone(), 0).await?;
        steps.end();
        Ok(rows(set))
    }

    async fn at_one_moment(&self, known: &Arc<Sharded>, statements: &[(Request, Option<u64>)], deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let shards: Vec<u32> = (0..known.map.bits.len() as u32).collect();
        let role = self.role.as_deref().unwrap_or("");
        let mut open = HashMap::new();
        for (shard, mut kept) in crate::order::hold_moment(&self.state, &self.name, role, &shards).await? {
            holds_still(&mut kept, role, &shard_name(&self.name, shard), known.map.bits[shard as usize]).await?;
            open.insert(shard, kept);
        }
        let mut responses = Vec::with_capacity(statements.len());
        for (n, (statement, expect)) in statements.iter().enumerate() {
            let (Request::Query(q), params) = bare(statement) else { return Err(DbError::invalid("what is read at one moment is queries")) };
            let mut steps = self.steps(known, params, deadline);
            steps.open = open;
            let set = steps.answer(q.clone(), 0).await.map_err(|e| DbError { message: format!("statement {} of the batch: {}", n + 1, e.message), ..e })?;
            if let Some(expected) = expect.filter(|expected| *expected != set.affected) {
                return Err(DbError::new(ErrorCode::Unmet, format!("statement {} of the batch returned {} rows over every shard where it had to return {expected}", n + 1, set.affected)));
            }
            responses.extend(rows(set));
            if n + 1 == statements.len() {
                steps.end();
                break;
            }
            open = std::mem::take(&mut steps.open);
        }
        Ok(responses)
    }
}

/// Fails if the shard on this connection holds other keys than the map
/// says, `bits` low bits of a key's hash: one split since the map was
/// read holds some of the keys it had, and would answer for those as if
/// they were all. One that is split from here on closes the connection.
async fn holds_still(kept: &mut Kept, role: &str, name: &str, bits: u8) -> DbResult<()> {
    let holds = match kept.ask(Request::Shard(Shard::As { role: role.to_string(), request: Box::new(Request::Shard(Shard::Map)) }), 1).await?.pop() {
        Some(Response::Text(text)) => text.lines().find_map(|line| line.strip_prefix("shards ")?.parse::<u8>().ok()),
        _ => None,
    };
    match holds == Some(bits) {
        true => Ok(()),
        false => Err(DbError::new(ErrorCode::WrongShard, format!("{name:?} holds the keys of {holds:?} low bits, where the map a query was taken apart by has {bits}"))),
    }
}

impl Steps {
    /// Answers a query that reads nothing of another it is in.
    async fn answer(&mut self, q: Query, depth: u32) -> DbResult<RowSet> {
        if depth > DEEPEST {
            return Err(DbError::invalid("queries over several shards are nested too deeply"));
        }
        let q = Box::pin(self.prepared(q, depth)).await?;
        // What the whole query gives goes to whoever asked it, and is
        // held as any query's rows are.
        self.ask(&q, depth == 0).await
    }

    /// The query with every one inside it that its shards cannot answer
    /// answered, and its answer put in its place.
    async fn prepared(&mut self, mut q: Query, depth: u32) -> DbResult<Query> {
        let mut taken = self.take(&mut q);
        if !taken.iter().any(|taken| taken.needed) {
            // As it was: every one of them can be left to the shards.
            for (n, taken) in taken.into_iter().enumerate() {
                fill(&mut q, n, &Expr::Subquery(Box::new(taken.q), taken.kind));
            }
            return Ok(q);
        }
        // Those that stand alone first: the rest are then asked for the
        // fewer rows their answers leave.
        let mut keyed_ones = Vec::new();
        for (n, taken) in taken.drain(..).enumerate() {
            if !stands_alone(&self.map, &taken.q) {
                keyed_ones.push((n, taken));
                continue;
            }
            let with = match self.whole(taken.q.clone(), taken.kind, depth).await {
                Ok(value) => Expr::Value(value),
                Err(e) if taken.needed || went_away(&e) || e.code == ErrorCode::WrongShard => return Err(e),
                Err(_) => Expr::Subquery(Box::new(taken.q), taken.kind),
            };
            fill(&mut q, n, &with);
        }
        for (n, taken) in keyed_ones {
            let with = self.by_key(&q, taken, depth).await?;
            fill(&mut q, n, &with);
        }
        Ok(q)
    }

    /// Takes out of a query those inside it that are to be answered
    /// before it, the same one once wherever it stands.
    fn take(&self, q: &mut Query) -> Vec<Taken> {
        let whole = q.clone();
        let mut taken: Vec<Taken> = Vec::new();
        each_expr(q, false, &mut |e, output| {
            each_inner(e, &mut |inner| {
                let Expr::Subquery(of, kind) = &*inner else { return };
                let needed = !self.map.in_place(&whole, of, &self.params);
                // One that is the same for every row is worked out once.
                if !needed && (of.table.is_empty() || !self.map.anywhere(of, &self.params) || !stands_alone(&self.map, of) || draws(of)) {
                    return;
                }
                let n = match taken.iter().position(|taken| taken.kind == *kind && taken.q == **of) {
                    Some(n) => {
                        taken[n].output |= output;
                        n
                    }
                    None => {
                        taken.push(Taken { q: (**of).clone(), kind: *kind, output, needed });
                        taken.len() - 1
                    }
                };
                *inner = hole(n);
            })
        });
        taken
    }

    /// What a query that stands alone comes to, as the value of the
    /// expression it is in.
    async fn whole(&mut self, mut q: Query, kind: SubqueryKind, depth: u32) -> DbResult<Value> {
        // Its first row says all that is asked.
        if kind != SubqueryKind::List && !q.is_aggregate() {
            q.limit = Some(q.limit.map_or(1, |limit| limit.min(1)));
            q.with_total = false;
        }
        let mut rows = self.answer(q, depth + 1).await?.rows.into_iter();
        let first = |mut row: Vec<Value>| match row.is_empty() {
            true => Err(DbError::invalid("a subquery must select a column")),
            false => Ok(row.swap_remove(0)),
        };
        match kind {
            SubqueryKind::Exists => Ok(Value::Bool(rows.next().is_some())),
            SubqueryKind::Scalar => rows.next().map_or(Ok(Value::Null), first),
            SubqueryKind::List => {
                let list = Value::List(rows.map(first).collect::<DbResult<_>>()?);
                let list = vec![vec![list]];
                self.held += weight(&list);
                Ok(list.into_iter().flatten().next().unwrap_or(Value::Null))
            }
        }
    }

    /// What stands for a query that finds its rows by keys of `outer`,
    /// the query it was taken out of: a look at a table given with
    /// `outer`, of what each of the keys came to over every shard.
    async fn by_key(&mut self, outer: &Query, taken: Taken, depth: u32) -> DbResult<Expr> {
        let Taken { q, kind, output, .. } = taken;
        let cut = q.offset != 0 || q.limit == Some(0);
        let asked = match kind {
            SubqueryKind::Exists => !q.is_aggregate() && !cut,
            SubqueryKind::Scalar => q.is_aggregate() && q.group_by.is_empty() && q.having.is_none() && !q.distinct && !q.select.is_empty() && !cut,
            SubqueryKind::List => false,
        };
        let keyed = keyed(&self.known, &self.map, &q).filter(|keyed| asked && keyed.keys.iter().all(|(_, of)| lifts(&self.map, outer, of, output)));
        let mut loose = loosened(&self.map, outer, &self.params);
        let (Some(Keyed { keys, places, mut rest, at }), Some(mut keys_of)) = (keyed, loose.take()) else { return Err(reads_another_shard()) };
        let of_outer: Vec<Expr> = keys.iter().map(|(_, of)| of.clone()).collect();
        let named = |exprs: &[Expr]| -> Vec<Select> { exprs.iter().enumerate().map(|(n, e)| Select { name: key_column(n), expr: e.clone() }).collect() };

        // The keys `outer` may ask for, each once.
        keys_of.select = named(&of_outer);
        keys_of.group_by = of_outer.clone();
        let mut wanted = self.answer(keys_of, depth + 1).await?.rows;
        // Nothing equals a NULL.
        wanted.retain(|key| !key.iter().any(Value::is_null));

        // What it comes to where no row has the key.
        let nothing = match kind {
            SubqueryKind::Scalar => {
                let mut none = rest.clone();
                none.access = Access::Primary { ranges: Vec::new(), reverse: false };
                (none.filter, none.unnest, none.limit, none.with_total) = (None, None, None, false);
                none.joins.clear();
                none.order_by.clear();
                none.select.truncate(1);
                self.answer(none, depth + 1).await?.rows.pop().and_then(|mut row| row.pop()).unwrap_or(Value::Null)
            }
            _ => Value::Null,
        };

        // What each key has of it, over every shard.
        let own: Vec<Expr> = keys.into_iter().map(|(own, _)| own).collect();
        let mut found = Vec::new();
        if !wanted.is_empty() {
            rest.group_by = own.clone();
            let value = rest.select.first().map(|select| select.expr.clone());
            rest.select = named(&own);
            if let (SubqueryKind::Scalar, Some(expr)) = (kind, value) {
                rest.select.push(Select { name: VALUE.to_string(), expr });
            }
            (rest.limit, rest.distinct, rest.with_total) = (None, false, false);
            rest.order_by.clear();
            if !places.is_empty() {
                each_run(&mut rest.access, &places, &wanted);
            }
            // The keys its way in does not read, tested where the first
            // of them was.
            let sought = at.map(|_| self.give(own.len(), wanted));
            if let (Some(at), Some(table)) = (at, &sought) {
                let mut parts = rest.filter.take().map(conditions).unwrap_or_default();
                parts.insert(at, exists(look_up(table, &own)));
                rest.filter = all_of(parts);
            }
            found = self.answer(rest, depth + 1).await?.rows;
            if let Some(table) = sought {
                if let Some(at) = self.given.iter().position(|given| given.name == table) {
                    self.held -= weight(&self.given.swap_remove(at).rows);
                }
                self.map.tables.remove(&table);
            }
        }
        let table = self.give(of_outer.len(), found);
        let there = exists(look_up(&table, &of_outer));
        if kind == SubqueryKind::Exists {
            return Ok(there);
        }
        let value = scalar(look_up(&table, &of_outer).select(VALUE, Expr::Column(Some(table.clone()), VALUE.to_string())));
        Ok(match nothing {
            Value::Null => value,
            nothing => Expr::Case(vec![(there, value)], Some(Box::new(Expr::Value(nothing)))),
        })
    }

    /// Gives a table of these rows to the steps after this one, and
    /// says its name.
    fn give(&mut self, keys: usize, rows: Vec<Vec<Value>>) -> String {
        let name = format!("{GIVEN}given {}", self.named);
        self.named += 1;
        // Every shard is given it whole, as it has a reference table.
        let columns = (0..keys).map(key_column).chain([VALUE.to_string()]).map(|column| (column, Type::Json)).collect();
        self.map.tables.insert(name.clone(), Split { key: Vec::new(), leading: Vec::new(), columns });
        self.held += weight(&rows);
        self.given.push(Given { name: name.clone(), keys: keys as u32, rows });
        name
    }

    /// Asks the shards that have its rows a query they can answer.
    async fn ask(&mut self, q: &Query, last: bool) -> DbResult<RowSet> {
        let statement = Request::Query(q.clone());
        let (route, own) = (self.map.route(&statement, &self.params), self.map.own(&statement, &self.params));
        let one = match &route {
            // One it has asked already, if it has.
            Route::Any => Some(if self.open.contains_key(&self.any) { self.any } else { self.open.keys().min().copied().unwrap_or(self.any) }),
            route => route.one(),
        };
        if let Some(shard) = one {
            return self.on_shards(vec![(shard, q.clone())], last).await?.pop().ok_or_else(|| DbError::new(ErrorCode::Internal, "no shard answered a query"));
        }
        if route != own || !self.map.apart(&statement, &self.params) {
            return Err(reads_another_shard());
        }
        let each = asked_of_each(&self.known, q)?;
        let shards: Vec<u32> = match &route {
            Route::Shards(shards) => shards.iter().copied().collect(),
            _ => (0..self.map.bits.len() as u32).collect(),
        };
        let asked = shards.into_iter().map(|shard| (shard, self.map.of_shard(&each, &self.params, shard).unwrap_or_else(|| each.clone()))).collect();
        let sets = self.on_shards(asked, last).await?;
        let q = q.clone();
        in_place(move || read_of(&q, sets))
    }

    /// A query as a shard is sent it: as this connection's role, with
    /// its values, with the given tables it reads, and told how much it
    /// may answer.
    fn request(&self, q: Query, most: u64) -> Request {
        let mut given: Vec<Given> = Vec::new();
        inside(&q, &mut |inner| {
            if inner.table.starts_with(GIVEN) && !given.iter().any(|given| given.name == inner.table) {
                given.extend(self.given.iter().find(|given| given.name == inner.table).cloned());
            }
        });
        let request = Box::new(match self.params.is_empty() {
            true => Request::Query(q),
            false => Request::Prepared { id: 0, statement: Some(Arc::new(Request::Query(q))), params: self.params.clone() },
        });
        Request::Shard(Shard::With { role: self.role.clone(), most, given, request })
    }

    /// Asks each shard its query, side by side, each in this server's
    /// reading transaction there, begun if it has not been. Answered in
    /// the order asked. What they answer together fits in what is left
    /// of the query's memory, unless it is the last step; and each is
    /// sent a copy of what is held, so no more are sent at once than
    /// fit in as much again.
    async fn on_shards(&mut self, asked: Vec<(u32, Query)>, last: bool) -> DbResult<Vec<RowSet>> {
        let count = asked.len();
        let most = match last {
            true => u64::MAX,
            false => self.limit.checked_sub(self.held).ok_or_else(too_much)? / count.max(1) as u64,
        };
        let at_once = (self.limit / self.held.max(1)).clamp(1, count.max(1) as u64) as usize;
        let mut asking = tokio::task::JoinSet::new();
        let mut asked = asked.into_iter().enumerate();
        let mut sets: Vec<Option<RowSet>> = (0..count).map(|_| None).collect();
        loop {
            while asking.len() < at_once {
                let Some((n, (shard, q))) = asked.next() else { break };
                let request = self.request(q, most);
                let (state, name, role, kept) = (self.state.clone(), shard_name(&self.name, shard), self.role.clone(), self.open.remove(&shard));
                let bits = self.map.bits.get(shard as usize).copied().unwrap_or_default();
                asking.spawn(async move {
                    let mut kept = match kept {
                        Some(kept) => kept,
                        None => {
                            let mut kept = state.cluster.as_ref().expect("a sharded database is in a cluster").peers.keep(&state, &name).await?;
                            let begin = Request::Begin { kind: TxnKind::Read, lock_wait_ms: 0 };
                            kept.ask(Request::Shard(Shard::As { role: role.clone(), request: Box::new(begin) }), 1).await?;
                            holds_still(&mut kept, &role, &name, bits).await?;
                            kept
                        }
                    };
                    let answer = kept.ask(request, 1).await?.pop();
                    Ok::<_, DbError>((n, shard, kept, answer))
                });
            }
            let next = asking.join_next();
            let joined = match self.deadline {
                Some(deadline) => tokio::time::timeout_at(deadline.into(), next).await.map_err(|_| DbError::new(ErrorCode::Timeout, "the statement ran past its deadline"))?,
                None => next.await,
            };
            let Some(joined) = joined else { break };
            let (n, shard, kept, answer) = joined.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??;
            self.open.insert(shard, kept);
            match answer {
                Some(Response::Rows { set, .. }) => sets[n] = Some(set),
                other => return Err(DbError::new(ErrorCode::Internal, format!("a shard answered {other:?} to a query"))),
            }
        }
        Ok(sets.into_iter().flatten().collect())
    }

    /// Ends the transactions, once the query is answered: whoever asked
    /// it does not wait for that. After an error the connections close,
    /// which ends them too.
    fn end(self) {
        tokio::spawn(async move {
            for mut kept in self.open.into_values() {
                let end = Request::Shard(Shard::As { role: self.role.clone(), request: Box::new(Request::Rollback) });
                if kept.ask(end, 1).await.is_ok() {
                    kept.settled();
                }
            }
        });
    }
}

/// A look at the given table `table` for the row of these keys.
fn look_up(table: &str, keys: &[Expr]) -> Query {
    Query::table(table).key(keys.to_vec())
}

/// Makes the one run of keys that is a query's way in a run for each of
/// `wanted`, whose first values stand at `places` in both its bounds.
fn each_run(access: &mut Access, places: &[usize], wanted: &[Vec<Value>]) {
    let (Access::Primary { ranges, .. } | Access::Index { ranges, .. }) = access else { return };
    let Some(run) = ranges.pop() else { return };
    let mut seen = std::collections::HashSet::new();
    for key in wanted.iter().map(|key| &key[..places.len()]) {
        if !seen.insert(database_engine::exec::row_key(key)) {
            continue;
        }
        let mut run = run.clone();
        for bound in [&mut run.lower, &mut run.upper] {
            if let Bound::Included(exprs) | Bound::Excluded(exprs) = bound {
                places.iter().zip(key).for_each(|(place, value)| exprs[*place] = Expr::Value(value.clone()));
            }
        }
        ranges.push(run);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_protocol::expr::{col, param, val};

    fn map() -> Map {
        let split = |key: Vec<(String, Type)>, columns: &[(&str, Type)]| Split { key, leading: Vec::new(), columns: columns.iter().map(|(name, ty)| (name.to_string(), ty.clone())).collect() };
        let tables = [("a", split(Vec::new(), &[("id", Type::Int), ("name", Type::Text)])), ("b", split(vec![("n".to_string(), Type::Int)], &[("n", Type::Int), ("of", Type::Int), ("body", Type::Text)]))];
        Map { version: 1, bits: vec![1, 1], tables: tables.into_iter().map(|(name, split)| (name.to_string(), split)).collect() }
    }

    #[test]
    fn a_query_stands_alone_if_every_name_in_it_is_its_own() {
        let (map, b) = (map(), || Query::table("b").planned());
        let alone = |q: Query| stands_alone(&map, &q);
        assert!(alone(b().filter(col("of").eq(3)).select("n", col("b.n"))));
        assert!(!alone(b().filter(col("of").eq(col("id")))));
        assert!(!alone(b().filter(col("of").eq(col("a.id")))));
        assert!(alone(b().join(Query::table("a").key([col("of")])).filter(col("name").eq("x"))));
        // A join's way in is read before the joined table's row is.
        assert!(!alone(b().join(Query::table("a").key([col("name")]))));
        // A name of a selected item is one for the order, not the filter.
        assert!(alone(b().select("twice", col("n")).order_by(col("twice"))));
        assert!(!alone(b().filter(col("twice").gt(1)).select("twice", col("n"))));
        // What a query inside it names is its own if it has it.
        assert!(alone(b().filter(exists(Query::table("a").planned().filter(col("id").eq(col("of")))))));
        assert!(!alone(b().filter(exists(Query::table("a").planned().filter(col("id").eq(col("c.of")))))));
        assert!(alone(Query::row().each("item", val(Value::List(Vec::new()))).select("most", col("item"))));
        // The rank of a search is that search's.
        let search = Query::table("b").search("b_body", Vec::<Expr>::new(), "word");
        assert!(alone(search.order_by(Expr::Rank.desc())));
        assert!(!alone(b().order_by(Expr::Rank.desc())));
    }

    #[test]
    fn keys_are_asked_for_without_a_condition_that_could_fail_after_one_left_out() {
        let map = map();
        let open = || hole(0).gt(1);
        let left = |filter: Expr| loosened(&map, &Query::table("a").planned().filter(filter), &[Value::Int(4), Value::Text("x".into())]).unwrap().filter;
        let (sound, fails) = (col("id").lt(5), (val(1) / col("id")).gt(0));
        assert_eq!(left(open()), None);
        assert_eq!(left(fails.clone().and(open()).and(sound.clone())), Some(fails.clone().and(sound.clone())), "tested before it");
        assert_eq!(left(open().and(fails.clone()).and(sound.clone())), Some(sound.clone()));
        assert_eq!(left(open().and(col("id").eq("text"))), None, "an int compared with a text is an error");
        assert_eq!(left(open().and(col("id").eq(param(0)))), Some(col("id").eq(param(0))));
        assert_eq!(left(open().and(col("id").eq(param(1)))), None);
        assert_eq!(left(open().and(col("name").like("a%"))), Some(col("name").like("a%")));
        // In a joined table's condition, which is tested before the
        // query's own.
        let join = |filter: Expr| Query::table("b").planned().join(Query::table("a").key([col("of")]).filter(filter)).filter(fails.clone());
        assert_eq!(loosened(&map, &join(open()), &[]).unwrap().filter, None);
        assert_eq!(loosened(&map, &join(sound), &[]).unwrap().filter, Some(fails.clone()));
        // Which rows are joined to none would change.
        assert!(loosened(&map, &Query::table("b").planned().left_join(Query::table("a").key([col("of")]).filter(open())), &[]).is_none());
        assert!(loosened(&map, &Query::table("b").planned().join(Query::table("a").key([col("of")]).filter(open()).limit(1)), &[]).is_none());
        assert!(loosened(&map, &Query::table("b").planned().join(Query::table("a").key([open()])), &[]).is_none());
    }
}
