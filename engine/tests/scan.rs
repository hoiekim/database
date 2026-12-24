//! A query that counts or groups, its rows read where they lie in
//! their pages (`fast.rs`; `docs/SCALING.md`, section 6), against the
//! executor reading the same rows as values. R-O26.
//!
//! The first test is differential, as `planner.rs` is. It makes a table
//! with columns of every type, rows full of NULLs and of floats whose
//! sum depends on the order they are added in, values kept outside
//! their rows and rows written before a column was added, then queries
//! that count and group in every shape, and runs each twice: once as
//! the server would, once with nothing chosen for it
//! (`Options::plan`), which reads every row as the executor does. The
//! two must answer the same, to the last bit of a float and the text of
//! an error.
//!
//! The tests after it take one at a time what the scan must leave to
//! the executor.
#![cfg(feature = "cluster")]

mod common;

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, MutexGuard};

use common::*;
use database_protocol::expr::*;
use database_protocol::message::{Ddl, RowSet};
use database_protocol::query::*;
use database_protocol::schema::*;
use database_protocol::value::{Type, Value};
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::Engine;
use hoie_database_engine::error::Error;
use hoie_database_engine::eval::Way;
use hoie_database_engine::fast::{ANSWERED, ANSWERED_IN_RUNS, CUT_SMALL, THREADS};
use hoie_database_engine::vfs::{MemVfs, Rng};

/// The scan counts the queries it answers for the whole process, so the
/// tests here, which read that count, run one at a time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn new_database() -> (Engine, Arc<Database>) {
    let engine = open(&MemVfs::new());
    let db = engine.create_database("d").unwrap();
    (engine, db)
}

fn shown(answer: &Result<RowSet, Error>) -> String {
    format!("{answer:?}")
}

/// Runs a query as the server would and as the executor alone does, and
/// returns the first answer with whether the scan gave it, having
/// checked that the two are the same and read the same.
fn both_ways(db: &Arc<Database>, q: &Query, params: &[Value]) -> (Result<RowSet, Error>, bool) {
    let mut txn = db.begin_read();
    let before = ANSWERED.load(Relaxed);
    txn.plan = true;
    let fast = txn.query_with(q, params, None);
    let read = txn.take_read();
    let scanned = ANSWERED.load(Relaxed) - before;
    txn.plan = false;
    let plain = txn.query_with(q, params, None);
    let read_plain = txn.take_read();
    assert_eq!(ANSWERED.load(Relaxed) - before, scanned, "the scan answered a query that was to be read as written: {q:?}");
    assert_eq!(shown(&fast), shown(&plain), "\nthe query: {q:?}\nits values: {params:?}\nscanned: {scanned}");
    if scanned > 0 && q.access.is_unnamed() {
        // The way in was chosen for it, and is said as the executor
        // says it: the whole table or runs of its primary key, of
        // which it read every row and no more.
        assert_eq!(read.chosen.len(), 1, "{q:?}");
        assert!(read.rows <= read_plain.rows && (read.rows == read_plain.rows || read.chosen[0].way == Way::Primary), "the scan read {read:?}, the executor {read_plain:?}: {q:?}");
    } else if scanned > 0 {
        // A way in that was named reads the same rows whoever reads
        // them.
        assert_eq!(read, read_plain, "{q:?}");
    }
    (fast, scanned > 0)
}

/// Has a table of a few leaves read cut into runs, by so many threads,
/// until it is dropped.
struct Cut;

impl Cut {
    fn by(threads: usize) -> Cut {
        CUT_SMALL.store(true, Relaxed);
        THREADS.store(threads, Relaxed);
        Cut
    }
}

impl Drop for Cut {
    fn drop(&mut self) {
        CUT_SMALL.store(false, Relaxed);
        THREADS.store(0, Relaxed);
    }
}

/// The answers of the scan to a query whose table it reads cut into
/// runs, by one thread and by three, with how many of the two it gave
/// from runs: none where the table is one leaf, or the query not the
/// scan's.
fn cut_ways(db: &Arc<Database>, q: &Query, params: &[Value]) -> (Vec<String>, u64) {
    let before = ANSWERED_IN_RUNS.load(Relaxed);
    let answers = [1, 3]
        .into_iter()
        .map(|threads| {
            let _cut = Cut::by(threads);
            let mut txn = db.begin_read();
            txn.plan = true;
            shown(&txn.query_with(q, params, None))
        })
        .collect();
    (answers, ANSWERED_IN_RUNS.load(Relaxed) - before)
}

// ------------------------------------------------------------ generating

const TEXTS: [&str; 7] = ["", "a", "A", "ab", "b", "é", "zz"];
const DAYS: [i32; 6] = [0, 1, -1, 19_700, 19_701, 20_000];
const MOMENTS: [i64; 5] = [0, 1, -5, 86_400_000_000, 1_700_000_000_000_000];

/// What a generated table is like.
struct Shape {
    columns: Vec<(&'static str, Type)>,
    /// Floats that are no number or without end, and integers at the
    /// ends of their range: sums of them overflow or come to nothing.
    wild: bool,
    /// Floats whose sums are the same in whatever order they are
    /// added: eighths, few enough and small enough that no sum of
    /// them or of their products is rounded. A table of them is also
    /// read cut into runs, and must come to the same to the last bit.
    exact: bool,
    /// Some texts are too large for their rows.
    large: bool,
    /// The column `late` was added when half the rows were written.
    late: bool,
}

fn value(rng: &mut Rng, shape: &Shape, name: &str, ty: &Type) -> Value {
    let pick = |rng: &mut Rng, n: usize| rng.below(n as u64) as usize;
    match ty {
        Type::Bool => Value::Bool(rng.chance(2)),
        // Small, where floats are made of them and are to add up
        // the same in any order.
        Type::Int if shape.exact => Value::Int(rng.below(7) as i64 - 2),
        Type::Int => Value::Int(match rng.below(60) {
            0 if shape.wild => i64::MAX,
            1 if shape.wild => i64::MIN,
            0..=11 => rng.below(1_000) as i64 - 500,
            _ => rng.below(7) as i64 - 2,
        }),
        Type::Float if shape.exact => Value::Float(match rng.below(24) {
            0 if shape.wild => f64::NAN,
            1 if shape.wild => f64::INFINITY,
            2 if shape.wild => f64::NEG_INFINITY,
            4 => -0.0,
            5 => 0.0,
            6..=13 => [0.125, 0.25, 0.5, 0.75, 2.5, -1.5][pick(rng, 6)],
            _ => rng.below(64) as f64 / 8.0 - 4.0,
        }),
        Type::Float => Value::Float(match rng.below(24) {
            0 if shape.wild => f64::NAN,
            1 if shape.wild => f64::INFINITY,
            2 if shape.wild => f64::NEG_INFINITY,
            3 if shape.wild => 1e300,
            4 => -0.0,
            5 => 0.0,
            // Sums of these depend on the order they are added in.
            6 => 1e16,
            7 => -1e16,
            8..=13 => [0.1, 0.2, 0.3, 0.7, 2.5, -1.5][pick(rng, 6)],
            _ => rng.below(10_000) as f64 / 7.0 - 300.0,
        }),
        Type::Decimal(_) => Value::Decimal(["0", "1", "1.5", "-2.25", "10.01", "7"][pick(rng, 6)].parse().unwrap()),
        Type::Text if name == "body" && shape.large && rng.chance(25) => Value::Text("x".repeat(6_000 + pick(rng, 3_000))),
        Type::Text if shape.large && rng.chance(40) => Value::Text(["y", "z"][pick(rng, 2)].repeat(6_000)),
        Type::Text => Value::Text(if rng.chance(4) { format!("k{}", rng.below(40)) } else { TEXTS[pick(rng, TEXTS.len())].to_string() }),
        Type::Uuid => {
            let mut bytes = [0u8; 16];
            let of = if rng.chance(4) { 200 } else { 5 };
            bytes[15] = rng.below(of) as u8;
            Value::Uuid(bytes)
        }
        Type::Timestamp => Value::Timestamp(if rng.chance(4) { rng.below(500) as i64 } else { MOMENTS[pick(rng, MOMENTS.len())] }),
        Type::Date => Value::Date(DAYS[pick(rng, DAYS.len())]),
        Type::Json => Value::Json([database_protocol::json!({"a": 1}), database_protocol::json!([1, 2]), database_protocol::json!(null)][pick(rng, 3)].clone()),
        _ => Value::List((0..rng.below(3)).map(|_| Value::Text(["x", "y"][pick(rng, 2)].to_string())).collect()),
    }
}

fn make(rng: &mut Rng, db: &Arc<Database>, rows: u64) -> Shape {
    let mut columns = vec![
        ("i", Type::Int),
        ("j", Type::Int),
        ("body", Type::Text),
        ("f", Type::Float),
        ("g", Type::Float),
        ("s", Type::Text),
        ("u", Type::Uuid),
        ("ts", Type::Timestamp),
        ("day", Type::Date),
        ("due", Type::Date),
        ("ok", Type::Bool),
        ("m", Type::decimal(12, 2)),
        ("doc", Type::Json),
        ("tags", Type::list(Type::Text)),
    ];
    // In any order, so that what a query reads is now before and now
    // after what it has to step over.
    for n in (1..columns.len()).rev() {
        columns.swap(n, rng.below(n as u64 + 1) as usize);
    }
    columns.insert(rng.below(3) as usize, ("id", Type::Int));
    let mut shape = Shape { columns, wild: rng.chance(3), exact: rng.chance(2), large: rng.chance(3), late: rng.chance(4) };
    let mut def = TableDef::new("t");
    for (name, ty) in &shape.columns {
        let column = ColumnDef::new(name, ty.clone());
        def = def.column(if *name == "id" || rng.chance(4) { column } else { column.nullable() });
    }
    def = def.primary_key(["id"]).index(IndexDef::new("t_i").on(["i"]));
    let other = TableDef::new("u").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("i", Type::Int)).primary_key(["id"]);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
    tx.ddl(&Ddl::CreateTable { def: other, if_not_exists: false }, None).unwrap();
    tx.insert(&Insert::into("u").columns(["id", "i"]).values([1, 1]).values([2, 1]).values([3, 4]), None).unwrap();
    tx.commit().unwrap();

