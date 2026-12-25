//! Columns kept apart from the rows of a table that is scanned
//! (`columns.rs`; `docs/SCALING.md`, section 6). R-O36.
//!
//! What is read from them must be what the rows say, whatever was
//! written since they were made and whoever has the database now. So
//! each test here changes a table, or stops its server, or gives it to
//! another, and asks the same queries twice: as a scan reads them, from
//! columns where there are any, and as the executor does, which reads
//! the rows. The tables are small enough to be read as one run, so the
//! two answer alike to the last bit of a float.
//!
//! Two engines are two servers of a cluster, as in `layers.rs`.
#![cfg(feature = "cluster")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard};

use common::{options, WAIT};
use database_protocol::expr::*;
use database_protocol::message::Ddl;
use database_protocol::query::*;
use database_protocol::schema::*;
use database_protocol::value::{Type, Value};
use hoie_database_engine::archive::Archive;
use hoie_database_engine::asleep::Asleep;
use hoie_database_engine::cached::Budget;
use hoie_database_engine::columns::ROWS;
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::{Engine, EngineOptions};
use hoie_database_engine::page::PAGE_SIZE;
use hoie_database_engine::vfs::{Fate, Fault, File, MemVfs, OpKind, Rng, Vfs};

const ARCHIVE: &str = "/archive";
/// Room for every page and block, or little of it.
const CACHE: usize = 8 << 20;

/// `ROWS` counts for the whole process, so the tests here run one at a
/// time.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A server of the cluster that may keep `pages` pages on its own disk
/// (0: all).
fn server(vfs: &MemVfs, dir: &str, pages: u64) -> Engine {
    let mut options: EngineOptions = options();
    options.cache_bytes = CACHE;
    options.db.checkpoint_bytes = u64::MAX;
    options.archive = Some(PathBuf::from(ARCHIVE));
    options.db.layers = Some(Arc::new(Budget::new(pages * PAGE_SIZE as u64)));
    options.db.columns = true;
    Engine::open_with(Arc::new(vfs.clone()), Path::new(dir), options, None).expect("the engine starts")
}

fn archive_of(vfs: &MemVfs) -> Arc<Archive> {
    Arc::new(Archive::new(Arc::new(vfs.clone()), Path::new(ARCHIVE)))
}

/// How many rows have a value there.
fn count_there(e: Expr) -> Expr {
    Expr::Agg { func: AggFunc::Count, arg: Some(Box::new(e)), filter: None, distinct: false }
}

fn maybe(rng: &mut Rng, one_in: u64, value: Value) -> Value {
    if rng.chance(one_in) { Value::Null } else { value }
}

const NAMES: [&str; 13] = ["id", "flag", "kind", "yes", "day", "at", "who", "price", "rate", "noise", "big", "words", "doc"];

/// A column for each way columns are kept: few texts, short and long;
/// whole numbers near each other and far apart; floats that are few,
/// that are hundredths and that are neither; and what is kept only as
/// there or not.
fn definition() -> TableDef {
    TableDef::new("t")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("flag", Type::Text).nullable())
        .column(ColumnDef::new("kind", Type::Int).nullable())
        .column(ColumnDef::new("yes", Type::Bool).nullable())
        .column(ColumnDef::new("day", Type::Date))
        .column(ColumnDef::new("at", Type::Timestamp).nullable())
        .column(ColumnDef::new("who", Type::Uuid).nullable())
        .column(ColumnDef::new("price", Type::Float).nullable())
        .column(ColumnDef::new("rate", Type::Float))
        .column(ColumnDef::new("noise", Type::Float).nullable())
        .column(ColumnDef::new("big", Type::Int))
        .column(ColumnDef::new("words", Type::Text).nullable())
        .column(ColumnDef::new("doc", Type::Json).nullable())
        .primary_key(["id"])
}

