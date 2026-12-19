//! Summary indexes: totals per group, kept by every write.
//!
//! The first test is differential. It writes rows at random (inserts,
//! updates that move rows between groups and change what they count,
//! deletes, transactions rolled back) and after each commit reads every
//! summary index and the grouped query over the rows that it stands for:
//! the two must give the same groups with the same totals. `check`
//! builds each summary again from the rows now and then, and the
//! database is reopened at the end and compared once more.
//!
//! The tests after it take the rules one at a time (R-Q25).

mod common;

use std::sync::Arc;

use common::*;
use hoie_database_engine::db::Database;
use hoie_database_engine::vfs::{MemVfs, Rng};
use database_protocol::error::ErrorCode;
use database_protocol::expr::*;
use database_protocol::message::Ddl;
use database_protocol::query::*;
use database_protocol::schema::*;
use database_protocol::value::{Type, Value};

const TEXTS: [&str; 7] = ["", "a", "ab", "b", "é", "zz", "a\0"];
// 10 and 10.0 are one key and two values: a member whose key stays
// while its value changes.
const DECIMALS: [&str; 7] = ["0", "1.5", "-2.25", "10", "10.0", "0.001", "7.10"];

fn table() -> TableDef {
    TableDef::new("t")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("g", Type::Int).nullable())
        .column(ColumnDef::new("h", Type::Text).nullable())
        .column(ColumnDef::new("tags", Type::list(Type::Text)).nullable())
        .column(ColumnDef::new("i", Type::Int).nullable())
        .column(ColumnDef::new("d", Type::Decimal(None)).nullable())
        .column(ColumnDef::new("m", Type::decimal(12, 2)).nullable())
        .column(ColumnDef::new("at", Type::Timestamp).nullable())
        .column(ColumnDef::new("f", Type::Float).nullable())
        .column(ColumnDef::new("flag", Type::Bool))
        .primary_key(["id"])
}

/// A summary index and the query whose groups it keeps: `group_by`
/// its keys, after its filter and `each`, selecting the keys and totals.
struct Case {
    def: IndexDef,
    query: Query,
}

/// `count(x)`: the rows where `x` is not NULL.
fn count_of(arg: Expr) -> Expr {
    Expr::Agg { func: AggFunc::Count, arg: Some(Box::new(arg)), filter: None, distinct: false }
}

fn totals() -> Vec<(&'static str, Expr)> {
    vec![
        ("n", count()),
        ("with_i", count_of(col("i"))),
        ("sum_i", sum(col("i"))),
        ("sum_d", sum(col("d"))),
        ("sum_m", sum(col("m")).filter(col("flag"))),
        ("first_at", min(col("at"))),
        ("last_at", max(col("at"))),
        ("last_h", max(col("h"))),
        ("first_d", min(col("d")).filter(col("i").gt(0))),
        ("last_f", max(col("f"))),
        ("flagged", count().filter(col("flag"))),
    ]
}

fn cases() -> Vec<Case> {
    let select = |q: Query, keys: &[(&str, Expr)]| {
        let mut q = q.group_by(keys.iter().map(|(_, e)| e.clone()));
        for (name, e) in keys {
            q = q.select(name, e.clone());
        }
        for (name, e) in totals() {
            q = q.select(name, e);
        }
        q
    };
    vec![
        // An owner and the items of a list, as the mail's accounts are.
        Case {
            def: IndexDef::new("by_tag").on(["g"]).on_each(col("tags")).filter(col("flag").or(col("i").gt(2))).summary(["g", "tag"], totals()),
            query: select(Query::table("t").whole().filter(col("flag").or(col("i").gt(2))).each("tag", col("tags")), &[("g", col("g")), ("tag", col("tag"))]),
        },
        // No keys: one group of every row.
        Case {
            def: IndexDef::new("all_rows").summary(Vec::<&str>::new(), totals()),
            query: select(Query::table("t").whole(), &[]),
        },
        // An expression and a descending key.
        Case {
            def: IndexDef { keys: vec![IndexKey { expr: col("h"), desc: true, each: false }, IndexKey { expr: col("g").gt(1), desc: false, each: false }], ..IndexDef::new("by_h").summary(["h", "big"], totals()) },
            query: select(Query::table("t").whole(), &[("h", col("h")), ("big", col("g").gt(1))]),
        },
    ]
}

fn pick<T: Clone>(rng: &mut Rng, items: &[T]) -> T {
    items[rng.below(items.len() as u64) as usize].clone()
}