    let nullable: Vec<bool> = db.begin_read().describe().iter().find(|t| t.name == "t").unwrap().columns.iter().map(|c| c.nullable).collect();
    let mut id = 0i64;
    let mut write = |rng: &mut Rng, shape: &Shape, rows: u64| {
        let names: Vec<&str> = shape.columns.iter().map(|(name, _)| *name).collect();
        let mut tx = db.begin_write(WAIT, false).unwrap();
        let mut left = rows;
        while left > 0 {
            let mut insert = Insert::into("t").columns(names.iter().copied());
            for _ in 0..left.min(50) {
                id += 1 + rng.below(3) as i64;
                let row: Vec<Value> = shape
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(n, (name, ty))| match *name {
                        "id" => Value::Int(id),
                        _ if nullable.get(n).copied().unwrap_or(false) && rng.chance(5) => Value::Null,
                        _ => value(rng, shape, name, ty),
                    })
                    .collect();
                insert = insert.values(row);
            }
            tx.insert(&insert, None).unwrap();
            left -= left.min(50);
        }
        tx.commit().unwrap();
    };
    if !shape.late {
        write(rng, &shape, rows);
        return shape;
    }
    write(rng, &shape, rows / 2);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::AddColumn { table: "t".into(), column: ColumnDef::new("late", Type::Int).default(7), if_not_exists: false }, None).unwrap();
    tx.commit().unwrap();
    shape.columns.push(("late", Type::Int));
    write(rng, &shape, rows - rows / 2);
    shape
}

struct Gen<'a> {
    shape: &'a Shape,
    /// What the query calls its table, if not by its name.
    alias: Option<&'static str>,
    params: Vec<Value>,
}

