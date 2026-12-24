//! TPC-C at its standard mix, against this server, the cluster's
//! router in front of it, Postgres and CockroachDB, and its consistency
//! conditions checked after each run.
//!
//! ```text
//! ./target/release/bench-standard --tpcc --only ours,postgres
//! BENCH_TPCC_WAREHOUSES=8 BENCH_TPCC_SECONDS=120 ./target/release/bench-standard --tpcc --only cluster --cluster-binary target/release/database-cluster
//! ```
//!
//! The data, the five transactions and the mix are those of the TPC's
//! "TPC Benchmark C Standard Specification", revision 5.11, with what
//! every benchmark that runs it without its terminals leaves out: no
//! keying or thinking time, so each terminal sends its next transaction
//! once the last is answered, and the throughput is not held to 12.86
//! New-Orders a minute a warehouse. Each terminal has a home warehouse,
//! as the specification's do. Delivery is run as it comes, not queued.
//!
//! Each transaction is written the way an application of each server
//! would write it, one request per statement. On this server it is
//! `Client::transaction`, which may run it again after a conflict; the
//! two that only read are `Client::read`. On Postgres it is `BEGIN` at
//! its default, read committed, with `FOR UPDATE` on the rows a
//! transaction reads and then writes, as the specification's own
//! example does; on CockroachDB the same statements, serializable as it
//! always is, run again when it refuses one with `40001` as its
//! documentation asks. The order lines of a New-Order are taken in the
//! order of their items, so that two never wait on each other in
//! Postgres.
//!
//! The figures are New-Orders a minute (tpmC), every transaction a
//! minute, and New-Orders a minute for each core the server kept busy:
//! its CPU time over the run, divided by the run's length.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use database_client::*;

use crate::mysql::{MyConn, MyError, P};
use crate::{PgConn, Target};

/// Whether the target is a sharded database: its tables are then split
/// by warehouse, the items copied to every shard, and a New-Order with
/// a line another warehouse supplies is not sent as a batch.
pub static SHARDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// How many warehouses: `BENCH_TPCC_WAREHOUSES`, 4 unless set.
pub fn warehouses() -> i64 {
    std::env::var("BENCH_TPCC_WAREHOUSES").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(4)
}

/// How long the mix runs: `BENCH_TPCC_SECONDS`, 60 unless set.
pub fn seconds() -> u64 {
    std::env::var("BENCH_TPCC_SECONDS").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(60)
}

const ITEMS: i64 = 100_000;
const DISTRICTS: i64 = 10;
const CUSTOMERS: i64 = 3_000;
/// The orders each district starts with; the last 900 are not delivered.
const ORDERS: i64 = 3_000;
const FIRST_NEW_ORDER: i64 = 2_101;

/// The constants of NURand (2.1.6): for the load's last names, and for
/// the run's. Their difference is 66, which 2.1.6.1 allows.
const C_LAST_LOAD: i64 = 157;
const C_LAST_RUN: i64 = 223;
const C_ID: i64 = 259;
const C_ITEM: i64 = 7_911;

// ---------------------------------------------------------- randomness

/// A generator of the numbers and strings of 4.3.2.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(crate::mix(seed))
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        crate::mix(self.0)
    }

    /// A whole number from `low` to `high`, both included.
    pub fn range(&mut self, low: i64, high: i64) -> i64 {
        low + (self.next() % (high - low + 1) as u64) as i64
    }

    /// NURand(A, x, y) of 2.1.6, with its constant `c`.
    fn nurand(&mut self, a: i64, x: i64, y: i64, c: i64) -> i64 {
        (((self.range(0, a) | self.range(x, y)) + c) % (y - x + 1)) + x
    }

    /// A random a-string (4.3.2.2): letters and digits, of a length from
    /// `low` to `high`.
    pub fn letters(&mut self, low: i64, high: i64) -> String {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let n = self.range(low, high);
        (0..n).map(|_| ALPHABET[(self.next() % ALPHABET.len() as u64) as usize] as char).collect()
    }

    fn digits(&mut self, n: i64) -> String {
        (0..n).map(|_| (b'0' + (self.next() % 10) as u8) as char).collect()
    }

    fn zip(&mut self) -> String {
        format!("{}11111", self.digits(4))
    }

    /// The data of an item or a stock row: one in ten holds "ORIGINAL".
    fn data(&mut self) -> String {
        let mut data = self.letters(26, 50);
        if self.range(1, 10) == 1 {
            let at = self.range(0, data.len() as i64 - 8) as usize;
            data.replace_range(at..at + 8, "ORIGINAL");
        }
        data
    }
}

/// The last name made of the three syllables of `n`'s digits (4.3.2.3).
fn last_name(n: i64) -> String {
    const SYLLABLES: [&str; 10] = ["BAR", "OUGHT", "ABLE", "PRI", "PRES", "ESE", "ANTI", "CALLY", "ATION", "EING"];
    format!("{}{}{}", SYLLABLES[(n / 100) as usize], SYLLABLES[(n / 10 % 10) as usize], SYLLABLES[(n % 10) as usize])
}

// -------------------------------------------------------------- tables

/// What a column holds.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Int,
    /// An exact number of this precision and scale.
    Money(u8, u8),
    Text,
    Time,
    IntOrNull,
    TimeOrNull,
    /// A random id the server makes: the history's key, which the
    /// specification leaves without one.
    Id,
}