fn row(rng: &mut Rng, id: i64) -> Vec<Value> {
    let flag = ["A", "N", "", "a flag of more than sixteen bytes", "another as long as the one before"][rng.below(5) as usize];
    let (kind, yes, day, at, who) = (Value::Int(rng.below(9) as i64 - 4), Value::Bool(rng.chance(2)), Value::Date(8_000 + rng.below(3_000) as i32), Value::Timestamp(rng.next() as i64 >> 20), Value::Uuid([rng.below(4) as u8; 16]));
    let (price, noise) = (Value::Float(rng.below(9_000_000) as f64 / 100.0), Value::Float(rng.next() as f64 / 3e7));
    let words = Value::Text("w".repeat(60 + rng.below(160) as usize));
    vec![
        Value::Int(id),
        maybe(rng, 9, Value::Text(flag.into())),
        maybe(rng, 7, kind),
        maybe(rng, 5, yes),
        day,
        maybe(rng, 11, at),
        maybe(rng, 6, who),
        maybe(rng, 40, price),
        Value::Float([0.0, -0.0, 0.05, 1.5, f64::NAN, 1e300][if rng.chance(50) { rng.below(6) as usize } else { 2 + rng.below(2) as usize }]),
        maybe(rng, 4, noise),
        Value::Int(rng.next() as i64 >> (rng.below(3) * 20 + 8)),
        maybe(rng, 8, words),
        maybe(rng, 3, Value::Json(database_protocol::json!({"a": [1, null]}))),
    ]
}

fn insert(db: &Arc<Database>, rng: &mut Rng, ids: std::ops::Range<i64>) {
    for start in ids.clone().step_by(200) {
        let some = (start..(start + 200).min(ids.end)).fold(Insert::into("t").columns(NAMES), |insert, id| insert.values(row(rng, id)));
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.insert(&some, None).unwrap();
        txn.commit().unwrap();
    }
}