impl Gen<'_> {
    fn col(&self, rng: &mut Rng, name: &str) -> Expr {
        match self.alias {
            Some(alias) if rng.chance(2) => Expr::Column(Some(alias.into()), name.into()),
            None if rng.chance(8) => Expr::Column(Some("t".into()), name.into()),
            _ => col(name),
        }
    }

    /// A value, written out or given with the statement.
    fn constant(&mut self, rng: &mut Rng, value: Value) -> Expr {
        if rng.chance(4) {
            self.params.push(value);
            return param(self.params.len() as u32 - 1);
        }
        Expr::Value(value)
    }

    fn int(&self, rng: &mut Rng) -> Expr {
        let name = if self.shape.late && rng.chance(3) { "late" } else { ["i", "j", "id"][rng.below(3) as usize] };
        self.col(rng, name)
    }

    /// An integer among floats: not the row's number, which is large,
    /// where their sums are to be the same in any order.
    fn int_among_floats(&self, rng: &mut Rng) -> Expr {
        if !self.shape.exact {
            return self.int(rng);
        }
        let name = ["i", "j"][rng.below(2) as usize];
        self.col(rng, name)
    }

    /// An expression of floats, with integers among them.
    fn float(&mut self, rng: &mut Rng, depth: u32) -> Expr {
        let leaf = |gen: &mut Gen, rng: &mut Rng| match rng.below(6) {
            0 | 1 => gen.col(rng, "f"),
            2 | 3 => gen.col(rng, "g"),
            4 => {
                let value = Value::Float([1.0, 0.5, -2.0, if gen.shape.exact { 0.25 } else { 0.1 }][rng.below(4) as usize]);
                gen.constant(rng, value)
            }
            _ => gen.int_among_floats(rng).mul(gen.col(rng, "f")),
        };
        if depth == 0 {
            return leaf(self, rng);
        }
        let other = |gen: &mut Gen, rng: &mut Rng| match rng.below(5) {
            0 => gen.int_among_floats(rng),
            1 => {
                let value = Value::Int(rng.below(4) as i64 - 1);
                gen.constant(rng, value)
            }
            _ => gen.float(rng, depth - 1),
        };
        match rng.below(9) {
            0 | 1 => self.float(rng, depth - 1).add(other(self, rng)),
            2 | 3 => other(self, rng).sub(self.float(rng, depth - 1)),
            4 | 5 => self.float(rng, depth - 1).mul(other(self, rng)),
            6 => Expr::Neg(Box::new(self.float(rng, depth - 1))),
            // What the scan leaves to the executor.
            7 if rng.chance(6) => self.float(rng, depth - 1).div(other(self, rng)),
            _ => leaf(self, rng),
        }
    }

    fn compared(&mut self, rng: &mut Rng, a: Expr, b: Expr) -> Expr {
        let (a, b) = if rng.chance(4) { (b, a) } else { (a, b) };
        match rng.below(6) {
            0 => a.eq(b),
            1 => a.ne(b),
            2 => a.lt(b),
            3 => a.le(b),
            4 => a.gt(b),
            _ => a.ge(b),
        }
    }

    fn condition(&mut self, rng: &mut Rng, depth: u32) -> Expr {
        if depth > 0 && rng.chance(3) {
            let parts: Vec<Expr> = (0..2 + rng.below(2)).map(|_| self.condition(rng, depth - 1)).collect();
            return match rng.below(3) {
                0 => Expr::And(parts),
                1 => Expr::Or(parts),
                _ => parts.into_iter().next().unwrap().not(),
            };
        }
        match rng.below(48) {
            // What the scan leaves to the executor, or the executor
            // refuses.
            0 => self.col(rng, "s").eq(TEXTS[rng.below(TEXTS.len() as u64) as usize]),
            1 => self.col(rng, "zz").eq(1),
            n => self.read_in_place(rng, n % 14),
        }
    }

    /// A condition of the kinds the scan reads.
    fn read_in_place(&mut self, rng: &mut Rng, kind: u64) -> Expr {
        match kind {
            0..=2 => {
                let value = Value::Int(rng.below(9) as i64 - 3);
                let (a, b) = (self.int(rng), self.constant(rng, value));
                self.compared(rng, a, b)
            }
            3 => {
                let (a, b) = (self.int(rng), self.int(rng));
                self.compared(rng, a, b)
            }
            4 | 5 => {
                let a = self.float(rng, 1);
                let value = Value::Int(rng.below(5) as i64 - 1);
                let b = if rng.chance(2) { self.float(rng, 1) } else { self.constant(rng, value) };
                self.compared(rng, a, b)
            }
            6 | 7 => {
                let day = DAYS[rng.below(DAYS.len() as u64) as usize];
                let value = match rng.below(24) {
                    0..=2 => Value::Text("2023-12-09".into()),
                    3 => Value::Text("no day".into()),
                    4 => Value::Timestamp(0),
                    _ => Value::Date(day),
                };
                let (a, b) = (self.col(rng, "day"), if rng.chance(5) { self.col(rng, "due") } else { self.constant(rng, value) });
                self.compared(rng, a, b)
            }
            8 => {
                let value = if rng.chance(5) { Value::Text("1970-01-01 00:00:00".into()) } else { Value::Timestamp(MOMENTS[rng.below(MOMENTS.len() as u64) as usize]) };
                let (a, b) = (self.col(rng, "ts"), self.constant(rng, value));
                self.compared(rng, a, b)
            }
            9 => self.col(rng, "ok"),
            10 => {
                let value = Value::Bool(rng.chance(2));
                let (a, b) = (self.col(rng, "ok"), self.constant(rng, value));
                self.compared(rng, a, b)
            }
            11 | 12 => {
                let (name, _) = self.shape.columns[rng.below(self.shape.columns.len() as u64) as usize];
                let column = self.col(rng, name);
                if rng.chance(2) {
                    column.is_null()
                } else {
                    column.is_not_null()
                }
            }
            _ => {
                let value = [Value::Bool(true), Value::Bool(false), Value::Null][rng.below(3) as usize].clone();
                self.constant(rng, value)
            }
        }
    }

    fn aggregate(&mut self, rng: &mut Rng) -> Expr {
        let func = match rng.below(48) {
            0 => AggFunc::Collect,
            1 => AggFunc::BoolOr,
            2..=11 => AggFunc::Count,
            12..=27 => AggFunc::Sum,
            28..=35 => AggFunc::Avg,
            36..=41 => AggFunc::Min,
            _ => AggFunc::Max,
        };
        let arg = match (func, rng.below(36)) {
            (AggFunc::Count, 0..=17) => None,
            (AggFunc::Count, 18..=29) => {
                let (name, _) = self.shape.columns[rng.below(self.shape.columns.len() as u64) as usize];
                Some(self.col(rng, name))
            }
            (AggFunc::BoolOr, _) => Some(self.col(rng, "ok")),
            (_, 0..=19) => Some(self.float(rng, 2)),
            (_, 20..=29) => Some(self.int(rng)),
            (AggFunc::Min | AggFunc::Max | AggFunc::Collect, 30..=33) => {
                let name = ["day", "ts", "due"][rng.below(3) as usize];
                Some(self.col(rng, name))
            }
            (AggFunc::Min | AggFunc::Max | AggFunc::Collect, 34) => {
                let name = ["day", "ts", "s", "u", "ok"][rng.below(5) as usize];
                Some(self.col(rng, name))
            }
            (_, 35) => {
                let name = ["m", "s", "day"][rng.below(3) as usize];
                Some(self.col(rng, name))
            }
            _ => Some(self.int(rng).add(self.int(rng))),
        };
        let filter = rng.chance(4).then(|| Box::new(self.condition(rng, 1)));
        Expr::Agg { func, arg: arg.map(Box::new), filter, distinct: rng.chance(40) }
    }

    fn query(&mut self, rng: &mut Rng, last: i64) -> Query {
        let mut q = Query::table("t").planned();
        if let Some(alias) = self.alias {
            q = q.alias(alias);
        }
        let key = |rng: &mut Rng| vec![Expr::Value(Value::Int(rng.below(last.max(1) as u64 + 2) as i64))];
        q = match rng.below(24) {
            0..=7 => q.whole(),
            8..=10 => q.range(KeyRange::new(Bound::Included(key(rng)), Bound::Excluded(key(rng)))),
            11 => q.range(KeyRange::new(Bound::Excluded(key(rng)), Bound::Unbounded)).range(KeyRange::new(Bound::Unbounded, Bound::Included(key(rng)))),
            12 => q.whole().join(Query::table("u").planned().filter(Expr::Column(Some("u".into()), "i".into()).eq(Expr::Column(Some(self.alias.unwrap_or("t").into()), "i".into())))),
            13 if rng.chance(2) => q.each("tag", col("tags")),
            13 => q.reverse(),
            14 => q.index("t_i", KeyRange::all()),
            _ => q,
        };
        if rng.chance(2) {
            q = q.filter(self.condition(rng, 2));
        }
        let groups: Vec<&str> = match rng.below(12) {
            0..=3 => Vec::new(),
            4 => vec!["s"],
            5 => vec!["i"],
            6 => vec![["u", "ts", "day", "ok", "j"][rng.below(5) as usize]],
            7 => vec!["ok", "s"],
            8 => vec!["day", "i"],
            // Many groups: nearly one for a row.
            9 => vec!["id"],
            // What the scan does not group by.
            10 if rng.chance(2) => vec![["f", "m", "body", "doc"][rng.below(4) as usize]],
            _ => vec!["s", "s", "j"],
        };
        let group_by: Vec<Expr> = groups.iter().map(|name| self.col(rng, name)).collect();
        for (n, e) in group_by.iter().enumerate() {
            if !rng.chance(5) {
                q = q.select(&format!("k{n}"), e.clone());
            }
        }
        if rng.chance(30) {
            q = q.select("loose", self.col(rng, "j"));
        }
        if rng.chance(30) {
            q = q.group_by(group_by.into_iter().chain([self.int(rng).add(1)]));
        } else {
            q = q.group_by(group_by);
        }
        for n in 0..1 + rng.below(4) {
            let aggregate = self.aggregate(rng);
            let item = match rng.below(10) {
                0 => aggregate.add(self.aggregate(rng)),
                1 => aggregate.mul(self.constant(rng, Value::Float(2.0))),
                2 => aggregate.div(count()),
                _ => aggregate,
            };
            q = q.select(&format!("a{n}"), item);
        }
        if rng.chance(5) {
            q = q.having(if rng.chance(2) { count().gt(1) } else { col("a0").is_not_null() });
        }
        if rng.chance(3) {
            q = q.order_by(if rng.chance(2) { col("a0") } else { count() });
        }
        if rng.chance(5) {
            q = q.limit(rng.below(6)).offset(rng.below(3));
        }
        if rng.chance(8) {
            q = q.with_total();
        }
        q
    }
}

// -------------------------------------------------------------- comparing