fn random_value(rng: &mut Rng, column: &str) -> Value {
    let value = match column {
        "g" => Value::Int(rng.below(4) as i64),
        "h" => Value::Text(pick(rng, &TEXTS).to_string()),
        "tags" => {
            let n = rng.below(4);
            Value::List((0..n).map(|_| Value::Text(pick(rng, &TEXTS[..4]).to_string())).collect())
        }
        "i" => Value::Int(rng.below(9) as i64 - 3),
        "d" | "m" => Value::Decimal(pick(rng, &DECIMALS).parse().unwrap()),
        "at" => Value::Timestamp(rng.below(1000) as i64 * 1_000_000),
        "f" => Value::Float(pick(rng, &[-1.5, 0.0, 2.5, 1e300, f64::INFINITY])),
        "flag" => return Value::Bool(rng.chance(2)),
        _ => unreachable!(),
    };
    if rng.chance(6) {
        Value::Null
    } else {
        value
    }
}

const COLUMNS: [&str; 9] = ["g", "h", "tags", "i", "d", "m", "at", "f", "flag"];

fn insert(rng: &mut Rng, id: i64) -> Insert {
    COLUMNS.iter().fold(Insert::into("t").set("id", id), |ins, c| ins.set(c, random_value(rng, c)))
}

/// Rows of a result, sorted the same way whatever order they came in.
fn sorted(rows: Vec<Vec<Value>>) -> Vec<String> {
    let mut out: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

fn compare(db: &Arc<Database>, cases: &[Case], step: &str) {
    let txn = db.begin_read();
    for case in cases {
        let kept = txn.query(&Query::table("t").index(&case.def.name, KeyRange::all()), None).unwrap();
        let counted = txn.query(&case.query, None).unwrap();
        assert_eq!(kept.columns, counted.columns, "{step}: the columns of {}", case.def.name);
        assert_eq!(sorted(kept.rows), sorted(counted.rows), "{step}: the groups of {}", case.def.name);
    }
}

fn write(db: &Arc<Database>, rng: &mut Rng, next_id: &mut i64) {
    let mut txn = db.begin_write(WAIT, false).unwrap();
    for _ in 0..1 + rng.below(6) {
        match rng.below(10) {
            0..=3 => {
                txn.insert(&insert(rng, *next_id), None).unwrap();
                *next_id += 1;
            }
            4..=6 => {
                let column = pick(rng, &COLUMNS);
                let mut upd = Update::table("t").whole().set(column, random_value(rng, column));
                upd = if rng.chance(3) { upd.filter(col("g").eq(rng.below(4) as i64)) } else { upd.filter(col("id").eq(rng.below(*next_id as u64 + 1) as i64)) };
                txn.update(&upd, None).unwrap();
            }
            7 => {
                // Moves a row's whole counting at once.
                let id = rng.below(*next_id as u64 + 1) as i64;
                let upd = COLUMNS.iter().fold(Update::table("t").whole(), |u, c| u.set(c, random_value(rng, c))).filter(col("id").eq(id));
                txn.update(&upd, None).unwrap();
            }
            _ => {
                txn.delete(&Delete::from("t").whole().filter(col("id").eq(rng.below(*next_id as u64 + 1) as i64)), None).unwrap();
            }
        }
    }
    if rng.chance(8) {
        // Dropped unfinished: nothing of it stays.
        drop(txn);
    } else {
        txn.commit().unwrap();
    }
}

#[test]
fn a_summary_index_gives_what_its_grouped_query_gives_after_any_writes() {
    // R-Q25
    // SUMMARY_SEEDS=200 for a longer hunt.
    let seeds: u64 = std::env::var("SUMMARY_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(12);
    for seed in 0..seeds {
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let db = engine.create_database("test").unwrap();
        let cases = cases();
        let mut rng = Rng::new(seed);
        // Some of the indexes are made first, the rest over rows that
        // are already there.
        let early = rng.below(cases.len() as u64 + 1) as usize;
        let mut def = table();
        for case in &cases[..early] {
            def = def.index(case.def.clone());
        }
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let mut next_id = 0;
        for _ in 0..20 {
            write(&db, &mut rng, &mut next_id);
        }
        let mut txn = db.begin_write(WAIT, false).unwrap();
        for case in &cases[early..] {
            txn.ddl(&Ddl::CreateIndex { table: "t".into(), index: case.def.clone(), if_not_exists: false }, None).unwrap();
        }
        txn.commit().unwrap();
        for step in 0..120 {
            write(&db, &mut rng, &mut next_id);
            compare(&db, &cases, &format!("seed {seed}, step {step}"));
            if step % 30 == 29 {
                db.check().unwrap_or_else(|e| panic!("seed {seed}, step {step}: {e}"));
            }
        }
        drop(db);
        engine.close().unwrap();
        let engine = open(&vfs);
        let db = engine.database("test").unwrap();
        compare(&db, &cases, &format!("seed {seed}, reopened"));
        db.check().unwrap();
    }
}

fn mails() -> TableDef {
    TableDef::new("mails")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("user_id", Type::Int))
        .column(ColumnDef::new("to", Type::Json))
        .column(ColumnDef::new("date", Type::Timestamp))
        .column(ColumnDef::new("read", Type::Bool).default(false))
        .column(ColumnDef::new("expunged", Type::Bool).default(false))
        .primary_key(["id"])
        .index(
            IndexDef::new("accounts")
                .on(["user_id"])
                .on_each(col("to").json_pluck("address"))
                .filter(col("expunged").eq(false))
                .summary(["user_id", "address"], [("count", count()), ("unread", count().filter(col("read").eq(false))), ("latest", max(col("date")))]),
        )
}

fn mail(id: i64, user: i64, to: &[&str], date: i64) -> Insert {
    let to: Vec<database_protocol::value::Json> = to.iter().map(|a| database_protocol::json!({"address": a})).collect();
    Insert::into("mails").set("id", id).set("user_id", user).set("to", Value::Json(database_protocol::value::Json::Array(to))).set("date", Value::Timestamp(date))
}

fn setup(engine: &hoie_database_engine::engine::Engine, def: TableDef) -> Arc<Database> {
    let db = engine.create_database("test").unwrap();
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
    db
}

fn run(db: &Arc<Database>, f: impl FnOnce(&mut hoie_database_engine::db::WriteTxn)) {
    let mut txn = db.begin_write(WAIT, false).unwrap();
    f(&mut txn);
    txn.commit().unwrap();
}

fn accounts(db: &Arc<Database>, user: i64) -> Vec<Vec<Value>> {
    db.begin_read().query(&Query::table("mails").index("accounts", KeyRange::eq([user])), None).unwrap().rows
}

#[test]
fn a_read_costs_the_groups_and_no_rows() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, mails());
    run(&db, |txn| {
        for n in 0..300 {
            txn.insert(&mail(n, n % 2, &[["a@x", "b@x", "c@y"][n as usize % 3], "a@x"], n), None).unwrap();
        }
    });
    let txn = db.begin_read();
    let groups = txn.query(&Query::table("mails").index("accounts", KeyRange::eq([1])).filter(col("address").like("%@x")).order_by(col("latest").desc()), None).unwrap();
    let read = txn.take_read();
    assert_eq!((read.entries, read.rows), (3, 0), "three groups of user 1 read, and no row");
    assert_eq!(groups.columns, ["user_id", "address", "count", "unread", "latest"]);
    // Every mail of user 1 names a@x; b@x is named by those whose number
    // is 1 more than a multiple of 3, among the odd ones.
    assert_eq!(groups.rows[0][1], Value::Text("a@x".into()));
    assert_eq!(groups.rows[0][2], Value::Int(150));
    assert_eq!(groups.rows[0][4], Value::Timestamp(299));
    assert_eq!(groups.rows.len(), 2);
}