/// The table, of `rows` rows: five or so to a leaf's kilobyte.
fn fill(db: &Arc<Database>, rng: &mut Rng, rows: i64) {
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::CreateTable { def: definition(), if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
    insert(db, rng, 0..rows);
}

/// Queries that read each column in each way a scan does.
fn queries(rng: &mut Rng) -> Vec<Query> {
    let day = 8_000 + rng.below(3_000) as i32;
    let t = || Query::table("t").planned();
    vec![
        t().filter(col("day").le(Value::Date(day))).group_by([col("flag")]).select("flag", col("flag")).select("n", count()).select("a", sum(col("price"))).select("b", avg(col("noise"))).select("c", sum(col("price").mul(val(1).sub(col("rate"))))).order_by(col("flag")),
        t().group_by([col("kind"), col("yes")]).select("kind", col("kind")).select("yes", col("yes")).select("n", count()).select("least", min(col("at"))).select("most", max(col("day"))).select("big", max(col("big"))),
        t().group_by([col("who"), col("flag"), col("kind")]).select("who", col("who")).select("flag", col("flag")).select("kind", col("kind")).select("n", count_there(col("words"))).select("docs", count_there(col("doc"))),
        t().filter(col("yes").and(col("kind").gt(0)).or(col("noise").is_null())).select("n", count()).select("least", min(col("price"))).select("most", max(col("noise"))).select("k", sum(col("kind"))),
        t().group_by([col("day")]).select("day", col("day")).select("rate", sum(col("rate"))).order_by(col("day")).limit(40),
    ]
}

/// Asks each query of the database and of its rows, and returns how
/// many rows the first way read from columns.
fn alike(db: &Arc<Database>, rng: &mut Rng, when: &str) -> u64 {
    let before = ROWS.load(Relaxed);
    let mut txn = db.begin_read();
    for q in queries(rng) {
        txn.plan = true;
        let read = format!("{:?}", txn.query(&q, None));
        txn.plan = false;
        assert_eq!(read, format!("{:?}", txn.query(&q, None)), "{when}: {q:?}");
    }
    ROWS.load(Relaxed) - before
}

/// Has columns made of all that two scans find unchanged.
fn make(db: &Arc<Database>, rng: &mut Rng, when: &str) {
    for _ in 0..2 {
        alike(db, rng, when);
    }
    db.make_columns(&|| false).unwrap();
}

/// `make`, where the archive may refuse what is made.
fn make_or_not(db: &Arc<Database>, rng: &mut Rng) {
    for _ in 0..2 {
        alike(db, rng, "refused");
    }
    let _ = db.make_columns(&|| false);
}

/// Changes and removes some rows, side by side or all over.
fn change(db: &Arc<Database>, rng: &mut Rng, rows: i64) {
    let from = rng.below(rows as u64) as i64;
    let near = rng.chance(2);
    let mut txn = db.begin_write(WAIT, false).unwrap();
    for n in 0..1 + rng.below(30) as i64 {
        let id = if near { (from + n) % rows } else { rng.below(rows as u64) as i64 };
        if rng.chance(4) {
            txn.delete(&Delete::from("t").key([id]), None).unwrap();
        } else {
            let new = row(rng, id);
            let update = (1..NAMES.len()).filter(|_| rng.chance(2)).fold(Update::table("t").key([id]).set("price", 0.25), |update, i| update.set(NAMES[i], Expr::Value(new[i].clone())));
            txn.update(&update, None).unwrap();
        }
    }
    // Pages taken and given back are numbers given out again.
    if rng.chance(5) {
        drop(txn);
    } else {
        txn.commit().unwrap();
    }
}

// Whatever is written, in whatever order the database is checkpointed,
// stopped, cut off, handed over or given a base, and columns are made
// in between: a scan that reads them answers as the rows do.
#[test]
fn columns_say_what_the_rows_say_whatever_becomes_of_the_database() {
    let _alone = alone();
    let seeds: u64 = std::env::var("COLUMN_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(6);
    let first: u64 = std::env::var("COLUMN_FIRST").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    // Rows read from columns in all, and after each kind of handing over
    // before any were made there.
    let (mut in_all, mut started, mut taken, mut asleep) = (0, 0, 0, 0);
    for seed in first..first + seeds {
        let mut rng = Rng::new(seed);
        let mut vfs = MemVfs::new();
        let may = [0, 0, 400][rng.below(3) as usize];
        let mut engine = server(&vfs, "/0", may);
        let mut db = engine.create_database("test").unwrap();
        let mut rows = 1_500 + rng.below(1_500) as i64;
        fill(&db, &mut rng, rows);
        let mut home = 0;
        make(&db, &mut rng, "made");
        for step in 0..14 {
            let when = format!("seed {seed}, step {step}");
            match rng.below(10) {
                0 => {
                    insert(&db, &mut rng, rows..rows + 300);
                    rows += 300;
                }
                1 | 2 => make(&db, &mut rng, &when),
                3 => db.checkpoint().unwrap(),
                4 => {
                    // The server stops, in good order or by a power cut
                    // that keeps or loses each write that was not synced.
                    let mut fates = Rng::new(rng.next());
                    let image = if rng.chance(2) { vfs.snapshot() } else { vfs.crash_image_with(&mut |_| if fates.chance(2) { Fate::Lost } else { Fate::Kept }) };
                    drop(db);
                    drop(engine);
                    vfs = image;
                    engine = server(&vfs, &format!("/{home}"), may);
                    db = engine.database("test").unwrap();
                    started += alike(&db, &mut rng, &format!("{when}, started again"));
                }
                5 | 6 => {
                    // Another server has it from here on.
                    let history = engine.detach_database(&db, false).unwrap();
                    drop(db);
                    let lies = Asleep::open(&archive_of(&vfs), &history).unwrap().expect("its pages are in the archive");
                    let before = ROWS.load(Relaxed);
                    let read: Vec<String> = queries(&mut Rng::new(seed)).iter().map(|q| format!("{:?}", lies.query(None, q, &[], true, None).0)).collect();
                    asleep += ROWS.load(Relaxed) - before;
                    let by_rows: Vec<String> = queries(&mut Rng::new(seed)).iter().map(|q| format!("{:?}", lies.query(None, q, &[], false, None).0)).collect();
                    assert_eq!(read, by_rows, "{when}, read where it lies");
                    drop(engine);
                    home += 1;
                    engine = server(&vfs, &format!("/{home}"), may);
                    assert!(engine.take_up(&history, "test").unwrap());
                    db = engine.database("test").unwrap();
                    taken += alike(&db, &mut rng, &format!("{when}, taken up"));
                }
                7 if rng.chance(2) => {
                    // Of a checkpoint of its own.
                    change(&db, &mut rng, rows);
                    insert(&db, &mut rng, rows..rows + 1);
                    rows += 1;
                    engine.base_copy(&["test".to_string()]).unwrap();
                }
                _ => (0..1 + rng.below(4)).for_each(|_| change(&db, &mut rng, rows)),
            }
            in_all += alike(&db, &mut rng, &when);
        }
        db.check().unwrap();
    }
    println!("rows read from columns: {in_all}; by a server started again {started}, by one that took the database up {taken}, where it lay {asleep}");
    if first == 0 && seeds >= 6 {
        assert!(in_all > 100_000 && started > 1_000 && taken > 1_000 && asleep > 1_000, "{in_all}, {started}, {taken}, {asleep}: the comparison proves nothing where no columns are read");
    }
}

fn files(vfs: &MemVfs, history: &str) -> Vec<(String, u64)> {
    let archive = archive_of(vfs);
    archive.list(history).unwrap().columns.into_iter().map(|file| (file.clone(), vfs.file_len(&Path::new(ARCHIVE).join(history).join(&file)))).collect()
}

// A table is read from columns once two scans have found it as it is,
// and nothing is made before; a leaf that is written is read as rows,
// and the rest is not.
#[test]
fn columns_are_made_of_what_two_scans_have_found_unchanged() {
    let _alone = alone();
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = engine.create_database("test").unwrap();
    let mut rng = Rng::new(3);
    fill(&db, &mut rng, 3_000);
    let q = &queries(&mut rng)[1];
    let ask = || {
        let before = ROWS.load(Relaxed);
        db.begin_read().query(q, None).unwrap();
        ROWS.load(Relaxed) - before
    };
    assert_eq!(ask(), 0);
    assert!(!db.make_columns(&|| false).unwrap(), "one scan is no reason to make any");
    ask();
    db.make_columns(&|| false).unwrap();
    assert_eq!(ask(), 3_000);
    assert_eq!(db.columns_kept().unwrap().rows, 3_000);
    // A row changed: its leaf's rows, and no others.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.update(&Update::table("t").key([1_500]).set("kind", 3), None).unwrap();
    txn.commit().unwrap();
    let read = ask();
    assert!((2_900..3_000).contains(&read), "{read} rows are read from columns after one was changed");
    // A query that reads another column is read as rows until it has
    // been asked twice; what was made serves the first meanwhile.
    let other = Query::table("t").planned().select("rate", sum(col("rate")));
    let asked = || {
        let before = ROWS.load(Relaxed);
        db.begin_read().query(&other, None).unwrap();
        ROWS.load(Relaxed) - before
    };
    assert_eq!(asked(), 0);
    assert!(ask() > 2_900);
    asked();
    db.make_columns(&|| false).unwrap();
    assert_eq!((asked(), ask()), (3_000, 3_000));
    // A table that is read by its keys has none.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::DropTable { name: "t".into(), if_exists: false }, None).unwrap();
    txn.commit().unwrap();
    fill(&db, &mut rng, 1_000);
    for id in 0..300 {
        db.begin_read().query(&Query::table("t").range(KeyRange::new(Bound::Included(vec![val(id)]), Bound::Excluded(vec![val(id + 3)]))).select("n", count()), None).unwrap();
    }
    assert!(!db.make_columns(&|| false).unwrap());
}

// A column that queries begin to ask for once others are kept is made by
// the engine's own thread as the first were: every leaf of a segment
// that lacks it counts, however many the segment has.
#[test]
fn a_column_asked_for_later_is_made_with_nobody_calling_for_it() {
    let _alone = alone();
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = engine.create_database("test").unwrap();
    fill(&db, &mut Rng::new(3), 4_000);
    for column in ["price", "rate"] {
        let q = Query::table("t").planned().select("sum", sum(col(column)));
        let began = std::time::Instant::now();
        loop {
            let before = ROWS.load(Relaxed);
            db.begin_read().query(&q, None).unwrap();
            if ROWS.load(Relaxed) - before == 4_000 {
                break;
            }
            assert!(began.elapsed() < std::time::Duration::from_secs(30), "{column} is still read of rows, after thirty seconds of queries");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

// The archive holds the columns that stand, and not twice as much again
// however often the table is written over; a new history has its own
// once it has a base, and the files it read of the other may go.
#[test]
fn the_archive_keeps_the_columns_that_stand_and_little_more() {
    let _alone = alone();
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = engine.create_database("test").unwrap();
    let mut rng = Rng::new(5);
    fill(&db, &mut rng, 3_000);
    make(&db, &mut rng, "made");
    db.checkpoint().unwrap();
    let history = engine.history_of("test").unwrap();
    let once: u64 = files(&vfs, &history).iter().map(|(_, len)| len).sum();
    assert!(once > 50_000, "{once} bytes");
    for round in 0..12 {
        for part in 0..4i64 {
            let mut txn = db.begin_write(WAIT, false).unwrap();
            txn.update(&Update::table("t").whole().filter(col("id").ge(part * 750).and(col("id").lt(part * 750 + 750))).set("kind", round), None).unwrap();
            txn.commit().unwrap();
            db.checkpoint().unwrap();
        }
        make(&db, &mut rng, "written over");
        db.checkpoint().unwrap();
        let now = files(&vfs, &history);
        assert!(now.iter().map(|(_, len)| len).sum::<u64>() < once * 5 / 2, "round {round}: {now:?} where all of it once takes {once}");
        assert_eq!(now.iter().filter(|(file, _)| file.starts_with("columns-map-")).count(), 1, "{now:?}");
    }
    // Another server's: read from this history's files, until a base.
    let handed = engine.detach_database(&db, false).unwrap();
    drop(db);
    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&handed, "test").unwrap());
    let db = second.database("test").unwrap();
    assert!(alike(&db, &mut rng, "taken up") > 10_000);
    let mine = second.history_of("test").unwrap();
    assert_eq!(files(&vfs, &mine), [], "nothing is copied for a move");
    second.base_copy(&["test".to_string()]).unwrap();
    assert!(files(&vfs, &mine).iter().map(|(_, len)| len).sum::<u64>() > once / 2);
    archive_of(&vfs).remove_history(&handed).unwrap();
    let again = second.detach_database(&db, false).unwrap();
    drop(db);
    let third = server(&vfs, "/c", 0);
    assert!(third.take_up(&again, "test").unwrap());
    assert!(alike(&third.database("test").unwrap(), &mut rng, "taken up again") > 10_000);
}

// A server keeps no more columns on its disk than a quarter of what it
// may keep of its databases' pages: the rest are read from the archive
// when they are asked for.
#[test]
fn a_server_keeps_no_more_columns_than_it_may() {
    let _alone = alone();
    let vfs = MemVfs::new();
    const MAY: u64 = 160;
    let engine = server(&vfs, "/a", MAY);
    let db = engine.create_database("test").unwrap();
    let mut rng = Rng::new(8);
    fill(&db, &mut rng, 4_000);
    db.checkpoint().unwrap();
    make(&db, &mut rng, "made");
    let kept = db.columns_kept().unwrap();
    assert!(kept.archived > 100_000, "{kept:?}");
    for _ in 0..3 {
        assert!(alike(&db, &mut rng, "with little room") > 10_000);
        let here = db.columns_kept().unwrap().here / PAGE_SIZE as u64;
        assert!(here <= MAY / 4 + 16, "{here} blocks are here, of {MAY} pages that may be");
    }
}

// A disk or an archive that refuses columns, or gives back other bytes
// than were written, costs a scan nothing but its speed, and a write
// nothing at all.
#[test]
fn columns_that_cannot_be_kept_or_read_are_read_as_rows() {
    let _alone = alone();
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = engine.create_database("test").unwrap();
    let mut rng = Rng::new(13);
    fill(&db, &mut rng, 2_500);
    db.checkpoint().unwrap();
    let failing = |path: &'static str| {
        let failed = Arc::new(AtomicBool::new(false));
        let seen = failed.clone();
        vfs.set_plan(Some(Box::new(move |op| {
            let refuse = op.path.to_string_lossy().contains(path) && matches!(op.kind, OpKind::Write { .. });
            seen.fetch_or(refuse, Relaxed);
            if refuse { Fault::Fail(std::io::ErrorKind::StorageFull) } else { Fault::None }
        })));
        failed
    };
    // No room for them on this server.
    let failed = failing("test.columns");
    alike(&db, &mut rng, "no room");
    alike(&db, &mut rng, "no room");
    assert!(db.make_columns(&|| false).is_err() && failed.load(Relaxed));
    assert_eq!(alike(&db, &mut rng, "no room"), 0);
    change(&db, &mut rng, 2_500);
    // Nor in the archive: they are kept here, and given it later.
    let failed = failing("/columns-");
    alike(&db, &mut rng, "refused");
    alike(&db, &mut rng, "refused");
    assert!(db.make_columns(&|| false).is_err() && failed.load(Relaxed));
    assert!(alike(&db, &mut rng, "refused") > 10_000);
    change(&db, &mut rng, 2_500);
    db.checkpoint().unwrap();
    vfs.set_plan(None);
    change(&db, &mut rng, 2_500);
    db.checkpoint().unwrap();
    assert!(db.columns_kept().unwrap().archived > 0);
    let history = engine.detach_database(&db, false).unwrap();
    drop(db);

    // Each file of the archive in turn with some bytes changed.
    let columns = files(&vfs, &history);
    assert!(columns.len() >= 2, "{columns:?}");
    for (n, (file, len)) in columns.iter().enumerate() {
        for round in 0..6 {
            let image = vfs.snapshot();
            image.corrupt(&Path::new(ARCHIVE).join(&history).join(file), if round == 0 { len - 6 } else { rng.below(*len) });
            let second = server(&image, &format!("/b{n}{round}"), 0);
            assert!(second.take_up(&history, "test").unwrap());
            alike(&second.database("test").unwrap(), &mut rng, &format!("{file} damaged"));
        }
        // And without it, from after the database was taken up with it.
        let image = vfs.snapshot();
        let second = server(&image, "/c", 0);
        assert!(second.take_up(&history, "test").unwrap());
        image.remove(&Path::new(ARCHIVE).join(&history).join(file)).unwrap();
        let db = second.database("test").unwrap();
        make(&db, &mut rng, &format!("{file} gone"));
        // What it said is made again.
        assert!(alike(&db, &mut rng, &format!("{file} gone, and made again")) > 10_000, "without {file}");
    }
}

// A server that does not know its database was given to another goes on
// writing it, and makes columns of what it writes: the other reads those
// of the checkpoint it took the database up at, and none of the first's
// go while it may.
#[test]
fn columns_of_a_history_its_last_server_adds_to_are_read_as_of_one_checkpoint() {
    let _alone = alone();
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = engine.create_database("test").unwrap();
    let mut rng = Rng::new(21);
    fill(&db, &mut rng, 2_500);
    make(&db, &mut rng, "made");
    db.checkpoint().unwrap();
    // What the cluster says of the database, asked before anything goes.
    let mine = Arc::new(AtomicBool::new(true));
    let asked = mine.clone();
    db.tidy_archive_if(Arc::new(move || asked.load(Relaxed)));
    let history = engine.history_of("test").unwrap();
    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&history, "test").unwrap());
    mine.store(false, Relaxed);
    for _ in 0..3 {
        for _ in 0..20 {
            change(&db, &mut rng, 2_500);
        }
        db.checkpoint().unwrap();
        make(&db, &mut rng, "by the first");
        db.checkpoint().unwrap();
    }
    let other = second.database("test").unwrap();
    assert!(alike(&other, &mut rng, "by the second") > 10_000);
    for _ in 0..5 {
        change(&other, &mut rng, 2_500);
        alike(&other, &mut rng, "written by the second");
    }
}

