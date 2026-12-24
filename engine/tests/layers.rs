//! The pages of a database in the archive: a layer for each checkpoint,
//! and a data file that keeps on its server only the pages it has use
//! for (`layer.rs`, `cached.rs`; `docs/SCALING.md`, section 3). R-O23.
//! And a history carried on by a server that kept a copy of its log
//! (section 4). R-O24.
//!
//! Two engines here are two servers of a cluster: each has a data
//! directory of its own, and they share the archive.
#![cfg(feature = "cluster")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::*;
use database_protocol::query::*;
use hoie_database_engine::archive::{parse_history, Archive};
use hoie_database_engine::cached::Budget;
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::{Engine, EngineOptions};
use hoie_database_engine::layer::Pages;
use hoie_database_engine::page::PAGE_SIZE;
use hoie_database_engine::vfs::{Fate, Fault, MemVfs, Op, OpKind, Rng, Vfs};

const ARCHIVE: &str = "/archive";

/// A server of the cluster: layers in the shared archive, and no more
/// than `pages` pages of its databases on its own disk (0: all).
fn layered(pages: u64) -> EngineOptions {
    let mut options = options();
    options.db.checkpoint_bytes = u64::MAX;
    options.archive = Some(PathBuf::from(ARCHIVE));
    options.db.layers = Some(Arc::new(Budget::new(pages * PAGE_SIZE as u64)));
    options
}

fn server(vfs: &MemVfs, dir: &str, pages: u64) -> Engine {
    Engine::open_with(Arc::new(vfs.clone()), Path::new(dir), layered(pages), None).expect("the engine starts")
}

fn archive_of(vfs: &MemVfs) -> Arc<Archive> {
    Arc::new(Archive::new(Arc::new(vfs.clone()), Path::new(ARCHIVE)))
}

/// The histories the archive holds of `test` that have not ended.
fn histories(vfs: &MemVfs) -> Vec<String> {
    let archive = archive_of(vfs);
    archive.histories().unwrap().into_iter().filter(|h| parse_history(h).unwrap().0 == "test" && archive.ended(h).unwrap().is_none()).collect()
}

/// Commits `rows` more rows, in transactions of ten.
fn add(db: &Arc<Database>, model: &mut Model, rng: &mut Rng, rows: i64) {
    let first = model.keys().next_back().map_or(1, |last| last + 1);
    for start in (first..first + rows).step_by(10) {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        for id in start..(start + 10).min(first + rows) {
            let item = random_item(rng, id);
            txn.insert(&insert_of(id, &item), None).unwrap();
            model.insert(id, item);
        }
        txn.commit().unwrap();
    }
}

fn one(db: &Arc<Database>, id: i64) -> usize {
    db.begin_read().query(&Query::table("items").key([id]), None).unwrap().rows.len()
}

// A database let go by one server is taken up by another without being
// copied: it answers from the pages it is asked for, which are read
// from the archive then, and what it commits is its own history, under
// which the next server finds it again.
#[test]
fn a_database_is_taken_up_by_the_pages_it_is_asked_for() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(7), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    for _ in 0..6 {
        add(&db, &mut model, &mut rng, 200);
        db.checkpoint().unwrap();
    }
    let began = histories(&vfs).pop().unwrap();
    let whole = db.stats().split(" pages").next().and_then(|before| before.rsplit(' ').next().map(|n| n.parse::<u64>().unwrap())).unwrap();
    assert!(whole > 100, "a database of some size: {whole} pages");
    let history = first.detach_database(&db, false).unwrap();
    assert_eq!(history, began);
    drop(db);

    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&history, "test").unwrap());
    let db = second.database("test").unwrap();
    let (here, brought, _) = db.cached_pages().unwrap();
    assert!(here < 12 && brought < 12, "it is opened with {here} of its {whole} pages here, {brought} of them read from the archive");
    // One row costs the pages on the way to it.
    assert_eq!(one(&db, 700), 1);
    let (here, _, _) = db.cached_pages().unwrap();
    assert!(here < 24, "a row by its key is read with {here} of {whole} pages here");
    // All of it is all of them, and they are the pages that were written.
    verify(&db, &model);
    assert!(db.cached_pages().unwrap().0 >= whole / 2);
    db.check().unwrap();

    // It is a history of its own, which carries the first one on.
    let mine = second.history_of("test").unwrap();
    assert_ne!(mine, history);
    assert_eq!(archive_of(&vfs).list(&mine).unwrap().from.map(|(_, parent)| parent), Some(history.clone()));
    add(&db, &mut model, &mut rng, 300);
    db.checkpoint().unwrap();
    assert!(!archive_of(&vfs).list(&mine).unwrap().layers.is_empty());
    assert!(archive_of(&vfs).list(&mine).unwrap().bases.is_empty(), "no copy of the database was written for the move");
    // It is restored to a moment as any history is, though it has no
    // base: from the pages it took up, and its own log since.
    second.recover_database(&mine, hoie_database_engine::archive::Moment::End, "copy", false).unwrap();
    verify(&second.database("copy").unwrap(), &model);
    second.drop_database("copy").unwrap();
    let handed = second.detach_database(&db, false).unwrap();
    drop(db);

    // The first server again: pages of the second history, and under
    // them those of the first.
    assert!(first.take_up(&handed, "test").unwrap());
    let db = first.database("test").unwrap();
    verify(&db, &model);
    db.check().unwrap();
    // A base of its own, and it needs the others no more: they end.
    first.base_copy(&["test".to_string()]).unwrap();
    let now = first.history_of("test").unwrap();
    assert_eq!(histories(&vfs), [now.clone()], "the histories it carried on are marked as ended");
    let pages = Pages::open(&archive_of(&vfs), &now, None).unwrap().unwrap();
    assert_eq!(pages.histories, [now]);
}

