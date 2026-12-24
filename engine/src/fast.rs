//! A scan for a query that counts or groups the rows of one table
//! (`docs/SCALING.md`, section 6).
//!
//! The executor reads a row as values: each column it needs is made a
//! `Value`, each expression is worked out into another, and a group is
//! found by a key built of them. For a point read that is nothing; for
//! a query that reads every row of a table to add up a few columns it
//! is nearly all the time there is. This reads such a query's rows
//! where they lie in their pages, a thousand at a time: it steps over
//! the columns the query does not read, keeps the numbers it reads as
//! numbers, works each expression out for the thousand rows in one
//! loop, and finds a row's group by the bytes of its group columns.
//!
//! It answers nothing by itself. It gives `exec::aggregate` the groups
//! with what their aggregates came to, in the order the executor would
//! have made them, and the executor finishes the query as it finishes
//! any: so `having`, the order and the cut have one implementation.
//! Sums are added in the order the rows are read, as the executor adds
//! them: of a table read as one run the two give the same floats to
//! the last bit.
//!
//! A table whose tree is deep enough is cut into runs where its upper
//! branches divide, and the runs are read on as many threads as the
//! machine has cores (`read_runs`), each into groups of its own that
//! are put together in the runs' order. The runs are the tree's, not
//! the threads': the answer is the same by however many threads read
//! them. A sum of floats is then the sum of the runs' sums, which is
//! not to the last bit what the rows added one by one come to.
//!
//! It takes only what it is sure to read as the executor does. A
//! query, or a row, with anything else in it is the executor's: this
//! says so by answering `None`, at the start or in the middle, having
//! done nothing that shows, and the executor then runs the query from
//! its beginning.
//!
//! What it takes: one table, read whole or by ranges of its primary
//! key, with no join. A filter, and filters of aggregates, made of
//! `and`, `or`, `not`, `is null`, a column of booleans, and
//! comparisons of numbers: a column of integers, dates, timestamps or
//! booleans with a value or a column of its kind, and floats, with
//! `+ - *` and integers among them. Groups by columns of integers,
//! text, booleans, dates, timestamps and uuids. `count`; `sum` and
//! `avg` of floats so made and of a column of integers; `min` and `max`
//! of those and of a column of dates or timestamps.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use database_protocol::codec::{self, Reader};
use database_protocol::error::ErrorCode;
use database_protocol::expr::{AggFunc, ArithOp, CmpOp, Expr};
use database_protocol::query::{Access, Query};
use database_protocol::value::{Type, Value};

use crate::btree::{self, Pages};
use crate::catalog::Table;
use crate::columns::{self, Columns, Form, Here, Segment, Serves, ROOM};
use crate::error::{Error, Result};
use crate::page::{put_varint, Page, PageId, HEADER};
use crate::eval::{self, AggValues, Ctx, Scope, Way};
use crate::exec::{self, Acc, Group};
use crate::plan::{Choice, Tree};

/// How many queries this scan has answered since the process began. A
/// test that compares it with the executor reads this, to know that it
/// was this it compared.
pub static ANSWERED: AtomicU64 = AtomicU64::new(0);

/// How many of them it answered from a table cut into runs: for a
/// test of that, to know that it was that it tested.
pub static ANSWERED_IN_RUNS: AtomicU64 = AtomicU64::new(0);

/// How many rows are read before anything is worked out of them.
const BATCH: usize = 1024;

/// Up to this many groups are looked for one by one. Past it they are
/// found by a hash of their key, which costs more than a few
/// comparisons of a few bytes.
const FEW: usize = 8;

// What a condition comes to for a row. In this order `and` is the least
// of its parts and `or` the greatest.
const FALSE: u8 = 0;
const UNKNOWN: u8 = 1;
const TRUE: u8 = 2;

/// How a column the query reads is kept for the rows of a batch.
#[derive(Clone, Copy, PartialEq)]
enum Keep {
    /// Only whether it is there.
    Flag,
    /// An integer, a date's days, a timestamp's microseconds or a
    /// boolean's 0 or 1, in this place among the batch's integers.
    Int(usize),
    /// A float, in this register.
    Float(usize),
}

/// A column the query reads.
struct Column {
    /// The tag a row holds it under when it has a value, if the query
    /// reads the value or groups by it: a row that holds it under
    /// another is not read here.
    tag: Option<u8>,
    keep: Keep,
    /// Whether its bytes are part of a group's key.
    key: bool,
    /// Where the batch says which rows have none.
    null: usize,
}

/// A step of the walk along stored rows, from a row's first column
/// to the last the query reads. The steps are made once for the query
/// from the table's columns, and each is taken for every row of a leaf
/// before the next: so a column is read by what it is known to be, in a
/// loop that does nothing else, and by what a row holds there only
/// where that is something else.
#[derive(Clone, Copy)]
enum Op {
    /// So many columns stepped over, whatever they hold.
    Skip(usize),
    /// So many columns stepped over that hold this tag, if they hold
    /// anything.
    Past(u8, usize),
    /// Floats side by side that the query reads: `Plan::floats` from
    /// here to there says of each from which place on it is kept among
    /// the batch's floats, and which of the batch's runs of nulls says
    /// the rows that have none.
    Floats(usize, usize),
    /// A whole number under this tag, kept among the batch's integers.
    Number(u8, usize, usize),
    Bool(usize, usize),
    /// A text or a uuid that is part of the key.
    Bytes(u8, usize),
    /// Whether it is there is noted, whatever it is.
    Flag(usize),
    /// From here to the `Key` of the same number, a row's bytes are
    /// part of its key.
    Mark(usize),
    Key(usize),
}

/// How a register of floats is filled from those before it.
#[derive(PartialEq)]
enum Step {
    /// From a column of integers, as the executor reads an integer
    /// beside a float.
    Int(usize),
    Bin(ArithOp, usize, usize),
    Neg(usize),
}

/// A condition, worked out from the batch and from those before it.
enum Test {
    /// A column of whole numbers against a value.
    Int(CmpOp, usize, i64),
    /// Two such columns.
    Ints(CmpOp, usize, usize),
    Floats(CmpOp, usize, usize),
    /// Whether a column is missing; or is there, with the flag.
    Null(usize, bool),
    Bool(usize),
    Lit(u8),
    Not(usize),
    And(Vec<usize>),
    Or(Vec<usize>),
}

/// What is kept for each group as its rows are read. Aggregates that
/// read the same share one: a sum and an average of one column.
#[derive(PartialEq)]
enum Feed {
    /// How many rows have a value here: `nulls[0]` says none lacks one.
    Count(usize),
    /// The sum of a register, and how many values it is of.
    SumF(usize),
    /// The greatest of a register, with the flag, or the least.
    BestF(bool, usize),
    SumI(usize),
    BestI(bool, usize),
}

/// What an aggregate of the query is read from.
enum Out {
    /// `count()`: the group's rows.
    Rows,
    Count(usize),
    Sum(usize),
    Avg(usize),
    /// A least or a greatest, and the type of the column it is of.
    Best(usize, Type),
}

/// A part of the query that holds no aggregate: what each group shows
/// of its first row.
enum Plain {
    /// A group column: this one of the key's.
    Key(usize),
    /// A value, written out or given.
    Given,
}

#[derive(PartialEq)]
enum Kind {
    Int,
    Float,
}

/// A query, made ready to be read from batches.
#[derive(Default)]
struct Plan {
    /// By the table's column: 0 for one the query does not read, else
    /// one more than its place in `columns`.
    codes: Vec<u16>,
    columns: Vec<Column>,
    /// The table's columns the query reads, ascending: `codes`, the
    /// other way round.
    reads: Vec<usize>,
    /// How rows are walked.
    ops: Vec<Op>,
    /// How many runs of a row's bytes its key is of: `Op::Key`.
    runs: usize,
    /// See `Op::Floats`.
    floats: Vec<(usize, usize)>,
    /// For each place among the batch's integers, where its nulls are.
    ints: Vec<usize>,
    /// For each register, where its nulls are, and its value if it is
    /// one written in the query.
    regs: Vec<(usize, Option<f64>)>,
    steps: Vec<(usize, Step)>,
    /// How many lists of nulls a batch keeps. The first says "none".
    nulls: usize,
    /// Lists of nulls that are two others, either.
    either: Vec<(usize, usize, usize)>,
    tests: Vec<Test>,
    filter: Option<usize>,
    /// How many columns a group's key is of.
    keys: usize,
    plain: Vec<Plain>,
    fed: Vec<(Feed, Option<usize>)>,
    outs: Vec<Out>,
}

struct Maker<'t> {
    table: &'t Table,
    alias: &'t str,
    params: &'t [Value],
    plan: Plan,
}

fn turned(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        other => other,
    }
}