// Numbers of leaves are given out again, to other leaves, and what was
// made of the first says nothing of the second: to the server that has
// the database, to one that takes it up, whether or not the archive took
// the last word on which columns stand, and to one that is started
// again and writes before it reads.
#[test]
fn a_leaf_s_number_given_to_another_is_not_read_as_the_first() {
    let _alone = alone();
    for seed in 0..4 {
        let mut vfs = MemVfs::new();
        let mut engine = server(&vfs, "/a", 0);
        let mut db = engine.create_database("test").unwrap();
        let mut rng = Rng::new(seed);
        fill(&db, &mut rng, 6_000);
        make(&db, &mut rng, "made");
        db.checkpoint().unwrap();
        // A few leaves here and there, so that each segment stands, and
        // checkpoints between, after which their numbers are free.
        let write = |db: &Arc<Database>, rng: &mut Rng| {
            for _ in 0..4 {
                for _ in 0..5 {
                    let mut txn = db.begin_write(WAIT, false).unwrap();
                    let id = rng.below(6_000) as i64;
                    txn.update(&Update::table("t").key([id]).set("kind", rng.below(9) as i64).set("price", 0.75), None).unwrap();
                    txn.commit().unwrap();
                }
                db.checkpoint().unwrap();
            }
        };
        write(&db, &mut rng);
        assert!(alike(&db, &mut rng, "written") > 5_000);
        if seed % 2 == 1 {
            // Which columns stand is said no more.
            vfs.set_plan(Some(Box::new(|op| if op.path.to_string_lossy().contains("columns-map-") { Fault::Fail(std::io::ErrorKind::Other) } else { Fault::None })));
            write(&db, &mut rng);
        }
        let history = engine.detach_database(&db, false).unwrap();
        drop(db);
        vfs.set_plan(None);
        let second = server(&vfs, "/b", 0);
        assert!(second.take_up(&history, "test").unwrap());
        db = second.database("test").unwrap();
        assert!(alike(&db, &mut rng, "taken up") > 5_000);
        // Its own word on them, and then started again.
        db.checkpoint().unwrap();
        write(&db, &mut rng);
        drop(db);
        drop(second);
        vfs = vfs.snapshot();
        engine = server(&vfs, "/b", 0);
        db = engine.database("test").unwrap();
        write(&db, &mut rng);
        for _ in 0..3 {
            change(&db, &mut rng, 6_000);
        }
        assert!(alike(&db, &mut rng, "started again") > 5_000);
    }
}