// A server keeps no more pages on its disk than it may, of those the
// archive holds: the others are holes in its file, and are read from
// the archive again when they are asked for.
#[test]
fn a_server_keeps_no_more_pages_than_it_may() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(11), Model::new());
    const MAY: u64 = 48;
    // A database made here, and grown past what this server may keep.
    let small = server(&vfs, "/a", MAY);
    let db = create(&small);
    for _ in 0..8 {
        add(&db, &mut model, &mut rng, 200);
        db.checkpoint().unwrap();
    }
    let (here, _, gone) = db.cached_pages().unwrap();
    assert!(gone > 0 && here <= MAY + 24, "{here} pages are here and {gone} were let go, where {MAY} may be kept beside those not yet in the archive");
    // Every row is still read, some from the archive.
    verify(&db, &model);
    let (here, brought, _) = db.cached_pages().unwrap();
    assert!(brought > 0 && here <= MAY + 24, "{here} here after reading all of it, {brought} read from the archive");
    db.check().unwrap();
    // The file keeps the length of all its pages, and what was let go
    // is not in it: a server's disk holds what it may, not the database.
    let file = vfs.open(Path::new("/a/test.db"), false).unwrap();
    let mut zeros = 0;
    let mut page = vec![0u8; PAGE_SIZE];
    for n in 0..file.len().unwrap() / PAGE_SIZE as u64 {
        hoie_database_engine::vfs::read_exact_at(&*file, &mut page, n * PAGE_SIZE as u64).unwrap();
        zeros += u64::from(page.iter().all(|byte| *byte == 0));
    }
    assert!(zeros > 20, "{zeros} pages of the file are holes");
    // Stopped and started, it knows which pages it has.
    add(&db, &mut model, &mut rng, 50);
    drop(db);
    drop(small);
    let small = server(&vfs, "/a", MAY);
    let db = small.database("test").unwrap();
    verify(&db, &model);
    db.check().unwrap();
}

// A server that stops between a checkpoint and the archive's taking its
// pages starts with a data file the archive does not hold the last
// checkpoint of. Where pages are missing from it, it is filled again
// from what the archive does hold, and the log brings it to its last
// commit: nothing acknowledged is lost, and no page is taken for one it
// is not.
#[test]
fn a_stop_before_the_archive_has_a_checkpoint_s_pages_loses_nothing() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(13), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    add(&db, &mut model, &mut rng, 400);
    db.checkpoint().unwrap();
    let history = first.detach_database(&db, false).unwrap();
    drop(db);
    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&history, "test").unwrap());
    let db = second.database("test").unwrap();
    add(&db, &mut model, &mut rng, 100);
    db.checkpoint().unwrap();
    // From here the archive takes no layer: checkpoints are made on
    // this server's disk alone.
    vfs.set_plan(Some(Box::new(|op| match op.path.starts_with(ARCHIVE) && op.path.to_string_lossy().contains("layer-") && matches!(op.kind, OpKind::Write { .. }) {
        true => Fault::Fail(std::io::ErrorKind::Other),
        false => Fault::None,
    })));
    add(&db, &mut model, &mut rng, 100);
    db.checkpoint().unwrap();
    add(&db, &mut model, &mut rng, 30);
    assert!(db.archive_progress().unwrap().1.error.is_some(), "the archive refused the checkpoint's pages");
    // The power is cut. What was synced stays, on both.
    let cut = vfs.crash_image_with(&mut |_| Fate::Lost);
    drop(db);
    drop(second);
    let second = server(&cut, "/b", 0);
    let db = second.database("test").unwrap();
    verify(&db, &model);
    db.check().unwrap();
    // And the archive is whole again: another server takes it up.
    add(&db, &mut model, &mut rng, 20);
    let handed = second.detach_database(&db, false).unwrap();
    drop(db);
    let third = server(&cut, "/c", 0);
    assert!(third.take_up(&handed, "test").unwrap());
    verify(&third.database("test").unwrap(), &model);
}

// However many checkpoints a database has had, its layers in the
// archive are a few dozen: they are written again as one, sixteen at a
// time, and a server that takes it up reads their indexes and no page.
#[test]
fn layers_are_put_together_as_they_pile_up() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(17), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    for _ in 0..70 {
        add(&db, &mut model, &mut rng, 10);
        db.checkpoint().unwrap();
    }
    let history = first.history_of("test").unwrap();
    let layers = archive_of(&vfs).list(&history).unwrap().layers;
    assert!(layers.len() < 24, "70 checkpoints left {} layers: {layers:?}", layers.len());
    assert!(layers.iter().any(|(from, to, _)| to - from >= 15), "{layers:?}");
    // From the first of them on: a history with a base of its own
    // keeps none of its layers apart.
    assert!(layers.first().is_some_and(|(from, to, _)| to - from >= 15), "{layers:?}");
    let handed = first.detach_database(&db, false).unwrap();
    drop(db);
    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&handed, "test").unwrap());
    let db = second.database("test").unwrap();
    verify(&db, &model);
    db.check().unwrap();
}