#[test]
fn the_newest_mail_leaving_gives_the_next_newest() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, mails());
    run(&db, |txn| {
        for (id, date) in [(1, 10), (2, 30), (3, 20)] {
            txn.insert(&mail(id, 7, &["a@x"], date), None).unwrap();
        }
    });
    assert_eq!(accounts(&db, 7), [vec![Value::Int(7), Value::Text("a@x".into()), Value::Int(3), Value::Int(3), Value::Timestamp(30)]]);
    // Expunged: out of the group, which now ends at the next newest.
    run(&db, |txn| {
        txn.update(&Update::table("mails").whole().set("expunged", true).filter(col("id").eq(2)), None).unwrap();
    });
    assert_eq!(accounts(&db, 7), [vec![Value::Int(7), Value::Text("a@x".into()), Value::Int(2), Value::Int(2), Value::Timestamp(20)]]);
    // Read: counted, but no longer unread.
    run(&db, |txn| {
        txn.update(&Update::table("mails").whole().set("read", true).filter(col("id").eq(3)), None).unwrap();
    });
    assert_eq!(accounts(&db, 7), [vec![Value::Int(7), Value::Text("a@x".into()), Value::Int(2), Value::Int(1), Value::Timestamp(20)]]);
    // The last mail of the address gone: so is its group.
    run(&db, |txn| {
        txn.delete(&Delete::from("mails").whole().filter(col("id").ne(2)), None).unwrap();
    });
    assert!(accounts(&db, 7).is_empty());
    db.check().unwrap();
}

#[test]
fn a_mail_that_names_an_address_twice_counts_once_under_it() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, mails());
    run(&db, |txn| {
        txn.insert(&mail(1, 1, &["a@x", "a@x", "b@x"], 5), None).unwrap();
    });
    let counts: Vec<(Value, Value)> = accounts(&db, 1).into_iter().map(|r| (r[1].clone(), r[2].clone())).collect();
    assert_eq!(counts, [(Value::Text("a@x".into()), Value::Int(1)), (Value::Text("b@x".into()), Value::Int(1))]);
}