#[test]
fn a_query_that_counts_or_groups_answers_as_the_executor_does_whichever_reads_its_rows() {
    // R-O26
    // SCAN_SEEDS=2000 for a longer hunt.
    let _alone = alone();
    let seeds: u64 = std::env::var("SCAN_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(48);
    let (mut cases, mut scanned, mut failed, mut many, mut in_runs) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for seed in 0..seeds {
        let mut rng = Rng::new(seed);
        let (_engine, db) = new_database();
        let rows = match rng.below(8) {
            0 => 0,
            1 => 1 + rng.below(4),
            // More than the scan reads at a time, twice over.
            2 | 3 => 2_100 + rng.below(1_200),
            _ => 30 + rng.below(300),
        };
        let shape = make(&mut rng, &db, rows);
        let last = db.begin_read().query(&Query::table("t").planned().select("last", max(col("id"))), None).unwrap().rows[0][0].clone();
        let last = if let Value::Int(last) = last { last } else { 0 };
        for _ in 0..120 {
            let mut gen = Gen { shape: &shape, alias: rng.chance(4).then_some("a"), params: Vec::new() };
            let q = gen.query(&mut rng, last);
            let (answer, by_scan) = both_ways(&db, &q, &gen.params);
            // And read in runs, where what the runs add up to is what
            // the rows do: the same, by however many threads.
            if shape.exact {
                let (cut, from_runs) = cut_ways(&db, &q, &gen.params);
                for (threads, cut) in [1, 3].into_iter().zip(&cut) {
                    assert_eq!(*cut, shown(&answer), "\nread in runs by {threads}\nthe query: {q:?}\nits values: {:?}", gen.params);
                }
                in_runs += from_runs;
            }
            cases += 1;
            scanned += u64::from(by_scan);
            failed += u64::from(answer.is_err());
            many += u64::from(by_scan && answer.as_ref().is_ok_and(|rows| rows.rows.len() > 8));
        }
    }
    println!("{cases} queries, {scanned} answered by the scan ({many} of them with more than eight groups), {in_runs} answers from a table cut into runs, {failed} with an error");
    // The comparison proves nothing where the scan answered nothing.
    assert!(scanned * 4 >= cases, "the scan answered {scanned} of {cases} queries");
    assert!(many * 40 >= cases, "the scan answered {many} of {cases} queries with more than a few groups");
    assert!(failed * 50 >= cases, "{failed} of {cases} queries failed: errors are compared too");
    assert!(in_runs * 8 >= cases, "the scan gave {in_runs} answers from runs, of {cases} queries");
    println!("{} rows read from columns", hoie_database_engine::columns::ROWS.load(Relaxed));
}

// ------------------------------------------- what it reads, one by one

/// Orders with their lines, as an analytics query reads them: a flag
/// and a status, a quantity, a price, a discount, a tax and the day
/// each was shipped.
fn lines(rows: i64) -> (Engine, Arc<Database>) {
    let (engine, db) = new_database();
    let def = TableDef::new("lines")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("note", Type::Text).nullable())
        .column(ColumnDef::new("quantity", Type::Float))
        .column(ColumnDef::new("price", Type::Float))
        .column(ColumnDef::new("discount", Type::Float).nullable())
        .column(ColumnDef::new("flag", Type::Text))
        .column(ColumnDef::new("shipped", Type::Date))
        .column(ColumnDef::new("pieces", Type::Int).nullable())
        .primary_key(["id"]);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
    for id in 0..rows {
        let discount = if id % 10 == 9 { Value::Null } else { Value::Float((id % 4) as f64 / 4.0) };
        let row = [Value::Int(id), Value::Null, Value::Float((id % 5) as f64), Value::Float(2.0), discount, Value::Text(["A", "B", "C"][(id % 3) as usize].into()), Value::Date((id % 100) as i32), Value::Int(id % 7)];
        tx.insert(&Insert::into("lines").columns(["id", "note", "quantity", "price", "discount", "flag", "shipped", "pieces"]).values(row), None).unwrap();
    }
    tx.commit().unwrap();
    (engine, db)
}

/// The query of `lines` that the tests below vary.
fn summed() -> Query {
    Query::table("lines").planned()
        .filter(col("shipped").le(Value::Date(89)))
        .group_by([col("flag")])
        .select("flag", col("flag"))
        .select("n", count())
        .select("quantity", sum(col("quantity")))
        .select("paid", sum(col("price").mul(val(1).sub(col("discount")))))
        .select("discount", avg(col("discount")))
        .select("pieces", sum(col("pieces")))
        .select("first", min(col("shipped")))
        .order_by(col("flag"))
}

/// Whether two answers are the same but for the last bits of their
/// floats: what a sum of floats added run by run may differ by from
/// the same floats added one by one.
fn same_but_for_rounding(a: &RowSet, b: &RowSet) -> bool {
    let close = |a: &Value, b: &Value| match (a, b) {
        (Value::Float(x), Value::Float(y)) => x.to_bits() == y.to_bits() || (x - y).abs() <= 1e-9 * x.abs().max(y.abs()),
        _ => a == b,
    };
    a.columns == b.columns && a.total == b.total && a.rows.len() == b.rows.len() && a.rows.iter().zip(&b.rows).all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| close(a, b)))
}

// R-O26. A table read cut into runs gives the same answer however
// many threads read the runs, to the last bit; and that answer is the
// executor's but for the rounding of its sums of floats, which are the
// sums of the runs' sums.
#[test]
fn a_table_read_in_runs_adds_up_the_same_by_however_many_threads() {
    let _alone = alone();
    // Prices that no float holds exactly, so that it matters in what
    // order they are added.
    let (_engine, db) = new_database();
    let def = TableDef::new("lines")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("flag", Type::Text))
        .column(ColumnDef::new("price", Type::Float))
        .column(ColumnDef::new("discount", Type::Float).nullable())
        .column(ColumnDef::new("pieces", Type::Int))
        .primary_key(["id"]);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
    let mut rng = Rng::new(31);
    for id in 0..4_000i64 {
        let discount = if id % 11 == 0 { Value::Null } else { Value::Float(rng.below(11) as f64 / 100.0) };
        let row = Insert::into("lines").set("id", id).set("flag", ["A", "N", "R"][rng.below(3) as usize]).set("price", 900.0 + rng.below(1_000_000) as f64 / 97.0).set("discount", discount).set("pieces", rng.below(50) as i64);
        tx.insert(&row, None).unwrap();
    }
    tx.commit().unwrap();
    let q = Query::table("lines").planned()
        .filter(col("pieces").lt(45))
        .group_by([col("flag")])
        .select("flag", col("flag"))
        .select("n", count())
        .select("paid", sum(col("price").mul(val(1.0).sub(col("discount")))))
        .select("price", avg(col("price")))
        .select("dearest", max(col("price")))
        .select("pieces", sum(col("pieces")))
        .order_by(col("flag"));
    let (answer, by_scan) = both_ways(&db, &q, &[]);
    assert!(by_scan);
    let answer = answer.unwrap();
    let before = ANSWERED_IN_RUNS.load(Relaxed);
    let mut in_runs = Vec::new();
    for threads in [1, 2, 3, 8] {
        let _cut = Cut::by(threads);
        let mut txn = db.begin_read();
        txn.plan = true;
        in_runs.push(txn.query(&q, None).unwrap());
    }
    assert_eq!(ANSWERED_IN_RUNS.load(Relaxed) - before, 4, "the table was not read in runs");
    for (threads, cut) in [2, 3, 8].into_iter().zip(&in_runs[1..]) {
        assert_eq!(shown(&Ok(cut.clone())), shown(&Ok(in_runs[0].clone())), "by {threads} threads and by one");
    }
    assert!(same_but_for_rounding(&in_runs[0], &answer), "in runs:\n{:?}\nrow by row:\n{answer:?}", in_runs[0]);
    // The runs' sums are not the rows': or this table would show
    // nothing of how they are put together.
    assert_ne!(shown(&Ok(in_runs[0].clone())), shown(&Ok(answer.clone())), "the sums of the runs are the sums of the rows to the last bit: prices that are exact?");
    // What is counted, compared, or summed of integers is the same.
    for (cut, row) in in_runs[0].rows.iter().zip(&answer.rows) {
        assert_eq!((&cut[0], &cut[1], &cut[4], &cut[5]), (&row[0], &row[1], &row[4], &row[5]));
    }
}

