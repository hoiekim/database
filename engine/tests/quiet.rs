//! A base written of a database with no commit since its last checkpoint,
//! and what is made of that history afterwards: taken up by one server
//! after another, from its pages alone or with a copy of the log, as of
//! one of its checkpoints, restored to a moment, and read where it lies.
//! R-O23, R-O24, R-O32.
//!
//! Such a base has a later number than the checkpoint it is of: log
//! files were begun and closed since, with nothing in them. A build
//! before this one wrote it over a data file that still named the
//! checkpoint's own number, and the archives it left are read here too
//! (`Before`).
#![cfg(feature = "cluster")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use database_protocol::query::Query;
use hoie_database_engine::archive::{history_name, parse_history, Archive, Moment};
use hoie_database_engine::asleep::Asleep;
use hoie_database_engine::cached::Budget;
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::Engine;
use hoie_database_engine::layer::Pages;
use hoie_database_engine::page::PAGE_SIZE;
use hoie_database_engine::store::{Named, Store};
use hoie_database_engine::vfs::{read_exact_at, Fault, MemVfs, Op, OpKind, Rng, Vfs};
use hoie_database_engine::wal;

const ARCHIVE: &str = "/archive";
const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);

/// A server of the cluster that keeps no more than `pages` pages on its
/// disk (0: all) and `keep` of the past in the archive.
fn server(vfs: &MemVfs, dir: &str, pages: u64, keep: Duration) -> Engine {
    let mut options = options();
    options.db.checkpoint_bytes = u64::MAX;
    options.db.archive_keep = keep;
    options.archive = Some(PathBuf::from(ARCHIVE));
    options.db.layers = Some(Arc::new(Budget::new(pages * PAGE_SIZE as u64)));
    Engine::open_with(Arc::new(vfs.clone()), Path::new(dir), options, None).expect("the engine starts")
}

fn archive_of(vfs: &MemVfs) -> Archive {
    Archive::new(Arc::new(vfs.clone()), Path::new(ARCHIVE))
}

/// Commits `rows` more rows.
fn add(db: &Arc<Database>, model: &mut Model, rng: &mut Rng, rows: i64) {
    let first = model.keys().next_back().map_or(1, |last| last + 1);
    let mut txn = db.begin_write(WAIT, false).unwrap();
    for id in first..first + rows {
        let item = random_item(rng, id);
        txn.insert(&insert_of(id, &item), None).unwrap();
        model.insert(id, item);
    }
    txn.commit().unwrap();
}

/// How many rows the history holds, read where it lies.
fn asleep(vfs: &MemVfs, history: &str) -> usize {
    let asleep = Asleep::open(&archive_of(vfs), history).unwrap().expect("it is read where it lies");
    asleep.query(None, &Query::table("items").whole(), &[], false, None).0.unwrap().rows.len()
}

/// Has the history taken up by `servers` servers, one after another, each
/// of which commits first if `commits` says so of it, and checks that
/// each has every row. Returns the last history.
#[allow(clippy::too_many_arguments)]
fn through(vfs: &MemVfs, history: &str, model: &mut Model, rng: &mut Rng, pages: u64, servers: u64, commits: impl Fn(u64) -> bool, what: &str) -> String {
    let mut history = history.to_string();
    for n in 1..=servers {
        assert_eq!(asleep(vfs, &history), model.len(), "{what}: before server {n}");
        let next = server(vfs, &format!("/then{n}"), pages, WEEK);
        assert!(next.take_up(&history, "test").unwrap_or_else(|e| panic!("{what}: server {n}: {e}")), "{what}: server {n}");
        let db = next.database("test").unwrap();
        verify(&db, model);
        if commits(n) {
            add(&db, model, rng, 10);
            db.checkpoint().unwrap();
            // Read again from the archive as it is now.
            verify(&db, model);
        }
        history = next.detach_database(&db, false).unwrap();
        // Restored whole, it is what it was.
        next.recover_database(&history, Moment::End, "copy", false).unwrap_or_else(|e| panic!("{what}: restored after server {n}: {e}"));
        verify(&next.database("copy").unwrap(), model);
        next.drop_database("copy").unwrap();
    }
    history
}