#[test]
fn a_summary_index_is_refused_what_it_could_not_keep() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = engine.create_database("test").unwrap();
    let base = || table().index(IndexDef::new("x").on(["g"]).summary(["g"], [("n", count())]));
    let refused = |def: TableDef, why: &str| {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let e = txn.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap_err().into_db();
        assert_eq!(e.code, ErrorCode::InvalidRequest, "{why}: {e:?}");
        assert!(e.message.contains(why), "{why}: {}", e.message);
    };
    let with = |index: IndexDef| table().index(index);
    refused(with(IndexDef::new("x").on(["g"]).unique().summary(["g"], [("n", count())])), "cannot be unique");
    refused(with(IndexDef::new("x").on(["g", "h"]).summary(["g"], [("n", count())])), "has 2 keys and names 1");
    refused(with(IndexDef::new("x").on(["g"]).summary(["g"], [("g", count())])), "names \"g\" twice");
    refused(with(IndexDef::new("x").on(["g"]).summary(["g"], [("n", avg(col("i")))])), "keep a sum and a count");
    refused(with(IndexDef::new("x").on(["g"]).summary(["g"], [("n", count().distinct())])), "no distinct totals");
    refused(with(IndexDef::new("x").on(["g"]).summary(["g"], [("n", col("i"))])), "must be count, sum, min or max");
    refused(with(IndexDef::new("x").on(["g"]).summary(["g"], [("n", max(now()))])), "the clock");
    // And the one that is right is taken.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::CreateTable { def: base(), if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
}

#[test]
fn a_sum_of_floats_is_refused_at_the_write_and_nothing_is_kept() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, table().index(IndexDef::new("x").on(["g"]).summary(["g"], [("total", sum(col("f")))])));
    let mut txn = db.begin_write(WAIT, false).unwrap();
    let e = txn.insert(&Insert::into("t").set("id", 1).set("g", 1).set("f", 1.5).set("flag", true), None).unwrap_err().into_db();
    assert_eq!(e.code, ErrorCode::TypeMismatch, "{e:?}");
    assert!(e.message.contains("sums integers and decimals"), "{}", e.message);
    drop(txn);
    // A row whose float is NULL counts nowhere, and is taken.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.insert(&Insert::into("t").set("id", 2).set("g", 1).set("flag", true), None).unwrap();
    txn.commit().unwrap();
    let rows = db.begin_read().query(&Query::table("t").index("x", KeyRange::all()), None).unwrap().rows;
    assert_eq!(rows, [vec![Value::Int(1), Value::Null]]);
}

#[test]
fn rows_are_not_found_for_a_write_through_a_summary_index() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, mails());
    run(&db, |txn| {
        txn.insert(&mail(1, 1, &["a@x"], 5), None).unwrap();
    });
    let mut txn = db.begin_write(WAIT, false).unwrap();
    let e = txn.delete(&Delete::from("mails").index("accounts", KeyRange::all()), None).unwrap_err().into_db();
    assert!(e.message.contains("is a summary index"), "{}", e.message);
}

#[test]
fn a_decimal_sum_answers_at_the_scale_of_the_decimals_still_in_it() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, table().index(IndexDef::new("x").on(["g"]).summary(["g"], [("total", sum(col("d"))), ("ints", sum(col("i")))])));
    let row = |id: i64, d: &str| Insert::into("t").set("id", id).set("g", 0).set("i", id).set("d", Value::Decimal(d.parse().unwrap())).set("flag", true);
    run(&db, |txn| {
        txn.insert(&row(1, "1.5"), None).unwrap();
        txn.insert(&row(2, "0.125"), None).unwrap();
        txn.insert(&row(3, "2"), None).unwrap();
    });
    let total = || db.begin_read().query(&Query::table("t").index("x", KeyRange::all()).columns(["total", "ints"]), None).unwrap().rows[0].clone();
    assert_eq!(format!("{}", total()[0]), "3.625");
    assert_eq!(total()[1], Value::Int(6));
    run(&db, |txn| {
        txn.delete(&Delete::from("t").whole().filter(col("id").eq(2)), None).unwrap();
    });
    // As a query would add 1.5 and 2: at one digit after the point.
    assert_eq!(format!("{}", total()[0]), "3.5");
    db.check().unwrap();
}