// R-O26. A sum of integers says that it passed the greatest when it
// does so on its way, though what follows would bring it back: by the
// rows one by one, and so by a table's runs, each of which comes to
// less. Where it may have, the runs are not taken for an answer.
#[test]
fn a_sum_of_integers_past_the_greatest_on_its_way_is_said_so_of_a_table_read_in_runs() {
    let _alone = alone();
    // The values to sum, each with the row it is in, of 1,500: a run
    // is some hundreds of rows. And whether adding them row by row
    // passes the greatest on the way.
    let most = i64::MAX;
    let cases: [(&[(i64, i64)], bool); 6] = [
        // Past it between two runs, and back in a third.
        (&[(250, most), (750, 1), (1_250, -10)], true),
        // Never past it, though the values' sizes together are.
        (&[(250, most), (750, -most), (1_250, most)], false),
        // Past it within a run, counted from nothing, and not counted
        // from what the run before left.
        (&[(250, -5), (740, most), (760, 3)], false),
        // Past it within the first run, in a group no other run has.
        (&[(240, most), (260, 1), (1_250, -10)], true),
        (&[(240, most), (260, 1)], true),
        (&[(250, 5), (750, 6), (1_250, 7)], false),
    ];
    for (values, fails) in cases {
        let (_engine, db) = new_database();
        let def = TableDef::new("t").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("n", Type::Int)).column(ColumnDef::new("third", Type::Int)).column(ColumnDef::new("pad", Type::Text)).primary_key(["id"]);
        let mut tx = db.begin_write(WAIT, false).unwrap();
        tx.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
        for id in 0..1_500i64 {
            let n = values.iter().find(|(at, _)| *at == id).map_or(0, |(_, n)| *n);
            tx.insert(&Insert::into("t").set("id", id).set("n", n).set("third", id / 500).set("pad", "x".repeat(60)), None).unwrap();
        }
        tx.commit().unwrap();
        let small = values.iter().all(|(_, value)| value.abs() < 100);
        for grouped in [false, true] {
            let q = Query::table("t").planned().select("sum", sum(col("n"))).select("n", count());
            let q = if grouped { q.group_by([col("third")]).select("third", col("third")).order_by(col("third")) } else { q };
            // Each third of the table is a group of its own then, and
            // is added up by itself.
            let passes = |third: Option<i64>| values.iter().filter(|(at, _)| third.is_none_or(|third| at / 500 == third)).try_fold(0i64, |sum, (_, n)| sum.checked_add(*n)).is_none();
            assert_eq!(passes(None), fails, "{values:?}");
            let fails = if grouped { (0..3).any(|third| passes(Some(third))) } else { fails };
            let (answer, by_scan) = both_ways(&db, &q, &[]);
            assert_eq!((answer.is_err(), by_scan), (fails, !fails), "{values:?}, grouped: {grouped}");
            let before = ANSWERED_IN_RUNS.load(Relaxed);
            let (cut, _) = cut_ways(&db, &q, &[]);
            assert!(cut.iter().all(|cut| *cut == shown(&answer)), "{values:?}, grouped: {grouped}: in runs {cut:?}, row by row {}", shown(&answer));
            // Taken from the runs only where no sum could have passed:
            // each group's own values, where the thirds are groups.
            let could = if grouped { (0..3).any(|third| values.iter().filter(|(at, _)| at / 500 == third).map(|(_, n)| n.unsigned_abs()).sum::<u64>() > most as u64) } else { !small };
            assert_eq!(ANSWERED_IN_RUNS.load(Relaxed) - before, if could { 0 } else { 2 }, "{values:?}, grouped: {grouped}");
        }
    }
}

#[test]
fn the_scan_gives_what_the_rows_add_up_to() {
    let _alone = alone();
    let (_engine, db) = lines(3_000);
    let (answer, by_scan) = both_ways(&db, &summed(), &[]);
    assert!(by_scan, "a query of plain columns is read where its rows lie");
    // Worked out here, row by row, as the query says.
    let mut expected: Vec<(f64, f64, f64, f64, u64, i64, i32)> = vec![(0.0, 0.0, 0.0, 0.0, 0, 0, i32::MAX); 3];
    for id in 0..3_000i64 {
        if id % 100 > 89 {
            continue;
        }
        let group = &mut expected[(id % 3) as usize];
        group.0 += 1.0;
        group.1 += (id % 5) as f64;
        if id % 10 != 9 {
            let discount = (id % 4) as f64 / 4.0;
            group.2 += 2.0 * (1.0 - discount);
            group.3 += discount;
            group.4 += 1;
        }
        group.5 += id % 7;
        group.6 = group.6.min((id % 100) as i32);
    }
    let rows = answer.unwrap().rows;
    assert_eq!(rows.len(), 3);
    for (row, (flag, expected)) in rows.iter().zip(["A", "B", "C"].iter().zip(expected)) {
        let (n, quantity, paid, discounts, discounted, pieces, first) = expected;
        assert_eq!(*row, vec![Value::Text(flag.to_string()), Value::Int(n as i64), Value::Float(quantity), Value::Float(paid), Value::Float(discounts / discounted as f64), Value::Int(pieces), Value::Date(first)]);
    }
}

#[test]
fn floats_side_by_side_are_each_read_however_many_there_are() {
    let _alone = alone();
    let (_engine, db) = new_database();
    let names = ["a", "b", "c", "d", "e", "f", "g"];
    let mut def = TableDef::new("wide").column(ColumnDef::new("id", Type::Int));
    for name in names {
        def = def.column(ColumnDef::new(name, Type::Float).nullable());
    }
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::CreateTable { def: def.primary_key(["id"]), if_not_exists: false }, None).unwrap();
    for id in 0..300i64 {
        // Each column a number of its own, and now and then none.
        let row = (0..7).map(|n| if (id + n) % 11 == 0 { Value::Null } else { Value::Float((id * 10 + n) as f64) });
        tx.insert(&Insert::into("wide").columns(["id"].into_iter().chain(names)).values([Value::Int(id)].into_iter().chain(row)), None).unwrap();
    }
    tx.commit().unwrap();
    // All seven, then some of them with others between that the query
    // does not read.
    for read in [&names[..], &["a", "c", "d", "g"], &["f"], &["b", "c", "d", "e", "f"]] {
        let mut q = Query::table("wide").planned();
        for name in read {
            q = q.select(name, sum(col(name)));
        }
        let (answer, by_scan) = both_ways(&db, &q, &[]);
        assert!(by_scan, "{read:?}");
        let expected: Vec<Value> = read.iter().map(|name| names.iter().position(|n| n == name).unwrap() as i64).map(|n| Value::Float((0..300i64).filter(|id| (id + n) % 11 != 0).map(|id| (id * 10 + n) as f64).sum())).collect();
        assert_eq!(answer.unwrap().rows, vec![expected], "{read:?}");
    }
}

#[test]
fn a_query_read_as_written_is_not_scanned() {
    let _alone = alone();
    let (_engine, db) = lines(50);
    let mut txn = db.begin_read();
    let before = ANSWERED.load(Relaxed);
    txn.plan = false;
    txn.query(&summed(), None).unwrap();
    assert_eq!(ANSWERED.load(Relaxed), before, "with nothing chosen for it a query is the executor's");
    txn.plan = true;
    txn.query(&summed(), None).unwrap();
    assert_eq!(ANSWERED.load(Relaxed), before + 1);
}

#[test]
fn a_value_kept_outside_its_row_is_the_executor_s_to_read() {
    let _alone = alone();
    let (_engine, db) = lines(40);
    let long = "n".repeat(20_000);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    for id in [100, 101] {
        tx.insert(&Insert::into("lines").columns(["id", "note", "quantity", "price", "flag", "shipped"]).values([Value::Int(id), Value::Text(long.clone()), Value::Float(1.0), Value::Float(1.0), Value::Text("A".into()), Value::Date(1)]), None).unwrap();
    }
    tx.commit().unwrap();
    // The two long notes are one group: by their text, not by where
    // each is kept.
    let q = Query::table("lines").planned().filter(col("id").ge(100)).group_by([col("note")]).select("n", count()).select("note", col("note"));
    let (answer, by_scan) = both_ways(&db, &q, &[]);
    assert!(!by_scan, "a group column kept outside its row is not read where the row lies");
    assert_eq!(answer.unwrap().rows, vec![vec![Value::Int(2), Value::Text(long)]]);
    // A column before the note is read without coming to it, and one
    // after it by stepping over it.
    for (column, by) in [("id", true), ("quantity", true)] {
        let q = Query::table("lines").planned().select("n", count()).select("most", max(col(column)));
        assert_eq!(both_ways(&db, &q, &[]).1, by, "{column}");
    }
    // Whether the note is there is read from the row; nothing more is.
    let q = Query::table("lines").planned().select("n", Expr::Agg { func: AggFunc::Count, arg: Some(Box::new(col("note"))), filter: None, distinct: false });
    let (answer, by_scan) = both_ways(&db, &q, &[]);
    assert!(by_scan);
    assert_eq!(answer.unwrap().rows, vec![vec![Value::Int(2)]]);
}