// R-O9, R-O23. A history that carries another on is restored to any
// moment of its own, though it has no base: also once its layers have
// been put together, and whether or not commits of a copy of the
// other's log were applied as it was taken up.
#[test]
fn a_history_carried_on_is_restored_to_its_first_moments_after_its_layers_are_put_together() {
    use hoie_database_engine::archive::Moment;
    for with_a_copy_of_the_log in [false, true] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(29), Model::new());
        let first = server(&vfs, "/a", 0);
        let db = create(&first);
        add(&db, &mut model, &mut rng, 100);
        db.checkpoint().unwrap();
        let history = first.history_of("test").unwrap();
        let second = server(&vfs, "/b", 0);
        if with_a_copy_of_the_log {
            add(&db, &mut model, &mut rng, 40);
            let copy = Path::new("/b/followed/test");
            vfs.create_dir_all(copy).unwrap();
            for generation in hoie_database_engine::wal::list_logs(&vfs, Path::new("/a"), "test").unwrap() {
                let from = vfs.open(&hoie_database_engine::wal::wal_path(Path::new("/a"), "test", generation), false).unwrap();
                let mut bytes = vec![0u8; from.len().unwrap() as usize];
                hoie_database_engine::vfs::read_exact_at(&*from, &mut bytes, 0).unwrap();
                let to = vfs.open(&copy.join(format!("wal-{generation}")), true).unwrap();
                to.write_at(&bytes, 0).unwrap();
                to.sync().unwrap();
            }
            assert!(second.take_up_with(&history, "test", Some(copy)).unwrap());
        } else {
            assert_eq!(first.detach_database(&db, false).unwrap(), history);
            assert!(second.take_up(&history, "test").unwrap());
        }
        drop(db);
        let taken = second.database("test").unwrap();
        let carried = second.history_of("test").unwrap();
        // Its first commits, and where each ended in its log.
        let mut early = Vec::new();
        for _ in 0..3 {
            add(&taken, &mut model, &mut rng, 10);
            early.push((model.clone(), taken.log_kept().0));
            taken.checkpoint().unwrap();
        }
        // And many checkpoints more: its layers are put together.
        for _ in 0..40 {
            add(&taken, &mut model, &mut rng, 10);
            taken.checkpoint().unwrap();
        }
        let listing = archive_of(&vfs).list(&carried).unwrap();
        assert!(listing.bases.is_empty(), "{listing:?}");
        assert!(listing.layers.iter().any(|(from, to, _)| to - from >= 15) && listing.layers.len() < 24, "{:?}", listing.layers);
        for (n, (then, (generation, offset))) in early.iter().enumerate() {
            let name = format!("then{n}");
            second.recover_database(&carried, Moment::Position { generation: *generation, offset: *offset }, &name, false).unwrap_or_else(|e| panic!("with a copy of the log: {with_a_copy_of_the_log}: {e}"));
            verify(&second.database(&name).unwrap(), then);
        }
        second.recover_database(&carried, Moment::End, "now", false).unwrap();
        verify(&second.database("now").unwrap(), &model);
    }
}

// A history whose log holds commits after its newest pages, as a server
// that died leaves it, is not taken up by its pages alone.
#[test]
fn a_history_with_commits_after_its_pages_is_restored_whole() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(19), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    add(&db, &mut model, &mut rng, 100);
    db.checkpoint().unwrap();
    add(&db, &mut model, &mut rng, 50);
    // The log goes to the archive with no checkpoint of the data file:
    // the server stops there.
    let history = first.history_of("test").unwrap();
    db.checkpoint().unwrap();
    add(&db, &mut model, &mut rng, 10);
    let archive = archive_of(&vfs);
    let listing = archive.list(&history).unwrap();
    let newest = listing.layers.last().map_or(0, |(_, to, _)| *to).max(*listing.bases.last().unwrap());
    // Whatever the archive holds, a history that is another's is taken
    // up only when its log ends with its pages.
    let second = server(&vfs, "/b", 0);
    let lazily = second.take_up(&history, "test").unwrap();
    if lazily {
        // Then nothing was committed after them that the archive has.
        let db = second.database("test").unwrap();
        assert!(read_model(&db).len() <= model.len());
        assert!(listing.logs.iter().all(|generation| *generation < newest || archive.read_log(&history, &parse_history(&history).unwrap().1, *generation, &mut |_| Ok(())).unwrap().at <= hoie_database_engine::wal::FIRST_RECORD));
    }
}