#[test]
fn a_minimum_of_integers_and_decimals_is_by_value_and_the_next_best_too() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let def = table().index(IndexDef::new("x").on(["g"]).summary(["g"], [("least", min(call(Func::Coalesce, [col("d"), col("i")])))]));
    let db = setup(&engine, def);
    run(&db, |txn| {
        txn.insert(&Insert::into("t").set("id", 1).set("g", 0).set("i", 10).set("flag", true), None).unwrap();
        txn.insert(&Insert::into("t").set("id", 2).set("g", 0).set("d", Value::Decimal("1".parse().unwrap())).set("flag", true), None).unwrap();
        txn.insert(&Insert::into("t").set("id", 3).set("g", 0).set("d", Value::Decimal("2".parse().unwrap())).set("flag", true), None).unwrap();
    });
    let least = || format!("{}", db.begin_read().query(&Query::table("t").index("x", KeyRange::all()).columns(["least"]), None).unwrap().rows[0][0]);
    assert_eq!(least(), "1");
    run(&db, |txn| {
        txn.delete(&Delete::from("t").whole().filter(col("id").eq(2)), None).unwrap();
    });
    // 2 is less than 10: members sort by value, not by kind.
    assert_eq!(least(), "2");
    db.check().unwrap();
}

#[test]
fn groups_join_read_backwards_and_are_no_way_to_walk_a_tree() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, table().index(IndexDef::new("by_g").on(["g"]).summary(["g"], [("n", count())])));
    run(&db, |txn| {
        for (id, g) in [(1, 1), (2, 1), (3, 3)] {
            txn.insert(&Insert::into("t").set("id", id).set("g", g).set("flag", true), None).unwrap();
        }
    });
    let txn = db.begin_read();
    // A left join that finds no group pads with the group's columns.
    let joined = Query::table("t").alias("a").whole().left_join(Query::table("t").alias("s").index("by_g", KeyRange::eq([col("a.id")]))).select("id", col("a.id")).select("n", col("s.n"));
    let rows = txn.query(&joined, None).unwrap().rows;
    assert_eq!(rows, [vec![Value::Int(1), Value::Int(2)], vec![Value::Int(2), Value::Null], vec![Value::Int(3), Value::Int(1)]]);
    // Backwards, in the keys' order reversed.
    let back = txn.query(&Query::table("t").index("by_g", KeyRange::all()).reverse().columns(["g"]), None).unwrap().rows;
    assert_eq!(back, [vec![Value::Int(3)], vec![Value::Int(1)]]);
    // Its entries are groups, not rows: no tree is walked through it.
    let e = txn.query(&Query::table("t").descendants([[1]], "g", "by_g"), None).unwrap_err().into_db();
    assert!(e.message.contains("not an ordered index"), "{}", e.message);
}

fn texts() -> TableDef {
    TableDef::new("t")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("a", Type::Text).nullable())
        .column(ColumnDef::new("b", Type::Text).nullable())
        .column(ColumnDef::new("c", Type::Text).nullable())
        .primary_key(["id"])
}

fn row(id: i64, a: Option<String>, b: Option<String>, c: Option<String>) -> Insert {
    let v = |t: Option<String>| t.map_or(Value::Null, Value::Text);
    Insert::into("t").set("id", id).set("a", v(a)).set("b", v(b)).set("c", v(c))
}

fn read_all(db: &Arc<Database>, index: &str) -> Vec<Vec<Value>> {
    db.begin_read().query(&Query::table("t").index(index, KeyRange::all()), None).unwrap().rows
}

#[test]
fn a_long_minimum_is_kept_as_long_as_an_ordered_index_keeps_a_key_and_a_row_leaving_is_never_refused() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let mins = IndexDef::new("mins").summary(Vec::<&str>::new(), [("a", min(col("a"))), ("b", min(col("b"))), ("c", min(col("c")))]);
    let db = setup(&engine, texts().index(mins).index(IndexDef::new("tops").summary(Vec::<&str>::new(), [("top", max(col("a")))])));
    let long = |n: usize, ch: &str| Some(ch.repeat(n));
    // A value of 1,800 bytes: what an ordered index takes as a key.
    run(&db, |txn| {
        txn.insert(&row(1, long(1, "a"), long(1, "a"), long(1, "a")), None).unwrap();
        txn.insert(&row(2, long(700, "x"), long(700, "y"), long(700, "z")), None).unwrap();
        txn.insert(&row(3, long(1_800, "~"), None, None), None).unwrap();
    });
    assert_eq!(read_all(&db, "tops"), [vec![Value::Text("~".repeat(1_800))]]);
    // The best leaving makes the long ones the best: nothing to refuse.
    run(&db, |txn| {
        txn.delete(&Delete::from("t").whole().filter(col("id").eq(1)), None).unwrap();
    });
    assert_eq!(read_all(&db, "mins"), [vec![Value::Text("x".repeat(700)), Value::Text("y".repeat(700)), Value::Text("z".repeat(700))]]);
    run(&db, |txn| {
        txn.update(&Update::table("t").whole().set("b", Value::Null).set("c", Value::Null).filter(col("id").eq(2)), None).unwrap();
    });
    assert_eq!(read_all(&db, "mins"), [vec![Value::Text("x".repeat(700)), Value::Null, Value::Null]]);
    // Made over rows already there.
    run(&db, |txn| {
        txn.insert(&row(4, long(700, "p"), long(700, "q"), long(700, "r")), None).unwrap();
        txn.ddl(&Ddl::CreateIndex { table: "t".into(), index: IndexDef::new("later").summary(Vec::<&str>::new(), [("a", min(col("a"))), ("b", min(col("b"))), ("c", min(col("c")))]), if_not_exists: false }, None).unwrap();
    });
    assert_eq!(read_all(&db, "later"), [vec![Value::Text("p".repeat(700)), Value::Text("q".repeat(700)), Value::Text("r".repeat(700))]]);
    db.check().unwrap();
    // Longer than any key: refused as a key is, with nothing kept.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    let e = txn.insert(&row(5, long(2_000, "~"), None, None), None).unwrap_err().into_db();
    assert_eq!(e.code, ErrorCode::KeyTooLong, "{e:?}");
}