#[test]
fn a_row_written_before_a_column_was_added_is_the_executor_s_to_read() {
    let _alone = alone();
    let (_engine, db) = lines(20);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::AddColumn { table: "lines".into(), column: ColumnDef::new("weight", Type::Int).default(3), if_not_exists: false }, None).unwrap();
    tx.insert(&Insert::into("lines").columns(["id", "quantity", "price", "flag", "shipped", "weight"]).values([Value::Int(50), Value::Float(1.0), Value::Float(1.0), Value::Text("A".into()), Value::Date(1), Value::Int(10)]), None).unwrap();
    tx.commit().unwrap();
    let (answer, by_scan) = both_ways(&db, &Query::table("lines").planned().select("weight", sum(col("weight"))), &[]);
    assert!(!by_scan, "the rows that have no such column are read as what the column was added with");
    assert_eq!(answer.unwrap().rows, vec![vec![Value::Int(20 * 3 + 10)]]);
    // What the rows all have is read where they lie.
    assert!(both_ways(&db, &Query::table("lines").planned().select("pieces", sum(col("pieces"))), &[]).1);
}

#[test]
fn what_a_part_of_an_entry_of_the_order_reads_is_noted_though_it_only_counts() {
    let _alone = alone();
    let (_engine, db) = lines(30);
    let before = ANSWERED.load(Relaxed);
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.watch().unwrap();
    tx.query(&summed(), None).unwrap();
    let vote = tx.watched().unwrap();
    assert_eq!(vote.read.len(), 1, "the table it read is what an earlier entry must not write: {:?}", vote.read);
    assert_eq!(ANSWERED.load(Relaxed), before);
}

// ------------------------------------------------------- what it costs

/// TPC-H's `lineitem` as far as its first and sixth queries read it,
/// with numbers drawn as the benchmark draws them: 1 to 7 lines an
/// order, quantities of 1 to 50, discounts to 0.10 and taxes to 0.08,
/// seven years of ship dates. Floats where the benchmark has decimals.
fn lineitem(db: &Arc<Database>, rows: i64) {
    let names = ["l_orderkey", "l_partkey", "l_suppkey", "l_linenumber", "l_quantity", "l_extendedprice", "l_discount", "l_tax", "l_returnflag", "l_linestatus", "l_shipdate", "l_commitdate", "l_receiptdate", "l_shipinstruct", "l_shipmode", "l_comment"];
    let types = [Type::Int, Type::Int, Type::Int, Type::Int, Type::Float, Type::Float, Type::Float, Type::Float, Type::Text, Type::Text, Type::Date, Type::Date, Type::Date, Type::Text, Type::Text, Type::Text];
    let mut def = TableDef::new("lineitem");
    for (name, ty) in names.iter().zip(types) {
        def = def.column(ColumnDef::new(name, ty));
    }
    let mut tx = db.begin_write(WAIT, false).unwrap();
    tx.ddl(&Ddl::CreateTable { def: def.primary_key(["l_orderkey", "l_linenumber"]), if_not_exists: false }, None).unwrap();
    tx.commit().unwrap();
    let mut rng = Rng::new(7);
    let (mut order, mut line, mut lines, mut ordered, mut written) = (0i64, 0i64, 0i64, 0i64, 0i64);
    while written < rows {
        let mut tx = db.begin_write(WAIT, false).unwrap();
        for _ in 0..40 {
            let mut insert = Insert::into("lineitem").columns(names);
            for _ in 0..250 {
                if line == lines {
                    order += 1 + i64::from(order % 8 == 7) * 24;
                    (line, lines, ordered) = (0, 1 + rng.below(7) as i64, 8_035 + rng.below(2_406) as i64);
                }
                line += 1;
                let quantity = 1 + rng.below(50) as i64;
                let shipped = ordered + 1 + rng.below(121) as i64;
                let received = shipped + 1 + rng.below(30) as i64;
                insert = insert.values([
                    Value::Int(order),
                    Value::Int(1 + rng.below(200_000) as i64),
                    Value::Int(1 + rng.below(10_000) as i64),
                    Value::Int(line),
                    Value::Float(quantity as f64),
                    Value::Float(((90_000 + rng.below(110_000) as i64) * quantity) as f64 / 100.0),
                    Value::Float(rng.below(11) as f64 / 100.0),
                    Value::Float(rng.below(9) as f64 / 100.0),
                    Value::Text(if received <= 9_298 { ["R", "A"][rng.below(2) as usize] } else { "N" }.into()),
                    Value::Text(if shipped > 9_298 { "O" } else { "F" }.into()),
                    Value::Date(shipped as i32),
                    Value::Date((ordered + 30 + rng.below(61) as i64) as i32),
                    Value::Date(received as i32),
                    Value::Text(["DELIVER IN PERSON", "COLLECT COD", "NONE", "TAKE BACK RETURN"][rng.below(4) as usize].into()),
                    Value::Text(["REG AIR", "AIR", "RAIL", "SHIP", "TRUCK", "MAIL", "FOB"][rng.below(7) as usize].into()),
                    Value::Text("carefully final deposits haggle furiously"[..10 + rng.below(32) as usize].into()),
                ]);
                written += 1;
            }
            tx.insert(&insert, None).unwrap();
        }
        tx.commit().unwrap();
    }
}

/// TPC-H's first query: every line shipped up to a day, by flag and
/// status, with its sums and averages.
fn pricing_summary() -> Query {
    let discounted = || col("l_extendedprice").mul(val(1).sub(col("l_discount")));
    Query::table("lineitem").planned()
        .filter(col("l_shipdate").le(Value::Date(10_471)))
        .group_by([col("l_returnflag"), col("l_linestatus")])
        .select("l_returnflag", col("l_returnflag"))
        .select("l_linestatus", col("l_linestatus"))
        .select("sum_qty", sum(col("l_quantity")))
        .select("sum_base_price", sum(col("l_extendedprice")))
        .select("sum_disc_price", sum(discounted()))
        .select("sum_charge", sum(discounted().mul(val(1).add(col("l_tax")))))
        .select("avg_qty", avg(col("l_quantity")))
        .select("avg_price", avg(col("l_extendedprice")))
        .select("avg_disc", avg(col("l_discount")))
        .select("count_order", count())
        .order_by(col("l_returnflag"))
        .order_by(col("l_linestatus"))
}

/// Its sixth: what a year's small discounts on small quantities came
/// to.
fn forecast_revenue() -> Query {
    let year = col("l_shipdate").ge(Value::Date(8_766)).and(col("l_shipdate").lt(Value::Date(9_131)));
    Query::table("lineitem").planned().filter(year.and(col("l_discount").ge(0.05)).and(col("l_discount").le(0.07)).and(col("l_quantity").lt(24))).select("revenue", sum(col("l_extendedprice").mul(col("l_discount"))))
}

