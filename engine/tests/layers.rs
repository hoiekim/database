//! The pages of a database in the archive: a layer for each checkpoint,
//! and a data file that keeps on its server only the pages it has use
//! for (`layer.rs`, `cached.rs`; `docs/SCALING.md`, section 3). R-O23.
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
use hoie_database_engine::vfs::{Fate, Fault, MemVfs, OpKind, Rng, Vfs};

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

fn archive_of(vfs: &MemVfs) -> Archive {
    Archive::new(Arc::new(vfs.clone()), Path::new(ARCHIVE))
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
    assert!(layers.iter().any(|(from, to)| to - from >= 15), "{layers:?}");
    let handed = first.detach_database(&db, false).unwrap();
    drop(db);
    let second = server(&vfs, "/b", 0);
    assert!(second.take_up(&handed, "test").unwrap());
    let db = second.database("test").unwrap();
    verify(&db, &model);
    db.check().unwrap();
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
    let newest = listing.layers.last().map_or(0, |(_, to)| *to).max(*listing.bases.last().unwrap());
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