// A server is lost, and another that kept a copy of its log carries its
// history on: the columns are those of the archive's pages, and what the
// log changed after them is read as rows. The last columns the lost
// server made may be in the archive with no word on them, if it was lost
// between writing the two: they are then nobody's.
#[test]
fn columns_are_carried_on_with_a_copy_of_a_lost_server_s_log() {
    let _alone = alone();
    for between in [false, true] {
        let vfs = MemVfs::new();
        let engine = server(&vfs, "/a", 0);
        let db = engine.create_database("test").unwrap();
        let mut rng = Rng::new(55);
        fill(&db, &mut rng, 5_000);
        make(&db, &mut rng, "made");
        db.checkpoint().unwrap();
        for _ in 0..3 {
            change(&db, &mut rng, 5_000);
            db.checkpoint().unwrap();
        }
        if between {
            vfs.set_plan(Some(Box::new(|op| if op.path.to_string_lossy().contains("columns-map-") { Fault::Fail(std::io::ErrorKind::Other) } else { Fault::None })));
            insert(&db, &mut rng, 5_000..7_000);
            make_or_not(&db, &mut rng);
            vfs.set_plan(None);
        }
        // In no layer: in the log, and the copy of it.
        for _ in 0..8 {
            change(&db, &mut rng, 5_000);
        }
        let history = engine.history_of("test").unwrap();
        let copy = Path::new("/b/followed/test");
        for generation in hoie_database_engine::wal::list_logs(&vfs, Path::new("/a"), "test").unwrap() {
            let from = vfs.open(&hoie_database_engine::wal::wal_path(Path::new("/a"), "test", generation), false).unwrap();
            let mut bytes = vec![0u8; from.len().unwrap() as usize];
            hoie_database_engine::vfs::read_exact_at(&*from, &mut bytes, 0).unwrap();
            let to = vfs.open(&copy.join(format!("wal-{generation}")), true).unwrap();
            to.write_at(&bytes, 0).unwrap();
            to.sync().unwrap();
        }
        let rows = |db: &Arc<Database>| {
            let mut txn = db.begin_read();
            txn.plan = false;
            format!("{:?}", txn.query(&queries(&mut Rng::new(1))[0], None))
        };
        let answer = rows(&db);
        let second = server(&vfs, "/b", 0);
        assert!(second.take_up_with(&history, "test", Some(copy)).unwrap());
        let taken = second.database("test").unwrap();
        assert_eq!(rows(&taken), answer, "every commit is there");
        assert!(alike(&taken, &mut rng, "carried on") > 5_000);
        for _ in 0..5 {
            change(&taken, &mut rng, 5_000);
            taken.checkpoint().unwrap();
            alike(&taken, &mut rng, "written since");
        }
    }
}