// R-O24: the database of a server that is lost is carried on by one
// that kept a copy of its log: from the archive's pages and that copy,
// with every commit the copy holds. If the lost server is only cut
// off, what it still writes to the archive, and what it would remove
// from it, takes nothing from the history that carries its own on.
#[test]
fn a_lost_server_s_history_is_carried_on_from_its_pages_and_a_copy_of_its_log() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(23), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    // One layer short of what is put together into one.
    for _ in 0..15 {
        add(&db, &mut model, &mut rng, 10);
        db.checkpoint().unwrap();
    }
    let history = first.history_of("test").unwrap();
    let archive = archive_of(&vfs);
    let before = archive.list(&history).unwrap().layers;
    // Committed since, and in no layer: on its own disk, and in the
    // copy another server keeps of its log.
    add(&db, &mut model, &mut rng, 40);
    let copy = Path::new("/b/followed/test");
    vfs.create_dir_all(copy).unwrap();
    for generation in hoie_database_engine::wal::list_logs(&vfs, Path::new("/a"), "test").unwrap() {
        let from = vfs.open(&hoie_database_engine::wal::wal_path(Path::new("/a"), "test", generation), false).unwrap();
        let mut bytes = vec![0u8; from.len().unwrap() as usize];
        hoie_database_engine::vfs::read_exact_at(&*from, &mut bytes, 0).unwrap();
        let to = vfs.open(&copy.join(format!("wal-{generation}")), true).unwrap();
        to.write_at(&bytes, 0).unwrap();
        to.sync().unwrap();
    }
    // By a server that keeps few pages: what the log changes is in no
    // layer until the new history's first, and is kept until then.
    let second = server(&vfs, "/b", 4);
    assert!(second.take_up_with(&history, "test", Some(copy)).unwrap());
    let taken = second.database("test").unwrap();
    verify(&taken, &model);
    taken.check().unwrap();
    let carried = second.history_of("test").unwrap();
    assert_ne!(carried, history);
    // Carried on by its layers, the first of which holds what the copy
    // of the log changed: no copy of the database is written for it,
    // when it is taken up or at its next checkpoint.
    assert!(archive.list(&carried).unwrap().bases.is_empty(), "the database was copied to the archive whole as it was taken up");
    // The server that had it is there still, and has not heard: it
    // commits what nobody is answered for, and its next checkpoint's
    // pages go to the archive as the sixteenth layer of its history.
    // It has been told to remove nothing, and removes nothing.
    db.tidy_archive_if(Arc::new(|| false));
    let mut unanswered = model.clone();
    add(&db, &mut unanswered, &mut rng, 30);
    db.checkpoint().unwrap();
    let after = archive.list(&history).unwrap().layers;
    assert!(before.iter().all(|layer| after.contains(layer)), "a layer the new history reads was removed: {before:?} then {after:?}");
    assert!(after.len() > before.len(), "{after:?}");
    // The new history goes on with what it took, wherever it is read
    // next: on this server with few of its pages, and on another.
    add(&taken, &mut model, &mut rng, 30);
    taken.checkpoint().unwrap();
    verify(&taken, &model);
    let listing = archive.list(&carried).unwrap();
    assert!(listing.bases.is_empty() && listing.layers.len() > 1, "the database was copied to the archive whole at its checkpoint: {listing:?}");
    let handed = second.detach_database(&taken, false).unwrap();
    assert_eq!(handed, carried);
    drop(taken);
    let third = server(&vfs, "/c", 0);
    assert!(third.take_up(&handed, "test").unwrap());
    let db = third.database("test").unwrap();
    verify(&db, &model);
    db.check().unwrap();
}

// A copy of the log that begins after a file the archive lacks is not
// what a history can be carried on with: the commits between are lost.
#[test]
fn a_copy_of_the_log_with_a_gap_before_it_is_refused() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(29), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    add(&db, &mut model, &mut rng, 20);
    db.checkpoint().unwrap();
    let history = first.history_of("test").unwrap();
    add(&db, &mut model, &mut rng, 20);
    let newest = *hoie_database_engine::wal::list_logs(&vfs, Path::new("/a"), "test").unwrap().last().unwrap();
    let copy = Path::new("/b/followed/test");
    vfs.create_dir_all(copy).unwrap();
    let from = vfs.open(&hoie_database_engine::wal::wal_path(Path::new("/a"), "test", newest), false).unwrap();
    let mut bytes = vec![0u8; from.len().unwrap() as usize];
    hoie_database_engine::vfs::read_exact_at(&*from, &mut bytes, 0).unwrap();
    // Kept under the number of a later file than the log goes on with.
    let to = vfs.open(&copy.join(format!("wal-{}", newest + 2)), true).unwrap();
    to.write_at(&bytes, 0).unwrap();
    let second = server(&vfs, "/b", 0);
    let refused = second.take_up_with(&history, "test", Some(copy));
    assert!(refused.is_err(), "{refused:?}");
    assert!(second.database("test").is_err());
}

// R-O24: the server that had a history may add to it while another
// takes it up: back after it was lost, it hands the archive its last
// checkpoint's pages and the rest of its log. What is taken up is the
// history as of one checkpoint, the one the taking began with, and the
// log from there: no page of it is read as of a checkpoint the other
// server wrote meanwhile.
#[test]
fn a_history_its_last_server_adds_to_meanwhile_is_taken_up_as_of_one_checkpoint() {
    // The other server's checkpoint comes as the data file is made
    // here, before the archive is asked which log files it has, or as
    // the first log file is, after.
    for (made, whole_log) in [(".db", true), (".wal-", false)] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(29), Model::new());
        let first = server(&vfs, "/a", 0);
        let db = create(&first);
        add(&db, &mut model, &mut rng, 300);
        db.checkpoint().unwrap();
        let history = first.history_of("test").unwrap();
        // Committed since, and in the copy another server keeps.
        add(&db, &mut model, &mut rng, 300);
        let copy = Path::new("/b/followed/test");
        vfs.create_dir_all(copy).unwrap();
        for generation in hoie_database_engine::wal::list_logs(&vfs, Path::new("/a"), "test").unwrap() {
            let from = vfs.open(&hoie_database_engine::wal::wal_path(Path::new("/a"), "test", generation), false).unwrap();
            let mut bytes = vec![0u8; from.len().unwrap() as usize];
            hoie_database_engine::vfs::read_exact_at(&*from, &mut bytes, 0).unwrap();
            let to = vfs.open(&copy.join(format!("wal-{generation}")), true).unwrap();
            to.write_at(&bytes, 0).unwrap();
            to.sync().unwrap();
        }
        // What the server that had it commits then is in no copy, and
        // nobody is answered for it; its checkpoint's pages go to the
        // archive, and the log file that ended with it.
        db.tidy_archive_if(Arc::new(|| false));
        let unanswered = Arc::new(std::sync::Mutex::new(model.clone()));
        let (old, theirs, mut more, mut done) = (db.clone(), unanswered.clone(), Rng::new(31), false);
        let second = server(&vfs, "/b", 4);
        vfs.set_plan(Some(Box::new(move |op: &Op| {
            let path = op.path.to_string_lossy();
            if !done && matches!(op.kind, OpKind::Create) && path.contains("/b/test--") && path.contains(made) {
                done = true;
                add(&old, &mut theirs.lock().unwrap(), &mut more, 300);
                old.checkpoint().unwrap();
            }
            Fault::None
        })));
        assert!(second.take_up_with(&history, "test", Some(copy)).unwrap());
        vfs.set_plan(None);
        let unanswered = unanswered.lock().unwrap().clone();
        assert!(unanswered.len() > model.len(), "the other server's checkpoint came while the history was taken up");
        // Every commit the copy holds; and where the archive had the
        // log file whole by then, what the other server committed to
        // the end of it, which is the same log.
        let mut model = if whole_log { unanswered } else { model };
        let taken = second.database("test").unwrap();
        verify(&taken, &model);
        taken.check().unwrap();
        // And so it is read wherever it is taken up next.
        add(&taken, &mut model, &mut rng, 10);
        let handed = second.detach_database(&taken, false).unwrap();
        drop(taken);
        let third = server(&vfs, "/c", 0);
        assert!(third.take_up(&handed, "test").unwrap());
        let db = third.database("test").unwrap();
        verify(&db, &model);
        db.check().unwrap();
    }
}