impl Maker<'_> {
    /// The column of the table an expression is, if it is one.
    fn column(&self, e: &Expr) -> Option<usize> {
        let Expr::Column(of, name) = e else { return None };
        if of.as_deref().is_some_and(|of| of != self.alias) {
            return None;
        }
        self.table.by_name.get(name.as_str()).copied()
    }

    /// The value an expression is, if it is one written out or given.
    fn value<'v>(&self, e: &'v Expr) -> Option<&'v Value>
    where
        Self: 'v,
    {
        match e {
            Expr::Value(value) => Some(value),
            Expr::Param(n) => self.params.get(*n as usize),
            _ => None,
        }
    }

    /// Notes that the query reads a column: as a number, as part of a
    /// group's key, or only for whether it is there. `None` if its type
    /// is not one this scan reads so.
    fn need(&mut self, i: usize, number: bool, key: bool) -> Option<usize> {
        let ty = &self.table.cols[i].def.ty;
        if (number && !matches!(ty, Type::Bool | Type::Int | Type::Float | Type::Timestamp | Type::Date)) || (key && matches!(ty, Type::Float)) {
            return None;
        }
        let at = match self.plan.codes[i] {
            0 => {
                self.plan.nulls += 1;
                self.plan.columns.push(Column { tag: None, keep: Keep::Flag, key: false, null: self.plan.nulls - 1 });
                self.plan.codes[i] = u16::try_from(self.plan.columns.len()).ok()?;
                self.plan.columns.len() - 1
            }
            code => usize::from(code) - 1,
        };
        if !(number || key) {
            return Some(at);
        }
        let column = &mut self.plan.columns[at];
        column.tag = Some(columns::tag_of(ty)?);
        column.key |= key;
        // A boolean has a tag for each of its values: one that is
        // grouped by is read as the number it is, to know its tag is
        // one of the two.
        if (number || *ty == Type::Bool) && column.keep == Keep::Flag {
            column.keep = if *ty == Type::Float {
                self.plan.regs.push((column.null, None));
                Keep::Float(self.plan.regs.len() - 1)
            } else {
                self.plan.ints.push(column.null);
                Keep::Int(self.plan.ints.len() - 1)
            };
        }
        Some(at)
    }

    /// The place among the batch's integers of a column of whole
    /// numbers.
    fn whole(&mut self, i: usize) -> Option<usize> {
        let at = self.need(i, true, false)?;
        match self.plan.columns[at].keep {
            Keep::Int(slot) => Some(slot),
            _ => None,
        }
    }

    /// Whether an expression is a float or an integer whatever its rows
    /// hold, made of what this scan works out in floats: columns and
    /// values of the two kinds, and `+ - *` with a float on a side, as
    /// the executor then works those out in floats too.
    fn kind(&self, e: &Expr) -> Option<Kind> {
        match e {
            Expr::Arith(ArithOp::Add | ArithOp::Sub | ArithOp::Mul, a, b) => match (self.kind(a)?, self.kind(b)?) {
                (Kind::Int, Kind::Int) => None,
                _ => Some(Kind::Float),
            },
            Expr::Neg(a) => (self.kind(a)? == Kind::Float).then_some(Kind::Float),
            _ => match (self.column(e).map(|i| &self.table.cols[i].def.ty), self.value(e)) {
                (Some(Type::Int), _) | (None, Some(Value::Int(_))) => Some(Kind::Int),
                (Some(Type::Float), _) | (None, Some(Value::Float(_))) => Some(Kind::Float),
                _ => None,
            },
        }
    }

    /// The register an expression is worked out into. Only for one that
    /// `kind` knows.
    fn float(&mut self, e: &Expr) -> Option<usize> {
        match e {
            Expr::Arith(op @ (ArithOp::Add | ArithOp::Sub | ArithOp::Mul), a, b) => {
                let (a, b) = (self.float(a)?, self.float(b)?);
                Some(self.step(Step::Bin(*op, a, b)))
            }
            Expr::Neg(a) => {
                let a = self.float(a)?;
                Some(self.step(Step::Neg(a)))
            }
            _ => {
                if let Some(i) = self.column(e) {
                    let at = self.need(i, true, false)?;
                    return match self.plan.columns[at].keep {
                        Keep::Float(reg) => Some(reg),
                        Keep::Int(slot) => Some(self.step(Step::Int(slot))),
                        Keep::Flag => None,
                    };
                }
                let value = match self.value(e)? {
                    Value::Float(f) => *f,
                    Value::Int(n) => *n as f64,
                    _ => return None,
                };
                // The same number written twice is one register.
                let written = self.plan.regs.iter().position(|(_, lit)| lit.is_some_and(|lit| lit.to_bits() == value.to_bits()));
                Some(written.unwrap_or_else(|| {
                    self.plan.regs.push((0, Some(value)));
                    self.plan.regs.len() - 1
                }))
            }
        }
    }

    /// The register a step fills: the one that is filled so already, if
    /// the query works the same out twice.
    fn step(&mut self, step: Step) -> usize {
        if let Some((reg, _)) = self.plan.steps.iter().find(|(_, known)| *known == step) {
            return *reg;
        }
        let null = match &step {
            Step::Int(slot) => self.plan.ints[*slot],
            Step::Neg(a) => self.plan.regs[*a].0,
            Step::Bin(_, a, b) => self.either(self.plan.regs[*a].0, self.plan.regs[*b].0),
        };
        self.plan.regs.push((null, None));
        self.plan.steps.push((self.plan.regs.len() - 1, step));
        self.plan.regs.len() - 1
    }

    /// Where the rows are told for which one of two things is missing.
    fn either(&mut self, a: usize, b: usize) -> usize {
        if a == 0 || a == b {
            return b;
        }
        if b == 0 {
            return a;
        }
        if let Some((known, ..)) = self.plan.either.iter().find(|(_, x, y)| (*x, *y) == (a, b)) {
            return *known;
        }
        self.plan.nulls += 1;
        self.plan.either.push((self.plan.nulls - 1, a, b));
        self.plan.nulls - 1
    }

    fn test(&mut self, e: &Expr) -> Option<usize> {
        let test = match e {
            Expr::Not(inner) => Test::Not(self.test(inner)?),
            Expr::And(parts) => Test::And(parts.iter().map(|part| self.test(part)).collect::<Option<_>>()?),
            Expr::Or(parts) => Test::Or(parts.iter().map(|part| self.test(part)).collect::<Option<_>>()?),
            Expr::IsNull(inner, negated) => {
                let at = self.need(self.column(inner)?, false, false)?;
                Test::Null(self.plan.columns[at].null, *negated)
            }
            Expr::Cmp(op, a, b) if !matches!(op, CmpOp::IsDistinctFrom | CmpOp::IsNotDistinctFrom) => self.comparison(*op, a, b)?,
            _ => match (self.column(e), self.value(e)) {
                (Some(i), _) if self.table.cols[i].def.ty == Type::Bool => Test::Bool(self.whole(i)?),
                (None, Some(Value::Bool(true))) => Test::Lit(TRUE),
                (None, Some(Value::Bool(false))) => Test::Lit(FALSE),
                (None, Some(Value::Null)) => Test::Lit(UNKNOWN),
                _ => return None,
            },
        };
        self.plan.tests.push(test);
        Some(self.plan.tests.len() - 1)
    }

    fn comparison(&mut self, op: CmpOp, a: &Expr, b: &Expr) -> Option<Test> {
        // A column of whole numbers against a value of its kind, written
        // either way round.
        for (column, value, op) in [(a, b, op), (b, a, turned(op))] {
            let (Some(i), Some(value)) = (self.column(column), self.value(value)) else { continue };
            let ty = &self.table.cols[i].def.ty;
            // A text is read as a date or a timestamp where it is
            // compared with one, as the executor reads it for each row.
            // One that cannot be read so is the executor's to refuse.
            let read;
            let value = match (ty, value) {
                (Type::Date, Value::Text(_)) => {
                    read = eval::harmonize(&Value::Date(0), value).ok()?.1.into_owned();
                    &read
                }
                (Type::Timestamp, Value::Text(_)) => {
                    read = eval::harmonize(&Value::Timestamp(0), value).ok()?.1.into_owned();
                    &read
                }
                _ => value,
            };
            let n = match (ty, value) {
                (Type::Int, Value::Int(n)) | (Type::Timestamp, Value::Timestamp(n)) => *n,
                (Type::Date, Value::Date(d)) => i64::from(*d),
                (Type::Bool, Value::Bool(b)) => i64::from(*b),
                _ => continue,
            };
            return Some(Test::Int(op, self.whole(i)?, n));
        }
        if let (Some(i), Some(j)) = (self.column(a), self.column(b)) {
            let ty = &self.table.cols[i].def.ty;
            if *ty == self.table.cols[j].def.ty && matches!(ty, Type::Bool | Type::Int | Type::Timestamp | Type::Date) {
                return Some(Test::Ints(op, self.whole(i)?, self.whole(j)?));
            }
        }
        match (self.kind(a)?, self.kind(b)?) {
            (Kind::Int, Kind::Int) => None,
            _ => Some(Test::Floats(op, self.float(a)?, self.float(b)?)),
        }
    }

    fn aggregate(&mut self, node: &Expr) -> Option<Out> {
        let Expr::Agg { func, arg, filter, distinct: false } = node else { return None };
        let filter = match filter {
            Some(filter) => Some(self.test(filter)?),
            None => None,
        };
        let mut of = Type::Float;
        let feed = match (func, arg.as_deref()) {
            (AggFunc::Count, None) if filter.is_none() => return Some(Out::Rows),
            (AggFunc::Count, None) => Feed::Count(0),
            (AggFunc::Count, Some(arg)) => Feed::Count(match self.column(arg) {
                Some(i) => {
                    let at = self.need(i, false, false)?;
                    self.plan.columns[at].null
                }
                None => {
                    self.kind(arg)?;
                    let reg = self.float(arg)?;
                    self.plan.regs[reg].0
                }
            }),
            (AggFunc::Sum | AggFunc::Avg | AggFunc::Min | AggFunc::Max, Some(arg)) => {
                let best = match func {
                    AggFunc::Min => Some(false),
                    AggFunc::Max => Some(true),
                    _ => None,
                };
                if self.kind(arg) == Some(Kind::Float) {
                    let reg = self.float(arg)?;
                    best.map_or(Feed::SumF(reg), |greatest| Feed::BestF(greatest, reg))
                } else {
                    let i = self.column(arg)?;
                    of = self.table.cols[i].def.ty.clone();
                    // A sum of dates is nothing, and a sum of integers
                    // made here by arithmetic could overflow where the
                    // executor's would.
                    if !matches!((&of, best), (Type::Int, _) | (Type::Timestamp | Type::Date, Some(_))) {
                        return None;
                    }
                    let slot = self.whole(i)?;
                    best.map_or(Feed::SumI(slot), |greatest| Feed::BestI(greatest, slot))
                }
            }
            _ => return None,
        };
        let fed = (feed, filter);
        let at = self.plan.fed.iter().position(|known| *known == fed).unwrap_or_else(|| {
            self.plan.fed.push(fed);
            self.plan.fed.len() - 1
        });
        Some(match func {
            AggFunc::Count => Out::Count(at),
            AggFunc::Sum => Out::Sum(at),
            AggFunc::Avg => Out::Avg(at),
            _ => Out::Best(at, of),
        })
    }
}

/// The query as this scan reads it, or `None` if it is the executor's.
fn plan_of(table: &Table, alias: &str, params: &[Value], q: &Query, plain: &[&Expr], agg_nodes: &[&Expr]) -> Option<Plan> {
    let mut maker = Maker { table, alias, params, plan: Plan { codes: vec![0; table.cols.len()], nulls: 1, ..Plan::default() } };
    let mut keys = Vec::new();
    for e in &q.group_by {
        let i = maker.column(e)?;
        maker.need(i, false, true)?;
        keys.push(i);
    }
    // A key is its columns' bytes in the order the row has them.
    keys.sort_unstable();
    keys.dedup();
    maker.plan.keys = keys.len();
    for e in plain {
        let part = match maker.column(e) {
            Some(i) => Plain::Key(keys.binary_search(&i).ok()?),
            None => {
                maker.value(e)?;
                Plain::Given
            }
        };
        maker.plan.plain.push(part);
    }
    if let Some(filter) = &q.filter {
        maker.plan.filter = Some(maker.test(filter)?);
    }
    for node in agg_nodes {
        let out = maker.aggregate(node)?;
        maker.plan.outs.push(out);
    }
    let mut plan = maker.plan;
    let Some(last) = plan.codes.iter().rposition(|code| *code != 0) else { return Some(plan) };
    let (mut ops, mut marked, mut runs) = (Vec::new(), false, 0);
    let mut floats = Vec::new();
    for i in 0..=last {
        let read = plan.codes[i].checked_sub(1).map(|at| &plan.columns[usize::from(at)]);
        // The bytes of group columns that lie side by side are taken
        // as one run.
        let key = read.is_some_and(|column| column.key);
        if marked && !key {
            ops.push(Op::Key(runs));
            runs += 1;
        } else if key && !marked {
            ops.push(Op::Mark(runs));
        }
        marked = key;
        let op = match read {
            // A column that was dropped is in the rows that had it, and
            // holds whatever it held.
            None if table.cols[i].dropped => Op::Skip(1),
            None => match table.cols[i].def.ty {
                Type::Int => Op::Past(codec::TAG_INT, 1),
                Type::Timestamp => Op::Past(codec::TAG_TIMESTAMP, 1),
                Type::Date => Op::Past(codec::TAG_DATE, 1),
                Type::Float => Op::Past(codec::TAG_FLOAT, 1),
                Type::Uuid => Op::Past(codec::TAG_UUID, 1),
                Type::Text => Op::Past(codec::TAG_TEXT, 1),
                _ => Op::Skip(1),
            },
            Some(column) => match (column.tag, column.keep) {
                (None, _) => Op::Flag(column.null),
                (Some(_), Keep::Float(reg)) => {
                    floats.push((reg * BATCH, column.null));
                    Op::Floats(floats.len() - 1, floats.len())
                }
                (Some(codec::TAG_TRUE), Keep::Int(slot)) => Op::Bool(slot * BATCH, column.null),
                (Some(tag), Keep::Int(slot)) => Op::Number(tag, slot * BATCH, column.null),
                // A group column nothing reads as a number.
                (Some(tag), Keep::Flag) => Op::Bytes(tag, column.null),
            },
        };
        match (ops.last_mut(), op) {
            (Some(Op::Skip(n)), Op::Skip(more)) => *n += more,
            (Some(Op::Past(tag, n)), Op::Past(same, more)) if *tag == same => *n += more,
            (Some(Op::Floats(first, to)), Op::Floats(_, more)) if more - *first <= FLOATS => *to = more,
            (_, op) => ops.push(op),
        }
    }
    if marked {
        ops.push(Op::Key(runs));
        runs += 1;
    }
    plan.reads = (0..=last).filter(|i| plan.codes[*i] != 0).collect();
    plan.ops = ops;
    plan.runs = runs;
    plan.floats = floats;
    Some(plan)
}

/// The rows read and not yet worked out. Each list is so many runs of
/// `BATCH` places, a run for each thing kept.
struct Batch {
    n: usize,
    ints: Vec<i64>,
    regs: Vec<f64>,
    /// Which rows have nothing where a run's column or expression is.
    /// A run is written only where that is so, and is all false again
    /// before the next batch: nearly every run always is.
    nulls: Vec<bool>,
    /// For each run of nulls, whether it has one for a row of this
    /// batch.
    any: Vec<bool>,
    /// Each row's key: the bytes of its group columns as one number,
    /// and how many they are, where they are sixteen or fewer, as
    /// nearly every key is. A key of more is `LONG`, and its number
    /// says where its bytes lie in `long`: from its low half to its
    /// high.
    words: Vec<u128>,
    lens: Vec<u32>,
    long: Vec<u8>,
    /// For each row of the leaf being read: where the walk along it
    /// has come to in the leaf's page; and for each run of its key,
    /// where that begins and ends.
    at: Vec<u32>,
    from: Vec<u32>,
    to: Vec<u32>,
    tests: Vec<u8>,
    /// Each row's group, counted from one: none for a row the query's
    /// filter does not keep.
    gid: Vec<u32>,
}