/// The archive's file system, which counts what is read of its files.
struct Counting {
    vfs: MemVfs,
    reads: Arc<AtomicU64>,
}

struct Counted(Arc<dyn File>, Arc<AtomicU64>);

impl File for Counted {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.1.fetch_add(1, Relaxed);
        self.0.read_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.0.write_at(buf, offset)
    }
    fn sync(&self) -> std::io::Result<()> {
        self.0.sync()
    }
    fn len(&self) -> std::io::Result<u64> {
        self.0.len()
    }
    fn set_len(&self, len: u64) -> std::io::Result<()> {
        self.0.set_len(len)
    }
}

impl Vfs for Counting {
    fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn File>> {
        Ok(Arc::new(Counted(self.vfs.open(path, create)?, self.reads.clone())))
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.vfs.remove(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.vfs.exists(path)
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.vfs.list(dir)
    }
    fn list_dirs(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.vfs.list_dirs(dir)
    }
    fn remove_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.vfs.remove_dir(dir)
    }
    fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
        self.vfs.create_dir_all(dir)
    }
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.vfs.sync_dir(dir)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.vfs.rename(from, to)
    }
}

// A server that takes a database up reads nothing of its columns to do
// so; and its first scan reads them from the archive, a column of many
// leaves at a time, where it would read each leaf.
#[test]
fn a_scan_after_a_move_reads_a_fraction_of_what_the_rows_would_cost() {
    let _alone = alone();
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = engine.create_database("test").unwrap();
    let mut rng = Rng::new(34);
    fill(&db, &mut rng, 6_000);
    make(&db, &mut rng, "made");
    let history = engine.detach_database(&db, false).unwrap();
    drop(db);
    let mut cost = Vec::new();
    for keeps in [false, true] {
        let image = vfs.snapshot();
        let reads = Arc::new(AtomicU64::new(0));
        let mut options: EngineOptions = options();
        options.cache_bytes = CACHE;
        options.archive = Some(PathBuf::from(ARCHIVE));
        options.archive_vfs = Some(Arc::new(Counting { vfs: image.clone(), reads: reads.clone() }));
        options.db.layers = Some(Arc::new(Budget::new(0)));
        options.db.columns = keeps;
        let second = Engine::open_with(Arc::new(image), Path::new("/b"), options, None).unwrap();
        assert!(second.take_up(&history, "test").unwrap());
        let db = second.database("test").unwrap();
        let up = reads.swap(0, Relaxed);
        let answer = format!("{:?}", db.begin_read().query(&queries(&mut Rng::new(1))[0], None).unwrap());
        cost.push((up, reads.load(Relaxed), answer));
    }
    let [(up, rows, by_rows), (up_too, columns, by_columns)] = &cost[..] else { unreachable!() };
    println!("reads of the archive: {up} and {up_too} to take it up, then {rows} by rows and {columns} by columns");
    assert_eq!(by_rows, by_columns);
    assert_eq!(up, up_too, "taking it up costs what it did");
    assert!(columns * 4 < *rows, "{columns} reads where the rows take {rows}");
}