/// A file system that counts the layers of one history opened to be
/// read.
struct Counting {
    vfs: MemVfs,
    history: String,
    layers_opened: Arc<std::sync::atomic::AtomicUsize>,
}

impl Vfs for Counting {
    fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn hoie_database_engine::vfs::File>> {
        if !create && path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("layer-")) && path.parent().is_some_and(|dir| dir.ends_with(&self.history)) {
            self.layers_opened.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.vfs.open(path, create)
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

/// The archive's file system, said to wait long on each thing asked of
/// it, as an object store across a network does: what it asks is asked
/// at once (`Vfs::slow`).
struct Slow(MemVfs);

impl Vfs for Slow {
    fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn hoie_database_engine::vfs::File>> {
        self.0.open(path, create)
    }
    fn remove(&self, path: &Path) -> std::io::Result<()> {
        self.0.remove(path)
    }
    fn exists(&self, path: &Path) -> bool {
        self.0.exists(path)
    }
    fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.0.list(dir)
    }
    fn list_dirs(&self, dir: &Path) -> std::io::Result<Vec<String>> {
        self.0.list_dirs(dir)
    }
    fn remove_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.0.remove_dir(dir)
    }
    fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
        self.0.create_dir_all(dir)
    }
    fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
        self.0.sync_dir(dir)
    }
    fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        self.0.rename(from, to)
    }
    fn slow(&self) -> bool {
        true
    }
}

// R-O23: a server that takes a database up opens each layer of the
// history it carries on once to do so, and the database it then has
// reads them as they were opened; once more only for the database that
// applies a copy of the log, where there is one. In an object store
// each is a request every time.
#[test]
fn a_database_is_taken_up_with_each_layer_of_the_archive_opened_once() {
    for with_log in [false, true] {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(31), Model::new());
        let first = server(&vfs, "/a", 0);
        let db = create(&first);
        for _ in 0..5 {
            add(&db, &mut model, &mut rng, 100);
            db.checkpoint().unwrap();
        }
        let history = first.history_of("test").unwrap();
        let copy = Path::new("/copy");
        if with_log {
            // Commits the archive has no pages of, and a copy of the
            // log that holds them, as a follower keeps one.
            add(&db, &mut model, &mut rng, 30);
            vfs.create_dir_all(copy).unwrap();
            for file in vfs.list(Path::new("/a")).unwrap() {
                if let Some(generation) = file.strip_prefix("test.wal-").and_then(|n| n.parse::<u64>().ok()) {
                    let from = vfs.open(&Path::new("/a").join(&file), false).unwrap();
                    let mut bytes = vec![0u8; from.len().unwrap() as usize];
                    hoie_database_engine::vfs::read_exact_at(&*from, &mut bytes, 0).unwrap();
                    vfs.open(&copy.join(format!("wal-{generation}")), true).unwrap().write_at(&bytes, 0).unwrap();
                }
            }
        } else {
            assert_eq!(first.detach_database(&db, false).unwrap(), history);
        }
        let layers = archive_of(&vfs).list(&history).unwrap().layers.len();
        assert!(layers >= 5, "{layers} layers");
        let layers_opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut options = layered(0);
        options.archive_vfs = Some(Arc::new(Counting { vfs: vfs.clone(), history: history.clone(), layers_opened: layers_opened.clone() }));
        let second = Engine::open_with(Arc::new(vfs.clone()), Path::new("/b"), options, None).expect("the engine starts");
        assert!(second.take_up_with(&history, "test", with_log.then_some(copy)).unwrap());
        let opened = layers_opened.load(std::sync::atomic::Ordering::Relaxed);
        let times = if with_log { 2 } else { 1 };
        assert_eq!(opened, layers * times, "with a copy of its log: {with_log}");
        // And not again for all that is then read from it.
        let taken = second.database("test").unwrap();
        verify(&taken, &model);
        assert_eq!(layers_opened.load(std::sync::atomic::Ordering::Relaxed), layers * times, "with a copy of its log: {with_log}");
    }
}