// R-O23: a base asked for of a database nobody has written to since its
// last checkpoint is one that any number of servers carry on, one after
// another, whether or not any of them commits.
#[test]
fn a_base_of_a_quiet_database_is_carried_on_by_any_number_of_servers() {
    for (idle, commit_first, commits, pages) in [(3, false, 0u64, 0u64), (3, true, 0, 0), (1, false, 0, 4), (3, false, 1, 0), (3, false, 2, 4), (6, false, 0b1010, 0)] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(1), Model::new());
        let first = server(&vfs, "/a", pages, WEEK);
        let db = create(&first);
        add(&db, &mut model, &mut rng, 60);
        for _ in 0..idle {
            db.checkpoint().unwrap();
        }
        if commit_first {
            add(&db, &mut model, &mut rng, 10);
        }
        first.base_copy(&["test".to_string()]).unwrap();
        let history = first.detach_database(&db, false).unwrap();
        let what = format!("{idle} checkpoints, committed before the base: {commit_first}, servers that commit: {commits:b}, {pages} pages");
        through(&vfs, &history, &mut model, &mut rng, pages, 6, |n| commits >> n & 1 == 1, &what);
    }
}

// R-O23: and so is one a server writes by itself, as it lets the
// database go, for the age of the one before.
#[test]
fn a_base_written_for_its_age_of_a_quiet_database_is_carried_on() {
    for (idle, aged) in [(0, 0), (2, 0), (0, 1), (2, 2)] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(1), Model::new());
        let keep = |n| if n == aged { Duration::from_millis(1) } else { WEEK };
        let first = server(&vfs, "/a", 0, keep(0));
        let db = create(&first);
        add(&db, &mut model, &mut rng, 60);
        for _ in 0..=idle {
            db.checkpoint().unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
        let mut history = first.detach_database(&db, false).unwrap();
        for n in 1..=aged {
            let next = server(&vfs, &format!("/aged{n}"), 0, keep(n));
            assert!(next.take_up(&history, "test").unwrap());
            std::thread::sleep(Duration::from_millis(5));
            history = next.detach_database(&next.database("test").unwrap(), false).unwrap();
        }
        assert!(!archive_of(&vfs).list(&history).unwrap().bases.is_empty(), "the server wrote one");
        through(&vfs, &history, &mut model, &mut rng, 0, 5, |_| false, &format!("{idle} checkpoints more, aged at server {aged}"));
    }
}

// R-O23: a base is of the checkpoint its number names, which the data
// file then names too, here and in the archive.
#[test]
fn a_quiet_database_s_checkpoint_has_the_number_of_the_base_written_of_it() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(3), Model::new());
    let first = server(&vfs, "/a", 0, WEEK);
    let db = create(&first);
    add(&db, &mut model, &mut rng, 60);
    for _ in 0..4 {
        db.checkpoint().unwrap();
    }
    let base = db.base_copy().unwrap();
    let history = first.history_of("test").unwrap();
    let archive = archive_of(&vfs);
    let file = archive.base_opened(&history, base).unwrap().1;
    assert_eq!(Store::peek(&*file).unwrap().wal_gen, base);
    assert_eq!(db.log_kept().1, Some(base));
    assert_eq!(db.checkpoint_layered().unwrap(), Some(base));
    assert_eq!(archive.list(&history).unwrap().layers.iter().filter(|layer| layer.1 >= base).count(), 0, "the base is all the archive needs of that checkpoint");
    add(&db, &mut model, &mut rng, 10);
    db.checkpoint().unwrap();
    db.check().unwrap();
    let handed = first.detach_database(&db, false).unwrap();
    through(&vfs, &handed, &mut model, &mut rng, 0, 3, |_| false, "after more commits");
}