/// As many floats side by side are read in one step.
const FLOATS: usize = 4;

/// A key of this many bytes or fewer is kept as a number, and compared
/// as one, not byte by byte.
const WORD: usize = 16;

/// In place of the length of a key of more.
const LONG: u32 = u32::MAX;

/// What keeps the first so many bytes of sixteen.
const MASKS: [u128; WORD + 1] = {
    let mut masks = [u128::MAX; WORD + 1];
    let mut len = 0;
    while len < WORD {
        masks[len] = (1 << (len * 8)) - 1;
        len += 1;
    }
    masks
};

/// The bytes that end a number in each of eight: those without their
/// high bit (`codec.rs`, "varint").
#[inline(always)]
fn stops(raw: &[u8], at: usize) -> Option<(u64, u64)> {
    let word = u64::from_le_bytes(raw.get(at..at + 8)?.try_into().expect("eight bytes"));
    let stops = !word & 0x8080_8080_8080_8080;
    (stops != 0).then_some((word, stops))
}

/// Where the number that starts at `at` ends.
#[inline(always)]
fn past_number(raw: &[u8], at: usize) -> Option<usize> {
    if let Some((_, stops)) = stops(raw, at) {
        return Some(at + (stops.trailing_zeros() as usize >> 3) + 1);
    }
    let mut end = at;
    crate::page::get_varint(raw, &mut end)?;
    Some(end)
}

/// The number that starts at `at`, and where it ends: `get_varint`,
/// without a call or a loop for one that lies in eight bytes the row
/// has.
#[inline(always)]
fn number(raw: &[u8], at: usize) -> Option<(u64, usize)> {
    match raw.get(at) {
        Some(one) if *one < 0x80 => return Some((u64::from(*one), at + 1)),
        _ => {}
    }
    if let Some((word, stops)) = stops(raw, at) {
        let last = stops.trailing_zeros();
        let w = word & (u64::MAX >> (63 - last));
        // Seven bits of each byte, moved down beside each other: of
        // the first four bytes, which hold nearly every number, and of
        // the rest only where there is more.
        let mut v = (w & 0x7f) | (w & 0x7f00) >> 1 | (w & 0x7f_0000) >> 2 | (w & 0x7f00_0000) >> 3;
        if last > 32 {
            v |= (w & 0x7f_0000_0000) >> 4 | (w & 0x7f00_0000_0000) >> 5 | (w & 0x7f_0000_0000_0000) >> 6 | (w & 0x7f00_0000_0000_0000) >> 7;
        }
        return Some((v, at + (last as usize >> 3) + 1));
    }
    let mut end = at;
    let v = crate::page::get_varint(raw, &mut end)?;
    Some((v, end))
}

/// Where `n` columns, each `tag` and a whole number, that begin at `at`
/// end: found from 32 bytes at once. `None` where they do not lie in
/// those bytes, or one holds something else: then column by column.
#[inline(always)]
fn past_numbers(raw: &[u8], at: usize, tag: u8, n: usize) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let bytes = raw.get(at..at + 32)?;
        // SAFETY: the 32 bytes are there, read unaligned; SSE2 is in
        // every x86-64 processor.
        let (stops, tags) = unsafe {
            let lo = _mm_loadu_si128(bytes.as_ptr().cast());
            let hi = _mm_loadu_si128(bytes.as_ptr().add(16).cast());
            let high = (_mm_movemask_epi8(lo) as u32 & 0xffff) | (_mm_movemask_epi8(hi) as u32) << 16;
            let want = _mm_set1_epi8(tag as i8);
            let same = (_mm_movemask_epi8(_mm_cmpeq_epi8(lo, want)) as u32 & 0xffff) | (_mm_movemask_epi8(_mm_cmpeq_epi8(hi, want)) as u32) << 16;
            (!high, same)
        };
        // A tag is a byte without its high bit, and so is a number's
        // last: the first, third, fifth of those are the tags.
        let mut odd = stops;
        odd ^= odd << 1;
        odd ^= odd << 2;
        odd ^= odd << 4;
        odd ^= odd << 8;
        odd ^= odd << 16;
        let mut last = stops;
        for _ in 1..2 * n {
            last &= last.wrapping_sub(1);
        }
        if last == 0 {
            return None;
        }
        let end = last.trailing_zeros();
        let before = (1u32 << end) - 1;
        if stops & odd & before & !tags != 0 {
            return None;
        }
        Some(at + end as usize + 1)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (raw, at, tag, n);
        None
    }
}

/// Where the column of a stored row that starts at `at` ends, as
/// `row::skip` finds it: here for the columns nearly every row is made
/// of, without a call.
#[inline(always)]
fn step_over(raw: &[u8], at: usize) -> Option<usize> {
    use codec::*;
    let after = at + 1;
    let end = match *raw.get(at)? {
        TAG_NULL | TAG_FALSE | TAG_TRUE => after,
        TAG_INT | TAG_TIMESTAMP | TAG_DATE => return past_number(raw, after),
        TAG_FLOAT => after + 8,
        TAG_DECIMAL => after + 17,
        TAG_UUID => after + 16,
        TAG_TEXT | TAG_BYTES | TAG_JSON if *raw.get(after)? < 0x80 => after + 1 + usize::from(raw[after]),
        _ => return crate::row::skip(raw, at),
    };
    (end <= raw.len()).then_some(end)
}

impl Batch {
    fn new(plan: &Plan) -> Batch {
        let mut regs = vec![0.0; plan.regs.len() * BATCH];
        for (reg, (_, lit)) in plan.regs.iter().enumerate() {
            regs[reg * BATCH..][..BATCH].fill(lit.unwrap_or(0.0));
        }
        Batch {
            n: 0,
            ints: vec![0; plan.ints.len() * BATCH],
            regs,
            nulls: vec![false; plan.nulls * BATCH],
            any: vec![false; plan.nulls],
            words: vec![0; BATCH],
            lens: vec![0; BATCH],
            long: Vec::new(),
            at: vec![0; BATCH],
            from: vec![0; plan.runs * BATCH],
            to: vec![0; plan.runs * BATCH],
            tests: vec![FALSE; plan.tests.len() * BATCH],
            gid: vec![0; BATCH],
        }
    }

    /// Takes from stored rows what the query reads of them: the rows
    /// lie in `page`, each from its `rows` to where that ends, and
    /// there is room for them. False if one holds, at or before a
    /// column the query reads, something this scan does not read: a
    /// value kept outside its row, a column the row was written before,
    /// a tag its column's type does not write.
    fn read(&mut self, page: &[u8], rows: &[(u32, u32)], plan: &Plan, ahead: Option<&[u8]>) -> bool {
        // The next leaf's memory is asked for a part before each step,
        // and not all at once: a processor follows only so many such
        // asks at a time, and stops at the next until one is done.
        let per_step = ahead.map_or(0, |ahead| ahead.len().div_ceil(64).div_ceil(plan.ops.len() + 1));
        let mut asked = 0;
        let mut ask = |lines: usize| {
            #[cfg(target_arch = "x86_64")]
            if let Some(ahead) = ahead {
                for line in ahead.chunks(64).skip(asked).take(lines) {
                    // SAFETY: a prefetch reads and writes nothing the
                    // program can see, whatever address it is given, and
                    // every x86-64 processor has the instruction. Into
                    // the second level: the first is the batch's.
                    unsafe { std::arch::x86_64::_mm_prefetch(line.as_ptr().cast(), std::arch::x86_64::_MM_HINT_T1) };
                }
            }
            asked += lines;
        };
        use codec::*;
        let Batch { n, ints, regs, nulls, any, words, lens, long, at, from, to, .. } = self;
        let (base, m) = (*n, rows.len());
        let at = &mut at[..m];
        // Each step is taken for every row, then the next step: `$at`
        // is where the walk along the row has come to in the page, and
        // what the step gives is where it goes on from, or nothing for
        // a row this scan does not read. No step asks where its row
        // ends: that is asked once, below.
        macro_rules! each {
            (|$at:ident| $next:expr) => {
                for place in at.iter_mut() {
                    let $at = *place as usize;
                    let next: Option<usize> = $next;
                    let Some(next) = next else { return false };
                    *place = next as u32;
                }
            };
            (|$at:ident, $i:ident| $next:expr) => {
                for ($i, place) in at.iter_mut().enumerate() {
                    let $at = *place as usize;
                    let next: Option<usize> = $next;
                    let Some(next) = next else { return false };
                    *place = next as u32;
                }
            };
        }
        let mut missing = |null: usize, i: usize| {
            nulls[null * BATCH + base + i] = true;
            any[null] = true;
        };
        // First the count of the row's columns: `row.rs`.
        for ((start, _), place) in rows.iter().zip(at.iter_mut()) {
            let Some((_, next)) = number(page, *start as usize) else { return false };
            *place = next as u32;
        }
        ask(per_step);
        for op in &plan.ops {
            ask(per_step);
            match *op {
                Op::Skip(columns) => each!(|at| (0..columns).try_fold(at, |at, _| step_over(page, at))),
                Op::Past(tag @ (TAG_INT | TAG_TIMESTAMP | TAG_DATE), columns) if columns > 1 => each!(|at| (|| {
                    let mut at = at;
                    let mut left = columns;
                    while left > 0 {
                        let k = left.min(4);
                        at = match past_numbers(page, at, tag, k) {
                            Some(end) => end,
                            None => (0..k).try_fold(at, |at, _| match page.get(at) {
                                Some(holds) if *holds == tag => past_number(page, at + 1),
                                _ => step_over(page, at),
                            })?,
                        };
                        left -= k;
                    }
                    Some(at)
                })()),
                Op::Past(tag @ (TAG_INT | TAG_TIMESTAMP | TAG_DATE), columns) => each!(|at| (0..columns).try_fold(at, |at, _| match page.get(at) {
                    Some(holds) if *holds == tag => past_number(page, at + 1),
                    _ => step_over(page, at),
                })),
                Op::Past(TAG_TEXT, columns) => each!(|at| (0..columns).try_fold(at, |at, _| match (page.get(at), page.get(at + 1)) {
                    (Some(&TAG_TEXT), Some(len)) if *len < 0x80 => Some(at + 2 + usize::from(*len)),
                    _ => step_over(page, at),
                })),
                Op::Past(tag, columns) => {
                    let width = if tag == TAG_FLOAT { 9 } else { 17 };
                    each!(|at| (0..columns).try_fold(at, |at, _| match page.get(at) {
                        Some(holds) if *holds == tag => Some(at + width),
                        _ => step_over(page, at),
                    }))
                }
                Op::Floats(first, last) => {
                    let spots = &plan.floats[first..last.min(first + FLOATS)];
                    each!(|at, i| match page.get(at..at + FLOATS * 9).map(<[u8; FLOATS * 9]>::try_from) {
                        // As the floats lie if every one of them is
                        // there: nine bytes each. As many bytes as the
                        // most there can be are looked at, whatever
                        // follows the last.
                        Some(Ok(run)) if (0..spots.len()).all(|k| run[k * 9] == TAG_FLOAT) => {
                            for (k, (place, _)) in spots.iter().enumerate() {
                                let float = [run[k * 9 + 1], run[k * 9 + 2], run[k * 9 + 3], run[k * 9 + 4], run[k * 9 + 5], run[k * 9 + 6], run[k * 9 + 7], run[k * 9 + 8]];
                                regs[place + base + i] = f64::from_le_bytes(float);
                            }
                            Some(at + spots.len() * 9)
                        }
                        _ => spots.iter().try_fold(at, |at, (place, null)| match page.get(at..at + 9) {
                            Some(float) if float[0] == TAG_FLOAT => {
                                regs[place + base + i] = f64::from_le_bytes(float[1..].try_into().expect("eight bytes"));
                                Some(at + 9)
                            }
                            _ if page.get(at) == Some(&TAG_NULL) => {
                                missing(*null, i);
                                Some(at + 1)
                            }
                            _ => None,
                        }),
                    })
                }
                Op::Number(tag, place, null) => {
                    let out = &mut ints[place + base..][..m];
                    each!(|at, i| match page.get(at) {
                        Some(holds) if *holds == tag => number(page, at + 1).map(|(v, next)| {
                            out[i] = ((v >> 1) as i64) ^ -((v & 1) as i64);
                            next
                        }),
                        Some(&TAG_NULL) => {
                            missing(null, i);
                            Some(at + 1)
                        }
                        _ => None,
                    })
                }
                Op::Bool(place, null) => {
                    let out = &mut ints[place + base..][..m];
                    each!(|at, i| match page.get(at) {
                        Some(&tag @ (TAG_TRUE | TAG_FALSE)) => {
                            out[i] = i64::from(tag == TAG_TRUE);
                            Some(at + 1)
                        }
                        Some(&TAG_NULL) => {
                            missing(null, i);
                            Some(at + 1)
                        }
                        _ => None,
                    })
                }
                Op::Bytes(tag, null) => each!(|at, i| match (page.get(at), page.get(at + 1)) {
                    // A text of fewer than 128 bytes: its length is the
                    // byte after its tag.
                    (Some(&TAG_TEXT), Some(len)) if tag == TAG_TEXT && *len < 0x80 => Some(at + 2 + usize::from(*len)),
                    (Some(holds), _) if *holds == tag => step_over(page, at),
                    (Some(&TAG_NULL), _) => {
                        missing(null, i);
                        Some(at + 1)
                    }
                    _ => None,
                }),
                Op::Flag(null) => each!(|at, i| {
                    if page.get(at) == Some(&TAG_NULL) {
                        missing(null, i);
                    }
                    step_over(page, at)
                }),
                Op::Mark(run) => from[run * BATCH..][..m].copy_from_slice(at),
                Op::Key(run) => to[run * BATCH..][..m].copy_from_slice(at),
            }
        }
        // A row that the walk has gone past the end of does not have
        // the columns walked: it was written before one of them was
        // added, or is not a row. Every column takes a byte at least,
        // so a walk along more columns than a row has ends past it.
        if rows.iter().zip(at.iter()).any(|((_, end), at)| at > end) {
            return false;
        }
        // Each row's key: the runs of its bytes, end to end.
        if plan.runs > 0 {
            for (i, (word, len)) in words[base..][..m].iter_mut().zip(&mut lens[base..][..m]).enumerate() {
                let run = |run: usize| (from[run * BATCH + i] as usize, to[run * BATCH + i] as usize);
                // One run of sixteen bytes or fewer, with sixteen to
                // read where it lies: nearly every key.
                let (start, end) = run(0);
                if let (1, true, Some(bytes)) = (plan.runs, end - start <= WORD, page.get(start..start + WORD)) {
                    *word = u128::from_le_bytes(bytes.try_into().expect("sixteen bytes")) & MASKS[end - start];
                    *len = (end - start) as u32;
                    continue;
                }
                let of: usize = (0..plan.runs).map(|r| run(r).1 - run(r).0).sum();
                let mut bytes = [0u8; WORD];
                let all = if of <= WORD {
                    &mut bytes[..of]
                } else {
                    let start = long.len();
                    long.resize(start + of, 0);
                    *word = start as u128 | ((start + of) as u128) << 64;
                    &mut long[start..]
                };
                let mut filled = 0;
                for (start, end) in (0..plan.runs).map(run) {
                    all[filled..filled + end - start].copy_from_slice(&page[start..end]);
                    filled += end - start;
                }
                if of <= WORD {
                    *word = u128::from_le_bytes(bytes);
                }
                *len = if of <= WORD { of as u32 } else { LONG };
            }
        }
        *n += m;
        true
    }
}