#[test]
fn a_group_whose_keys_do_not_fit_twice_is_refused_as_too_long_a_key() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, texts().index(IndexDef::new("by_a").on(["a"]).summary(["a"], [("n", count())])));
    run(&db, |txn| {
        txn.insert(&row(1, Some("k".repeat(900)), None, None), None).unwrap();
    });
    let mut txn = db.begin_write(WAIT, false).unwrap();
    let e = txn.insert(&row(2, Some("k".repeat(1_100)), None, None), None).unwrap_err().into_db();
    assert_eq!(e.code, ErrorCode::KeyTooLong, "{e:?}");
    assert!(e.message.contains("held twice") && e.message.contains("(2,020 - 10) / 2"), "{}", e.message);
    drop(txn);
    assert_eq!(read_all(&db, "by_a"), [vec![Value::Text("k".repeat(900)), Value::Int(1)]]);
    db.check().unwrap();
}

#[test]
fn two_nans_in_a_list_are_one_key_and_count_the_row_once() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let def = TableDef::new("t").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("xs", Type::list(Type::Float))).primary_key(["id"]);
    let db = setup(&engine, def.index(IndexDef::new("by_x").on_each(col("xs")).summary(["x"], [("n", count())])));
    run(&db, |txn| {
        txn.insert(&Insert::into("t").set("id", 1).set("xs", Value::List(vec![Value::Float(f64::NAN), Value::Float(f64::NAN), Value::Float(1.0)])), None).unwrap();
    });
    let counts: Vec<Value> = read_all(&db, "by_x").into_iter().map(|r| r[1].clone()).collect();
    assert_eq!(counts, [Value::Int(1), Value::Int(1)]);
    run(&db, |txn| {
        txn.delete(&Delete::from("t").whole().filter(col("id").eq(1)), None).unwrap();
    });
    assert!(read_all(&db, "by_x").is_empty());
    db.check().unwrap();
}

/// A table of an integer id, a text key and a decimal, with summary index
/// `by_k` on the key keeping `totals`.
fn keyed(totals: Vec<(String, Expr)>) -> TableDef {
    let names: Vec<&str> = if totals.is_empty() { vec![] } else { vec!["k"] };
    let def = TableDef::new("t")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("k", Type::Text))
        .column(ColumnDef::new("d", Type::Decimal(None)).nullable())
        .primary_key(["id"]);
    def.index(IndexDef::new("by_k").on(["k"]).summary(names, totals))
}

/// `count` counts, `sums` sums and `bests` maximums, named apart.
fn totals_of(counts: usize, sums: usize, bests: usize) -> Vec<(String, Expr)> {
    let mut out: Vec<(String, Expr)> = Vec::new();
    out.extend((0..counts).map(|n| (format!("c{n}"), count())));
    out.extend((0..sums).map(|n| (format!("s{n}"), sum(if n % 2 == 0 { col("id") } else { col("d") }))));
    out.extend((0..bests).map(|n| (format!("b{n}"), max(col("id")))));
    out
}

/// The longest text key, of 128 bytes or more, a group of these totals
/// can be made with, as `docs/CLIENT.md` states it: (2,020 - T) / 2,
/// where T is 10 for each count, 37 for each sum and 11 for each
/// minimum or maximum.
fn longest_key(counts: usize, sums: usize, bests: usize) -> usize {
    (2_020 - (10 * counts + 37 * sums + 11 * bests)) / 2
}