// R-X10, R-O23: wherever a server stops while it writes such a base, it
// starts again with every row, and what it then hands over is taken up.
#[test]
fn a_stop_while_a_base_of_a_quiet_database_is_written_loses_nothing() {
    let mut stopped = 0;
    for at in 0.. {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(3), Model::new());
        let first = server(&vfs, "/a", 0, WEEK);
        let db = create(&first);
        add(&db, &mut model, &mut rng, 30);
        for _ in 0..3 {
            db.checkpoint().unwrap();
        }
        vfs.crash_after(at, at);
        let written = db.base_copy();
        let Some(image) = vfs.take_crash_image() else {
            written.unwrap();
            break;
        };
        stopped += 1;
        // Every page is here: the data file is read without what is
        // kept beside it, which a cut may tear.
        let _ = image.remove(Path::new("/a/test.pages"));
        let again = server(&image, "/a", 0, WEEK);
        let db = again.database("test").unwrap();
        verify(&db, &model);
        let handed = again.detach_database(&db, false).unwrap();
        through(&image, &handed, &mut model, &mut rng, 0, 3, |_| false, &format!("stopped at operation {at}"));
    }
    assert!(stopped > 10, "{stopped}");
}

/// What a build wrote before the data file was given the number of a
/// base written of it: made here by hand, as that build made it.
struct Before {
    vfs: MemVfs,
    archive: Archive,
    /// How many files were made, for a name for each.
    made: u64,
}

impl Before {
    fn new(vfs: &MemVfs) -> Before {
        Before { vfs: vfs.clone(), archive: archive_of(vfs), made: 0 }
    }

    /// Writes a base of the database's checkpoint under the number of
    /// the log file it writes now. Returns the checkpoint's own number
    /// and the base's.
    fn base(&mut self, db: &Arc<Database>, dir: &str) -> (u64, u64) {
        let history = db.archive_history().unwrap().to_string();
        let file = self.vfs.open(&Path::new(dir).join("test.db"), false).unwrap();
        let read = |buf: &mut [u8], at: u64| read_exact_at(&*file, buf, at);
        let meta = Store::peek(&*file).unwrap();
        let len = u64::from(meta.next_page) * PAGE_SIZE as u64;
        let (number, _) = db.log_position();
        self.archive.put_base(&history, number, database_protocol::time::now_micros(), len, &read, &Named::read(&read, len).unwrap()).unwrap();
        (meta.wal_gen, number)
    }

    /// Has a history carried on as that build did: its first layer, the
    /// header, under the number the header has, and the file that names
    /// the one it carries on, as of the number of its pages.
    fn carried_on(&mut self, parent: &str, upto: Option<u64>) -> String {
        let pages = Pages::open(&self.archive, parent, upto).unwrap().expect("the pages carried on");
        self.made += 1;
        let file = self.vfs.open(&PathBuf::from(format!("/made-{}", self.made)), true).unwrap();
        let mut page = vec![0u8; PAGE_SIZE];
        for n in 0..2u32 {
            assert!(pages.read(n, &mut page).unwrap());
            file.write_at(&page, u64::from(n) * PAGE_SIZE as u64).unwrap();
        }
        let mut uuid = [self.made as u8; 16];
        uuid[0] = 0xBE;
        Store::rebrand(&*file, uuid).unwrap();
        let child = history_name("test", &uuid);
        let meta = Store::peek(&*file).unwrap();
        self.archive.put_layer(&child, meta.wal_gen, pages.time, pages.pages, &[0, 1], &|buf, at| read_exact_at(&*file, buf, at)).unwrap();
        self.archive.put_from(&child, pages.generation, parent).unwrap();
        // Its log, which nothing was committed to.
        self.log(&child, meta.wal_gen);
        child
    }