/// A segment a run of rows is being read from: the columns the query
/// reads of it, each with the block read last.
struct Apart<'s> {
    segment: &'s Segment,
    columns: &'s [Arc<Here>],
    held: &'s mut [Option<(usize, Page)>],
}

/// The part of a group's key that one column gives, for the rows being
/// read.
enum Part<'s> {
    /// Which of these it is, as rows store them.
    Of(Vec<u8>, &'s [Box<[u8]>]),
    /// A whole number under this tag, or none where it is missing.
    Number(u8, Vec<i64>, Vec<bool>),
}

impl Apart<'_> {
    /// Shows `take` the bytes of the values of `m` rows from the
    /// `from`th on, of the query's `n`th column: a block's at a time,
    /// each with how many rows came before.
    fn values(&mut self, n: usize, width: usize, first: usize, (from, m): (usize, usize), take: &mut dyn FnMut(usize, &[u8])) -> Result<()> {
        let (per, mut done) = (ROOM / width, 0);
        while done < m {
            let (block, within) = (first + (from + done) / per, (from + done) % per);
            let some = (per - within).min(m - done);
            if self.held[n].as_ref().is_none_or(|(have, _)| *have != block) {
                self.held[n] = Some((block, self.columns[n].block(block)?));
            }
            let page = &self.held[n].as_ref().expect("just read").1;
            take(done, &page[HEADER + within * width..][..some * width]);
            done += some;
        }
        Ok(())
    }
}

impl Batch {
    /// Takes from a segment's columns what `read` takes from rows: of
    /// `m` rows from its `from`th on, for which there is room. An error,
    /// with nothing taken that counts, where a column cannot be read.
    fn read_apart(&mut self, apart: &mut Apart, from: usize, m: usize, plan: &Plan) -> Result<()> {
        let base = self.n;
        let rows = apart.segment.starts.last().copied().unwrap_or(0) as usize;
        let segment = apart.segment;
        let mut parts: Vec<Part> = Vec::new();
        for (n, i) in plan.reads.iter().enumerate() {
            let column = &plan.columns[usize::from(plan.codes[*i]) - 1];
            let kept = segment.cols[*i].as_ref().expect("a column it serves");
            let width = kept.form.width();
            // Which are missing: a bit for each row, eight to a byte.
            let mut missing = [false; BATCH];
            let mut any = false;
            if kept.nulls {
                let first = kept.blocks(rows);
                let mut at = 0;
                let (byte, skip) = (from / 8, from % 8);
                apart.values(n, 1, first, (byte, (skip + m).div_ceil(8)), &mut |_, bits| {
                    for byte in bits {
                        for bit in if at == 0 { skip } else { 0 }..8 {
                            if at < m {
                                missing[at] = byte & (1 << bit) != 0;
                                any |= missing[at];
                                at += 1;
                            }
                        }
                    }
                })?;
            }
            if any {
                self.nulls[column.null * BATCH + base..][..m].copy_from_slice(&missing[..m]);
                self.any[column.null] = true;
            }
            match column.keep {
                Keep::Float(reg) => {
                    let out = &mut self.regs[reg * BATCH + base..][..m];
                    apart.values(n, width, 0, (from, m), &mut |done, raw| {
                        let out = out[done..].iter_mut();
                        match &kept.form {
                            Form::F64 => out.zip(raw.chunks_exact(8)).for_each(|(out, x)| *out = f64::from_le_bytes(x.try_into().expect("eight bytes"))),
                            Form::Cents => out.zip(raw.chunks_exact(4)).for_each(|(out, x)| *out = f64::from(i32::from_le_bytes(x.try_into().expect("four bytes"))) / 100.0),
                            Form::DictF(distinct) => {
                                // Every number a byte can be has a place.
                                let mut of = [0.0; 256];
                                of[..distinct.len()].copy_from_slice(distinct);
                                out.zip(raw).for_each(|(out, code)| *out = of[usize::from(*code)]);
                            }
                            _ => unreachable!("floats it serves"),
                        }
                    })?;
                }
                Keep::Int(slot) => {
                    let out = &mut self.ints[slot * BATCH + base..][..m];
                    apart.values(n, width, 0, (from, m), &mut |done, raw| numbers(&kept.form, raw, &mut out[done..]))?;
                }
                Keep::Flag => {}
            }
            if column.key {
                parts.push(match &kept.form {
                    Form::Dict(distinct) => {
                        let mut codes = vec![0u8; m];
                        apart.values(n, width, 0, (from, m), &mut |done, raw| codes[done..done + raw.len()].copy_from_slice(raw))?;
                        // One that lies in no segment made: the bytes
                        // are not what was written.
                        if codes.iter().any(|code| usize::from(*code) >= distinct.len()) {
                            return Err(Error::corrupt("a column names a value it does not have"));
                        }
                        Part::Of(codes, distinct)
                    }
                    form => {
                        let mut values = vec![0i64; m];
                        apart.values(n, width, 0, (from, m), &mut |done, raw| numbers(form, raw, &mut values[done..]))?;
                        Part::Number(kept.tag, values, missing[..m].to_vec())
                    }
                });
            }
        }
        self.keys(&parts, base, m);
        self.n += m;
        columns::ROWS.fetch_add(m as u64, Relaxed);
        Ok(())
    }

    /// Each row's key, of its parts: the bytes `read` finds in the row.
    fn keys(&mut self, parts: &[Part], base: usize, m: usize) {
        if parts.is_empty() {
            return;
        }
        let longest = |part: &Part| match part {
            Part::Of(_, distinct) => distinct.iter().map(|text| text.len()).max().unwrap_or(0),
            Part::Number(..) => WORD + 1,
        };
        let (words, lens) = (&mut self.words[base..][..m], &mut self.lens[base..][..m]);
        // Texts of a few bytes: each is a number, and the key is those
        // one after another, as nearly every key is.
        if parts.iter().map(longest).sum::<usize>() <= WORD {
            for (n, part) in parts.iter().enumerate() {
                let Part::Of(codes, distinct) = part else { unreachable!("a number is longer than that") };
                let mut of = [(0u128, 0u32); 256];
                for (of, text) in of.iter_mut().zip(*distinct) {
                    let mut word = [0u8; WORD];
                    word[..text.len()].copy_from_slice(text);
                    *of = (u128::from_le_bytes(word), text.len() as u32);
                }
                let rows = words.iter_mut().zip(lens.iter_mut()).zip(codes);
                if n == 0 {
                    rows.for_each(|((word, len), code)| (*word, *len) = of[usize::from(*code)]);
                } else {
                    rows.for_each(|((word, len), code)| {
                        let (text, more) = of[usize::from(*code)];
                        // One of no bytes, after sixteen, moves nothing.
                        *word |= text.checked_shl(*len * 8).unwrap_or(0);
                        *len += more;
                    });
                }
            }
            return;
        }
        let mut key = Vec::new();
        for (i, (word, len)) in words.iter_mut().zip(lens).enumerate() {
            key.clear();
            for part in parts {
                match part {
                    Part::Of(codes, distinct) => key.extend_from_slice(&distinct[usize::from(codes[i])]),
                    Part::Number(_, _, missing) if missing[i] => key.push(codec::TAG_NULL),
                    Part::Number(codec::TAG_TRUE, values, _) => key.push(if values[i] != 0 { codec::TAG_TRUE } else { codec::TAG_FALSE }),
                    Part::Number(tag, values, _) => {
                        key.push(*tag);
                        put_varint(&mut key, ((values[i] << 1) ^ (values[i] >> 63)) as u64);
                    }
                }
            }
            if key.len() <= WORD {
                let mut bytes = [0u8; WORD];
                bytes[..key.len()].copy_from_slice(&key);
                (*word, *len) = (u128::from_le_bytes(bytes), key.len() as u32);
            } else {
                let start = self.long.len();
                self.long.extend_from_slice(&key);
                (*word, *len) = (start as u128 | (self.long.len() as u128) << 64, LONG);
            }
        }
    }
}

/// Whole numbers of a form, as they lie in a block, made what they are.
fn numbers(form: &Form, raw: &[u8], out: &mut [i64]) {
    let out = out.iter_mut();
    match form {
        Form::Int(1, least) => out.zip(raw).for_each(|(out, x)| *out = least + i64::from(*x)),
        Form::Int(2, least) => out.zip(raw.chunks_exact(2)).for_each(|(out, x)| *out = least + i64::from(u16::from_le_bytes([x[0], x[1]]))),
        Form::Int(_, least) => out.zip(raw.chunks_exact(4)).for_each(|(out, x)| *out = least + i64::from(u32::from_le_bytes([x[0], x[1], x[2], x[3]]))),
        Form::I64 => out.zip(raw.chunks_exact(8)).for_each(|(out, x)| *out = i64::from_le_bytes(x.try_into().expect("eight bytes"))),
        _ => unreachable!("numbers it serves"),
    }
}