#[test]
fn a_group_is_made_with_keys_up_to_the_stated_room_and_not_a_byte_more() {
    // The reviewer's table, and the most totals there can be.
    for (counts, sums, bests) in [(1, 0, 0), (3, 0, 1), (0, 1, 0), (1, 1, 1), (1, 2, 1), (1, 3, 0), (0, 5, 0), (0, 32, 0), (11, 11, 10)] {
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let db = setup(&engine, keyed(totals_of(counts, sums, bests)));
        let n = longest_key(counts, sums, bests);
        let what = format!("{counts} counts, {sums} sums, {bests} maximums: {n} bytes");
        run(&db, |txn| {
            txn.insert(&Insert::into("t").set("id", 1).set("k", "k".repeat(n)), None).unwrap_or_else(|e| panic!("{what}: {e}"));
        });
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let e = txn.insert(&Insert::into("t").set("id", 2).set("k", "k".repeat(n + 1)), None).unwrap_err().into_db();
        assert_eq!(e.code, ErrorCode::KeyTooLong, "{what}: {e:?}");
        assert!(e.message.contains("would take up to"), "{what}: {}", e.message);
        drop(txn);
        db.check().unwrap();
    }
}

#[test]
fn a_summary_of_no_keys_counts_rows_whatever_totals_it_keeps() {
    for (counts, sums, bests) in [(0, 32, 0), (10, 11, 11), (32, 0, 0)] {
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let def = TableDef::new("t").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("d", Type::Decimal(None)).nullable()).primary_key(["id"]);
        let db = setup(&engine, def.index(IndexDef::new("all").summary(Vec::<&str>::new(), totals_of(counts, sums, bests))));
        run(&db, |txn| {
            for id in 0..31i64 {
                let d = if id == 0 { "1".to_string() } else { format!("1.{}", "0".repeat(id as usize)) };
                txn.insert(&Insert::into("t").set("id", id).set("d", Value::Decimal(d.parse().unwrap())), None).unwrap();
            }
        });
        let rows = db.begin_read().query(&Query::table("t").index("all", KeyRange::all()), None).unwrap().rows;
        assert_eq!(rows.len(), 1, "{counts} {sums} {bests}");
        db.check().unwrap();
    }
}

#[test]
fn a_group_made_at_its_limit_takes_any_rows_and_scales_after() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    // A count, two sums and a maximum, keyed at the very most they leave.
    let db = setup(&engine, keyed(totals_of(1, 2, 1)));
    let key = "k".repeat(longest_key(1, 2, 1));
    run(&db, |txn| {
        for id in 1..=20_000 {
            txn.insert(&Insert::into("t").set("id", id).set("k", key.as_str()).set("d", Value::Decimal("0".parse().unwrap())), None).unwrap();
        }
    });
    // Decimals of every scale, each brought by an update that moves no row.
    run(&db, |txn| {
        for scale in 0..=30usize {
            let d = if scale == 0 { "1".to_string() } else { format!("1.{}", "0".repeat(scale)) };
            txn.update(&Update::table("t").whole().set("d", Value::Decimal(d.parse().unwrap())).filter(col("id").eq(scale as i64 + 1)), None).unwrap();
        }
    });
    let rows = read_all(&db, "by_k");
    assert_eq!(rows[0][1], Value::Int(20_000));
    assert_eq!(format!("{}", rows[0][3]), format!("31.{}", "0".repeat(30)));
    run(&db, |txn| {
        txn.delete(&Delete::from("t").whole().filter(col("id").gt(10)), None).unwrap();
    });
    let rows = read_all(&db, "by_k");
    assert_eq!(rows[0][1], Value::Int(10));
    // What is left is of scales 0 to 9: the sum comes down to 9.
    assert_eq!(format!("{}", rows[0][3]), format!("10.{}", "0".repeat(9)));
    db.check().unwrap();
}

/// Takes out the first entry of summary index `index` whose key starts
/// with `first`, behind the writes' back, as damage would.
fn damage(db: &Arc<Database>, index: &str, first: u8) {
    let mut txn = db.begin_write(WAIT, false).unwrap();
    let tx = txn.raw().unwrap();
    let table = tx.catalog.tables.get("mails").unwrap().clone();
    let i = table.index(index).unwrap();
    let key = {
        let mut cursor = hoie_database_engine::btree::Cursor::new(&tx.writer, table.index_roots[i]);
        cursor.seek(&[first]).unwrap();
        cursor.key().unwrap().to_vec()
    };
    let (root, found) = hoie_database_engine::btree::delete(&mut tx.writer, table.index_roots[i], &key).unwrap();
    assert!(found);
    Arc::make_mut(tx.catalog.tables.get_mut("mails").unwrap()).index_roots[i] = root;
    txn.commit().unwrap();
}

#[test]
fn the_check_names_the_summary_index_it_finds_damaged() {
    for (first, what) in [(0x01, "lacks a member"), (0x00, "lacks 1 groups")] {
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let db = setup(&engine, mails());
        run(&db, |txn| {
            for n in 0..20 {
                txn.insert(&mail(n, 1, &["a@x", "b@x"], n), None).unwrap();
            }
        });
        db.check().unwrap();
        damage(&db, "accounts", first);
        let e = db.check().unwrap_err().to_string();
        assert!(e.contains("summary index \"accounts\"") && e.contains(what), "{e}");
    }
}