    /// Hands the archive an empty log file.
    fn log(&mut self, history: &str, generation: u64) {
        self.made += 1;
        let file = self.vfs.open(&PathBuf::from(format!("/made-{}", self.made)), true).unwrap();
        let uuid = parse_history(history).unwrap().1;
        file.write_at(&wal::file_header(generation, &uuid), 0).unwrap();
        self.archive.put_log(history, &uuid, generation, &*file, Some(database_protocol::time::now_micros())).unwrap();
    }
}

/// A database of some rows whose newest base an earlier build wrote with
/// no commit since the checkpoint it is of, let go: its history, the
/// checkpoint's number and the base's.
fn quiet_before(vfs: &MemVfs, model: &mut Model, rng: &mut Rng) -> (String, u64, u64) {
    let first = server(vfs, "/a", 0, WEEK);
    let db = create(&first);
    add(&db, model, rng, 60);
    for _ in 0..4 {
        db.checkpoint().unwrap();
    }
    let (checkpoint, base) = Before::new(vfs).base(&db, "/a");
    assert!(checkpoint < base);
    (first.detach_database(&db, false).unwrap(), checkpoint, base)
}

// R-O23: an archive that an earlier build left so that no server could
// take the database up is one the database is taken up from, with every
// row and nothing done by hand; and from any history before the last.
#[test]
fn a_database_an_earlier_build_could_not_take_up_again_is_taken_up() {
    for (carried, pages) in [(0, 0), (1, 0), (2, 0), (3, 4), (5, 0)] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(5), Model::new());
        let (mut history, checkpoint, base) = quiet_before(&vfs, &mut model, &mut rng);
        let mut before = Before::new(&vfs);
        for _ in 0..carried {
            // As of the history's own newest checkpoint: that build
            // found its way there, once for each it had open.
            history = before.carried_on(&history, None);
            let listing = archive_of(&vfs).list(&history).unwrap();
            assert_eq!(listing.layers.first().map(|layer| layer.0), Some(checkpoint));
        }
        if carried == 1 {
            assert_eq!(archive_of(&vfs).list(&history).unwrap().from.map(|from| from.0), Some(base));
        }
        // Restored to where it began, which is all it is.
        let restorer = server(&vfs, "/restorer", 0, WEEK);
        restorer.recover_database(&history, Moment::Position { generation: checkpoint.max(if carried == 0 { base } else { 0 }), offset: wal::FIRST_RECORD }, "copy", false).unwrap();
        verify(&restorer.database("copy").unwrap(), &model);
        through(&vfs, &history, &mut model, &mut rng, pages, 4, |n| n % 2 == 0, &format!("carried on {carried} times"));
    }
}

/// Gives `to` a copy of the log a server has on its disk in `dir`, as a
/// server that follows it has one.
fn follow(vfs: &MemVfs, dir: &str, to: &str) {
    vfs.create_dir_all(Path::new(to)).unwrap();
    for generation in wal::list_logs(vfs, Path::new(dir), "test").unwrap() {
        let from = vfs.open(&wal::wal_path(Path::new(dir), "test", generation), false).unwrap();
        let mut bytes = vec![0u8; from.len().unwrap() as usize];
        read_exact_at(&*from, &mut bytes, 0).unwrap();
        let to = vfs.open(&Path::new(to).join(format!("wal-{generation}")), true).unwrap();
        to.write_at(&bytes, 0).unwrap();
        to.sync().unwrap();
    }
}