/// How a segment serves a query.
fn serves(segment: &Segment, plan: &Plan) -> Serves {
    let mut serves = Serves::Yes;
    for i in &plan.reads {
        let column = &plan.columns[usize::from(plan.codes[*i]) - 1];
        let Some(Some(kept)) = segment.cols.get(*i) else {
            // Another column may be one it will never serve.
            serves = Serves::Lacks;
            continue;
        };
        let read = match (column.tag, &kept.form) {
            (_, Form::Absent) => false,
            // Whether it is there is all the query asks.
            (None, _) => true,
            (Some(tag), form) => {
                tag == kept.tag
                    && match form {
                        Form::F64 | Form::Cents | Form::DictF(_) => matches!(column.keep, Keep::Float(_)),
                        Form::Int(..) | Form::I64 => !matches!(column.keep, Keep::Float(_)),
                        Form::Dict(_) => column.keep == Keep::Flag,
                        Form::Flags | Form::Absent => false,
                    }
            }
        };
        if !read {
            return Serves::No;
        }
    }
    serves
}

/// What a comparison comes to for each way two values can lie.
fn yes(op: CmpOp) -> [u8; 3] {
    let holds = |o| match op {
        CmpOp::Eq => o == Ordering::Equal,
        CmpOp::Ne => o != Ordering::Equal,
        CmpOp::Lt => o == Ordering::Less,
        CmpOp::Le => o != Ordering::Greater,
        CmpOp::Gt => o == Ordering::Greater,
        _ => o != Ordering::Less,
    };
    [Ordering::Less, Ordering::Equal, Ordering::Greater].map(|o| if holds(o) { TRUE } else { FALSE })
}

/// Floats as they compare everywhere: zero and minus zero equal, and
/// what is no number after every number.
#[inline]
fn floats(x: f64, y: f64) -> Ordering {
    x.partial_cmp(&y).unwrap_or_else(|| x.is_nan().cmp(&y.is_nan()))
}

/// For each of `n` rows: `take`, if the aggregate's own filter holds
/// for it (`held`, if it has one) and its value is there (`missing`,
/// if any row's is not), and else `leave`. The rows the query's filter
/// does not keep are among them, and are of the group that is none.
#[inline(always)]
fn feed(n: usize, held: Option<&[u8]>, missing: Option<&[bool]>, mut take: impl FnMut(usize), mut leave: impl FnMut(usize)) {
    if held.is_none() && missing.is_none() {
        return (0..n).for_each(take);
    }
    for i in 0..n {
        if held.is_none_or(|held| held[i] == TRUE) && !missing.is_some_and(|missing| missing[i]) {
            take(i);
        } else {
            leave(i);
        }
    }
}

/// Adds to each of `F` sums, for each row, the row's value: to the sum
/// of the row's group. One loop for however many sums, so that what it
/// reads and writes is found once.
fn add_up<const F: usize>(gid: &[u32], mut sums: [(&mut [f64], &[f64]); F]) {
    for (_, values) in &sums {
        assert_eq!(values.len(), gid.len());
    }
    for (i, g) in gid.iter().enumerate() {
        for (sums, values) in &mut sums {
            sums[*g as usize] += values[i];
        }
    }
}

/// What is kept for the groups, each a list with a place for every
/// group after one for no group: there goes what is read of the rows
/// the query's filter does not keep, so that no loop asks of each row
/// whether it is kept. How many values a sum is of is not counted: it
/// is the group's rows less those `left` out, which for nearly every
/// group is none.
enum Sofar {
    Count { left: Vec<u64> },
    SumF { sums: Vec<f64>, left: Vec<u64> },
    BestF(Vec<f64>, Vec<bool>),
    /// `far`: how far from nothing the sum could have been on its way
    /// here, the values' sizes added up. See `Groups::add`.
    SumI { sums: Vec<i64>, left: Vec<u64>, far: Vec<u64> },
    BestI(Vec<i64>, Vec<bool>),
}

/// The groups met so far, in the order they were first met.
struct Groups {
    keys: Vec<Box<[u8]>>,
    /// The first few groups' keys as a batch has them: `LONG` for one
    /// too long, which is then found by its bytes.
    few: Vec<(u128, u32)>,
    /// Used once there are more than a `FEW`.
    index: HashMap<Box<[u8]>, u32>,
    rows: Vec<u64>,
    sofar: Vec<Sofar>,
    /// Whether these are the groups of one run of several the table
    /// was cut into, to be added to those of the runs before it.
    part: bool,
}

impl Groups {
    /// No group yet, of a query's rows or of one run of them.
    fn new(plan: &Plan, part: bool) -> Groups {
        let mut groups = Groups {
            keys: Vec::new(),
            few: Vec::new(),
            index: HashMap::new(),
            rows: Vec::new(),
            sofar: plan
                .fed
                .iter()
                .map(|(feed, _)| match feed {
                    Feed::Count(_) => Sofar::Count { left: Vec::new() },
                    Feed::SumF(_) => Sofar::SumF { sums: Vec::new(), left: Vec::new() },
                    Feed::BestF(..) => Sofar::BestF(Vec::new(), Vec::new()),
                    Feed::SumI(_) => Sofar::SumI { sums: Vec::new(), left: Vec::new(), far: Vec::new() },
                    Feed::BestI(..) => Sofar::BestI(Vec::new(), Vec::new()),
                })
                .collect(),
            part,
        };
        groups.room();
        groups
    }

    /// The group of the row with this key, as a batch has it: one met
    /// before, or a new one of no rows yet.
    fn of(&mut self, key: (u128, u32), long: &[u8]) -> usize {
        let word = key.0.to_le_bytes();
        let bytes = if key.1 == LONG { &long[key.0 as u64 as usize..(key.0 >> 64) as usize] } else { &word[..key.1 as usize] };
        let found = if self.keys.len() > FEW {
            self.index.get(bytes).map(|g| *g as usize)
        } else if key.1 == LONG {
            self.keys.iter().position(|known| **known == *bytes)
        } else {
            self.few.iter().position(|known| *known == key)
        };
        match found {
            Some(g) => g,
            None => self.begin(bytes, (key.1 != LONG).then_some(key)),
        }
    }

    /// A new group, of no rows yet: by its key's bytes, and as a batch
    /// has the key if it has it so.
    fn begin(&mut self, bytes: &[u8], key: Option<(u128, u32)>) -> usize {
        self.rows.push(0);
        self.room();
        self.keys.push(bytes.into());
        let g = self.keys.len() - 1;
        if g < FEW {
            self.few.push(key.unwrap_or((0, LONG)));
        } else if g == FEW {
            self.index = self.keys.iter().enumerate().map(|(g, key)| (key.clone(), g as u32)).collect();
        } else {
            self.index.insert(bytes.into(), g as u32);
        }
        g
    }

    /// Adds the groups of the run that follows these: each to the group
    /// of its key, or after them all as a new one, so that the groups
    /// stay in the order their first rows are in. A count is two
    /// counts added, a least or a greatest the better of two, and a sum
    /// two sums added: of floats that is the sum of the runs' sums,
    /// which may differ in its last bits from the rows added one by
    /// one, and is the same however many threads read the runs.
    fn add(&mut self, plan: &Plan, next: Groups) {
        for (theirs, key) in next.keys.iter().enumerate() {
            let found = if self.keys.len() > FEW { self.index.get(&**key).map(|g| *g as usize) } else { self.keys.iter().position(|known| known == key) };
            // No row is looked up among these again: a key is kept by
            // its bytes alone.
            let mine = found.unwrap_or_else(|| self.begin(key, None));
            self.rows[mine] += next.rows[theirs];
            // What is kept for a group is one place on from its own.
            let (to, from) = (mine + 1, theirs + 1);
            for (((feed, _), sofar), more) in plan.fed.iter().zip(&mut self.sofar).zip(&next.sofar) {
                match (feed, sofar, more) {
                    (_, Sofar::Count { left }, Sofar::Count { left: more }) => left[to] += more[from],
                    (_, Sofar::SumF { sums, left }, Sofar::SumF { sums: more, left: more_left }) => {
                        sums[to] += more[from];
                        left[to] += more_left[from];
                    }
                    (_, Sofar::SumI { sums, left, far }, Sofar::SumI { sums: more, left: more_left, far: more_far }) => {
                        sums[to] = sums[to].wrapping_add(more[from]);
                        left[to] += more_left[from];
                        far[to] = far[to].saturating_add(more_far[from]);
                    }
                    (Feed::BestF(greatest, _), Sofar::BestF(best, has), Sofar::BestF(more, more_has)) => {
                        let better = if *greatest { Ordering::Greater } else { Ordering::Less };
                        if more_has[from] && (!has[to] || floats(more[from], best[to]) == better) {
                            (best[to], has[to]) = (more[from], true);
                        }
                    }
                    (Feed::BestI(greatest, _), Sofar::BestI(best, has), Sofar::BestI(more, more_has)) => {
                        let better = if *greatest { Ordering::Greater } else { Ordering::Less };
                        if more_has[from] && (!has[to] || more[from].cmp(&best[to]) == better) {
                            (best[to], has[to]) = (more[from], true);
                        }
                    }
                    _ => unreachable!("the runs of one query keep the same"),
                }
            }
        }
    }

    /// Whether no sum of integers here could have passed the greatest
    /// on its way, in whatever order its values were added: their
    /// sizes add up to no more than it. Adding the rows one by one
    /// says so when a sum passes it, with an error, though what
    /// follows would bring it back; runs added together could pass it
    /// where the rows did not, or not where they did.
    fn within(&self) -> bool {
        self.sofar.iter().all(|sofar| !matches!(sofar, Sofar::SumI { far, .. } if far.iter().skip(1).any(|far| *far > i64::MAX as u64)))
    }

    /// A place more in each list of what is kept.
    fn room(&mut self) {
        for sofar in &mut self.sofar {
            match sofar {
                Sofar::Count { left } => left.push(0),
                // Minus zero, which any float can be added to and come
                // out as it was: the first value of a sum is itself.
                Sofar::SumF { sums, left } => {
                    sums.push(-0.0);
                    left.push(0);
                }
                Sofar::BestF(best, has) => {
                    best.push(0.0);
                    has.push(false);
                }
                Sofar::SumI { sums, left, far } => {
                    sums.push(0);
                    left.push(0);
                    far.push(0);
                }
                Sofar::BestI(best, has) => {
                    best.push(0);
                    has.push(false);
                }
            }
        }
    }
}

/// One run of a batch's list.
#[inline(always)]
fn run<T>(list: &[T], at: usize, n: usize) -> &[T] {
    &list[at * BATCH..][..n]
}