struct Table {
    name: &'static str,
    columns: &'static [(&'static str, Kind)],
    key: &'static [&'static str],
    /// An index besides the key: its name and columns, a column marked
    /// `-` stored descending.
    index: Option<(&'static str, &'static [&'static str])>,
}

impl Table {
    /// The columns a row is loaded with: all but the one the server makes.
    fn loaded(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.columns.iter().filter(|(_, kind)| *kind != Kind::Id).map(|(name, _)| *name)
    }

    fn kind(&self, column: &str) -> Kind {
        self.columns.iter().find(|(name, _)| *name == column).map(|(_, kind)| *kind).unwrap_or_else(|| panic!("{}.{column}", self.name))
    }
}

use Kind::*;

const WAREHOUSE: Table = Table {
    name: "warehouse",
    columns: &[("w_id", Int), ("w_name", Text), ("w_street_1", Text), ("w_street_2", Text), ("w_city", Text), ("w_state", Text), ("w_zip", Text), ("w_tax", Money(4, 4)), ("w_ytd", Money(12, 2))],
    key: &["w_id"],
    index: None,
};
const DISTRICT: Table = Table {
    name: "district",
    columns: &[
        ("d_w_id", Int),
        ("d_id", Int),
        ("d_name", Text),
        ("d_street_1", Text),
        ("d_street_2", Text),
        ("d_city", Text),
        ("d_state", Text),
        ("d_zip", Text),
        ("d_tax", Money(4, 4)),
        ("d_ytd", Money(12, 2)),
        ("d_next_o_id", Int),
    ],
    key: &["d_w_id", "d_id"],
    index: None,
};
const CUSTOMER: Table = Table {
    name: "customer",
    columns: &[
        ("c_w_id", Int),
        ("c_d_id", Int),
        ("c_id", Int),
        ("c_first", Text),
        ("c_middle", Text),
        ("c_last", Text),
        ("c_street_1", Text),
        ("c_street_2", Text),
        ("c_city", Text),
        ("c_state", Text),
        ("c_zip", Text),
        ("c_phone", Text),
        ("c_since", Time),
        ("c_credit", Text),
        ("c_credit_lim", Money(12, 2)),
        ("c_discount", Money(4, 4)),
        ("c_balance", Money(12, 2)),
        ("c_ytd_payment", Money(12, 2)),
        ("c_payment_cnt", Int),
        ("c_delivery_cnt", Int),
        ("c_data", Text),
    ],
    key: &["c_w_id", "c_d_id", "c_id"],
    index: Some(("customer_name", &["c_w_id", "c_d_id", "c_last", "c_first"])),
};
const HISTORY: Table = Table {
    name: "history",
    columns: &[("h_w_id", Int), ("h_id", Id), ("h_d_id", Int), ("h_c_w_id", Int), ("h_c_d_id", Int), ("h_c_id", Int), ("h_date", Time), ("h_amount", Money(6, 2)), ("h_data", Text)],
    key: &["h_w_id", "h_id"],
    index: None,
};
const NEW_ORDER: Table = Table { name: "new_order", columns: &[("no_w_id", Int), ("no_d_id", Int), ("no_o_id", Int)], key: &["no_w_id", "no_d_id", "no_o_id"], index: None };
const ORDER: Table = Table {
    name: "orders",
    columns: &[("o_w_id", Int), ("o_d_id", Int), ("o_id", Int), ("o_c_id", Int), ("o_entry_d", Time), ("o_carrier_id", IntOrNull), ("o_ol_cnt", Int), ("o_all_local", Int)],
    key: &["o_w_id", "o_d_id", "o_id"],
    index: Some(("orders_customer", &["o_w_id", "o_d_id", "o_c_id", "-o_id"])),
};
const ORDER_LINE: Table = Table {
    name: "order_line",
    columns: &[
        ("ol_w_id", Int),
        ("ol_d_id", Int),
        ("ol_o_id", Int),
        ("ol_number", Int),
        ("ol_i_id", Int),
        ("ol_supply_w_id", Int),
        ("ol_delivery_d", TimeOrNull),
        ("ol_quantity", Int),
        ("ol_amount", Money(6, 2)),
        ("ol_dist_info", Text),
    ],
    key: &["ol_w_id", "ol_d_id", "ol_o_id", "ol_number"],
    index: None,
};
const ITEM: Table = Table { name: "item", columns: &[("i_id", Int), ("i_im_id", Int), ("i_name", Text), ("i_price", Money(5, 2)), ("i_data", Text)], key: &["i_id"], index: None };
const STOCK: Table = Table {
    name: "stock",
    columns: &[
        ("s_w_id", Int),
        ("s_i_id", Int),
        ("s_quantity", Int),
        ("s_dist_01", Text),
        ("s_dist_02", Text),
        ("s_dist_03", Text),
        ("s_dist_04", Text),
        ("s_dist_05", Text),
        ("s_dist_06", Text),
        ("s_dist_07", Text),
        ("s_dist_08", Text),
        ("s_dist_09", Text),
        ("s_dist_10", Text),
        ("s_ytd", Int),
        ("s_order_cnt", Int),
        ("s_remote_cnt", Int),
        ("s_data", Text),
    ],
    key: &["s_w_id", "s_i_id"],
    index: None,
};

const TABLES: [&Table; 9] = [&WAREHOUSE, &DISTRICT, &CUSTOMER, &HISTORY, &NEW_ORDER, &ORDER, &ORDER_LINE, &ITEM, &STOCK];

/// The tables, made on this server.
pub async fn create_ours(db: &Client) -> DbResult<()> {
    for table in TABLES {
        let mut def = TableDef::new(table.name);
        for (name, kind) in table.columns {
            let column = match kind {
                Int => ColumnDef::new(name, Type::Int),
                Money(precision, scale) => ColumnDef::new(name, Type::decimal(*precision, *scale)),
                Text => ColumnDef::new(name, Type::Text),
                Time => ColumnDef::new(name, Type::Timestamp),
                IntOrNull => ColumnDef::new(name, Type::Int).nullable(),
                TimeOrNull => ColumnDef::new(name, Type::Timestamp).nullable(),
                Id => ColumnDef::new(name, Type::Uuid).default_random_uuid(),
            };
            def = def.column(column);
        }
        def = def.primary_key(table.key.iter().copied());
        if let Some((name, columns)) = table.index {
            let mut index = IndexDef::new(name);
            for column in columns {
                index = match column.strip_prefix('-') {
                    Some(column) => index.on_desc(column),
                    None => index.on([*column]),
                };
            }
            def = def.index(index);
        }
        #[cfg(feature = "cluster")]
        if SHARDED.load(Ordering::Relaxed) {
            // Split by warehouse, which every table but the items'
            // begins its key with; the items are every warehouse's.
            match table.name {
                "item" => db.create_reference_table(def).await?,
                _ => db.create_sharded_table(def, [table.key[0]]).await?,
            }
            continue;
        }
        db.create_table(def).await?;
    }
    Ok(())
}

/// The same tables in SQL, for Postgres and CockroachDB.
fn sql_schema() -> Vec<String> {
    let mut statements = Vec::new();
    for table in TABLES {
        let columns: Vec<String> = table
            .columns
            .iter()
            .map(|(name, kind)| match kind {
                Int => format!("{name} int8 NOT NULL"),
                Money(precision, scale) => format!("{name} numeric({precision},{scale}) NOT NULL"),
                Text => format!("{name} text NOT NULL"),
                Time => format!("{name} timestamptz NOT NULL"),
                IntOrNull => format!("{name} int8"),
                TimeOrNull => format!("{name} timestamptz"),
                Id => format!("{name} uuid NOT NULL DEFAULT gen_random_uuid()"),
            })
            .collect();
        statements.push(format!("CREATE TABLE {} ({}, PRIMARY KEY ({}))", table.name, columns.join(", "), table.key.join(", ")));
        if let Some((name, columns)) = table.index {
            let columns: Vec<String> = columns.iter().map(|c| c.strip_prefix('-').map_or(c.to_string(), |c| format!("{c} DESC"))).collect();
            statements.push(format!("CREATE INDEX {name} ON {} ({})", table.name, columns.join(", ")));
        }
    }
    statements
}

/// The tables, as a server that speaks MySQL's protocol takes them: text
/// is a `varchar`, short where an index holds it, and the history's id is a number the
/// server counts, which needs a key of its own.
fn my_schema() -> Vec<String> {
    let mut statements = Vec::new();
    for table in TABLES {
        let columns: Vec<String> = table
            .columns
            .iter()
            .map(|(name, kind)| match kind {
                Int => format!("{name} bigint NOT NULL"),
                Money(precision, scale) => format!("{name} decimal({precision},{scale}) NOT NULL"),
                // An index's key is at most 3,072 bytes, a character four.
                Text if table.index.is_some_and(|(_, columns)| columns.contains(name)) => format!("{name} varchar(64) NOT NULL"),
                Text => format!("{name} varchar(500) NOT NULL"),
                Time => format!("{name} datetime(6) NOT NULL"),
                IntOrNull => format!("{name} bigint"),
                TimeOrNull => format!("{name} datetime(6)"),
                Id => format!("{name} bigint NOT NULL AUTO_INCREMENT"),
            })
            .collect();
        let mut keys = vec![format!("PRIMARY KEY ({})", table.key.join(", "))];
        keys.extend(table.columns.iter().filter(|(_, kind)| matches!(kind, Id)).map(|(name, _)| format!("KEY ({name})")));
        statements.push(format!("CREATE TABLE {} ({}, {})", table.name, columns.join(", "), keys.join(", ")));
        if let Some((name, columns)) = table.index {
            let columns: Vec<String> = columns.iter().map(|c| c.strip_prefix('-').map_or(c.to_string(), |c| format!("{c} DESC"))).collect();
            statements.push(format!("CREATE INDEX {name} ON {} ({})", table.name, columns.join(", ")));
        }
    }
    statements
}

// ---------------------------------------------------------------- load

/// A value of a row to load.
#[derive(Clone, Debug)]
enum F {
    I(i64),
    /// A number of `scale` decimal places, as its digits.
    D(i64, u8),
    S(String),
    /// The time of the load: the server's clock.
    Now,
    Null,
}

impl F {
    fn expr(&self) -> Expr {
        match self {
            F::I(n) => val(*n),
            F::D(digits, scale) => val(Decimal::new(*digits as i128, *scale)),
            F::S(s) => val(s.as_str()),
            F::Now => now(),
            F::Null => val(Value::Null),
        }
    }

    fn sql(&self) -> String {
        match self {
            F::I(n) => n.to_string(),
            F::D(digits, scale) => Decimal::new(*digits as i128, *scale).to_string(),
            // Letters and digits alone: nothing to escape.
            F::S(s) => format!("'{s}'"),
            F::Now => "now()".to_string(),
            F::Null => "NULL".to_string(),
        }
    }
}

fn address(rng: &mut Rng) -> [F; 5] {
    [F::S(rng.letters(10, 20)), F::S(rng.letters(10, 20)), F::S(rng.letters(10, 20)), F::S(rng.letters(2, 2).to_uppercase()), F::S(rng.zip())]
}

/// The rows of `table` in warehouse `w` (and for `item`, which is not of
/// one, all of them), in parts of a few hundred, as 4.3.3.1 makes them.
fn rows(table: &Table, w: i64, mut part: impl FnMut(Vec<Vec<F>>)) {
    const PART: usize = 500;
    let mut rng = Rng::new((w as u64) << 8 | TABLES.iter().position(|t| t.name == table.name).unwrap() as u64);
    let mut rows = Vec::with_capacity(PART);
    let mut push = |row: Vec<F>, rows: &mut Vec<Vec<F>>| {
        rows.push(row);
        if rows.len() == PART {
            part(std::mem::take(rows));
        }
    };
    match table.name {
        "item" => {
            for i in 1..=ITEMS {
                let row = vec![F::I(i), F::I(rng.range(1, 10_000)), F::S(rng.letters(14, 24)), F::D(rng.range(100, 10_000), 2), F::S(rng.data())];
                push(row, &mut rows);
            }
        }
        "warehouse" => {
            let mut row = vec![F::I(w), F::S(rng.letters(6, 10))];
            row.extend(address(&mut rng));
            row.extend([F::D(rng.range(0, 2_000), 4), F::D(30_000_000, 2)]);
            push(row, &mut rows);
        }
        "district" => {
            for d in 1..=DISTRICTS {
                let mut row = vec![F::I(w), F::I(d), F::S(rng.letters(6, 10))];
                row.extend(address(&mut rng));
                row.extend([F::D(rng.range(0, 2_000), 4), F::D(3_000_000, 2), F::I(ORDERS + 1)]);
                push(row, &mut rows);
            }
        }
        "customer" => {
            for d in 1..=DISTRICTS {
                for c in 1..=CUSTOMERS {
                    let last = if c <= 1_000 { last_name(c - 1) } else { last_name(rng.nurand(255, 0, 999, C_LAST_LOAD)) };
                    let mut row = vec![F::I(w), F::I(d), F::I(c), F::S(rng.letters(8, 16)), F::S("OE".into()), F::S(last)];
                    row.extend(address(&mut rng));
                    row.extend([
                        F::S(rng.digits(16)),
                        F::Now,
                        F::S(if rng.range(1, 10) == 1 { "BC" } else { "GC" }.into()),
                        F::D(5_000_000, 2),
                        F::D(rng.range(0, 5_000), 4),
                        F::D(-1_000, 2),
                        F::D(1_000, 2),
                        F::I(1),
                        F::I(0),
                        F::S(rng.letters(300, 500)),
                    ]);
                    push(row, &mut rows);
                }
            }
        }
        "history" => {
            for d in 1..=DISTRICTS {
                for c in 1..=CUSTOMERS {
                    let row = vec![F::I(w), F::I(d), F::I(w), F::I(d), F::I(c), F::Now, F::D(1_000, 2), F::S(rng.letters(12, 24))];
                    push(row, &mut rows);
                }
            }
        }
        "new_order" => {
            for d in 1..=DISTRICTS {
                for o in FIRST_NEW_ORDER..=ORDERS {
                    push(vec![F::I(w), F::I(d), F::I(o)], &mut rows);
                }
            }
        }
        "orders" | "order_line" => {
            // Both from one sequence, so that each order's count of lines
            // is the count its lines are made with.
            let mut rng = Rng::new((w as u64) << 8 | 0xFF);
            for d in 1..=DISTRICTS {
                let mut customers: Vec<i64> = (1..=CUSTOMERS).collect();
                for i in (1..customers.len()).rev() {
                    customers.swap(i, rng.range(0, i as i64) as usize);
                }
                for o in 1..=ORDERS {
                    let lines = rng.range(5, 15);
                    let delivered = o < FIRST_NEW_ORDER;
                    let carrier = rng.range(1, 10);
                    if table.name == "orders" {
                        let row = vec![F::I(w), F::I(d), F::I(o), F::I(customers[o as usize - 1]), F::Now, if delivered { F::I(carrier) } else { F::Null }, F::I(lines), F::I(1)];
                        push(row, &mut rows);
                    }
                    for n in 1..=lines {
                        let (item, amount, dist) = (rng.range(1, ITEMS), rng.range(1, 999_999), rng.letters(24, 24));
                        if table.name == "order_line" {
                            let row = vec![
                                F::I(w),
                                F::I(d),
                                F::I(o),
                                F::I(n),
                                F::I(item),
                                F::I(w),
                                if delivered { F::Now } else { F::Null },
                                F::I(5),
                                F::D(if delivered { 0 } else { amount }, 2),
                                F::S(dist),
                            ];
                            push(row, &mut rows);
                        }
                    }
                }
            }
        }
        "stock" => {
            for i in 1..=ITEMS {
                let mut row = vec![F::I(w), F::I(i), F::I(rng.range(10, 100))];
                row.extend((0..10).map(|_| F::S(rng.letters(24, 24))));
                row.extend([F::I(0), F::I(0), F::I(0), F::S(rng.data())]);
                push(row, &mut rows);
            }
        }
        other => unreachable!("{other}"),
    }
    if !rows.is_empty() {
        part(rows);
    }
}

async fn insert(target: &Target, worker: usize, table: &Table, rows: Vec<Vec<F>>) {
    match target {
        Target::Ours(db) => {
            let mut insert = Insert::into(table.name).columns(table.loaded());
            for row in &rows {
                insert = insert.values(row.iter().map(F::expr));
            }
            db.insert(insert).await.unwrap_or_else(|e| panic!("loading {}: {e}", table.name));
        }
        Target::Pg(_) | Target::My(_) => {
            let values: Vec<String> = rows.iter().map(|row| format!("({})", row.iter().map(F::sql).collect::<Vec<_>>().join(","))).collect();
            let sql = format!("INSERT INTO {} ({}) VALUES {}", table.name, table.loaded().collect::<Vec<_>>().join(","), values.join(","));
            match target {
                Target::Pg(_) => target.pg(worker).batch_execute(&sql).await.unwrap_or_else(|e| panic!("loading {}: {e}", table.name)),
                _ => target.my(worker).batch_execute(&sql).await.unwrap_or_else(|e| panic!("loading {}: {e}", table.name)),
            }
        }
    }
}

/// Makes the tables and loads `warehouses` of them, a task for each
/// warehouse and one for the items.
pub async fn load(target: &Target, warehouses: i64) {
    match target {
        Target::Ours(db) => create_ours(db).await.expect("the tables"),
        Target::Pg(_) => {
            for statement in sql_schema() {
                target.pg(0).batch_execute(&statement).await.unwrap_or_else(|e| panic!("{statement}: {e}"));
            }
        }
        Target::My(_) => {
            for statement in my_schema() {
                target.my(0).batch_execute(&statement).await.unwrap_or_else(|e| panic!("{statement}: {e}"));
            }
        }
    }
    let mut tasks = Vec::new();
    for w in 0..=warehouses {
        let target = target.clone();
        tasks.push(tokio::spawn(async move {
            let tables: &[&Table] = if w == 0 { &[&ITEM] } else { &[&WAREHOUSE, &DISTRICT, &CUSTOMER, &HISTORY, &ORDER, &ORDER_LINE, &NEW_ORDER, &STOCK] };
            for table in tables {
                let (send, mut receive) = tokio::sync::mpsc::channel(2);
                let made = tokio::task::spawn_blocking(move || rows(table, w, |part| send.blocking_send(part).expect("the loader")));
                while let Some(part) = receive.recv().await {
                    insert(&target, w as usize, table, part).await;
                }
                made.await.unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
}

// -------------------------------------------------------- transactions

/// The five transactions, in the order the report gives them.
pub const KINDS: [&str; 5] = ["New-Order", "Payment", "Order-Status", "Delivery", "Stock-Level"];

/// Which transaction a terminal sends next: 45% New-Order, 43% Payment,
/// and 4% each of the rest, the least the specification allows them
/// (5.2.3).
fn kind(rng: &mut Rng) -> usize {
    match rng.range(1, 100) {
        1..=45 => 0,
        46..=88 => 1,
        89..=92 => 2,
        93..=96 => 3,
        _ => 4,
    }
}

/// An order line of a New-Order: item, supplying warehouse, quantity.
#[derive(Clone, Copy)]
struct Line {
    item: i64,
    supply: i64,
    quantity: i64,
}

/// A customer chosen by number, or by last name (2.5.1.2, 2.6.1.2).
#[derive(Clone)]
enum Customer {
    Id(i64),
    Last(String),
}

fn customer(rng: &mut Rng) -> Customer {
    if rng.range(1, 100) <= 60 {
        Customer::Last(last_name(rng.nurand(255, 0, 999, C_LAST_RUN)))
    } else {
        Customer::Id(rng.nurand(1023, 1, CUSTOMERS, C_ID))
    }
}

/// A warehouse other than `w`, where there is one.
fn remote(rng: &mut Rng, w: i64, warehouses: i64) -> i64 {
    if warehouses == 1 {
        return w;
    }
    let other = rng.range(1, warehouses - 1);
    if other >= w { other + 1 } else { other }
}

/// What a transaction came to.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Outcome {
    Committed,
    /// A New-Order with an item that does not exist, rolled back as
    /// 2.4.2.3 requires: counted, as 5.4.2 counts it.
    RolledBack,
}

/// Why `work` of a transaction stopped: the server's error, or the
/// rollback a New-Order of an unused item asks for.
enum Abort {
    Db(DbError),
    Rollback,
}

impl From<DbError> for Abort {
    fn from(e: DbError) -> Abort {
        Abort::Db(e)
    }
}

/// This server's statements, each prepared once.
struct Ours {
    w_tax: Prepared,
    d_next: Prepared,
    c_new: Prepared,
    o_ins: Prepared,
    no_ins: Prepared,
    item: Prepared,
    /// The stock of an item, with the text of each district's order lines.
    stock: Vec<Prepared>,
    s_upd: Prepared,
    ol_ins: Prepared,
    w_pay: Prepared,
    d_pay: Prepared,
    c_by_name: Prepared,
    c_pay: Prepared,
    c_upd: Prepared,
    c_upd_bc: Prepared,
    h_ins: Prepared,
    c_os: Prepared,
    o_last: Prepared,
    ol_os: Prepared,
    no_oldest: Prepared,
    no_del: Prepared,
    o_carrier: Prepared,
    ol_deliver: Prepared,
    c_deliver: Prepared,
    d_next_sl: Prepared,
    low_stock: Prepared,
}

fn ours() -> &'static Ours {
    static OURS: std::sync::OnceLock<Ours> = std::sync::OnceLock::new();
    OURS.get_or_init(|| {
        let p = param;
        Ours {
            w_tax: Prepared::new(Query::table("warehouse").key([p(0)]).columns(["w_tax"])),
            d_next: Prepared::new(Update::table("district").key([p(0), p(1)]).set("d_next_o_id", col("d_next_o_id") + 1).returning(["d_tax", "d_next_o_id"])),
            c_new: Prepared::new(Query::table("customer").key([p(0), p(1), p(2)]).columns(["c_discount", "c_last", "c_credit"])),
            o_ins: Prepared::new(
                Insert::into("orders").columns(["o_w_id", "o_d_id", "o_id", "o_c_id", "o_entry_d", "o_carrier_id", "o_ol_cnt", "o_all_local"]).values([p(0), p(1), p(2), p(3), now(), val(Value::Null), p(4), p(5)]),
            ),
            no_ins: Prepared::new(Insert::into("new_order").columns(["no_w_id", "no_d_id", "no_o_id"]).values([p(0), p(1), p(2)])),
            item: Prepared::new(Query::table("item").key([p(0)]).columns(["i_price", "i_name", "i_data"])),
            stock: (1..=DISTRICTS)
                .map(|d| Prepared::new(Query::table("stock").key([p(0), p(1)]).select("s_quantity", col("s_quantity")).select("dist", col(&format!("s_dist_{d:02}"))).select("s_data", col("s_data"))))
                .collect(),
            s_upd: Prepared::new(
                Update::table("stock")
                    .key([p(0), p(1)])
                    .set("s_quantity", p(2))
                    .set("s_ytd", col("s_ytd") + p(3))
                    .set("s_order_cnt", col("s_order_cnt") + 1)
                    .set("s_remote_cnt", col("s_remote_cnt") + p(4)),
            ),
            ol_ins: Prepared::new(
                Insert::into("order_line")
                    .columns(["ol_w_id", "ol_d_id", "ol_o_id", "ol_number", "ol_i_id", "ol_supply_w_id", "ol_delivery_d", "ol_quantity", "ol_amount", "ol_dist_info"])
                    .values([p(0), p(1), p(2), p(3), p(4), p(5), val(Value::Null), p(6), p(7), p(8)]),
            ),
            w_pay: Prepared::new(Update::table("warehouse").key([p(0)]).set("w_ytd", col("w_ytd") + p(1)).returning(["w_name", "w_street_1", "w_street_2", "w_city", "w_state", "w_zip"])),
            d_pay: Prepared::new(Update::table("district").key([p(0), p(1)]).set("d_ytd", col("d_ytd") + p(2)).returning(["d_name", "d_street_1", "d_street_2", "d_city", "d_state", "d_zip"])),
            c_by_name: Prepared::new(Query::table("customer").index("customer_name", KeyRange::eq([p(0), p(1), p(2)])).columns(["c_id"])),
            c_pay: Prepared::new(Query::table("customer").key([p(0), p(1), p(2)]).columns([
                "c_first",
                "c_middle",
                "c_last",
                "c_street_1",
                "c_street_2",
                "c_city",
                "c_state",
                "c_zip",
                "c_phone",
                "c_since",
                "c_credit",
                "c_credit_lim",
                "c_discount",
                "c_balance",
            ])),
            c_upd: Prepared::new(
                Update::table("customer").key([p(0), p(1), p(2)]).set("c_balance", col("c_balance") - p(3)).set("c_ytd_payment", col("c_ytd_payment") + p(3)).set("c_payment_cnt", col("c_payment_cnt") + 1),
            ),
            c_upd_bc: Prepared::new(
                Update::table("customer")
                    .key([p(0), p(1), p(2)])
                    .set("c_balance", col("c_balance") - p(3))
                    .set("c_ytd_payment", col("c_ytd_payment") + p(3))
                    .set("c_payment_cnt", col("c_payment_cnt") + 1)
                    .set("c_data", concat([p(4), col("c_data")]).left(500)),
            ),
            h_ins: Prepared::new(
                Insert::into("history").columns(["h_c_id", "h_c_d_id", "h_c_w_id", "h_d_id", "h_w_id", "h_date", "h_amount", "h_data"]).values([p(0), p(1), p(2), p(3), p(4), now(), p(5), p(6)]),
            ),
            c_os: Prepared::new(Query::table("customer").key([p(0), p(1), p(2)]).columns(["c_balance", "c_first", "c_middle", "c_last"])),
            o_last: Prepared::new(Query::table("orders").index("orders_customer", KeyRange::eq([p(0), p(1), p(2)])).limit(1).columns(["o_id", "o_entry_d", "o_carrier_id"])),
            ol_os: Prepared::new(Query::table("order_line").range(KeyRange::eq([p(0), p(1), p(2)])).columns(["ol_i_id", "ol_supply_w_id", "ol_quantity", "ol_amount", "ol_delivery_d"])),
            no_oldest: Prepared::new(Query::table("new_order").range(KeyRange::eq([p(0), p(1)])).limit(1).columns(["no_o_id"])),
            no_del: Prepared::new(Delete::from("new_order").key([p(0), p(1), p(2)])),
            o_carrier: Prepared::new(Update::table("orders").key([p(0), p(1), p(2)]).set("o_carrier_id", p(3)).returning(["o_c_id"])),
            ol_deliver: Prepared::new(Update::table("order_line").range(KeyRange::eq([p(0), p(1), p(2)])).set("ol_delivery_d", now()).returning(["ol_amount"])),
            c_deliver: Prepared::new(Update::table("customer").key([p(0), p(1), p(2)]).set("c_balance", col("c_balance") + p(3)).set("c_delivery_cnt", col("c_delivery_cnt") + 1)),
            d_next_sl: Prepared::new(Query::table("district").key([p(0), p(1)]).columns(["d_next_o_id"])),
            low_stock: Prepared::new(
                Query::table("order_line")
                    .range(KeyRange::new(Bound::Included(vec![p(0), p(1), p(2)]), Bound::Excluded(vec![p(0), p(1), p(3)])))
                    .join(Query::table("stock").key([col("ol_w_id"), col("ol_i_id")]).filter(col("s_quantity").lt(p(4))))
                    .select("item", col("ol_i_id"))
                    .distinct(),
            ),
        }
    })
}

/// A decimal of two places, from its hundredths.
fn cents(n: i64) -> Value {
    Value::from(Decimal::new(n as i128, 2))
}

/// The hundredths of a decimal, as a check reads money.
fn hundredths(d: &Decimal) -> i64 {
    i64::try_from(d.rescaled(2).mantissa()).expect("money that fits")
}

/// The customer's number, looked up by last name where it is chosen so:
/// the one in the middle of those of that name, in order of first name
/// (2.5.2.2).
async fn ours_customer(tx: &Transaction, w: i64, d: i64, customer: &Customer) -> DbResult<i64> {
    match customer {
        Customer::Id(c) => Ok(*c),
        Customer::Last(last) => {
            let ids = tx.execute(&ours().c_by_name, [Value::from(w), Value::from(d), Value::from(last.as_str())]).await?.column::<i64>()?;
            assert!(!ids.is_empty(), "no customer is named {last}");
            Ok(ids[(ids.len() - 1) / 2])
        }
    }
}

async fn new_order_ours(db: &Client, w: i64, d: i64, c: i64, lines: &[Line]) -> Outcome {
    let st = ours();
    let all_local = i64::from(lines.iter().all(|line| line.supply == w));
    let done = db
        .transaction(|tx| async move {
            let _w_tax: Decimal = tx.execute(&st.w_tax, [w]).await?.one()?.get("w_tax")?;
            let district = tx.execute(&st.d_next, [w, d]).await?.one()?;
            let o = district.get::<i64>("d_next_o_id")? - 1;
            let _customer = tx.execute(&st.c_new, [w, d, c]).await?.one()?;
            tx.execute(&st.o_ins, [w, d, o, c, lines.len() as i64, all_local]).await?;
            tx.execute(&st.no_ins, [w, d, o]).await?;
            for (n, line) in lines.iter().enumerate() {
                let Some(item) = tx.execute(&st.item, [line.item]).await?.opt() else {
                    return Err(Abort::Rollback);
                };
                let price: Decimal = item.get("i_price")?;
                let stock = tx.execute(&st.stock[d as usize - 1], [line.supply, line.item]).await?.one()?;
                let quantity: i64 = stock.get("s_quantity")?;
                let dist: String = stock.get("dist")?;
                let left = if quantity >= line.quantity + 10 { quantity - line.quantity } else { quantity - line.quantity + 91 };
                tx.execute(&st.s_upd, [line.supply, line.item, left, line.quantity, i64::from(line.supply != w)]).await?;
                let amount = cents(hundredths(&price) * line.quantity);
                tx.execute(&st.ol_ins, [Value::from(w), Value::from(d), Value::from(o), Value::from(n as i64 + 1), Value::from(line.item), Value::from(line.supply), Value::from(line.quantity), amount, Value::from(dist)]).await?;
            }
            Ok::<_, Abort>(())
        })
        .await;
    match done {
        Ok(()) => Outcome::Committed,
        Err(Abort::Rollback) => Outcome::RolledBack,
        Err(Abort::Db(e)) => panic!("a New-Order: {e}"),
    }
}

async fn payment_ours(db: &Client, w: i64, d: i64, c_w: i64, c_d: i64, customer: &Customer, amount: i64) -> Outcome {
    let st = ours();
    db.transaction(|tx| async move {
        let warehouse = tx.execute(&st.w_pay, [Value::from(w), cents(amount)]).await?.one()?;
        let district = tx.execute(&st.d_pay, [Value::from(w), Value::from(d), cents(amount)]).await?.one()?;
        let c = ours_customer(&tx, c_w, c_d, customer).await?;
        let row = tx.execute(&st.c_pay, [c_w, c_d, c]).await?.one()?;
        let key = [Value::from(c_w), Value::from(c_d), Value::from(c), cents(amount)];
        if row.get::<String>("c_credit")? == "BC" {
            let data = format!("{c} {c_d} {c_w} {d} {w} {}", Decimal::new(amount as i128, 2));
            tx.execute(&st.c_upd_bc, key.into_iter().chain([Value::from(data)])).await?;
        } else {
            tx.execute(&st.c_upd, key).await?;
        }
        let data = format!("{}    {}", warehouse.get::<String>("w_name")?, district.get::<String>("d_name")?);
        tx.execute(&st.h_ins, [Value::from(c), Value::from(c_d), Value::from(c_w), Value::from(d), Value::from(w), cents(amount), Value::from(data)]).await?;
        Ok::<_, DbError>(())
    })
    .await
    .unwrap_or_else(|e| panic!("a Payment: {e}"));
    Outcome::Committed
}

async fn order_status_ours(db: &Client, w: i64, d: i64, customer: &Customer) -> Outcome {
    let st = ours();
    db.read(|tx| async move {
        let c = ours_customer(&tx, w, d, customer).await?;
        tx.execute(&st.c_os, [w, d, c]).await?.one()?;
        // A customer may have no order yet: then there is nothing more.
        if let Some(order) = tx.execute(&st.o_last, [w, d, c]).await?.opt() {
            let o: i64 = order.get("o_id")?;
            let lines = tx.execute(&st.ol_os, [w, d, o]).await?;
            assert!(!lines.is_empty(), "order {w}/{d}/{o} has no lines");
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap_or_else(|e| panic!("an Order-Status: {e}"));
    Outcome::Committed
}

async fn delivery_ours(db: &Client, w: i64, carrier: i64) -> Outcome {
    let st = ours();
    db.transaction(|tx| async move {
        for d in 1..=DISTRICTS {
            let Some(oldest) = tx.execute(&st.no_oldest, [w, d]).await?.opt() else { continue };
            let o: i64 = oldest.get("no_o_id")?;
            tx.execute(&st.no_del, [w, d, o]).await?;
            let c: i64 = tx.execute(&st.o_carrier, [w, d, o, carrier]).await?.one()?.get("o_c_id")?;
            let mut total = 0;
            for line in tx.execute(&st.ol_deliver, [w, d, o]).await?.iter() {
                total += hundredths(&line.get::<Decimal>("ol_amount")?);
            }
            tx.execute(&st.c_deliver, [Value::from(w), Value::from(d), Value::from(c), cents(total)]).await?;
        }
        Ok::<_, DbError>(())
    })
    .await
    .unwrap_or_else(|e| panic!("a Delivery: {e}"));
    Outcome::Committed
}

async fn stock_level_ours(db: &Client, w: i64, d: i64, threshold: i64) -> Outcome {
    let st = ours();
    db.read(|tx| async move {
        let next: i64 = tx.execute(&st.d_next_sl, [w, d]).await?.one()?.get("d_next_o_id")?;
        let _low = tx.execute(&st.low_stock, [w, d, next - 20, next, threshold]).await?.len();
        Ok::<_, DbError>(())
    })
    .await
    .unwrap_or_else(|e| panic!("a Stock-Level: {e}"));
    Outcome::Committed
}

/// Whether this server is sent New-Order, Payment and Delivery as
/// batches, each one request run once in the turn
/// (`BENCH_TPCC_BATCH=1`): the shape a transaction across shards takes
/// without votes (`SCALING.md`).
pub fn batches() -> bool {
    std::env::var_os("BENCH_TPCC_BATCH").is_some_and(|v| v != "0")
}

/// The batch forms of New-Order, Payment and Delivery, each statement
/// prepared once.
struct Batches {
    district: Prepared,
    warehouse: Prepared,
    customer: Prepared,
    order: Prepared,
    new_order: Prepared,
    /// For each district: a line's stock taken, and the line written
    /// with the stock's text for that district.
    stock: Prepared,
    line: Vec<Prepared>,
    pay_warehouse: Prepared,
    pay_district: Prepared,
    pay_customer: Prepared,
    pay_history: Prepared,
    deliver_order: Prepared,
    deliver_lines: Prepared,
    deliver_customer: Prepared,
    deliver_new_order: Prepared,
}

fn batch_statements() -> &'static Batches {
    static BATCHES: std::sync::OnceLock<Batches> = std::sync::OnceLock::new();
    BATCHES.get_or_init(|| {
        let p = param;
        // The order's number, once the district's counter has moved past it.
        let order_id = || scalar(Query::table("district").key([p(0), p(1)]).select("o", col("d_next_o_id") - 1));
        // The oldest order of a district not yet delivered.
        let oldest = || scalar(Query::table("new_order").range(KeyRange::eq([p(0), p(1)])).limit(1).columns(["no_o_id"]));
        Batches {
            district: Prepared::new(Update::table("district").key([p(0), p(1)]).set("d_next_o_id", col("d_next_o_id") + 1).returning(["d_tax", "d_next_o_id"])),
            warehouse: Prepared::new(Query::table("warehouse").key([p(0)]).columns(["w_tax"])),
            customer: Prepared::new(Query::table("customer").key([p(0), p(1), p(2)]).columns(["c_discount", "c_last", "c_credit"])),
            order: Prepared::new(Insert::into("orders").columns(["o_w_id", "o_d_id", "o_id", "o_c_id", "o_entry_d", "o_carrier_id", "o_ol_cnt", "o_all_local"]).values([p(0), p(1), order_id(), p(2), now(), val(Value::Null), p(3), p(4)])),
            new_order: Prepared::new(Insert::into("new_order").columns(["no_w_id", "no_d_id", "no_o_id"]).values([p(0), p(1), order_id()])),
            // An item that does not exist has no stock: the batch ends
            // here, with nothing of it kept, as 2.4.2.3 asks.
            stock: Prepared::new(
                Update::table("stock")
                    .key([p(0), p(1)])
                    .set("s_quantity", when(col("s_quantity").ge(p(2) + 10), col("s_quantity") - p(2), col("s_quantity") - p(2) + 91))
                    .set("s_ytd", col("s_ytd") + p(2))
                    .set("s_order_cnt", col("s_order_cnt") + 1)
                    .set("s_remote_cnt", col("s_remote_cnt") + p(3)),
            ),
            line: (1..=DISTRICTS)
                .map(|d| {
                    Prepared::new(Insert::into("order_line").columns(["ol_w_id", "ol_d_id", "ol_o_id", "ol_number", "ol_i_id", "ol_supply_w_id", "ol_delivery_d", "ol_quantity", "ol_amount", "ol_dist_info"]).values([
                        p(0),
                        p(1),
                        order_id(),
                        p(2),
                        p(3),
                        p(4),
                        val(Value::Null),
                        p(5),
                        p(5) * scalar(Query::table("item").key([p(3)]).columns(["i_price"])),
                        scalar(Query::table("stock").key([p(4), p(3)]).columns([format!("s_dist_{d:02}")])),
                    ]))
                })
                .collect(),
            pay_warehouse: Prepared::new(Update::table("warehouse").key([p(0)]).set("w_ytd", col("w_ytd") + p(1)).returning(["w_name", "w_street_1", "w_street_2", "w_city", "w_state", "w_zip"])),
            pay_district: Prepared::new(Update::table("district").key([p(0), p(1)]).set("d_ytd", col("d_ytd") + p(2)).returning(["d_name", "d_street_1", "d_street_2", "d_city", "d_state", "d_zip"])),
            pay_customer: Prepared::new(
                Update::table("customer")
                    .key([p(0), p(1), p(2)])
                    .set("c_balance", col("c_balance") - p(3))
                    .set("c_ytd_payment", col("c_ytd_payment") + p(3))
                    .set("c_payment_cnt", col("c_payment_cnt") + 1)
                    .set("c_data", when(col("c_credit").eq("BC"), concat([p(4), col("c_data")]).left(500), col("c_data")))
                    .returning(["c_first", "c_middle", "c_last", "c_street_1", "c_street_2", "c_city", "c_state", "c_zip", "c_phone", "c_since", "c_credit", "c_credit_lim", "c_discount", "c_balance"]),
            ),
            pay_history: Prepared::new(Insert::into("history").columns(["h_c_id", "h_c_d_id", "h_c_w_id", "h_d_id", "h_w_id", "h_date", "h_amount", "h_data"]).values([
                p(0),
                p(1),
                p(2),
                p(3),
                p(4),
                now(),
                p(5),
                concat([scalar(Query::table("warehouse").key([p(4)]).columns(["w_name"])), val("    "), scalar(Query::table("district").key([p(4), p(3)]).columns(["d_name"]))]),
            ])),
            deliver_order: Prepared::new(Update::table("orders").key([p(0), p(1), oldest()]).set("o_carrier_id", p(2))),
            deliver_lines: Prepared::new(Update::table("order_line").range(KeyRange::eq([p(0), p(1), oldest()])).set("ol_delivery_d", now())),
            deliver_customer: Prepared::new(
                Update::table("customer")
                    .key([p(0), p(1), scalar(Query::table("orders").key([p(0), p(1), oldest()]).columns(["o_c_id"]))])
                    .set("c_balance", col("c_balance") + coalesce([scalar(Query::table("order_line").range(KeyRange::eq([p(0), p(1), oldest()])).select("total", sum(col("ol_amount")))), val(Decimal::new(0, 2))]))
                    .set("c_delivery_cnt", col("c_delivery_cnt") + 1),
            ),
            deliver_new_order: Prepared::new(Delete::from("new_order").key([p(0), p(1), oldest()])),
        }
    })
}

async fn new_order_batch(db: &Client, w: i64, d: i64, c: i64, lines: &[Line]) -> Outcome {
    let st = batch_statements();
    let all_local = i64::from(lines.iter().all(|line| line.supply == w));
    let mut batch = Batch::new().add_prepared(&st.district, [w, d]).expect(1).add_prepared(&st.warehouse, [w]).add_prepared(&st.customer, [w, d, c]);
    batch = batch.add_prepared(&st.order, [w, d, c, lines.len() as i64, all_local]).add_prepared(&st.new_order, [w, d]);
    for (n, line) in lines.iter().enumerate() {
        batch = batch.add_prepared(&st.stock, [line.supply, line.item, line.quantity, i64::from(line.supply != w)]).expect(1);
        batch = batch.add_prepared(&st.line[d as usize - 1], [w, d, n as i64 + 1, line.item, line.supply, line.quantity]);
    }
    match db.batch(batch).await {
        Ok(_) => Outcome::Committed,
        Err(e) if e.code == ErrorCode::Unmet => Outcome::RolledBack,
        Err(e) => panic!("a New-Order: {e}"),
    }
}

async fn payment_batch(db: &Client, w: i64, d: i64, c_w: i64, c_d: i64, customer: &Customer, amount: i64) -> Outcome {
    let st = batch_statements();
    // The customer of a last name is found first, as a read: names do not
    // change, so the batch finds the same one.
    let c = match customer {
        Customer::Id(c) => *c,
        Customer::Last(last) => {
            let ids = db.execute(&ours().c_by_name, [Value::from(c_w), Value::from(c_d), Value::from(last.as_str())]).await.expect("a customer by name").column::<i64>().expect("their numbers");
            ids[(ids.len() - 1) / 2]
        }
    };
    let data = format!("{c} {c_d} {c_w} {d} {w} {}", Decimal::new(amount as i128, 2));
    let batch = Batch::new()
        .add_prepared(&st.pay_warehouse, [Value::from(w), cents(amount)])
        .expect(1)
        .add_prepared(&st.pay_district, [Value::from(w), Value::from(d), cents(amount)])
        .expect(1)
        .add_prepared(&st.pay_customer, [Value::from(c_w), Value::from(c_d), Value::from(c), cents(amount), Value::from(data)])
        .expect(1)
        .add_prepared(&st.pay_history, [Value::from(c), Value::from(c_d), Value::from(c_w), Value::from(d), Value::from(w), cents(amount)]);
    db.batch(batch).await.unwrap_or_else(|e| panic!("a Payment: {e}"));
    Outcome::Committed
}

async fn delivery_batch(db: &Client, w: i64, carrier: i64) -> Outcome {
    let st = batch_statements();
    let mut batch = Batch::new();
    for d in 1..=DISTRICTS {
        for statement in [&st.deliver_order, &st.deliver_lines, &st.deliver_customer, &st.deliver_new_order] {
            batch = batch.add_prepared(statement, [w, d, carrier]);
        }
    }
    db.batch(batch).await.unwrap_or_else(|e| panic!("a Delivery: {e}"));
    Outcome::Committed
}

// The same in SQL.

const PG_W_TAX: &str = "SELECT w_tax FROM warehouse WHERE w_id = $1";
const PG_D_NEXT: &str = "UPDATE district SET d_next_o_id = d_next_o_id + 1 WHERE d_w_id = $1 AND d_id = $2 RETURNING d_tax, d_next_o_id - 1";
const PG_C_NEW: &str = "SELECT c_discount, c_last, c_credit FROM customer WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const PG_O_INS: &str = "INSERT INTO orders (o_w_id, o_d_id, o_id, o_c_id, o_entry_d, o_carrier_id, o_ol_cnt, o_all_local) VALUES ($1, $2, $3, $4, now(), NULL, $5, $6)";
const PG_NO_INS: &str = "INSERT INTO new_order (no_w_id, no_d_id, no_o_id) VALUES ($1, $2, $3)";
const PG_ITEM: &str = "SELECT (i_price * 100)::int8, i_name, i_data FROM item WHERE i_id = $1";
const PG_S_UPD: &str = "UPDATE stock SET s_quantity = $3, s_ytd = s_ytd + $4, s_order_cnt = s_order_cnt + 1, s_remote_cnt = s_remote_cnt + $5 WHERE s_w_id = $1 AND s_i_id = $2";
const PG_OL_INS: &str = "INSERT INTO order_line (ol_w_id, ol_d_id, ol_o_id, ol_number, ol_i_id, ol_supply_w_id, ol_delivery_d, ol_quantity, ol_amount, ol_dist_info) VALUES ($1, $2, $3, $4, $5, $6, NULL, $7, $8::int8 * 0.01, $9)";
const PG_W_PAY: &str = "UPDATE warehouse SET w_ytd = w_ytd + $2::int8 * 0.01 WHERE w_id = $1 RETURNING w_name, w_street_1, w_street_2, w_city, w_state, w_zip";
const PG_D_PAY: &str = "UPDATE district SET d_ytd = d_ytd + $3::int8 * 0.01 WHERE d_w_id = $1 AND d_id = $2 RETURNING d_name, d_street_1, d_street_2, d_city, d_state, d_zip";
const PG_C_BY_NAME: &str = "SELECT c_id FROM customer WHERE c_w_id = $1 AND c_d_id = $2 AND c_last = $3 ORDER BY c_first";
const PG_C_PAY: &str = "SELECT c_first, c_middle, c_last, c_street_1, c_street_2, c_city, c_state, c_zip, c_phone, c_since, c_credit, c_credit_lim, c_discount, c_balance FROM customer WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3 FOR UPDATE";
const PG_C_UPD: &str = "UPDATE customer SET c_balance = c_balance - $4::int8 * 0.01, c_ytd_payment = c_ytd_payment + $4::int8 * 0.01, c_payment_cnt = c_payment_cnt + 1 WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const PG_C_UPD_BC: &str = "UPDATE customer SET c_balance = c_balance - $4::int8 * 0.01, c_ytd_payment = c_ytd_payment + $4::int8 * 0.01, c_payment_cnt = c_payment_cnt + 1, c_data = left($5 || c_data, 500) WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const PG_H_INS: &str = "INSERT INTO history (h_c_id, h_c_d_id, h_c_w_id, h_d_id, h_w_id, h_date, h_amount, h_data) VALUES ($1, $2, $3, $4, $5, now(), $6::int8 * 0.01, $7)";
const PG_C_OS: &str = "SELECT c_balance, c_first, c_middle, c_last FROM customer WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const PG_O_LAST: &str = "SELECT o_id, o_entry_d, o_carrier_id FROM orders WHERE o_w_id = $1 AND o_d_id = $2 AND o_c_id = $3 ORDER BY o_id DESC LIMIT 1";
const PG_OL_OS: &str = "SELECT ol_i_id, ol_supply_w_id, ol_quantity, ol_amount, ol_delivery_d FROM order_line WHERE ol_w_id = $1 AND ol_d_id = $2 AND ol_o_id = $3";
const PG_NO_OLDEST: &str = "SELECT no_o_id FROM new_order WHERE no_w_id = $1 AND no_d_id = $2 ORDER BY no_o_id LIMIT 1 FOR UPDATE";
const PG_NO_DEL: &str = "DELETE FROM new_order WHERE no_w_id = $1 AND no_d_id = $2 AND no_o_id = $3";
const PG_O_CARRIER: &str = "UPDATE orders SET o_carrier_id = $4 WHERE o_w_id = $1 AND o_d_id = $2 AND o_id = $3 RETURNING o_c_id";
const PG_OL_DELIVER: &str = "UPDATE order_line SET ol_delivery_d = now() WHERE ol_w_id = $1 AND ol_d_id = $2 AND ol_o_id = $3 RETURNING (ol_amount * 100)::int8";
const PG_C_DELIVER: &str = "UPDATE customer SET c_balance = c_balance + $4::int8 * 0.01, c_delivery_cnt = c_delivery_cnt + 1 WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const PG_D_NEXT_SL: &str = "SELECT d_next_o_id FROM district WHERE d_w_id = $1 AND d_id = $2";
const PG_LOW_STOCK: &str = "SELECT count(DISTINCT s_i_id) FROM order_line JOIN stock ON s_w_id = ol_w_id AND s_i_id = ol_i_id WHERE ol_w_id = $1 AND ol_d_id = $2 AND ol_o_id >= $3 AND ol_o_id < $4 AND s_quantity < $5";

fn pg_stock(d: i64) -> String {
    format!("SELECT s_quantity, s_dist_{d:02}, s_data FROM stock WHERE s_w_id = $1 AND s_i_id = $2 FOR UPDATE")
}

/// Whether the server refused a statement for something a run again may
/// not meet: CockroachDB's refusal of what it cannot serialize, and a
/// deadlock in Postgres.
fn retryable(e: &tokio_postgres::Error) -> bool {
    use tokio_postgres::error::SqlState;
    e.code().is_some_and(|code| *code == SqlState::T_R_SERIALIZATION_FAILURE || *code == SqlState::T_R_DEADLOCK_DETECTED)
}

/// Ends a transaction that `result` says how to end: committed if it
/// came to `Committed`, rolled back if to `RolledBack`. `None` if the
/// server refused it for what a run again may not meet, counted in
/// `retried`: the caller runs it again.
pub(crate) async fn pg_end(pg: &PgConn, retried: &AtomicU64, what: &str, result: Result<Outcome, tokio_postgres::Error>) -> Option<Outcome> {
    let ended = match result {
        Ok(Outcome::Committed) => pg.batch_execute("COMMIT").await.map(|()| Outcome::Committed),
        Ok(Outcome::RolledBack) => pg.batch_execute("ROLLBACK").await.map(|()| Outcome::RolledBack),
        Err(e) => Err(e),
    };
    match ended {
        Ok(outcome) => Some(outcome),
        Err(e) if retryable(&e) => {
            let _ = pg.batch_execute("ROLLBACK").await;
            retried.fetch_add(1, Ordering::Relaxed);
            None
        }
        Err(e) => panic!("{what}: {e}"),
    }
}

/// Runs `$body`, an async block that comes to an `Outcome`, in a
/// transaction on `$pg` until it ends without a refusal to run again.
macro_rules! pg_transaction {
    ($pg:expr, $retried:expr, $what:expr, $body:expr) => {
        loop {
            $pg.batch_execute("BEGIN").await.unwrap();
            let result: Result<Outcome, tokio_postgres::Error> = $body.await;
            if let Some(outcome) = $crate::tpcc::pg_end($pg, $retried, $what, result).await {
                break outcome;
            }
        }
    };
}
pub(crate) use pg_transaction;

async fn pg_customer(pg: &PgConn, w: i64, d: i64, customer: &Customer) -> Result<i64, tokio_postgres::Error> {
    match customer {
        Customer::Id(c) => Ok(*c),
        Customer::Last(last) => {
            let ids = pg.query(PG_C_BY_NAME, &[&w, &d, last]).await?;
            assert!(!ids.is_empty(), "no customer is named {last}");
            Ok(ids[(ids.len() - 1) / 2].get(0))
        }
    }
}

async fn new_order_pg(pg: &PgConn, retried: &AtomicU64, w: i64, d: i64, c: i64, lines: &[Line]) -> Outcome {
    let all_local = i64::from(lines.iter().all(|line| line.supply == w));
    let stock = pg_stock(d);
    pg_transaction!(pg, retried, "a New-Order", async {
        pg.query_one(PG_W_TAX, &[&w]).await?;
        let o: i64 = pg.query_one(PG_D_NEXT, &[&w, &d]).await?.get(1);
        pg.query_one(PG_C_NEW, &[&w, &d, &c]).await?;
        pg.execute(PG_O_INS, &[&w, &d, &o, &c, &(lines.len() as i64), &all_local]).await?;
        pg.execute(PG_NO_INS, &[&w, &d, &o]).await?;
        for (n, line) in lines.iter().enumerate() {
            let Some(item) = pg.query(PG_ITEM, &[&line.item]).await?.into_iter().next() else {
                return Ok(Outcome::RolledBack);
            };
            let price: i64 = item.get(0);
            let row = pg.query_one(&stock, &[&line.supply, &line.item]).await?;
            let quantity: i64 = row.get(0);
            let dist: String = row.get(1);
            let left = if quantity >= line.quantity + 10 { quantity - line.quantity } else { quantity - line.quantity + 91 };
            pg.execute(PG_S_UPD, &[&line.supply, &line.item, &left, &line.quantity, &i64::from(line.supply != w)]).await?;
            pg.execute(PG_OL_INS, &[&w, &d, &o, &(n as i64 + 1), &line.item, &line.supply, &line.quantity, &(price * line.quantity), &dist]).await?;
        }
        Ok(Outcome::Committed)
    })
}

#[allow(clippy::too_many_arguments)]
async fn payment_pg(pg: &PgConn, retried: &AtomicU64, w: i64, d: i64, c_w: i64, c_d: i64, customer: &Customer, amount: i64) -> Outcome {
    pg_transaction!(pg, retried, "a Payment", async {
        let warehouse = pg.query_one(PG_W_PAY, &[&w, &amount]).await?;
        let district = pg.query_one(PG_D_PAY, &[&w, &d, &amount]).await?;
        let c = pg_customer(pg, c_w, c_d, customer).await?;
        let row = pg.query_one(PG_C_PAY, &[&c_w, &c_d, &c]).await?;
        if row.get::<_, &str>(10) == "BC" {
            let data = format!("{c} {c_d} {c_w} {d} {w} {}", Decimal::new(amount as i128, 2));
            pg.execute(PG_C_UPD_BC, &[&c_w, &c_d, &c, &amount, &data]).await?;
        } else {
            pg.execute(PG_C_UPD, &[&c_w, &c_d, &c, &amount]).await?;
        }
        let data = format!("{}    {}", warehouse.get::<_, &str>(0), district.get::<_, &str>(0));
        pg.execute(PG_H_INS, &[&c, &c_d, &c_w, &d, &w, &amount, &data]).await?;
        Ok(Outcome::Committed)
    })
}

async fn order_status_pg(pg: &PgConn, retried: &AtomicU64, w: i64, d: i64, customer: &Customer) -> Outcome {
    pg_transaction!(pg, retried, "an Order-Status", async {
        let c = pg_customer(pg, w, d, customer).await?;
        pg.query_one(PG_C_OS, &[&w, &d, &c]).await?;
        if let Some(order) = pg.query(PG_O_LAST, &[&w, &d, &c]).await?.into_iter().next() {
            let o: i64 = order.get(0);
            assert!(!pg.query(PG_OL_OS, &[&w, &d, &o]).await?.is_empty(), "order {w}/{d}/{o} has no lines");
        }
        Ok(Outcome::Committed)
    })
}

async fn delivery_pg(pg: &PgConn, retried: &AtomicU64, w: i64, carrier: i64) -> Outcome {
    pg_transaction!(pg, retried, "a Delivery", async {
        for d in 1..=DISTRICTS {
            let Some(oldest) = pg.query(PG_NO_OLDEST, &[&w, &d]).await?.into_iter().next() else { continue };
            let o: i64 = oldest.get(0);
            pg.execute(PG_NO_DEL, &[&w, &d, &o]).await?;
            let c: i64 = pg.query_one(PG_O_CARRIER, &[&w, &d, &o, &carrier]).await?.get(0);
            let total: i64 = pg.query(PG_OL_DELIVER, &[&w, &d, &o]).await?.iter().map(|row| row.get::<_, i64>(0)).sum();
            pg.execute(PG_C_DELIVER, &[&w, &d, &c, &total]).await?;
        }
        Ok(Outcome::Committed)
    })
}

async fn stock_level_pg(pg: &PgConn, retried: &AtomicU64, w: i64, d: i64, threshold: i64) -> Outcome {
    pg_transaction!(pg, retried, "a Stock-Level", async {
        let next: i64 = pg.query_one(PG_D_NEXT_SL, &[&w, &d]).await?.get(0);
        pg.query_one(PG_LOW_STOCK, &[&w, &d, &(next - 20), &next, &threshold]).await?;
        Ok(Outcome::Committed)
    })
}

// The same five against a server that speaks MySQL's protocol (TiDB).
// It has no `RETURNING`: a row an `UPDATE` changes is read after it, by
// the same transaction, which holds it. And no `::` casts.

const MY_D_NEXT: &str = "UPDATE district SET d_next_o_id = d_next_o_id + 1 WHERE d_w_id = $1 AND d_id = $2";
const MY_D_NEXT_READ: &str = "SELECT d_tax, d_next_o_id - 1 FROM district WHERE d_w_id = $1 AND d_id = $2";
const MY_ITEM: &str = "SELECT CAST(i_price * 100 AS SIGNED), i_name, i_data FROM item WHERE i_id = $1";
const MY_OL_INS: &str = "INSERT INTO order_line (ol_w_id, ol_d_id, ol_o_id, ol_number, ol_i_id, ol_supply_w_id, ol_delivery_d, ol_quantity, ol_amount, ol_dist_info) VALUES ($1, $2, $3, $4, $5, $6, NULL, $7, $8 * 0.01, $9)";
const MY_W_PAY: &str = "UPDATE warehouse SET w_ytd = w_ytd + $2 * 0.01 WHERE w_id = $1";
const MY_W_PAY_READ: &str = "SELECT w_name, w_street_1, w_street_2, w_city, w_state, w_zip FROM warehouse WHERE w_id = $1";
const MY_D_PAY: &str = "UPDATE district SET d_ytd = d_ytd + $3 * 0.01 WHERE d_w_id = $1 AND d_id = $2";
const MY_D_PAY_READ: &str = "SELECT d_name, d_street_1, d_street_2, d_city, d_state, d_zip FROM district WHERE d_w_id = $1 AND d_id = $2";
const MY_C_UPD: &str = "UPDATE customer SET c_balance = c_balance - $4 * 0.01, c_ytd_payment = c_ytd_payment + $4 * 0.01, c_payment_cnt = c_payment_cnt + 1 WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const MY_C_UPD_BC: &str = "UPDATE customer SET c_balance = c_balance - $4 * 0.01, c_ytd_payment = c_ytd_payment + $4 * 0.01, c_payment_cnt = c_payment_cnt + 1, c_data = LEFT(CONCAT($5, c_data), 500) WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";
const MY_H_INS: &str = "INSERT INTO history (h_c_id, h_c_d_id, h_c_w_id, h_d_id, h_w_id, h_date, h_amount, h_data) VALUES ($1, $2, $3, $4, $5, now(), $6 * 0.01, $7)";
const MY_O_CARRIER: &str = "UPDATE orders SET o_carrier_id = $4 WHERE o_w_id = $1 AND o_d_id = $2 AND o_id = $3";
const MY_O_CARRIER_READ: &str = "SELECT o_c_id FROM orders WHERE o_w_id = $1 AND o_d_id = $2 AND o_id = $3";
const MY_OL_DELIVER: &str = "UPDATE order_line SET ol_delivery_d = now() WHERE ol_w_id = $1 AND ol_d_id = $2 AND ol_o_id = $3";
const MY_OL_DELIVER_READ: &str = "SELECT CAST(ol_amount * 100 AS SIGNED) FROM order_line WHERE ol_w_id = $1 AND ol_d_id = $2 AND ol_o_id = $3";
const MY_C_DELIVER: &str = "UPDATE customer SET c_balance = c_balance + $4 * 0.01, c_delivery_cnt = c_delivery_cnt + 1 WHERE c_w_id = $1 AND c_d_id = $2 AND c_id = $3";

/// `pg_end`, for a server that speaks MySQL's protocol.
pub(crate) async fn my_end(my: &MyConn, retried: &AtomicU64, what: &str, result: Result<Outcome, MyError>) -> Option<Outcome> {
    let ended = match result {
        Ok(Outcome::Committed) => my.batch_execute("COMMIT").await.map(|()| Outcome::Committed),
        Ok(Outcome::RolledBack) => my.batch_execute("ROLLBACK").await.map(|()| Outcome::RolledBack),
        Err(e) => Err(e),
    };
    match ended {
        Ok(outcome) => Some(outcome),
        Err(e) if e.retryable() => {
            let _ = my.batch_execute("ROLLBACK").await;
            retried.fetch_add(1, Ordering::Relaxed);
            None
        }
        Err(e) => panic!("{what}: {e}"),
    }
}

/// `pg_transaction`, for a server that speaks MySQL's protocol.
macro_rules! my_transaction {
    ($my:expr, $retried:expr, $what:expr, $body:expr) => {
        loop {
            $my.batch_execute("BEGIN").await.unwrap();
            let result: Result<Outcome, $crate::mysql::MyError> = $body.await;
            if let Some(outcome) = $crate::tpcc::my_end($my, $retried, $what, result).await {
                break outcome;
            }
        }
    };
}
pub(crate) use my_transaction;

async fn my_customer(my: &MyConn, w: i64, d: i64, customer: &Customer) -> Result<i64, MyError> {
    match customer {
        Customer::Id(c) => Ok(*c),
        Customer::Last(last) => {
            let ids = my.query(PG_C_BY_NAME, &[P::I(w), P::I(d), P::S(last)]).await?;
            assert!(!ids.is_empty(), "no customer is named {last}");
            Ok(ids[(ids.len() - 1) / 2].int(0))
        }
    }
}

async fn new_order_my(my: &MyConn, retried: &AtomicU64, w: i64, d: i64, c: i64, lines: &[Line]) -> Outcome {
    let all_local = i64::from(lines.iter().all(|line| line.supply == w));
    let stock = pg_stock(d);
    my_transaction!(my, retried, "a New-Order", async {
        my.query_one(PG_W_TAX, &[P::I(w)]).await?;
        my.execute(MY_D_NEXT, &[P::I(w), P::I(d)]).await?;
        let o = my.query_one(MY_D_NEXT_READ, &[P::I(w), P::I(d)]).await?.int(1);
        my.query_one(PG_C_NEW, &[P::I(w), P::I(d), P::I(c)]).await?;
        my.execute(PG_O_INS, &[P::I(w), P::I(d), P::I(o), P::I(c), P::I(lines.len() as i64), P::I(all_local)]).await?;
        my.execute(PG_NO_INS, &[P::I(w), P::I(d), P::I(o)]).await?;
        for (n, line) in lines.iter().enumerate() {
            let Some(item) = my.query(MY_ITEM, &[P::I(line.item)]).await?.into_iter().next() else {
                return Ok(Outcome::RolledBack);
            };
            let price = item.int(0);
            let row = my.query_one(&stock, &[P::I(line.supply), P::I(line.item)]).await?;
            let quantity = row.int(0);
            let dist = row.text(1).to_string();
            let left = if quantity >= line.quantity + 10 { quantity - line.quantity } else { quantity - line.quantity + 91 };
            my.execute(PG_S_UPD, &[P::I(line.supply), P::I(line.item), P::I(left), P::I(line.quantity), P::I(i64::from(line.supply != w))]).await?;
            my.execute(MY_OL_INS, &[P::I(w), P::I(d), P::I(o), P::I(n as i64 + 1), P::I(line.item), P::I(line.supply), P::I(line.quantity), P::I(price * line.quantity), P::S(&dist)]).await?;
        }
        Ok(Outcome::Committed)
    })
}

#[allow(clippy::too_many_arguments)]
async fn payment_my(my: &MyConn, retried: &AtomicU64, w: i64, d: i64, c_w: i64, c_d: i64, customer: &Customer, amount: i64) -> Outcome {
    my_transaction!(my, retried, "a Payment", async {
        my.execute(MY_W_PAY, &[P::I(w), P::I(amount)]).await?;
        let warehouse = my.query_one(MY_W_PAY_READ, &[P::I(w)]).await?;
        my.execute(MY_D_PAY, &[P::I(w), P::I(d), P::I(amount)]).await?;
        let district = my.query_one(MY_D_PAY_READ, &[P::I(w), P::I(d)]).await?;
        let c = my_customer(my, c_w, c_d, customer).await?;
        let row = my.query_one(PG_C_PAY, &[P::I(c_w), P::I(c_d), P::I(c)]).await?;
        if row.text(10) == "BC" {
            let data = format!("{c} {c_d} {c_w} {d} {w} {}", Decimal::new(amount as i128, 2));
            my.execute(MY_C_UPD_BC, &[P::I(c_w), P::I(c_d), P::I(c), P::I(amount), P::S(&data)]).await?;
        } else {
            my.execute(MY_C_UPD, &[P::I(c_w), P::I(c_d), P::I(c), P::I(amount)]).await?;
        }
        let data = format!("{}    {}", warehouse.text(0), district.text(0));
        my.execute(MY_H_INS, &[P::I(c), P::I(c_d), P::I(c_w), P::I(d), P::I(w), P::I(amount), P::S(&data)]).await?;
        Ok(Outcome::Committed)
    })
}

async fn order_status_my(my: &MyConn, retried: &AtomicU64, w: i64, d: i64, customer: &Customer) -> Outcome {
    my_transaction!(my, retried, "an Order-Status", async {
        let c = my_customer(my, w, d, customer).await?;
        my.query_one(PG_C_OS, &[P::I(w), P::I(d), P::I(c)]).await?;
        if let Some(order) = my.query(PG_O_LAST, &[P::I(w), P::I(d), P::I(c)]).await?.into_iter().next() {
            let o = order.int(0);
            assert!(!my.query(PG_OL_OS, &[P::I(w), P::I(d), P::I(o)]).await?.is_empty(), "order {w}/{d}/{o} has no lines");
        }
        Ok(Outcome::Committed)
    })
}

async fn delivery_my(my: &MyConn, retried: &AtomicU64, w: i64, carrier: i64) -> Outcome {
    my_transaction!(my, retried, "a Delivery", async {
        for d in 1..=DISTRICTS {
            let Some(oldest) = my.query(PG_NO_OLDEST, &[P::I(w), P::I(d)]).await?.into_iter().next() else { continue };
            let o = oldest.int(0);
            my.execute(PG_NO_DEL, &[P::I(w), P::I(d), P::I(o)]).await?;
            my.execute(MY_O_CARRIER, &[P::I(w), P::I(d), P::I(o), P::I(carrier)]).await?;
            let c = my.query_one(MY_O_CARRIER_READ, &[P::I(w), P::I(d), P::I(o)]).await?.int(0);
            my.execute(MY_OL_DELIVER, &[P::I(w), P::I(d), P::I(o)]).await?;
            let total: i64 = my.query(MY_OL_DELIVER_READ, &[P::I(w), P::I(d), P::I(o)]).await?.iter().map(|row| row.int(0)).sum();
            my.execute(MY_C_DELIVER, &[P::I(w), P::I(d), P::I(c), P::I(total)]).await?;
        }
        Ok(Outcome::Committed)
    })
}

async fn stock_level_my(my: &MyConn, retried: &AtomicU64, w: i64, d: i64, threshold: i64) -> Outcome {
    my_transaction!(my, retried, "a Stock-Level", async {
        let next = my.query_one(PG_D_NEXT_SL, &[P::I(w), P::I(d)]).await?.int(0);
        my.query_one(PG_LOW_STOCK, &[P::I(w), P::I(d), P::I(next - 20), P::I(next), P::I(threshold)]).await?;
        Ok(Outcome::Committed)
    })
}

/// Draws a transaction of `kind` for a terminal of warehouse `w`, with
/// its inputs as 2.4.1, 2.5.1, 2.6.1, 2.7.1 and 2.8.1 make them, and runs it.
async fn one(target: &Target, terminal: usize, rng: &mut Rng, kind: usize, w: i64, warehouses: i64, batch: bool) -> Outcome {
    let d = rng.range(1, DISTRICTS);
    match kind {
        0 => {
            let c = rng.nurand(1023, 1, CUSTOMERS, C_ID);
            let count = rng.range(5, 15);
            let unused = rng.range(1, 100) == 1;
            let mut lines: Vec<Line> = (0..count)
                .map(|n| {
                    let item = if unused && n == count - 1 { ITEMS + 1 } else { rng.nurand(8191, 1, ITEMS, C_ITEM) };
                    let supply = if rng.range(1, 100) == 1 { remote(rng, w, warehouses) } else { w };
                    Line { item, supply, quantity: rng.range(1, 10) }
                })
                .collect();
            // In the order their rows are taken in, so that no two wait
            // on each other; the unused item, the largest, stays last.
            lines.sort_by_key(|line| (line.item, line.supply));
            match target {
                // A line another warehouse supplies holds text of that
                // warehouse's stock row, read by the statement that
                // writes the line: across shards that is a read the
                // transaction makes itself, between its statements.
                Target::Ours(db) if batch && !(SHARDED.load(Ordering::Relaxed) && lines.iter().any(|line| line.supply != w)) => new_order_batch(db, w, d, c, &lines).await,
                Target::Ours(db) => new_order_ours(db, w, d, c, &lines).await,
                Target::Pg(pg) => new_order_pg(target.pg(terminal), &pg.retried, w, d, c, &lines).await,
                Target::My(my) => new_order_my(target.my(terminal), &my.retried, w, d, c, &lines).await,
            }
        }
        1 => {
            let (c_w, c_d) = if rng.range(1, 100) <= 85 { (w, d) } else { (remote(rng, w, warehouses), rng.range(1, DISTRICTS)) };
            let customer = customer(rng);
            let amount = rng.range(100, 500_000);
            match target {
                Target::Ours(db) if batch => payment_batch(db, w, d, c_w, c_d, &customer, amount).await,
                Target::Ours(db) => payment_ours(db, w, d, c_w, c_d, &customer, amount).await,
                Target::Pg(pg) => payment_pg(target.pg(terminal), &pg.retried, w, d, c_w, c_d, &customer, amount).await,
                Target::My(my) => payment_my(target.my(terminal), &my.retried, w, d, c_w, c_d, &customer, amount).await,
            }
        }
        2 => {
            let customer = customer(rng);
            match target {
                Target::Ours(db) => order_status_ours(db, w, d, &customer).await,
                Target::Pg(pg) => order_status_pg(target.pg(terminal), &pg.retried, w, d, &customer).await,
                Target::My(my) => order_status_my(target.my(terminal), &my.retried, w, d, &customer).await,
            }
        }
        3 => {
            let carrier = rng.range(1, 10);
            match target {
                Target::Ours(db) if batch => delivery_batch(db, w, carrier).await,
                Target::Ours(db) => delivery_ours(db, w, carrier).await,
                Target::Pg(pg) => delivery_pg(target.pg(terminal), &pg.retried, w, carrier).await,
                Target::My(my) => delivery_my(target.my(terminal), &my.retried, w, carrier).await,
            }
        }
        _ => {
            let threshold = rng.range(10, 20);
            match target {
                Target::Ours(db) => stock_level_ours(db, w, d, threshold).await,
                Target::Pg(pg) => stock_level_pg(target.pg(terminal), &pg.retried, w, d, threshold).await,
                Target::My(my) => stock_level_my(target.my(terminal), &my.retried, w, d, threshold).await,
            }
        }
    }
}

/// What the terminals did: for each kind of transaction, the time each
/// took, and how many New-Orders were rolled back.
pub struct Mix {
    pub seconds: f64,
    pub latencies: Vec<Vec<Duration>>,
    pub rolled_back: u64,
}

/// Runs the mix from `terminals` terminals for `seconds`, terminal `t`
/// of warehouse `t % warehouses + 1`.
pub async fn run(target: &Target, terminals: usize, warehouses: i64, seconds: u64) -> Mix {
    run_as(target, terminals, warehouses, seconds, batches()).await
}

/// `run`, with New-Order, Payment and Delivery sent to this server as
/// batches if `batch`.
async fn run_as(target: &Target, terminals: usize, warehouses: i64, seconds: u64, batch: bool) -> Mix {
    let rolled_back = Arc::new(AtomicU64::new(0));
    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let mut tasks = Vec::new();
    for terminal in 0..terminals {
        let (target, rolled_back) = (target.clone(), rolled_back.clone());
        tasks.push(tokio::spawn(async move {
            let w = terminal as i64 % warehouses + 1;
            let mut rng = Rng::new(0x7_0000 + terminal as u64);
            let mut latencies = vec![Vec::new(); KINDS.len()];
            while Instant::now() < deadline {
                let kind = kind(&mut rng);
                let at = Instant::now();
                if one(&target, terminal, &mut rng, kind, w, warehouses, batch).await == Outcome::RolledBack {
                    rolled_back.fetch_add(1, Ordering::Relaxed);
                }
                latencies[kind].push(at.elapsed());
            }
            latencies
        }));
    }
    let mut latencies = vec![Vec::new(); KINDS.len()];
    for task in tasks {
        for (all, these) in latencies.iter_mut().zip(task.await.unwrap()) {
            all.extend(these);
        }
    }
    Mix { seconds: started.elapsed().as_secs_f64(), latencies, rolled_back: rolled_back.load(Ordering::Relaxed) }
}

// --------------------------------------------------------- consistency

/// The values of `columns` of the rows of `table` whose key begins with
/// `prefix`: whole numbers as they are, money in hundredths, a time as 1,
/// and NULL as nothing.
async fn read(target: &Target, table: &Table, columns: &[&str], prefix: &[i64]) -> Vec<Vec<Option<i64>>> {
    match target {
        Target::Ours(db) => {
            let rows = db.query(Query::table(table.name).range(KeyRange::eq(prefix.iter().copied())).columns(columns)).await.unwrap_or_else(|e| panic!("reading {}: {e}", table.name));
            rows.iter()
                .map(|row| {
                    row.values()
                        .iter()
                        .map(|value| match value {
                            Value::Null => None,
                            Value::Int(n) => Some(*n),
                            Value::Decimal(d) => Some(hundredths(d)),
                            Value::Timestamp(_) => Some(1),
                            other => panic!("{}: {other:?}", table.name),
                        })
                        .collect()
                })
                .collect()
        }
        Target::Pg(_) => {
            let exprs: Vec<String> = columns
                .iter()
                .map(|c| match table.kind(c) {
                    Int | IntOrNull => format!("{c}::int8"),
                    Money(..) => format!("({c} * 100)::int8"),
                    Time | TimeOrNull => format!("CASE WHEN {c} IS NULL THEN NULL ELSE 1::int8 END"),
                    kind => panic!("{c}: {kind:?}"),
                })
                .collect();
            let filter: Vec<String> = table.key.iter().take(prefix.len()).enumerate().map(|(n, c)| format!("{c} = ${}", n + 1)).collect();
            let sql = format!("SELECT {} FROM {} WHERE {}", exprs.join(", "), table.name, filter.join(" AND "));
            let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = prefix.iter().map(|n| n as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
            let rows = target.pg(0).query(&sql, &params).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
            rows.iter().map(|row| (0..columns.len()).map(|n| row.get::<_, Option<i64>>(n)).collect()).collect()
        }
        Target::My(_) => {
            let exprs: Vec<String> = columns
                .iter()
                .map(|c| match table.kind(c) {
                    Int | IntOrNull => c.to_string(),
                    Money(..) => format!("CAST({c} * 100 AS SIGNED)"),
                    Time | TimeOrNull => format!("CASE WHEN {c} IS NULL THEN NULL ELSE 1 END"),
                    kind => panic!("{c}: {kind:?}"),
                })
                .collect();
            let filter: Vec<String> = table.key.iter().take(prefix.len()).enumerate().map(|(n, c)| format!("{c} = ${}", n + 1)).collect();
            let sql = format!("SELECT {} FROM {} WHERE {}", exprs.join(", "), table.name, filter.join(" AND "));
            let params: Vec<P> = prefix.iter().map(|n| P::I(*n)).collect();
            let rows = target.my(0).query(&sql, &params).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
            rows.iter().map(|row| (0..columns.len()).map(|n| row.opt_int(n)).collect()).collect()
        }
    }
}

/// Checks the twelve consistency conditions of 3.3.2 over the whole
/// database. Returns what does not hold, a line for each condition that
/// fails and the first place it fails at.
pub async fn check(target: &Target, warehouses: i64) -> Vec<String> {
    let mut failed: Vec<(u32, String)> = Vec::new();
    let mut fail = |n: u32, what: String| {
        if !failed.iter().any(|(m, _)| *m == n) {
            failed.push((n, what));
        }
    };
    let get = |row: &Vec<Option<i64>>, n: usize| row[n].expect("a value");
    // For conditions 10 and 12, which cross warehouses: by customer.
    let mut paid: HashMap<(i64, i64, i64), i64> = HashMap::new();
    let mut delivered: HashMap<(i64, i64, i64), i64> = HashMap::new();
    let mut customers: HashMap<(i64, i64, i64), (i64, i64)> = HashMap::new();
    for w in 1..=warehouses {
        let w_ytd = get(&read(target, &WAREHOUSE, &["w_ytd"], &[w]).await[0], 0);
        let districts = read(target, &DISTRICT, &["d_id", "d_ytd", "d_next_o_id"], &[w]).await;
        let d_ytd_sum: i64 = districts.iter().map(|row| get(row, 1)).sum();
        if w_ytd != d_ytd_sum {
            fail(1, format!("warehouse {w}: W_YTD {w_ytd} against the sum of D_YTD {d_ytd_sum}, in hundredths"));
        }
        let history = read(target, &HISTORY, &["h_d_id", "h_c_w_id", "h_c_d_id", "h_c_id", "h_amount"], &[w]).await;
        let h_sum: i64 = history.iter().map(|row| get(row, 4)).sum();
        if w_ytd != h_sum {
            fail(8, format!("warehouse {w}: W_YTD {w_ytd} against the sum of H_AMOUNT {h_sum}"));
        }
        let mut h_by_district: HashMap<i64, i64> = HashMap::new();
        for row in &history {
            *h_by_district.entry(get(row, 0)).or_default() += get(row, 4);
            *paid.entry((get(row, 1), get(row, 2), get(row, 3))).or_default() += get(row, 4);
        }
        for district in &districts {
            let (d, d_ytd, next) = (get(district, 0), get(district, 1), get(district, 2));
            if d_ytd != h_by_district.get(&d).copied().unwrap_or(0) {
                fail(9, format!("district {w}/{d}: D_YTD {d_ytd} against the sum of H_AMOUNT {}", h_by_district.get(&d).copied().unwrap_or(0)));
            }
            let orders = read(target, &ORDER, &["o_id", "o_c_id", "o_carrier_id", "o_ol_cnt"], &[w, d]).await;
            let new_orders: HashSet<i64> = read(target, &NEW_ORDER, &["no_o_id"], &[w, d]).await.iter().map(|row| get(row, 0)).collect();
            let lines = read(target, &ORDER_LINE, &["ol_o_id", "ol_amount", "ol_delivery_d"], &[w, d]).await;
            let in_district = read(target, &CUSTOMER, &["c_id", "c_balance", "c_ytd_payment", "c_delivery_cnt"], &[w, d]).await;
            let max_o = orders.iter().map(|row| get(row, 0)).max().unwrap_or(0);
            if next - 1 != max_o || new_orders.iter().max().is_some_and(|max| *max != max_o) {
                fail(2, format!("district {w}/{d}: D_NEXT_O_ID - 1 is {}, the greatest O_ID {max_o}, the greatest NO_O_ID {:?}", next - 1, new_orders.iter().max()));
            }
            if let (Some(min), Some(max)) = (new_orders.iter().min(), new_orders.iter().max()) {
                if max - min + 1 != new_orders.len() as i64 {
                    fail(3, format!("district {w}/{d}: NEW-ORDER runs from {min} to {max} and holds {} rows", new_orders.len()));
                }
            }
            let ol_cnt_sum: i64 = orders.iter().map(|row| get(row, 3)).sum();
            if ol_cnt_sum != lines.len() as i64 {
                fail(4, format!("district {w}/{d}: the sum of O_OL_CNT is {ol_cnt_sum}, ORDER-LINE holds {} rows", lines.len()));
            }
            let mut lines_of: HashMap<i64, (i64, i64, i64)> = HashMap::new();
            for line in &lines {
                let entry = lines_of.entry(get(line, 0)).or_default();
                entry.0 += 1;
                if line[2].is_some() {
                    entry.1 += 1;
                    entry.2 += get(line, 1);
                }
            }
            for order in &orders {
                let (o, c, carrier, count) = (get(order, 0), get(order, 1), order[2], get(order, 3));
                if carrier.is_none() != new_orders.contains(&o) {
                    fail(5, format!("order {w}/{d}/{o}: O_CARRIER_ID {carrier:?}, and a NEW-ORDER row: {}", new_orders.contains(&o)));
                }
                let (n, done, amount) = lines_of.get(&o).copied().unwrap_or_default();
                if n != count {
                    fail(6, format!("order {w}/{d}/{o}: O_OL_CNT {count} against {n} lines"));
                }
                if done != if carrier.is_some() { n } else { 0 } {
                    fail(7, format!("order {w}/{d}/{o}: O_CARRIER_ID {carrier:?}, and {done} of {n} lines delivered"));
                }
                *delivered.entry((w, d, c)).or_default() += amount;
            }
            let delivery_cnt: i64 = in_district.iter().map(|row| get(row, 3)).sum();
            if orders.len() as i64 - new_orders.len() as i64 != 2_100 + delivery_cnt {
                fail(11, format!("district {w}/{d}: {} orders and {} new orders, and the sum of C_DELIVERY_CNT is {delivery_cnt}", orders.len(), new_orders.len()));
            }
            for row in &in_district {
                customers.insert((w, d, get(row, 0)), (get(row, 1), get(row, 2)));
            }
        }
    }
    for (key, (balance, ytd)) in &customers {
        let (delivered, paid) = (delivered.get(key).copied().unwrap_or(0), paid.get(key).copied().unwrap_or(0));
        if *balance != delivered - paid {
            fail(10, format!("customer {key:?}: C_BALANCE {balance} against {delivered} delivered less {paid} paid"));
        }
        if balance + ytd != delivered {
            fail(12, format!("customer {key:?}: C_BALANCE {balance} and C_YTD_PAYMENT {ytd} against {delivered} delivered"));
        }
    }
    failed.sort();
    failed.into_iter().map(|(n, what)| format!("condition {n}: {what}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_names_are_the_three_syllables_of_a_number() {
        assert_eq!(last_name(0), "BARBARBAR");
        assert_eq!(last_name(371), "PRICALLYOUGHT");
        assert_eq!(last_name(999), "EINGEINGEING");
    }

    #[test]
    fn nurand_stays_within_its_bounds_and_favours_some() {
        let mut rng = Rng::new(1);
        let mut seen = vec![0u32; 3_001];
        for _ in 0..300_000 {
            let n = rng.nurand(1023, 1, CUSTOMERS, C_ID);
            assert!((1..=CUSTOMERS).contains(&n));
            seen[n as usize] += 1;
        }
        // Not uniform: some customers are chosen far more than others.
        let most = *seen.iter().max().unwrap();
        assert!(most > 4 * 100, "the most chosen was chosen {most} times");
    }

    #[test]
    fn the_mix_is_the_specification_s() {
        let mut rng = Rng::new(2);
        let mut counts = [0u32; 5];
        for _ in 0..100_000 {
            counts[kind(&mut rng)] += 1;
        }
        let share = |n: usize| f64::from(counts[n]) / 100_000.0;
        assert!((share(0) - 0.45).abs() < 0.01 && (share(1) - 0.43).abs() < 0.01, "{counts:?}");
        for n in 2..5 {
            assert!((share(n) - 0.04).abs() < 0.005, "{counts:?}");
        }
    }

    #[test]
    fn a_remote_warehouse_is_another_one() {
        let mut rng = Rng::new(3);
        for _ in 0..1_000 {
            let other = remote(&mut rng, 2, 3);
            assert!(other == 1 || other == 3);
        }
        assert_eq!(remote(&mut rng, 1, 1), 1);
    }

    #[test]
    fn every_order_is_loaded_with_as_many_lines_as_it_says() {
        let mut lines: HashMap<(i64, i64), i64> = HashMap::new();
        rows(&ORDER_LINE, 1, |part| {
            for row in part {
                let (F::I(d), F::I(o)) = (&row[1], &row[2]) else { panic!() };
                *lines.entry((*d, *o)).or_default() += 1;
            }
        });
        let mut orders = 0;
        rows(&ORDER, 1, |part| {
            for row in part {
                let (F::I(d), F::I(o), F::I(count)) = (&row[1], &row[2], &row[6]) else { panic!() };
                assert_eq!(lines[&(*d, *o)], *count);
                orders += 1;
            }
        });
        assert_eq!(orders, DISTRICTS * ORDERS);
    }

    #[test]
    fn each_table_is_loaded_with_a_value_for_each_column() {
        for table in TABLES {
            let columns = table.loaded().count();
            let w = if table.name == "item" { 0 } else { 1 };
            let mut seen = 0;
            rows(table, w, |part| {
                for row in &part {
                    assert_eq!(row.len(), columns, "{}", table.name);
                }
                seen += part.len();
            });
            assert!(seen > 0, "{}", table.name);
        }
    }

    /// Removes its directory when dropped, whatever the test came to.
    struct Directory(std::path::PathBuf);

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_consistency_conditions_hold_after_the_mix_and_fail_where_the_data_is_broken() {
        let dir = Directory(std::env::temp_dir().join(format!("database-bench-tpcc-test-{}", std::process::id())));
        let config = database_server::ServerConfig { cache_bytes: 32 << 20, ..database_server::ServerConfig::new(&dir.0, "") };
        let here = database_server::Embedded::open_with(config).await.unwrap();
        let db = here.database("bench").await.unwrap();
        let target = Target::Ours(db.clone());
        load(&target, 1).await;
        assert_eq!(check(&target, 1).await, Vec::<String>::new(), "as loaded");
        for batch in [false, true] {
            let mix = run_as(&target, 4, 1, 2, batch).await;
            assert!(mix.latencies.iter().all(|kind| !kind.is_empty()), "every kind ran: {:?}", mix.latencies.iter().map(Vec::len).collect::<Vec<_>>());
            assert!(mix.rolled_back > 0 || mix.latencies[0].len() < 300, "a New-Order of an unused item is rolled back");
            assert_eq!(check(&target, 1).await, Vec::<String>::new(), "after the mix, as batches: {batch}");
        }
        // A district paid without its warehouse, and an order that lost a line.
        db.update(Update::table("district").key([1, 1]).set("d_ytd", col("d_ytd") + Decimal::new(1, 2))).await.unwrap();
        db.delete(Delete::from("order_line").key([1, 1, 1, 1])).await.unwrap();
        let failed: Vec<String> = check(&target, 1).await.iter().map(|line| line.split(':').next().unwrap().to_string()).collect();
        assert_eq!(failed, ["condition 1", "condition 4", "condition 6", "condition 9"]);
        drop((db, target));
        here.close().await.unwrap();
    }

    #[test]
    fn the_schema_in_sql_names_each_key_and_index() {
        let sql = sql_schema();
        assert!(sql.contains(&"CREATE INDEX orders_customer ON orders (o_w_id, o_d_id, o_c_id, o_id DESC)".to_string()));
        assert!(sql.iter().any(|s| s.starts_with("CREATE TABLE history (h_w_id int8 NOT NULL, h_id uuid NOT NULL DEFAULT gen_random_uuid(),") && s.ends_with("PRIMARY KEY (h_w_id, h_id))")));
    }
}