// R-O23: a server that gives the archive its pages keeps its log files
// there packed, and one that does not keeps them as they were written.
// Either way they are read as the log that was written.
#[test]
fn log_files_are_kept_packed_in_the_archive_of_a_server_that_keeps_its_pages_there() {
    // How many bytes the archive's log files take, and the commits
    // read from them.
    let archived = |layers: bool| {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(29), Model::new());
        let mut options = layered(0);
        if !layers {
            options.db.layers = None;
        }
        let engine = Engine::open_with(Arc::new(vfs.clone()), Path::new("/a"), options, None).expect("the engine starts");
        let db = create(&engine);
        for _ in 0..3 {
            add(&db, &mut model, &mut rng, 300);
            db.checkpoint().unwrap();
        }
        let history = histories(&vfs).pop().unwrap();
        let (archive, uuid) = (archive_of(&vfs), parse_history(&history).unwrap().1);
        let logs = archive.list(&history).unwrap().logs;
        assert!(logs.len() >= 3, "{logs:?}");
        let (mut bytes, mut commits) = (0, Vec::new());
        for generation in logs {
            let file = vfs.open(&Path::new(ARCHIVE).join(&history).join(format!("wal-{generation:010}")), false).unwrap();
            let mut first = [0u8; 8];
            file.read_at(&mut first, 0).unwrap();
            assert_eq!(&first == b"dbpacked", layers, "log file {generation} begins with {first:?}");
            bytes += file.len().unwrap();
            let read = archive
                .read_log(&history, &uuid, generation, &mut |commit| {
                    commits.push((generation, commit.end, commit.changes.len()));
                    Ok(())
                })
                .unwrap();
            assert!(read.sealed != 0, "log file {generation} is read to its seal");
        }
        (bytes, commits)
    };
    let (packed, plain) = (archived(true), archived(false));
    assert!(plain.1.len() >= 90, "{} commits", plain.1.len());
    assert_eq!(packed.1, plain.1);
    assert!(packed.0 < plain.0 * 9 / 10, "{} bytes packed, of {}", packed.0, plain.0);
}

/// Writes again the rows of `model` that are the `part`th of `of`
/// parts of them by their keys, in transactions of fifty.
fn rewrite(db: &Arc<Database>, model: &mut Model, rng: &mut Rng, part: usize, of: usize) {
    let ids: Vec<i64> = model.keys().copied().collect();
    let part = &ids[ids.len() * (part % of) / of..ids.len() * (part % of + 1) / of];
    for some in part.chunks(50) {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        for id in some {
            let item = random_item(rng, *id);
            txn.delete(&Delete::from("items").key([*id]), None).unwrap();
            txn.insert(&insert_of(*id, &item), None).unwrap();
            model.insert(*id, item);
        }
        txn.commit().unwrap();
    }
}

// R-O23: a database that is written over and over does not come to be
// in the archive many times. Its layers are put together into one, each
// page once, when they hold half as many pages again as it has and not
// before, long before there are sixteen of them: at the same checkpoint
// whether or not its server was stopped meanwhile.
#[test]
fn layers_that_hold_a_database_several_times_over_are_put_together_into_one() {
    // How many checkpoints there were when the layers were put
    // together, with the server stopped and started again before the
    // checkpoint of that number, if one is given.
    let together_at = |stopped_before: Option<usize>| {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(41), Model::new());
        let mut first = server(&vfs, "/a", 0);
        let mut db = create(&first);
        add(&db, &mut model, &mut rng, 4_000);
        db.checkpoint().unwrap();
        let history = first.history_of("test").unwrap();
        let archive = archive_of(&vfs);
        let mut before = 0;
        for checkpoint in 2..16 {
            if stopped_before == Some(checkpoint) {
                drop(db);
                drop(first);
                first = server(&vfs, "/a", 0);
                db = first.database("test").unwrap();
            }
            // A quarter of it at a time.
            rewrite(&db, &mut model, &mut rng, checkpoint, 4);
            db.checkpoint().unwrap();
            let layers = archive.list(&history).unwrap().layers;
            let held: u64 = layers.iter().map(|(_, _, held)| *held).sum();
            let pages = u64::from(Pages::open(&archive, &history, None).unwrap().unwrap().pages);
            if layers.iter().any(|(from, to, _)| to > from) {
                // One layer, of every checkpoint so far, with each
                // page once: no more of them than the data file has.
                assert_eq!(layers.len(), 1, "{layers:?}");
                assert!(held <= pages, "{held} pages in the layer of a data file of {pages}");
                // Not before they held the database once and more than
                // a quarter over, to which this checkpoint added.
                assert!(before >= 2_048 && before > pages * 5 / 4, "put together when they held {before} pages, of a data file of {pages}");
                // And it is the database: taken up from it elsewhere.
                rewrite(&db, &mut model, &mut rng, 0, 4);
                let handed = first.detach_database(&db, false).unwrap();
                drop(db);
                let second = server(&vfs, "/b", 0);
                assert!(second.take_up(&handed, "test").unwrap());
                let taken = second.database("test").unwrap();
                verify(&taken, &model);
                taken.check().unwrap();
                return checkpoint;
            }
            // Until then they hold less than half as much again as the
            // data file.
            assert!(held <= pages * 3 / 2, "{held} pages in layers, of a data file of {pages}, and not put together");
            before = held;
        }
        panic!("fourteen checkpoints that wrote a quarter of the database each left all of them in the archive");
    };
    let at = together_at(None);
    assert!(at > 2, "put together at the checkpoint numbered {at}");
    // A small database's layers are left as they are, though it is
    // written all over as often: what they hold twice is not worth
    // the writing of it again.
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(43), Model::new());
    let small = server(&vfs, "/a", 0);
    let db = create(&small);
    add(&db, &mut model, &mut rng, 60);
    for _ in 0..8 {
        rewrite(&db, &mut model, &mut rng, 0, 1);
        db.checkpoint().unwrap();
    }
    let history = small.history_of("test").unwrap();
    let archive = archive_of(&vfs);
    let (layers, pages) = (archive.list(&history).unwrap().layers, Pages::open(&archive, &history, None).unwrap().unwrap().pages);
    assert!(layers.len() >= 8 && layers.iter().all(|(from, to, _)| from == to), "{layers:?}");
    let held: u64 = layers.iter().map(|(_, _, held)| *held).sum();
    assert!(held > u64::from(pages) * 3 / 2 && held < 2_048, "{held} pages in the layers of a data file of {pages}");
    assert_eq!(together_at(Some(at)), at, "a server that was stopped before the checkpoint put them together at another");
}