/// Works the rows of a batch out into the groups, and empties it.
fn take(plan: &Plan, batch: &mut Batch, groups: &mut Groups) -> Result<()> {
    let n = std::mem::take(&mut batch.n);
    if n == 0 {
        return Ok(());
    }
    for (dest, step) in &plan.steps {
        let (before, rest) = batch.regs.split_at_mut(*dest * BATCH);
        let out = &mut rest[..n];
        match step {
            Step::Int(slot) => out.iter_mut().zip(run(&batch.ints, *slot, n)).for_each(|(out, v)| *out = *v as f64),
            Step::Neg(a) => out.iter_mut().zip(run(before, *a, n)).for_each(|(out, v)| *out = -*v),
            Step::Bin(op, a, b) => {
                let pairs = out.iter_mut().zip(run(before, *a, n).iter().zip(run(before, *b, n)));
                match op {
                    ArithOp::Add => pairs.for_each(|(out, (x, y))| *out = x + y),
                    ArithOp::Sub => pairs.for_each(|(out, (x, y))| *out = x - y),
                    _ => pairs.for_each(|(out, (x, y))| *out = x * y),
                }
            }
        }
    }
    for (dest, a, b) in &plan.either {
        if batch.any[*a] | batch.any[*b] {
            batch.any[*dest] = true;
            let (before, rest) = batch.nulls.split_at_mut(*dest * BATCH);
            rest[..n].iter_mut().zip(run(before, *a, n).iter().zip(run(before, *b, n))).for_each(|(out, (x, y))| *out = x | y);
        }
    }
    for (t, test) in plan.tests.iter().enumerate() {
        let (before, rest) = batch.tests.split_at_mut(t * BATCH);
        let out = &mut rest[..n];
        // What a comparison comes to where one side is below the other,
        // above it or neither: one loop for the six of them, with
        // nothing in it to choose between.
        let pick = |yes: [u8; 3], below: bool, above: bool| if below { yes[0] } else if above { yes[2] } else { yes[1] };
        // And unknown wherever a side of it is missing.
        let mut missing: [Option<usize>; 2] = [None, None];
        match test {
            Test::Int(op, slot, value) => {
                let yes = yes(*op);
                out.iter_mut().zip(run(&batch.ints, *slot, n)).for_each(|(out, x)| *out = pick(yes, x < value, x > value));
                missing[0] = Some(plan.ints[*slot]);
            }
            Test::Ints(op, a, b) => {
                let yes = yes(*op);
                out.iter_mut().zip(run(&batch.ints, *a, n).iter().zip(run(&batch.ints, *b, n))).for_each(|(out, (x, y))| *out = pick(yes, x < y, x > y));
                missing = [Some(plan.ints[*a]), Some(plan.ints[*b])];
            }
            Test::Floats(op, a, b) => {
                let yes = yes(*op);
                // As floats compare everywhere: zero and minus zero
                // equal, and what is no number after every number.
                out.iter_mut()
                    .zip(run(&batch.regs, *a, n).iter().zip(run(&batch.regs, *b, n)))
                    .for_each(|(out, (x, y))| *out = pick(yes, (x < y) | (y.is_nan() & !x.is_nan()), (x > y) | (x.is_nan() & !y.is_nan())));
                missing = [Some(plan.regs[*a].0), Some(plan.regs[*b].0)];
            }
            Test::Null(null, negated) => out.iter_mut().zip(run(&batch.nulls, *null, n)).for_each(|(out, missing)| *out = if missing != negated { TRUE } else { FALSE }),
            Test::Bool(slot) => {
                out.iter_mut().zip(run(&batch.ints, *slot, n)).for_each(|(out, x)| *out = if *x != 0 { TRUE } else { FALSE });
                missing[0] = Some(plan.ints[*slot]);
            }
            Test::Lit(held) => out.fill(*held),
            Test::Not(inner) => out.iter_mut().zip(run(before, *inner, n)).for_each(|(out, held)| *out = TRUE - held),
            Test::And(parts) => {
                out.fill(TRUE);
                for part in parts {
                    out.iter_mut().zip(run(before, *part, n)).for_each(|(out, held)| *out = (*out).min(*held));
                }
            }
            Test::Or(parts) => {
                out.fill(FALSE);
                for part in parts {
                    out.iter_mut().zip(run(before, *part, n)).for_each(|(out, held)| *out = (*out).max(*held));
                }
            }
        }
        for null in missing.into_iter().flatten().filter(|null| batch.any[*null]) {
            out.iter_mut().zip(run(&batch.nulls, null, n)).filter(|(_, missing)| **missing).for_each(|(out, _)| *out = UNKNOWN);
        }
    }

    // Each row the filter keeps is its group's: the last such row's, if
    // the group columns hold the same bytes, else looked for by them.
    // A group is counted its rows when the next begins.
    let filter = plan.filter.map(|t| run(&batch.tests, t, n));
    let (mut last, mut last_key, mut rows) = (usize::MAX, (0, 0), 0);
    for (i, ((word, len), gid)) in batch.words[..n].iter().zip(&batch.lens[..n]).zip(&mut batch.gid[..n]).enumerate() {
        *gid = 0;
        if filter.is_none_or(|held| held[i] == TRUE) {
            let key = (*word, *len);
            // What a long key has for a number says where its bytes
            // are, not what they are: it is looked for each time.
            if last == usize::MAX || key != last_key || *len == LONG {
                if last != usize::MAX {
                    groups.rows[last] += std::mem::take(&mut rows);
                }
                last = groups.of(key, &batch.long);
                last_key = key;
            }
            rows += 1;
            *gid = last as u32 + 1;
        }
    }
    if last != usize::MAX {
        groups.rows[last] += rows;
    }
    batch.long.clear();

    // Each list of what is kept is taken as the places it is, once: a
    // loop that asked the list where they are would ask for each row.
    let mut overflowed = false;
    let gid = &batch.gid[..n];
    let mut together = Vec::new();
    for ((fed, filter), sofar) in plan.fed.iter().zip(&mut groups.sofar) {
        let held = filter.map(|t| run(&batch.tests, t, n));
        let missing = |null: usize| batch.any[null].then(|| run(&batch.nulls, null, n));
        // Sums of floats that take every row are added up together,
        // below.
        if matches!(fed, Feed::SumF(reg) if held.is_none() && !batch.any[plan.regs[*reg].0]) {
            let (Feed::SumF(reg), Sofar::SumF { sums, .. }) = (fed, sofar) else { unreachable!() };
            together.push((&mut sums[..], run(&batch.regs, *reg, n)));
            continue;
        }
        match (fed, sofar) {
            (Feed::Count(null), Sofar::Count { left }) => {
                let left = &mut left[..];
                feed(n, held, missing(*null), |_| {}, |i| left[gid[i] as usize] += 1);
            }
            (Feed::SumF(reg), Sofar::SumF { sums, left }) => {
                let (values, sums, left) = (run(&batch.regs, *reg, n), &mut sums[..], &mut left[..]);
                feed(n, held, missing(plan.regs[*reg].0), |i| sums[gid[i] as usize] += values[i], |i| left[gid[i] as usize] += 1);
            }
            (Feed::BestF(greatest, reg), Sofar::BestF(best, has)) => {
                let (best, has) = (&mut best[..], &mut has[..]);
                let (values, better) = (run(&batch.regs, *reg, n), if *greatest { Ordering::Greater } else { Ordering::Less });
                let take = |i: usize| {
                    let g = gid[i] as usize;
                    if !has[g] || floats(values[i], best[g]) == better {
                        best[g] = values[i];
                        has[g] = true;
                    }
                };
                feed(n, held, missing(plan.regs[*reg].0), take, |_| {});
            }
            (Feed::SumI(slot), Sofar::SumI { sums, left, far }) => {
                let (values, sums, left, far) = (run(&batch.ints, *slot, n), &mut sums[..], &mut left[..], &mut far[..]);
                let take = |i: usize| {
                    let g = gid[i] as usize;
                    let (sum, over) = sums[g].overflowing_add(values[i]);
                    sums[g] = sum;
                    far[g] = far[g].saturating_add(values[i].unsigned_abs());
                    // What is read of the rows of no group is not a sum.
                    overflowed |= over & (g != 0);
                };
                feed(n, held, missing(plan.ints[*slot]), take, |i| left[gid[i] as usize] += 1);
            }
            (Feed::BestI(greatest, slot), Sofar::BestI(best, has)) => {
                let (best, has) = (&mut best[..], &mut has[..]);
                let (values, better) = (run(&batch.ints, *slot, n), if *greatest { Ordering::Greater } else { Ordering::Less });
                let take = |i: usize| {
                    let g = gid[i] as usize;
                    if !has[g] || values[i].cmp(&best[g]) == better {
                        best[g] = values[i];
                        has[g] = true;
                    }
                };
                feed(n, held, missing(plan.ints[*slot]), take, |_| {});
            }
            _ => unreachable!("a group keeps what its query is fed"),
        }
    }
    // A sum goes on only when the row before it, of the same group,
    // has been added: so the sums are added row by row, each waiting
    // for its own last row and none for another's, and not sum by sum.
    let mut together = together.into_iter();
    loop {
        macro_rules! so_many {
            ($($many:literal)*) => {
                match together.len() {
                    0 => break,
                    $($many => add_up::<$many>(gid, std::array::from_fn(|_| together.next().expect("counted"))),)*
                    _ => add_up::<8>(gid, std::array::from_fn(|_| together.next().expect("counted"))),
                }
            };
        }
        so_many!(1 2 3 4 5 6 7);
    }
    for (null, any) in batch.any.iter_mut().enumerate() {
        if std::mem::take(any) {
            batch.nulls[null * BATCH..][..n].fill(false);
        }
    }
    // The executor's own error, for a sum of integers past the
    // greatest. Not of one run of several: whether the sum of them all
    // passed it is known when they are put together (`Groups::add`).
    if overflowed && !groups.part {
        eval::arith(ArithOp::Add, &Value::Int(i64::MAX), &Value::Int(1))?;
    }
    Ok(())
}

/// A run of primary keys: the first to read and the first not to, or
/// the table's own ends.
type Run = (Option<Vec<u8>>, Option<Vec<u8>>);

/// How many runs a table is cut into at the most. Not by how many
/// threads there are to read them: what the runs come to together
/// would then be another sum on another machine.
const RUNS: usize = 64;

/// Set by a test, to have a table of a few leaves cut as a large one
/// is.
pub static CUT_SMALL: AtomicBool = AtomicBool::new(false);

/// How many threads read a query's runs: as many as the machine has
/// cores, unless a test or a measurement sets another number here.
pub static THREADS: AtomicUsize = AtomicUsize::new(0);

/// The runs a query reads, each cut at the keys in `cut` that fall
/// inside it.
fn runs_of(spans: Vec<Run>, cut: &[Vec<u8>]) -> Vec<Run> {
    let mut runs = Vec::new();
    for (start, end) in spans {
        let mut from = start;
        for key in cut {
            let after = from.as_ref().is_none_or(|from| key > from);
            let before = end.as_ref().is_none_or(|end| key < end);
            if after && before {
                runs.push((from, Some(key.clone())));
                from = Some(key.clone());
            }
        }
        runs.push((from, end));
    }
    runs
}

/// What a scan reads its rows with, beside its plan.
struct Reading<'r> {
    /// Whether it reads several runs of a table that was cut.
    in_runs: bool,
    plan: &'r Plan,
    deadline: Option<Instant>,
    /// The leaves it has read, and how many of them it found due to be
    /// made columns of.
    leaves: AtomicUsize,
    due: AtomicUsize,
}

/// What one thread has come to of the rows it reads.
struct Sums<'s> {
    batch: &'s mut Batch,
    groups: &'s mut Groups,
    rows: u64,
}

impl Sums<'_> {
    /// Counts rows put into the batch, and works a full one out.
    fn took(&mut self, reading: &Reading, rows: usize) -> Result<()> {
        self.rows += rows as u64;
        if self.batch.n == BATCH {
            take(reading.plan, self.batch, self.groups)?;
            if reading.deadline.is_some_and(|deadline| Instant::now() > deadline) {
                return Err(Error::db(ErrorCode::Timeout, "the statement ran past its deadline"));
            }
        }
        Ok(())
    }

    /// Reads a leaf's rows, as many at a time as there is room for.
    /// `ahead` is the leaf read next: it is asked for as the first rows
    /// of this are read. False for a row this scan does not read.
    fn rows(&mut self, reading: &Reading, page: &[u8], rows: &[(u32, u32)], ahead: Option<&[u8]>) -> Result<bool> {
        let (mut left, mut ahead) = (rows, ahead);
        while !left.is_empty() {
            let (now, later) = left.split_at(left.len().min(BATCH - self.batch.n));
            if !self.batch.read(page, now, reading.plan, ahead.take()) {
                return Ok(false);
            }
            self.took(reading, now.len())?;
            left = later;
        }
        Ok(true)
    }
}

/// Rows of a segment that lie side by side, not read yet.
struct Span {
    segment: Arc<Segment>,
    /// The last of its leaves that is among them.
    leaf: usize,
    serves: bool,
    from: usize,
    to: usize,
}

/// The columns a query reads of the segment read last, and the blocks
/// of them.
#[derive(Default)]
struct Held {
    of: Option<Arc<Segment>>,
    columns: Vec<Arc<Here>>,
    blocks: Vec<Option<(usize, Page)>>,
}