/// How fast the two queries read a table of `SCAN_ROWS` lines (six
/// million, the benchmark's scale factor 1), every page in memory: by
/// the scan on one thread and on as many as the machine has cores,
/// and by the executor. The figures of `docs/PERFORMANCE.md`, "A query
/// that reads a whole table".
///
/// `cargo test --release -p hoie-database-engine --features cluster --test scan what_a_scan_costs -- --ignored --nocapture`
#[test]
#[ignore = "a measurement, not a check: it takes a minute and three gigabytes"]
fn what_a_scan_costs() {
    let _alone = alone();
    let rows: i64 = std::env::var("SCAN_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(6_000_000);
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let engine = try_open_with(&MemVfs::new(), hoie_database_engine::engine::EngineOptions { cache_bytes: 3 << 30, ..Default::default() }).unwrap();
    let db = engine.create_database("h").unwrap();
    let began = std::time::Instant::now();
    lineitem(&db, rows);
    println!("{rows} rows loaded in {:.1} s", began.elapsed().as_secs_f64());
    println!("| | The scan, one thread | The scan, {cores} threads | The executor |\n|---|---:|---:|---:|");
    for (name, q) in [("Q1", pricing_summary()), ("Q6", forecast_revenue())] {
        let mut rates = Vec::new();
        let mut answers = Vec::new();
        for (plan, threads, runs) in [(true, 1, 7), (true, cores, 7), (false, 1, 2)] {
            THREADS.store(threads, Relaxed);
            let mut txn = db.begin_read();
            txn.plan = plan;
            let (before, before_in_runs) = (ANSWERED.load(Relaxed), ANSWERED_IN_RUNS.load(Relaxed));
            // The least of the runs: the first reads the pages in.
            let least = (0..runs)
                .map(|_| {
                    let began = std::time::Instant::now();
                    answers.push(txn.query(&q, None).unwrap());
                    began.elapsed().as_secs_f64()
                })
                .fold(f64::MAX, f64::min);
            THREADS.store(0, Relaxed);
            assert_eq!(ANSWERED.load(Relaxed) - before, if plan { runs } else { 0 });
            assert_eq!(ANSWERED_IN_RUNS.load(Relaxed) - before_in_runs, if plan { runs } else { 0 }, "a table of this size is read in runs");
            rates.push(format!("{:.1}M rows/s ({:.3} s)", rows as f64 / least / 1e6, least));
        }
        // The scan's answers are one answer, by one thread or several;
        // the executor's is that but for the rounding of its sums.
        assert!(answers[..14].iter().all(|answer| *answer == answers[0]), "{name} answered differently by the scan from one time to the next");
        assert!(answers[14..].iter().all(|answer| same_but_for_rounding(answer, &answers[0])), "{name} answered differently by the scan and by the executor");
        println!("| {name} | {} | {} | {} |", rates[0], rates[1], rates[2]);
    }
}

/// Not a check that runs by itself: TPC-H's first and sixth queries
/// answered here, by the scan and by the executor, set beside DuckDB's
/// answers over the same rows (G6 of `docs/SCALING.md`). Writes the
/// table as CSV and the answers as lines of text to `TPCH_DIR`, which
/// `bench/tpch_duckdb.py` reads into DuckDB, asks the same two queries
/// in SQL, and compares with:
///
/// `TPCH_DIR=/tmp/tpch cargo test --release -p hoie-database-engine --features cluster --test scan tpch_answers_for_duckdb -- --ignored`
/// `python3 bench/tpch_duckdb.py /tmp/tpch`
#[test]
#[ignore = "writes files for a comparison with DuckDB, run by hand"]
fn tpch_answers_for_duckdb() {
    let _alone = alone();
    let dir = std::path::PathBuf::from(std::env::var("TPCH_DIR").expect("TPCH_DIR: where to write the table and the answers"));
    let rows: i64 = std::env::var("SCAN_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(600_000);
    let engine = try_open_with(&MemVfs::new(), hoie_database_engine::engine::EngineOptions { cache_bytes: 1 << 30, ..Default::default() }).unwrap();
    let db = engine.create_database("h").unwrap();
    lineitem(&db, rows);
    std::fs::create_dir_all(&dir).unwrap();
    // A value as DuckDB reads it from CSV: dates as days since 1970,
    // which the script turns back into dates.
    let text = |value: &Value| match value {
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format!("{f:?}"),
        Value::Date(d) => d.to_string(),
        Value::Text(t) => t.to_string(),
        Value::Null => String::new(),
        other => panic!("no CSV for {other:?}"),
    };
    let all = db.begin_read().query(&Query::table("lineitem").whole(), None).unwrap();
    let mut csv = all.columns.join(",") + "\n";
    for row in &all.rows {
        csv += &row.iter().map(text).collect::<Vec<_>>().join(",");
        csv.push('\n');
    }
    std::fs::write(dir.join("lineitem.csv"), csv).unwrap();
    for (name, q) in [("q1", pricing_summary()), ("q6", forecast_revenue())] {
        for plan in [true, false] {
            let mut txn = db.begin_read();
            txn.plan = plan;
            let answer = txn.query(&q, None).unwrap();
            let mut out = answer.columns.join("\t") + "\n";
            for row in &answer.rows {
                out += &row.iter().map(text).collect::<Vec<_>>().join("\t");
                out.push('\n');
            }
            std::fs::write(dir.join(format!("{name}-{}.tsv", if plan { "scan" } else { "executor" })), out).unwrap();
        }
    }
    println!("{rows} rows and the answers of Q1 and Q6 written to {}", dir.display());
}

/// PROTOTYPE: the ways to read the table, side by side.
#[test]
#[ignore = "a measurement"]
fn what_columns_cost() {
    use hoie_database_engine::columns::{LEAVES, MODE};
    let _alone = alone();
    let rows: i64 = std::env::var("SCAN_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(3_000_000);
    if let Ok(n) = std::env::var("SEG") {
        LEAVES.store(n.parse().unwrap(), Relaxed);
    }
    let engine = try_open_with(&MemVfs::new(), hoie_database_engine::engine::EngineOptions { cache_bytes: 3 << 30, ..Default::default() }).unwrap();
    let db = engine.create_database("h").unwrap();
    let began = std::time::Instant::now();
    lineitem(&db, rows);
    println!("{rows} rows loaded in {:.1} s", began.elapsed().as_secs_f64());
    let time = |what: &str, f: &dyn Fn()| {
        let began = std::time::Instant::now();
        f();
        let s = began.elapsed().as_secs_f64();
        println!("{what}: {s:.3} s, {:.2}M rows/s", rows as f64 / s / 1e6);
    };
    let txn = db.begin_read();
    txn.query(&pricing_summary(), None).unwrap();
    time("build columns", &|| txn.build_columns("lineitem", false));
    if std::env::var("OFFSETS").is_ok() {
        time("build offsets", &|| txn.build_columns("lineitem", true));
    }
    let (mut plain, mut packed) = (0, 0);
    for (i, (a, b)) in txn.column_sizes().into_iter().enumerate() {
        println!("  column {i}: {:.2} bytes a row, packed {:.2}", a as f64 / rows as f64, b as f64 / rows as f64);
        plain += a;
        packed += b;
    }
    println!("  all: {:.2} bytes a row, packed {:.2}", plain as f64 / rows as f64, packed as f64 / rows as f64);
    let modes: &[(&str, usize)] = if std::env::var("OFFSETS").is_ok() { &[("rows", 0), ("offsets", 2), ("columns", 1)] } else { &[("rows", 0), ("columns", 1)] };
    for threads in [1, 4] {
        THREADS.store(threads, Relaxed);
        for (name, q) in [("Q1", pricing_summary()), ("Q6", forecast_revenue())] {
            let mut least = vec![f64::MAX; modes.len()];
            let mut first = None;
            for _ in 0..15 {
                for ((_, mode), least) in modes.iter().zip(&mut least) {
                    MODE.store(*mode, Relaxed);
                    let began = std::time::Instant::now();
                    let answer = format!("{:?}", txn.query(&q, None).unwrap());
                    *least = least.min(began.elapsed().as_secs_f64());
                    assert_eq!(first.get_or_insert_with(|| answer.clone()), &answer);
                }
            }
            for ((mode, _), least) in modes.iter().zip(&least) {
                println!("{name}, {threads} threads, {mode}: {:.1}M rows/s", rows as f64 / least / 1e6);
            }
        }
    }
    MODE.store(0, Relaxed);
    THREADS.store(0, Relaxed);
}

/// Each way's least time of `runs`, in turn, in millions of rows a second.
fn rates(db: &Arc<Database>, rows: i64, runs: usize, before: &dyn Fn()) -> String {
    use hoie_database_engine::columns::MODE;
    let txn = db.begin_read();
    let mut line = String::new();
    for (name, q) in [("Q1", pricing_summary()), ("Q6", forecast_revenue())] {
        let mut least = [f64::MAX; 2];
        let mut answers = Vec::new();
        for _ in 0..runs {
            for (mode, least) in least.iter_mut().enumerate() {
                MODE.store(mode, Relaxed);
                before();
                let began = std::time::Instant::now();
                answers.push(txn.query(&q, None).unwrap());
                *least = least.min(began.elapsed().as_secs_f64());
            }
        }
        assert!(answers.iter().all(|a| *a == answers[0]));
        line += &format!("{name} rows {:.1}M columns {:.1}M; ", rows as f64 / least[0] / 1e6, rows as f64 / least[1] / 1e6);
    }
    MODE.store(0, Relaxed);
    line
}

/// PROTOTYPE: what writes cost beside columns, and what they leave of them.
#[test]
#[ignore = "a measurement"]
fn what_columns_cost_writes() {
    let _alone = alone();
    let rows = 1_000_000;
    let make = || {
        let engine = try_open_with(&MemVfs::new(), hoie_database_engine::engine::EngineOptions { cache_bytes: 1 << 30, ..Default::default() }).unwrap();
        let db = engine.create_database("h").unwrap();
        lineitem(&db, rows);
        (engine, db)
    };
    let (without, with) = (make(), make());
    let keys: Vec<Vec<Value>> = with.1.begin_read().query(&Query::table("lineitem").whole().select("k", col("l_orderkey")).select("n", col("l_linenumber")), None).unwrap().rows.into_iter().map(|row| row.to_vec()).collect();
    with.1.begin_read().build_columns("lineitem", false);
    THREADS.store(1, Relaxed);
    println!("untouched: {}", rates(&with.1, rows, 7, &|| {}));
    let mut rng = Rng::new(5);
    let mut done = 0;
    let mut spent = [0.0; 2];
    for upto in [200, 1_000, 5_000, 20_000, 60_000] {
        while done < upto {
            let some: Vec<usize> = (0..200).map(|_| rng.below(rows as u64) as usize).collect();
            for n in if done % 400 == 0 { [0, 1] } else { [1, 0] } {
                let db = &[&without, &with][n].1;
                let began = std::time::Instant::now();
                for few in some.chunks(10) {
                    let mut tx = db.begin_write(WAIT, false).unwrap();
                    for k in few {
                        tx.update(&Update::table("lineitem").key(keys[*k].clone()).set("l_quantity", 7.0), None).unwrap();
                    }
                    tx.commit().unwrap();
                }
                spent[n] += began.elapsed().as_secs_f64();
            }
            done += 200;
        }
        println!("{done} rows at random changed: {}", rates(&with.1, rows, 5, &|| {}));
    }
    println!("updates a second: without {:.0}, with {:.0}", done as f64 / spent[0], done as f64 / spent[1]);
    let mut spent = [0.0; 2];
    for round in 0..80i64 {
        // Each goes first every other time.
        for n in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let db = &[&without, &with][n].1;
            let began = std::time::Instant::now();
            let mut tx = db.begin_write(WAIT, false).unwrap();
            for part in 0..10 {
                let mut insert = Insert::into("lineitem").columns(["l_orderkey", "l_partkey", "l_suppkey", "l_linenumber", "l_quantity", "l_extendedprice", "l_discount", "l_tax", "l_returnflag", "l_linestatus", "l_shipdate", "l_commitdate", "l_receiptdate", "l_shipinstruct", "l_shipmode", "l_comment"]);
                for k in 0..250i64 {
                    insert = insert.values([Value::Int(1 << 30 | (round * 2500 + part * 250 + k)), Value::Int(k), Value::Int(k), Value::Int(1), Value::Float(1.0), Value::Float(2.5), Value::Float(0.05), Value::Float(0.01), Value::Text("N".into()), Value::Text("O".into()), Value::Date(9_000), Value::Date(9_010), Value::Date(9_020), Value::Text("NONE".into()), Value::Text("RAIL".into()), Value::Text("carefully final deposits".into())]);
                }
                tx.insert(&insert, None).unwrap();
            }
            tx.commit().unwrap();
            spent[n] += began.elapsed().as_secs_f64();
        }
    }
    println!("rows appended a second: without {:.0}, with {:.0}", 200_000.0 / spent[0], 200_000.0 / spent[1]);
    println!("a fifth appended: {}", rates(&with.1, rows + 200_000, 5, &|| {}));
    for round in 0..2 {
        let mut looked = [0.0; 2];
        for (n, (_, db)) in [&without, &with].into_iter().enumerate() {
            let began = std::time::Instant::now();
            let mut rng = Rng::new(9 + round);
            for _ in 0..100_000 {
                let k = &keys[rng.below(rows as u64) as usize];
                db.begin_read().query(&Query::table("lineitem").key(k.clone()), None).unwrap();
            }
            looked[n] = 100_000.0 / began.elapsed().as_secs_f64();
        }
        println!("rows read by key a second: without {:.0}, with {:.0}", looked[0], looked[1]);
    }
    THREADS.store(0, Relaxed);
}

/// PROTOTYPE: a table larger than the page cache, on the disk of `COLUMNS_DIR`.
#[test]
#[ignore = "a measurement"]
fn what_columns_cost_from_disk() {
    let _alone = alone();
    let rows = 3_000_000;
    let dir = std::path::PathBuf::from(std::env::var("COLUMNS_DIR").unwrap()).join(format!("scan-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let options = hoie_database_engine::engine::EngineOptions { cache_bytes: 16 << 20, ..Default::default() };
    let engine = Engine::open_with(Arc::new(hoie_database_engine::vfs::DiskVfs), &dir, options, None).unwrap();
    let db = engine.create_database("h").unwrap();
    lineitem(&db, rows);
    db.checkpoint().unwrap();
    let txn = db.begin_read();
    let began = std::time::Instant::now();
    txn.build_columns("lineitem", false);
    println!("columns made in {:.2} s: {} MB beside a data file of {} MB", began.elapsed().as_secs_f64(), txn.kept_columns().stored() >> 20, std::fs::metadata(dir.join("h.db")).map_or(0, |m| m.len() >> 20));
    for threads in [1, 4] {
        THREADS.store(threads, Relaxed);
        println!("{threads} threads, the system's cache: {}", rates(&db, rows, 3, &|| {}));
        println!("{threads} threads, the disk: {}", rates(&db, rows, 2, &|| {
            txn.kept_columns().cold();
            std::fs::write("/proc/sys/vm/drop_caches", "3").unwrap();
        }));
    }
    THREADS.store(0, Relaxed);
    drop((txn, db, engine));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// PROTOTYPE: appends, the median round of each, beside a table that has
/// columns and (`CONTROL`) beside one that does not either.
#[test]
#[ignore = "a measurement"]
fn what_columns_cost_appends() {
    let _alone = alone();
    let make = || {
        let engine = try_open_with(&MemVfs::new(), hoie_database_engine::engine::EngineOptions { cache_bytes: 1 << 30, ..Default::default() }).unwrap();
        let db = engine.create_database("h").unwrap();
        lineitem(&db, 500_000);
        (engine, db)
    };
    let control = std::env::var_os("CONTROL").is_some();
    let both = [make(), make()];
    if !control {
        both[1].1.begin_read().build_columns("lineitem", false);
    }
    let mut spent = [Vec::new(), Vec::new()];
    for round in 0..300i64 {
        for n in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
            let inserts: Vec<Insert> = (0..10)
                .map(|part| {
                    (0..250i64).fold(Insert::into("lineitem").columns(["l_orderkey", "l_partkey", "l_suppkey", "l_linenumber", "l_quantity", "l_extendedprice", "l_discount", "l_tax", "l_returnflag", "l_linestatus", "l_shipdate", "l_commitdate", "l_receiptdate", "l_shipinstruct", "l_shipmode", "l_comment"]), |insert, k| {
                        insert.values([Value::Int((1 << 30) + round * 2500 + part * 250 + k), Value::Int(k), Value::Int(k), Value::Int(1), Value::Float(1.0), Value::Float(2.5), Value::Float(0.05), Value::Float(0.01), Value::Text("N".into()), Value::Text("O".into()), Value::Date(9_000), Value::Date(9_010), Value::Date(9_020), Value::Text("NONE".into()), Value::Text("RAIL".into()), Value::Text("carefully final deposits".into())])
                    })
                })
                .collect();
            let began = std::time::Instant::now();
            let mut tx = both[n].1.begin_write(WAIT, false).unwrap();
            for insert in &inserts {
                tx.insert(insert, None).unwrap();
            }
            tx.commit().unwrap();
            spent[n].push(began.elapsed().as_secs_f64());
        }
    }
    let [a, b] = spent.map(|mut s| {
        s.sort_by(f64::total_cmp);
        2500.0 / s[s.len() / 2]
    });
    println!("{}: rows appended a second, the median round: without {a:.0}, {} {b:.0}", if control { "control" } else { "columns" }, if control { "without" } else { "with" });
}