// A log read on from a checkpoint while it is written to, as a split
// catches a shard's halves up (`Engine::read_log_since`): what the file
// read is given while it is read, past the room it had when the read
// began, and the file begun after it, are read too, each commit once.
#[test]
fn a_log_read_while_it_is_written_to_and_begun_again_is_read_whole() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(31), Model::new());
    let engine = server(&vfs, "/a", 0);
    let db = create(&engine);
    add(&db, &mut model, &mut rng, 10);
    db.checkpoint().unwrap();
    let history = engine.history_of("test").unwrap();
    let generation = *hoie_database_engine::wal::list_logs(&vfs, Path::new("/a"), "test").unwrap().last().unwrap();
    add(&db, &mut model, &mut rng, 10);
    let mut ends = Vec::new();
    engine
        .read_log_since("test", &history, generation, 0, &mut |at, commit| {
            if ends.is_empty() {
                add(&db, &mut model, &mut rng, 5_000);
                db.checkpoint().unwrap();
                add(&db, &mut model, &mut rng, 10);
            }
            ends.push((at, commit.end));
            Ok(())
        })
        .unwrap();
    assert_eq!(ends.len(), 1 + 500 + 1);
    assert!(ends.windows(2).all(|pair| pair[0] < pair[1]), "each commit once, in order");
    assert_eq!(ends.last().unwrap().0, generation + 1);
}

// A history that two carry on, as the halves of a split shard carry the
// shard's, is ended once neither needs it, and not before: each notes
// in it that it carries it (`carried-`), and the last to have a base of
// its own ends it.
#[test]
fn a_history_two_carry_on_is_ended_once_neither_needs_it() {
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(37), Model::new());
    let engine = server(&vfs, "/a", 0);
    let db = create(&engine);
    add(&db, &mut model, &mut rng, 300);
    let at = db.checkpoint_layered().unwrap().expect("the archive has the checkpoint's pages");
    let history = engine.history_of("test").unwrap();
    for half in ["left", "right"] {
        assert!(engine.take_up_at(&history, half, at).unwrap());
    }
    db.hold(WAIT).unwrap();
    engine.detach_database(&db, false).unwrap();
    let ended = || archive_of(&vfs).ended(&history).unwrap().is_some();
    assert!(!ended());
    engine.database("left").unwrap().base_copy().unwrap();
    assert!(!ended(), "the other half carries it still");
    engine.database("right").unwrap().base_copy().unwrap();
    assert!(ended(), "neither needs it");
}