/// Reads the rows of a span from the segment's columns; or, from where
/// one of them cannot be read, as rows of the leaves.
fn read_span<P: Pages + ?Sized>(pages: &P, kept: &Columns, reading: &Reading, span: &mut Span, held: &mut Held, sums: &mut Sums) -> Result<bool> {
    let plan = reading.plan;
    while span.from < span.to {
        let m = (span.to - span.from).min(BATCH - sums.batch.n);
        let read = (|| {
            if !held.of.as_ref().is_some_and(|of| Arc::ptr_eq(of, &span.segment)) {
                *held = Held { of: Some(span.segment.clone()), columns: kept.bring(&span.segment, &plan.reads)?, blocks: vec![None; plan.reads.len()] };
            }
            sums.batch.read_apart(&mut Apart { segment: &span.segment, columns: &held.columns, held: &mut held.blocks }, span.from, m, plan)
        })();
        if let Err(why) = read {
            *held = Held::default();
            kept.failed(&span.segment, &why);
            return read_span_as_rows(pages, reading, span, sums);
        }
        span.from += m;
        sums.took(reading, m)?;
    }
    Ok(true)
}

fn read_span_as_rows<P: Pages + ?Sized>(pages: &P, reading: &Reading, span: &mut Span, sums: &mut Sums) -> Result<bool> {
    let mut rows = Vec::new();
    while span.from < span.to {
        let leaf = span.segment.starts.partition_point(|start| *start as usize <= span.from) - 1;
        let page = pages.page_once(span.segment.leaves[leaf])?;
        btree::entries(&page, None, None, &mut rows)?;
        let read = span.from - span.segment.starts[leaf] as usize;
        if !sums.rows(reading, &page, &rows[read.min(rows.len())..], None)? {
            return Ok(false);
        }
        span.from = span.segment.starts[leaf + 1] as usize;
    }
    Ok(true)
}

/// Reads the rows of one run of the table's keys: of each leaf from the
/// columns kept apart of it, where they are and serve the query, and
/// else as they lie in the leaf. False if it came to a row this scan
/// does not read as the executor would.
fn read_run<P: Pages + ?Sized>(pages: &P, root: PageId, reading: &Reading, run: &Run, sums: &mut Sums) -> Result<bool> {
    let (start, end) = (run.0.as_deref(), run.1.as_deref());
    let btree::Leaves { ids, first } = btree::leaves(pages, root, start, end)?;
    // Of a few leaves, read again and again perhaps by requests that
    // each want a row or two of them, no columns are sought.
    let kept = pages.columns().filter(|kept| (reading.in_runs || ids.len() >= columns::WORTH) && kept.ready());
    let (mut span, mut held): (Option<Span>, Held) = (None, Held::default());
    let mut rows = Vec::new();
    // A leaf had already: the first, and then the one after the leaf
    // being read.
    let mut had = first.map(|page| (0, page));
    let mut due = 0;
    for (n, (id, others)) in ids.iter().enumerate() {
        let mut lacks = false;
        if let Some(kept) = kept.filter(|_| !others) {
            let last = span.as_ref().map(|span| (&span.segment, span.leaf));
            if let Some((segment, leaf)) = kept.find(*id, last) {
                // Where the span before ends, or a span of its own.
                let goes_on = span.as_mut().filter(|span| Arc::ptr_eq(&span.segment, &segment) && span.to == segment.starts[leaf] as usize && span.serves);
                if let Some(span) = goes_on {
                    (span.leaf, span.to) = (leaf, segment.starts[leaf + 1] as usize);
                    continue;
                }
                let serves = match &span {
                    Some(before) if Arc::ptr_eq(&before.segment, &segment) => if before.serves { Serves::Yes } else { Serves::No },
                    _ => serves(&segment, reading.plan),
                };
                lacks = matches!(serves, Serves::Lacks);
                if let Some(before) = span.as_mut().filter(|span| span.serves) {
                    if !read_span(pages, kept, reading, before, &mut held, sums)? {
                        return Ok(false);
                    }
                }
                let (from, to) = (segment.starts[leaf] as usize, segment.starts[leaf + 1] as usize);
                let serves = matches!(serves, Serves::Yes);
                span = Some(Span { segment, leaf, serves, from, to });
                if serves {
                    continue;
                }
            }
        }
        // The rows of the leaves before this one come before its own.
        if let (Some(kept), Some(before)) = (kept, span.as_mut().filter(|span| span.serves)) {
            if !read_span(pages, kept, reading, before, &mut held, sums)? {
                return Ok(false);
            }
        }
        if let Some(kept) = kept {
            due += usize::from(lacks || kept.note(*id));
        }
        let page = match had.take() {
            Some((of, page)) if of == n => page,
            _ => pages.page_once(*id)?,
        };
        // The leaf after this one, unless its columns are read: a leaf
        // is some hundred lines of memory that nothing has touched
        // lately, asked for while this one is read. One that cannot be
        // had is read, and fails, in its turn.
        had = ids.get(n + 1).filter(|(next, _)| !kept.is_some_and(|kept| kept.holds(*next))).and_then(|(next, _)| Some((n + 1, pages.page_once(*next).ok()?)));
        btree::entries(&page, start.filter(|_| *others), end.filter(|_| *others), &mut rows)?;
        if !sums.rows(reading, &page, &rows, had.as_ref().map(|(_, page)| &page[..]))? {
            return Ok(false);
        }
    }
    if let (Some(kept), Some(last)) = (kept, span.as_mut().filter(|span| span.serves)) {
        if !read_span(pages, kept, reading, last, &mut held, sums)? {
            return Ok(false);
        }
    }
    reading.leaves.fetch_add(ids.len(), Relaxed);
    reading.due.fetch_add(due, Relaxed);
    Ok(true)
}

/// Reads the runs a table was cut into on `threads` threads, this one
/// among them, each taking the next run nobody has, and puts their
/// groups together in the runs' order. `None` if a run came to a row
/// this scan does not read, or the runs to a sum of integers that may
/// have passed the greatest: the executor then says which.
fn read_runs(pages: &(dyn Pages + Sync), root: PageId, reading: &Reading, runs: &[Run], threads: usize) -> Result<Option<(Groups, u64)>> {
    type Read = Result<Option<(Groups, u64)>>;
    let plan = reading.plan;
    let (next, stop) = (AtomicUsize::new(0), AtomicBool::new(false));
    let done: Vec<Mutex<Option<Read>>> = runs.iter().map(|_| Mutex::new(None)).collect();
    let work = |helper: bool| {
        // The threads that help give way to whoever answers requests.
        if helper {
            lower();
        }
        let mut batch = Batch::new(plan);
        loop {
            let n = next.fetch_add(1, Relaxed);
            if n >= runs.len() || stop.load(Relaxed) {
                return;
            }
            let mut groups = Groups::new(plan, true);
            let mut sums = Sums { batch: &mut batch, groups: &mut groups, rows: 0 };
            let read = read_run(pages, root, reading, &runs[n], &mut sums).and_then(|whole| {
                let rows = sums.rows;
                take(plan, &mut batch, &mut groups)?;
                Ok(whole.then_some((groups, rows)))
            });
            // Nothing more is read once a run has come to nothing.
            if !matches!(read, Ok(Some(_))) {
                stop.store(true, Relaxed);
                batch.n = 0;
            }
            *done[n].lock().unwrap() = Some(read);
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(|| work(true));
        }
        work(false);
    });
    let mut all: Option<(Groups, u64)> = None;
    for read in done {
        // A run nobody read: one before it ended the reading, and its
        // word is come to first.
        let Some(read) = read.into_inner().unwrap() else { return Ok(None) };
        let Some((groups, rows)) = read? else { return Ok(None) };
        match &mut all {
            None => all = Some((groups, rows)),
            Some((so_far, read)) => {
                so_far.add(plan, groups);
                *read += rows;
            }
        }
    }
    let (mut groups, rows) = all.expect("a table is cut into two runs or more");
    groups.part = false;
    Ok(groups.within().then_some((groups, rows)))
}

/// Has this thread wait behind the others where they would run: on
/// Linux, where that is a thread's own to ask.
pub(crate) fn lower() {
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn setpriority(which: std::ffi::c_int, who: std::ffi::c_uint, priority: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: no memory is given to the call. 0 and 0 name the
        // thread that asks, which on Linux has a priority of its own.
        unsafe {
            setpriority(0, 0, 10);
        }
    }
}