// R-O24: a server lost after such a base is carried on by one that kept
// a copy of its log, with every commit: also once the archive has let go
// of all from before the base, for its age. And where the commits are in
// the archive's log and in no page of it, they are not passed over.
#[test]
fn a_lost_server_s_commits_after_a_base_of_its_quiet_database_are_carried_on() {
    for (before, tidied, copied, carried) in [(true, false, true, 0), (true, true, true, 0), (true, true, false, 0), (false, true, true, 0), (false, true, false, 0), (true, false, true, 1), (true, false, true, 2), (true, false, false, 2)] {
        let what = format!("a base of the build before: {before}, tidied: {tidied}, a copy: {copied}, carried on {carried} times");
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(5), Model::new());
        let mut last = server(&vfs, "/a", 0, WEEK);
        let mut dir = "/a".to_string();
        let mut db = create(&last);
        add(&db, &mut model, &mut rng, 60);
        for _ in 0..4 {
            db.checkpoint().unwrap();
        }
        let base = if before { Before::new(&vfs).base(&db, "/a").1 } else { db.base_copy().unwrap() };
        if tidied {
            archive_of(&vfs).remove_before(db.archive_history().unwrap(), base).unwrap();
        }
        if carried > 0 {
            let mut history = last.detach_database(&db, false).unwrap();
            let mut made = Before::new(&vfs);
            for _ in 0..carried {
                history = made.carried_on(&history, None);
            }
            last = server(&vfs, "/b", 0, WEEK);
            dir = "/b".to_string();
            assert!(last.take_up(&history, "test").unwrap(), "{what}");
            db = last.database("test").unwrap();
        }
        let history = last.history_of("test").unwrap();
        add(&db, &mut model, &mut rng, 30);
        if copied {
            follow(&vfs, &dir, "/then1/followed/test");
        } else {
            // Its log goes to the archive, and not the pages after it.
            vfs.set_plan(Some(Box::new(|op: &Op| if op.path.to_string_lossy().contains("/layer-") && matches!(op.kind, OpKind::Create) { Fault::Fail(std::io::ErrorKind::StorageFull) } else { Fault::None })));
            db.checkpoint().unwrap();
            vfs.set_plan(None);
        }
        // It stops there.
        drop(db);
        let next = server(&vfs, "/then1", 4, WEEK);
        let copy = copied.then_some(Path::new("/then1/followed/test"));
        let up = next.take_up_with(&history, "test", copy).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(up, copied, "{what}: commits that are in no page are not taken up without them");
        if !up {
            next.recover_database(&history, Moment::End, "test", false).unwrap();
        }
        let db = next.database("test").unwrap();
        verify(&db, &model);
        let handed = next.detach_database(&db, false).unwrap();
        through(&vfs, &handed, &mut model, &mut rng, 0, 3, |_| false, &what);
    }
}

// R-O23, R-O24: a log with a file missing is not taken for one that ends
// before it, whatever the reason: a history is not taken up without the
// commits, nor a shard split without them.
#[test]
fn a_history_whose_log_has_a_gap_is_not_carried_on_as_if_it_ended_there() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(5), Model::new());
    let engine = server(&vfs, "/a", 0, WEEK);
    let db = create(&engine);
    add(&db, &mut model, &mut rng, 60);
    let at = db.checkpoint_layered().unwrap().unwrap();
    let history = engine.history_of("test").unwrap();
    // The log of two checkpoints more reaches the archive, their pages
    // do not, and the first file of it is lost there.
    vfs.set_plan(Some(Box::new(|op: &Op| if op.path.to_string_lossy().contains("/layer-") && matches!(op.kind, OpKind::Create) { Fault::Fail(std::io::ErrorKind::StorageFull) } else { Fault::None })));
    for _ in 0..2 {
        add(&db, &mut model, &mut rng, 10);
        db.checkpoint().unwrap();
    }
    vfs.set_plan(None);
    let archive = archive_of(&vfs);
    assert_eq!(archive.logs_from(&history, at).unwrap(), [at, at + 1]);
    vfs.remove(&Path::new(ARCHIVE).join(&history).join(format!("wal-{at:010}"))).unwrap();
    let missing = |said: String| assert!(said.contains(&format!("log file {at}")) && said.contains(&format!("log file {}", at + 1)), "{said}");
    let next = server(&vfs, "/b", 0, WEEK);
    missing(next.take_up(&history, "test").unwrap_err().to_string());
    vfs.create_dir_all(Path::new("/b/followed/test")).unwrap();
    missing(next.take_up_with(&history, "test", Some(Path::new("/b/followed/test"))).unwrap_err().to_string());
    assert!(next.database("test").is_err());
    missing(engine.read_log_since("test", &history, at, 0, &mut |_, _| Ok(())).unwrap_err().to_string());
}