// R-O23: the file that says which history a history taken up carries
// on also names, in what it holds, every history under that one, each
// with the log file it is read as of, so that whoever takes it up next
// lists them all at once. What it names is only where to look: a file
// an earlier build wrote names nothing, and one that names what the
// histories do not lead to is passed over. The pages read are the same
// whatever it names.
#[test]
fn a_history_names_each_it_carries_on_and_is_read_alike_whatever_it_names() {
    for (named, slow) in ["as written", "nothing", "what is not there"].into_iter().flat_map(|named| [(named, false), (named, true)]) {
        let vfs = MemVfs::new();
        let (mut rng, mut model) = (Rng::new(37), Model::new());
        let mut engine = server(&vfs, "/s0", 0);
        let mut db = create(&engine);
        add(&db, &mut model, &mut rng, 100);
        db.checkpoint().unwrap();
        // Carried on through four servers, rows added on each.
        for n in 1..=4 {
            let history = engine.detach_database(&db, false).unwrap();
            drop(db);
            let next = server(&vfs, &format!("/s{n}"), 0);
            assert!(next.take_up(&history, "test").unwrap(), "{named}, slow: {slow}");
            db = next.database("test").unwrap();
            add(&db, &mut model, &mut rng, 50);
            db.checkpoint().unwrap();
            engine = next;
        }
        let history = engine.detach_database(&db, false).unwrap();
        drop(db);
        let archive = archive_of(&vfs);
        // What each history carries on, in turn, as the listings say.
        let mut chain = Vec::new();
        let mut at = history.clone();
        while let Some((generation, parent)) = archive.list(&at).unwrap().from {
            chain.push((at, generation, parent.clone()));
            at = parent;
        }
        assert_eq!(chain.len(), 4, "{named}, slow: {slow}");
        let from_file = |history: &str| {
            let dir = Path::new(ARCHIVE).join(history);
            dir.join(vfs.list(&dir).unwrap().into_iter().find(|name| name.starts_with("from-")).expect("a history taken up says what it carries on"))
        };
        // Each names those under it, as the listings lead to them.
        for (n, (history, ..)) in chain.iter().enumerate() {
            let file = vfs.open(&from_file(history), false).unwrap();
            let mut said = vec![0u8; file.len().unwrap() as usize];
            hoie_database_engine::vfs::read_exact_at(&*file, &mut said, 0).unwrap();
            let expected: String = chain[n..].iter().map(|(_, generation, parent)| format!("{generation} {parent}\n")).collect();
            assert_eq!(String::from_utf8(said).unwrap(), expected, "{named}, slow: {slow}");
        }
        let say = |what: &[u8]| {
            for (history, ..) in &chain {
                let file = vfs.open(&from_file(history), true).unwrap();
                file.set_len(0).unwrap();
                file.write_at(what, 0).unwrap();
            }
        };
        match named {
            "nothing" => say(b""),
            "what is not there" => say(format!("7 test.{}\nnot a line\n", "0".repeat(32)).as_bytes()),
            _ => {}
        }
        // Taken up once more, with every history under it.
        // Taken up once more, with every history under it: by a server
        // whose archive is slow, which lists them at once from what the
        // file names, or fast, which lists them in turn.
        let mut options = layered(0);
        options.archive_vfs = slow.then(|| -> Arc<dyn Vfs> { Arc::new(Slow(vfs.clone())) });
        let last = Engine::open_with(Arc::new(vfs.clone()), Path::new("/s5"), options, None).expect("the engine starts");
        assert!(last.take_up(&history, "test").unwrap(), "{named}, slow: {slow}");
        let db = last.database("test").unwrap();
        verify(&db, &model);
        db.check().unwrap();
        let pages = Pages::open(&archive, &last.history_of("test").unwrap(), None).unwrap().expect("its pages");
        assert_eq!(pages.histories.len(), 6, "{named}, slow: {slow}");
        // Opened by `open`, a history's pages say which log files the
        // archive holds of it, though a take-up lists only as far as
        // them: what reads it where it lies checks those for commits
        // after its pages (`asleep.rs`).
        let root = &chain.last().unwrap().2;
        let logs = archive.list(root).unwrap().logs;
        assert!(!logs.is_empty(), "{named}, slow: {slow}");
        assert_eq!(Pages::open(&archive, root, None).unwrap().expect("its pages").logs, logs, "{named}, slow: {slow}");
    }
}

// R-O32. A database that no server has is read where it lies: its layers, and
// the base under them, through every history it was carried on by. It
// answers as it did when it was let go, and nothing is written: no data
// file, no history, nothing in the archive. A history whose log holds
// commits after its newest pages is not read so: those are in no page.
#[test]
fn a_database_no_server_has_is_read_where_it_lies() {
    use database_protocol::expr::count;
    use database_protocol::value::Value;
    use hoie_database_engine::asleep::Asleep;
    let vfs = MemVfs::new();
    let (mut rng, mut model) = (Rng::new(11), Model::new());
    let first = server(&vfs, "/a", 0);
    let db = create(&first);
    for _ in 0..4 {
        add(&db, &mut model, &mut rng, 150);
        db.checkpoint().unwrap();
    }
    let history = first.detach_database(&db, false).unwrap();
    drop(db);
    // And carried on once, by another server, with more rows.
    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&history, "test").unwrap());
    let db = second.database("test").unwrap();
    add(&db, &mut model, &mut rng, 120);
    let handed = second.detach_database(&db, false).unwrap();
    drop(db);

    let files = |vfs: &MemVfs| {
        let archive = archive_of(vfs);
        archive.histories().unwrap().into_iter().map(|h| (h.clone(), archive.list(&h).unwrap().layers.len(), archive.list(&h).unwrap().logs.len())).collect::<Vec<_>>()
    };
    let before = files(&vfs);
    let asleep = Asleep::open(&archive_of(&vfs), &handed).unwrap().expect("its pages are in the archive");
    let count = Query::table("items").whole().select("n", count());
    let (rows, _) = asleep.query(None, &count, &[], true, None);
    assert_eq!(rows.unwrap().rows, vec![vec![Value::Int(model.len() as i64)]]);
    for id in [1, 300, model.len() as i64] {
        let (rows, _) = asleep.query(None, &Query::table("items").key([id]), &[], true, None);
        assert_eq!(rows.unwrap().rows.len(), 1, "{id}");
    }
    assert_eq!(files(&vfs), before, "nothing was written to the archive");
    assert!(second.database("test").is_err() && first.database("test").is_err(), "and no server has it");

    // A history whose last commits are in its log alone.
    let db = second.take_up(&handed, "test").map(|_| second.database("test").unwrap()).unwrap();
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.insert(&insert_of(100_000, &random_item(&mut rng, 100_000)), None).unwrap();
    txn.commit().unwrap();
    let mine = second.history_of("test").unwrap();
    db.checkpoint_archived(WAIT).ok();
    drop(db);
    // Its log reaches the archive with the commit, and no layer after.
    if let Some(asleep) = Asleep::open(&archive_of(&vfs), &mine).unwrap() {
        let (rows, _) = asleep.query(None, &count, &[], true, None);
        assert_eq!(rows.unwrap().rows, vec![vec![Value::Int(model.len() as i64 + 1)]], "read where it lies, it holds every commit");
    }
}