/// The groups of `q`, a query that counts or groups, each with what
/// its aggregates came to: what `exec::aggregate` makes by reading
/// rows as values, made here by reading them where they lie. `chosen`
/// is the way in the server chose for it, if that was the server's to
/// choose. `None` if the query, or a row it came to, is not one this
/// scan reads as the executor would: nothing was then done that the
/// executor does not do again.
#[allow(clippy::too_many_arguments)]
pub(crate) fn groups(ctx: &Ctx, q: &Query, table: &Table, alias: &str, chosen: Option<&Option<Choice>>, outer: &Scope, plain: &[&Expr], agg_nodes: &[&Expr]) -> Result<Option<Vec<Group>>> {
    // A query is read as it is written where the server was told to
    // choose nothing (`Options::plan`). What a part of an entry of the
    // order reads is noted as it reads (`aside.rs`): the executor does
    // that.
    if !ctx.plan || q.table.is_empty() || !q.joins.is_empty() || q.unnest.is_some() || ctx.watch.is_some() {
        return Ok(None);
    }
    // The way in: the whole table, or runs of its primary key.
    let mut spans: Vec<Run> = Vec::new();
    let way = match (chosen, &q.access) {
        (Some(None), _) => {
            spans.push((None, None));
            Some(Way::Whole)
        }
        (Some(Some(Choice::Range { tree: Tree::Primary, spans: chosen })), _) => {
            spans.extend(chosen.iter().map(|(start, end)| (Some(start.clone()), end.clone())));
            Some(Way::Primary)
        }
        (None, Access::Whole) => {
            spans.push((None, None));
            None
        }
        (None, Access::Primary { ranges, reverse: false }) => {
            for range in ranges {
                #[cfg(feature = "cluster")]
                exec::own_range(ctx, outer, table, range)?;
                spans.extend(exec::range_bytes(ctx, outer, range, exec::pk_parts(table))?);
            }
            None
        }
        _ => return Ok(None),
    };
    let Some(plan) = plan_of(table, alias, ctx.params, q, plain, agg_nodes) else { return Ok(None) };

    // A table of any size is cut into runs where its tree divides,
    // and each run is read by whichever thread is free: this one, and
    // as many more as the machine has other cores. The runs' groups
    // are then put together in the runs' order.
    let cut = match ctx.pages.shared() {
        Some(_) => btree::cuts(ctx.pages, table.root, RUNS, CUT_SMALL.load(Relaxed))?,
        None => Vec::new(),
    };
    let runs = runs_of(spans, &cut);
    let reading = Reading { in_runs: ctx.pages.shared().is_some() && runs.len() > 1, plan: &plan, deadline: ctx.deadline, leaves: AtomicUsize::new(0), due: AtomicUsize::new(0) };
    let (groups, rows) = match ctx.pages.shared() {
        Some(pages) if runs.len() > 1 => {
            let threads = match THREADS.load(Relaxed) {
                0 => std::thread::available_parallelism().map_or(1, usize::from),
                set => set,
            };
            let Some(read) = read_runs(pages, table.root, &reading, &runs, threads.min(runs.len()))? else { return Ok(None) };
            ANSWERED_IN_RUNS.fetch_add(1, Relaxed);
            read
        }
        // As the executor reads them, a row after another: one batch
        // and one list of groups, through every run.
        _ => {
            let (mut batch, mut groups) = (Batch::new(&plan), Groups::new(&plan, false));
            let mut sums = Sums { batch: &mut batch, groups: &mut groups, rows: 0 };
            for run in &runs {
                if !read_run(ctx.pages, table.root, &reading, run, &mut sums)? {
                    return Ok(None);
                }
            }
            let rows = sums.rows;
            take(&plan, &mut batch, &mut groups)?;
            (groups, rows)
        }
    };
    if let Some(kept) = ctx.pages.columns() {
        kept.scanned(table.id, &plan.reads, reading.leaves.into_inner(), reading.due.into_inner());
    }
    // What each group selects beside its aggregates: of its key, or
    // given with the query. The executor works the latter out as it
    // comes to a group's first row, and says what is wrong with one
    // then.
    let mut known = Vec::with_capacity(groups.keys.len());
    for key in &groups.keys {
        let mut reader = Reader::new(key);
        let values = (0..plan.keys).map(|_| Ok(codec::get_value(&mut reader)?)).collect::<Result<Vec<Value>>>()?;
        let mut of_group = AggValues::new();
        for (e, part) in plain.iter().zip(&plan.plain) {
            let value = match part {
                Plain::Key(k) => values[*k].clone(),
                Plain::Given => match eval::eval(ctx, outer, e) {
                    Ok(value) => value,
                    Err(_) => return Ok(None),
                },
            };
            of_group.insert(*e as *const Expr, value);
        }
        known.push(of_group);
    }
    ANSWERED.fetch_add(1, Relaxed);
    ctx.cost.rows(rows);
    if let Some(way) = way {
        ctx.cost.chose(&table.name, way);
    }

    let Groups { rows, sofar, .. } = groups;
    Ok(Some(
        known
            .into_iter()
            .enumerate()
            .map(|(g, known)| {
                // A sum of no values is nothing, not zero. What is kept
                // for a group is one place on from the group's own.
                let at = g + 1;
                let float = |sums: &[f64], of: u64| if of > 0 { Value::Float(sums[at]) } else { Value::Null };
                let int = |sums: &[i64], of: u64| if of > 0 { Value::Int(sums[at]) } else { Value::Null };
                let accs = plan
                    .outs
                    .iter()
                    .map(|out| match out {
                        Out::Rows => Acc::Count(rows[g]),
                        Out::Count(fed) => match &sofar[*fed] {
                            Sofar::Count { left } => Acc::Count(rows[g] - left[at]),
                            _ => unreachable!(),
                        },
                        Out::Sum(fed) => Acc::Sum(match &sofar[*fed] {
                            Sofar::SumF { sums, left } => float(sums, rows[g] - left[at]),
                            Sofar::SumI { sums, left, .. } => int(sums, rows[g] - left[at]),
                            _ => unreachable!(),
                        }),
                        Out::Avg(fed) => match &sofar[*fed] {
                            Sofar::SumF { sums, left } => Acc::Avg(float(sums, rows[g] - left[at]), rows[g] - left[at]),
                            Sofar::SumI { sums, left, .. } => Acc::Avg(int(sums, rows[g] - left[at]), rows[g] - left[at]),
                            _ => unreachable!(),
                        },
                        Out::Best(fed, of) => Acc::Best(match &sofar[*fed] {
                            Sofar::BestF(best, has) if has[at] => Value::Float(best[at]),
                            Sofar::BestI(best, has) if has[at] => match of {
                                Type::Date => Value::Date(best[at] as i32),
                                Type::Timestamp => Value::Timestamp(best[at]),
                                _ => Value::Int(best[at]),
                            },
                            _ => Value::Null,
                        }),
                    })
                    .collect();
                Group { known, accs, seen: Vec::new() }
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::{get_varint, put_varint};
    use crate::row::Row;
    use crate::vfs::Rng;

    #[test]
    fn a_number_is_read_as_the_engine_reads_it_wherever_it_lies() {
        // Of every length, with as few bytes after it as none: the
        // eight bytes read at once are not always there.
        let mut rng = Rng::new(3);
        for bits in 0..=64u32 {
            for _ in 0..40 {
                let v = if bits == 0 { 0 } else { rng.next() >> (64 - bits) };
                for before in [0usize, 1, 5] {
                    for after in 0..10usize {
                        let mut raw = vec![0xff; before];
                        put_varint(&mut raw, v);
                        let end = raw.len();
                        raw.extend((0..after).map(|_| rng.next() as u8));
                        let mut at = before;
                        assert_eq!(get_varint(&raw, &mut at), Some(v));
                        assert_eq!(number(&raw, before), Some((v, end)), "{v} with {after} bytes after it");
                        assert_eq!(past_number(&raw, before), Some(end), "{v} with {after} bytes after it");
                    }
                }
            }
        }
        // One that does not end is no number, here as there.
        for len in 0..12 {
            let raw = vec![0x80u8; len];
            assert_eq!(number(&raw, 0), None);
            assert_eq!(past_number(&raw, 0), None);
            assert_eq!(get_varint(&raw, &mut 0), None);
        }
    }

    #[test]
    fn numbers_stepped_over_together_end_where_they_do_one_by_one() {
        // Runs of integers, dates and timestamps of every length, with
        // now and then a null or a value of another kind among them, and
        // as few bytes after them as none.
        let mut rng = Rng::new(5);
        for _ in 0..20_000 {
            let (tag, kind) = [(codec::TAG_INT, 0), (codec::TAG_DATE, 1), (codec::TAG_TIMESTAMP, 2)][rng.below(3) as usize];
            let n = 1 + rng.below(4) as usize;
            let values: Vec<Value> = (0..n + 1)
                .map(|_| match rng.below(12) {
                    0 => Value::Null,
                    1 => Value::Float(1.0),
                    2 => Value::Text("x".into()),
                    _ => {
                        let v = (rng.next() >> rng.below(64)) as i64 * if rng.chance(2) { -1 } else { 1 };
                        [Value::Int(v), Value::Date(v as i32), Value::Timestamp(v)][kind].clone()
                    }
                })
                .collect();
            let row = Row::from_values(&values);
            let mut raw = row.raw().to_vec();
            raw.truncate(raw.len() - rng.below(3) as usize);
            let (_, at) = number(&raw, 0).unwrap();
            let one_by_one = (0..n).try_fold(at, |at, _| match raw.get(at) {
                Some(holds) if *holds == tag => past_number(&raw, at + 1),
                _ => None,
            });
            if let Some(end) = past_numbers(&raw, at, tag, n) {
                assert_eq!(Some(end), one_by_one, "{values:?}");
            }
            // And they are found so wherever they lie in 32 bytes the
            // row has.
            #[cfg(target_arch = "x86_64")]
            if one_by_one.is_some_and(|end| end - at <= 32 && at + 32 <= raw.len()) {
                assert_eq!(past_numbers(&raw, at, tag, n), one_by_one, "{values:?}");
            }
        }
    }

    fn any_value(rng: &mut Rng) -> Value {
        match rng.below(12) {
            0 => Value::Null,
            1 => Value::Bool(rng.chance(2)),
            2 => {
                let bits = rng.below(63);
                Value::Int((rng.next() >> 1 >> bits) as i64 * if rng.chance(2) { -1 } else { 1 })
            }
            3 => Value::Float(rng.below(1000) as f64 / 3.0),
            4 => Value::Decimal("12.50".parse().unwrap()),
            5 => {
                let most = if rng.chance(4) { 300 } else { 20 };
                Value::Text("t".repeat(rng.below(most) as usize))
            }
            6 => Value::Bytes(vec![7; rng.below(200) as usize]),
            7 => Value::Uuid([rng.next() as u8; 16]),
            8 => {
                let bits = rng.below(40);
                Value::Timestamp(rng.next() as i64 >> bits)
            }
            9 => Value::Date(rng.below(40_000) as i32 - 20_000),
            10 => Value::Json(database_protocol::json!({"a": [1, 2, {"b": null}]})),
            _ => Value::List((0..rng.below(4)).map(|_| Value::Text("x".into())).collect()),
        }
    }

    #[test]
    fn a_column_is_stepped_over_to_where_the_row_says_the_next_begins() {
        let mut rng = Rng::new(11);
        for _ in 0..2_000 {
            let values: Vec<Value> = (0..1 + rng.below(8)).map(|_| any_value(&mut rng)).collect();
            let row = Row::from_values(&values);
            let raw = row.raw();
            let (count, mut at) = number(raw, 0).unwrap();
            assert_eq!(count as usize, values.len());
            for i in 0..values.len() {
                let next = step_over(raw, at).expect("a column of the row");
                assert_eq!(&raw[at..next], row.raw_col(i).unwrap(), "column {i} of {values:?}");
                assert_eq!(crate::row::skip(raw, at), Some(next));
                at = next;
            }
            assert_eq!(at, raw.len());
            // And past the row's last there is none.
            assert_eq!(step_over(raw, at), None);
        }
    }

    /// A batch read from rows of these values, by these steps: what it
    /// kept, or nothing if the scan gave a row up.
    fn read(rows: &[Vec<Value>], plan: &Plan) -> Option<Batch> {
        let (mut page, mut spans) = (Vec::new(), Vec::new());
        for values in rows {
            let start = page.len() as u32;
            page.extend_from_slice(Row::from_values(values).raw());
            spans.push((start, page.len() as u32));
        }
        let mut batch = Batch::new(plan);
        batch.read(&page, &spans, plan, None).then_some(batch)
    }

    #[test]
    fn a_row_that_holds_something_else_than_its_column_s_type_writes_is_given_up() {
        // Two columns: an integer the query reads, kept in place 0 with
        // its nulls in run 1, after one it steps over.
        let plan = Plan { ops: vec![Op::Skip(1), Op::Number(codec::TAG_INT, 0, 1)], ints: vec![1], nulls: 2, ..Plan::default() };
        let batch = read(&[vec![Value::Text("a".into()), Value::Int(-7)], vec![Value::Null, Value::Null], vec![Value::Int(1), Value::Int(1 << 40)]], &plan).expect("rows of integers");
        assert_eq!((batch.n, &batch.ints[..3]), (3, &[-7, 0, 1 << 40][..]));
        assert_eq!(&batch.nulls[BATCH..][..3], [false, true, false]);
        // A date, a float, a text or a list where the integer is to be:
        // no such row is written, and none is read as if it were.
        for other in [Value::Date(3), Value::Float(1.0), Value::Text("1".into()), Value::Bool(true), Value::List(vec![Value::Int(1)])] {
            assert!(read(&[vec![Value::Null, Value::Int(1)], vec![Value::Null, other.clone()]], &plan).is_none(), "{other:?}");
        }
        // A row written before the column was added ends before it.
        assert!(read(&[vec![Value::Text("a".into())]], &plan).is_none());
        assert!(read(&[vec![Value::Text("a".into())], vec![Value::Null, Value::Int(1)]], &plan).is_none());
    }

    #[test]
    fn a_query_s_runs_are_cut_at_the_keys_inside_them() {
        let key = |n: u8| vec![n];
        let run = |from: Option<u8>, to: Option<u8>| (from.map(key), to.map(key));
        let cut = [key(10), key(20), key(30)];
        // The whole table: a run to each cut, and one after the last.
        assert_eq!(runs_of(vec![run(None, None)], &cut), [run(None, Some(10)), run(Some(10), Some(20)), run(Some(20), Some(30)), run(Some(30), None)]);
        // A run is cut at what lies inside it, not at its own ends,
        // which would make a run of nothing.
        assert_eq!(runs_of(vec![run(Some(10), Some(30))], &cut), [run(Some(10), Some(20)), run(Some(20), Some(30))]);
        assert_eq!(runs_of(vec![run(Some(11), Some(19))], &cut), [run(Some(11), Some(19))]);
        // Each run of several, in their order.
        assert_eq!(runs_of(vec![run(None, Some(15)), run(Some(25), None)], &cut), [run(None, Some(10)), run(Some(10), Some(15)), run(Some(25), Some(30)), run(Some(30), None)]);
        assert_eq!(runs_of(vec![run(Some(5), Some(6))], &[]), [run(Some(5), Some(6))]);
        assert!(runs_of(Vec::new(), &cut).is_empty());
    }

    #[test]
    fn a_key_longer_than_a_number_is_kept_by_its_bytes() {
        // One group column of text, in run 0 of the key.
        let plan = Plan { ops: vec![Op::Mark(0), Op::Bytes(codec::TAG_TEXT, 1), Op::Key(0)], runs: 1, nulls: 2, ..Plan::default() };
        let texts = ["", "short", "sixteen bytes..", "seventeen bytes..", &"long".repeat(40)];
        let rows: Vec<Vec<Value>> = texts.iter().map(|text| vec![Value::Text(text.to_string())]).collect();
        let batch = read(&rows, &plan).expect("rows of text");
        for (i, text) in texts.iter().enumerate() {
            // The key is the column as the row holds it: a tag, a
            // length and the text.
            let stored = Row::from_values(&rows[i]);
            let column = stored.raw_col(0).unwrap();
            let word = batch.words[i].to_le_bytes();
            let key = if batch.lens[i] == LONG { &batch.long[batch.words[i] as u64 as usize..(batch.words[i] >> 64) as usize] } else { &word[..batch.lens[i] as usize] };
            assert_eq!(key, column, "{text:?}");
            assert_eq!(batch.lens[i] == LONG, column.len() > WORD, "{text:?}");
        }
    }
}