// R-O22: commits an earlier build left out as it took a database up are
// in the history it carried on, which is there for as long as the
// archive keeps one after the new history has a base of its own.
#[test]
fn commits_an_earlier_build_left_out_are_restored_from_the_history_carried_on() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(5), Model::new());
    let first = server(&vfs, "/a", 0, WEEK);
    let db = create(&first);
    add(&db, &mut model, &mut rng, 60);
    for _ in 0..4 {
        db.checkpoint().unwrap();
    }
    let mut made = Before::new(&vfs);
    let (_, base) = made.base(&db, "/a");
    let history = first.history_of("test").unwrap();
    archive_of(&vfs).remove_before(&history, base).unwrap();
    let without = model.clone();
    add(&db, &mut model, &mut rng, 30);
    vfs.set_plan(Some(Box::new(|op: &Op| if op.path.to_string_lossy().contains("/layer-") && matches!(op.kind, OpKind::Create) { Fault::Fail(std::io::ErrorKind::StorageFull) } else { Fault::None })));
    db.checkpoint().unwrap();
    vfs.set_plan(None);
    drop(db);
    // Taken up without them, and given a base of its own.
    let taken = made.carried_on(&history, None);
    let next = server(&vfs, "/b", 0, WEEK);
    assert!(next.take_up(&taken, "test").unwrap());
    verify(&next.database("test").unwrap(), &without);
    next.base_copy(&["test".to_string()]).unwrap();
    assert!(archive_of(&vfs).ended(&history).unwrap().is_some());
    assert_eq!(next.forget_ended_histories().unwrap(), 0);
    next.recover_database(&history, Moment::End, "found", false).unwrap();
    verify(&next.database("found").unwrap(), &model);
    // Which they are, by their place in its log: from the log file on
    // that the new history names it by.
    assert_eq!(archive_of(&vfs).list(&taken).unwrap().from, Some((base, history.clone())));
    let told = next.archive_report(&history, true).unwrap();
    assert!(told.lines().any(|line| line.starts_with(&format!("{base}:"))), "{told}");
}

// R-O23: a shard is split from a checkpoint of it: also where the
// archive holds that checkpoint as a base written since, and nothing
// from before the base any more. What is committed after it is found in
// the log from there.
#[test]
fn a_quiet_database_is_split_from_its_base() {
    for (before, tidied) in [(false, false), (false, true), (true, false), (true, true)] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(9), Model::new());
        let engine = server(&vfs, "/a", 0, WEEK);
        let db = create(&engine);
        add(&db, &mut model, &mut rng, 60);
        for _ in 0..4 {
            db.checkpoint().unwrap();
        }
        let history = engine.history_of("test").unwrap();
        let base = if before { Before::new(&vfs).base(&db, "/a").1 } else { db.base_copy().unwrap() };
        if tidied {
            archive_of(&vfs).remove_before(&history, base).unwrap();
        }
        drop(db);
        // A server that finds it so, as one does that is given a new
        // build.
        drop(engine);
        let engine = server(&vfs, "/a", 0, WEEK);
        let db = engine.database("test").unwrap();
        let at = db.checkpoint_layered().unwrap().expect("the archive has the checkpoint's pages");
        let then = model.clone();
        add(&db, &mut model, &mut rng, 20);
        db.checkpoint().unwrap();
        add(&db, &mut model, &mut rng, 20);
        for half in ["left", "right"] {
            assert!(engine.take_up_at(&history, half, at).unwrap(), "a base of the build before: {before}, tidied: {tidied}");
            let half = engine.database(half).unwrap();
            verify(&half, &then);
        }
        // Every commit since is in the log from there.
        let mut commits = 0;
        engine.read_log_since("test", &history, at, 0, &mut |_, _| { commits += 1; Ok(()) }).unwrap();
        assert_eq!(commits, 2, "a base of the build before: {before}, tidied: {tidied}");
        let half = engine.detach_database(&engine.database("left").unwrap(), false).unwrap();
        let other = server(&vfs, "/b", 0, WEEK);
        assert!(other.take_up(&half, "left").unwrap());
        verify(&other.database("left").unwrap(), &then);
    }
}