#[test]
fn the_check_names_the_summary_index_whose_group_does_not_read() {
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = setup(&engine, mails());
    run(&db, |txn| {
        txn.insert(&mail(1, 1, &["a@x"], 1), None).unwrap();
    });
    // The group's entry made one byte, behind the writes' back.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    let tx = txn.raw().unwrap();
    let table = tx.catalog.tables.get("mails").unwrap().clone();
    let i = table.index("accounts").unwrap();
    let key = {
        let mut cursor = hoie_database_engine::btree::Cursor::new(&tx.writer, table.index_roots[i]);
        cursor.seek(&[0x00]).unwrap();
        cursor.key().unwrap().to_vec()
    };
    let (root, _) = hoie_database_engine::btree::put(&mut tx.writer, table.index_roots[i], &key, &[0xFF]).unwrap();
    Arc::make_mut(tx.catalog.tables.get_mut("mails").unwrap()).index_roots[i] = root;
    txn.commit().unwrap();
    let e = db.check().unwrap_err().to_string();
    assert!(e.contains("summary index \"accounts\"") && e.contains("malformed"), "{e}");
}

#[test]
fn the_check_names_the_summary_index_whose_counts_of_scales_are_damaged() {
    // Each way a count of a scale can be wrong: gone, one too many, or
    // holding another count.
    for how in ["taken out", "added", "changed"] {
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let db = setup(&engine, keyed(totals_of(1, 2, 1)));
        run(&db, |txn| {
            for (id, d) in [(1, "1.5"), (2, "2.25"), (3, "3")] {
                txn.insert(&Insert::into("t").set("id", id).set("k", "a").set("d", Value::Decimal(d.parse().unwrap())), None).unwrap();
            }
        });
        db.check().unwrap();
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let tx = txn.raw().unwrap();
        let table = tx.catalog.tables.get("t").unwrap().clone();
        let i = table.index("by_k").unwrap();
        let (key, value) = {
            let mut cursor = hoie_database_engine::btree::Cursor::new(&tx.writer, table.index_roots[i]);
            cursor.seek(&[0x02]).unwrap();
            (cursor.key().unwrap().to_vec(), cursor.value().unwrap().to_vec())
        };
        assert_eq!(key[0], 0x02, "a count of a scale is there to damage");
        let root = table.index_roots[i];
        let root = match how {
            "taken out" => hoie_database_engine::btree::delete(&mut tx.writer, root, &key).unwrap().0,
            "added" => {
                let mut other = key.clone();
                *other.last_mut().unwrap() = 29;
                hoie_database_engine::btree::put(&mut tx.writer, root, &other, &value).unwrap().0
            }
            _ => hoie_database_engine::btree::put(&mut tx.writer, root, &key, &[value[0] + 1]).unwrap().0,
        };
        Arc::make_mut(tx.catalog.tables.get_mut("t").unwrap()).index_roots[i] = root;
        txn.commit().unwrap();
        let e = db.check().unwrap_err().to_string();
        assert!(e.contains("summary index \"by_k\""), "{how}: {e}");
    }
}

#[test]
fn the_account_lists_keyed_by_a_uuid_user_take_addresses_of_977_and_972_bytes_and_not_a_byte_more() {
    // CLIENT.md's account list (two counts and a maximum), and the
    // benchmark's (`bench/src/accounts.rs`, a third count, `saved_count`).
    for (saved, longest) in [(false, 977), (true, 972)] {
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let mut totals = vec![("count", count()), ("unread", count().filter(col("read").eq(false)))];
        if saved {
            totals.push(("saved_count", count().filter(col("saved").eq(true))));
        }
        totals.push(("latest", max(col("date"))));
        let def = TableDef::new("t")
            .column(ColumnDef::new("id", Type::Int))
            .column(ColumnDef::new("user_id", Type::Uuid))
            .column(ColumnDef::new("address", Type::Text))
            .column(ColumnDef::new("read", Type::Bool))
            .column(ColumnDef::new("saved", Type::Bool))
            .column(ColumnDef::new("date", Type::Timestamp))
            .primary_key(["id"])
            .index(IndexDef::new("accounts").on(["user_id", "address"]).summary(["user_id", "address"], totals));
        let db = setup(&engine, def);
        let row = |id: i64, n: usize| Insert::into("t").set("id", id).set("user_id", Value::Uuid([7; 16])).set("address", "a".repeat(n)).set("read", false).set("saved", false).set("date", Value::Timestamp(1));
        run(&db, |txn| {
            txn.insert(&row(1, longest), None).unwrap();
        });
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let e = txn.insert(&row(2, longest + 1), None).unwrap_err().into_db();
        assert_eq!(e.code, ErrorCode::KeyTooLong, "{e:?}");
        assert!(e.message.contains("lone text key") && e.message.contains("each other key takes about its own length"), "{}", e.message);
    }
}