// R-O23: whatever numbers its log files and its parent's have, a history
// is read as of the checkpoint asked for and as of no other: each of its
// own, with its parent's pages as of where it began; and before its
// first, there is nothing of it.
#[test]
fn a_history_is_read_as_of_the_checkpoint_asked_for_whatever_its_parent_s_numbers() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(11), Model::new());
    let (parent, checkpoint, base) = quiet_before(&vfs, &mut model, &mut rng);
    let history = Before::new(&vfs).carried_on(&parent, None);
    // Commits on a history whose numbers begin below its parent's and
    // come to pass them.
    let engine = server(&vfs, "/b", 0, WEEK);
    let archive = archive_of(&vfs);
    let mut then = vec![(history.clone(), checkpoint, model.clone())];
    assert!(engine.take_up(&history, "test").unwrap());
    let db = engine.database("test").unwrap();
    let mine = engine.history_of("test").unwrap();
    for _ in 0..base + 3 {
        let at = db.checkpoint_layered().unwrap().unwrap();
        then.push((mine.clone(), at, model.clone()));
        add(&db, &mut model, &mut rng, 7);
    }
    let reader = server(&vfs, "/c", 0, WEEK);
    for (n, (history, at, model)) in then.iter().enumerate() {
        let name = format!("then{n}");
        assert!(reader.take_up_at(history, &name, *at).unwrap(), "{history} as of {at}");
        verify(&reader.database(&name).unwrap(), model);
    }
    for (history, first) in [(&history, checkpoint), (&mine, then[1].1)] {
        for upto in 0..first {
            assert!(Pages::open(&archive, history, Some(upto)).unwrap().is_none(), "{history} began at {first}, and is read as of {upto}");
            assert!(!reader.take_up_at(history, "none", upto).unwrap());
        }
    }
}

// R-O22: nothing a history needs is removed from the archive for its age
// while no server can take the history up: those it carries on are not
// marked as ended, however old they are.
#[test]
fn what_a_history_that_was_stuck_needs_is_not_removed_for_its_age() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(13), Model::new());
    let (history, ..) = quiet_before(&vfs, &mut model, &mut rng);
    let mut before = Before::new(&vfs);
    let one = before.carried_on(&history, None);
    let two = before.carried_on(&one, None);
    let archive = archive_of(&vfs);
    // A server that keeps next to nothing, with a database of its own.
    let engine = server(&vfs, "/b", 0, Duration::from_millis(1));
    let other = engine.create_database("other").unwrap();
    let histories = archive.histories().unwrap();
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(3));
        other.checkpoint().unwrap();
        assert_eq!(engine.forget_ended_histories().unwrap(), 0);
    }
    assert_eq!(archive.histories().unwrap(), histories);
    for history in [&history, &one, &two] {
        assert_eq!(archive.ended(history).unwrap(), None);
        assert_eq!(asleep(&vfs, history), model.len());
    }
    // Taken up by it, and given a base for its age: the others are then
    // needed no more, and go.
    assert!(engine.take_up(&two, "test").unwrap());
    let db = engine.database("test").unwrap();
    std::thread::sleep(Duration::from_millis(3));
    let last = engine.detach_database(&db, false).unwrap();
    std::thread::sleep(Duration::from_millis(3));
    assert_eq!(engine.forget_ended_histories().unwrap(), 3);
    through(&vfs, &last, &mut model, &mut rng, 0, 4, |_| false, "once the others are gone");
}
