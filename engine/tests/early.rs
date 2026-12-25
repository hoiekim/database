//! Pages that commits write to the data file early, while a checkpoint
//! is still giving the archive its files (`Store::flush_dirty_if_many`):
//! the archive comes to hold each, whichever of its files it is being
//! given then (R-O23). And how a database is had back whose pages a
//! build before this one left out of the archive (R-O22).
#![cfg(feature = "cluster")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::*;
use hoie_database_engine::archive::{Archive, Moment};
use hoie_database_engine::cached::Budget;
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::Engine;
use hoie_database_engine::layer::Pages;
use hoie_database_engine::page::{kind, PageId, KIND_CHAIN, PAGE_SIZE};
use hoie_database_engine::vfs::{Fault, MemVfs, Op, OpKind, Rng, Vfs};

/// A server that keeps no more than `pages` pages on its disk (0: all).
fn server(vfs: &MemVfs, dir: &str, pages: u64) -> Engine {
    let mut options = options();
    options.db.checkpoint_bytes = u64::MAX;
    options.archive = Some(PathBuf::from("/archive"));
    options.db.layers = Some(Arc::new(Budget::new(pages * PAGE_SIZE as u64)));
    Engine::open_with(Arc::new(vfs.clone()), Path::new(dir), options, None).expect("the engine starts")
}

fn archive_of(vfs: &MemVfs) -> Archive {
    Archive::new(Arc::new(vfs.clone()), Path::new("/archive"))
}

/// Commits `rows` more rows, ten at a time.
fn add(db: &Arc<Database>, model: &mut Model, rng: &mut Rng, rows: i64) {
    let first = model.keys().next_back().map_or(1, |last| last + 1);
    for start in (first..first + rows).step_by(10) {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        for id in start..start + 10 {
            let item = random_item(rng, id);
            txn.insert(&insert_of(id, &item), None).unwrap();
            model.insert(id, item);
        }
        txn.commit().unwrap();
    }
}

// R-O23: commits made while the archive is given a checkpoint's log, its
// pages or a base write pages past the checkpoint's end, and pages that
// were free at it. This server reads every row, and so does the next.
#[test]
fn pages_written_while_the_archive_is_given_a_checkpoint_come_to_be_in_it() {
    for base in [false, true] {
        for given in ["/wal-", "/layer-", "/base-"] {
            // A checkpoint alone gives no base, and one with a base no layer.
            if (base, given) == (false, "/base-") || (base, given) == (true, "/layer-") {
                continue;
            }
            for (pages, reads, freed) in [(0, false, false), (0, true, true), (40, false, false), (40, true, false), (40, false, true), (4, true, true)] {
                let what = format!("a base: {base}, given {given}, {pages} pages, read between: {reads}, pages free: {freed}");
                let vfs = MemVfs::new();
                let engine = server(&vfs, "/a", pages);
                let db = create(&engine);
                let (mut rng, mut model) = (Rng::new(1), Model::new());
                add(&db, &mut model, &mut rng, 300);
                db.checkpoint().unwrap();
                if freed {
                    let mut txn = db.begin_write(WAIT, false).unwrap();
                    for id in 1..=200 {
                        txn.delete(&database_protocol::query::Delete::from("items").key([id]), None).unwrap();
                        model.remove(&id);
                    }
                    txn.commit().unwrap();
                    // Free from the checkpoint after the one that frees them.
                    db.checkpoint().unwrap();
                    db.checkpoint().unwrap();
                }
                add(&db, &mut model, &mut rng, 50);
                let shared = Arc::new(Mutex::new((model, 0u32)));
                let (writer, model, mut more) = (db.clone(), shared.clone(), Rng::new(2));
                vfs.set_plan(Some(Box::new(move |op: &Op| {
                    let path = op.path.to_string_lossy();
                    let mut model = model.lock().unwrap();
                    if model.1 == 0 && matches!(op.kind, OpKind::Create) && path.starts_with("/archive") && path.contains(given) {
                        model.1 = 1;
                        add(&writer, &mut model.0, &mut more, 600);
                    }
                    Fault::None
                })));
                if base { db.base_copy().map(drop).unwrap() } else { db.checkpoint().unwrap() }
                vfs.set_plan(None);
                let (mut model, came) = shared.lock().unwrap().clone();
                assert_eq!(came, 1, "{what}: rows were added meanwhile");
                if reads {
                    verify(&db, &model);
                }
                add(&db, &mut model, &mut rng, 10);
                db.checkpoint().unwrap();
                verify(&db, &model);
                let history = engine.detach_database(&db, false).unwrap();
                let next = server(&vfs, "/b", pages);
                assert!(next.take_up(&history, "test").unwrap(), "{what}");
                verify(&next.database("test").unwrap(), &model);
            }
        }
    }
}

/// Takes pages out of the archive's newest layer of `history`, as a build
/// before this one left them out: some that its data file's checkpoint
/// names and no other file of the history holds.
fn leave_out(vfs: &MemVfs, history: &str, before: PageId) {
    let archive = archive_of(vfs);
    let named = *archive.list(history).unwrap().layers.last().unwrap();
    let pages = Pages::open(&archive, history, None).unwrap().unwrap();
    assert_eq!(pages.generation, named.1);
    let mut buf = vec![0u8; PAGE_SIZE];
    // Every page as of it, but for some that came after `before`; not of
    // the catalog and the free list, which each checkpoint writes itself.
    let kept: Vec<PageId> = (0..pages.pages).filter(|page| pages.read(*page, &mut buf).unwrap() && (*page < before || page % 41 != 0 || kind(&buf) == KIND_CHAIN)).collect();
    assert!(kept.len() < pages.pages as usize);
    archive.put_layer(history, named.1, pages.time, pages.pages, &kept, &|buf, at| pages.read((at / PAGE_SIZE as u64) as PageId, buf).map(drop).map_err(|e| std::io::Error::other(e.to_string()))).unwrap();
    let file = format!("layer-{:010}-{:010}-{:010}", named.0, named.1, named.2);
    vfs.remove(&Path::new("/archive").join(history).join(file)).unwrap();
}

/// A database whose newest layer lacks pages, on the server that wrote it.
fn left_out(vfs: &MemVfs, pages: u64) -> (Engine, String, Model) {
    let engine = server(vfs, "/a", pages);
    let db = create(&engine);
    let (mut rng, mut model) = (Rng::new(1), Model::new());
    add(&db, &mut model, &mut rng, 100);
    db.checkpoint().unwrap();
    let history = engine.history_of("test").unwrap();
    let before = Pages::open(&archive_of(vfs), &history, None).unwrap().unwrap().pages;
    add(&db, &mut model, &mut rng, 300);
    db.checkpoint().unwrap();
    leave_out(vfs, &history, before);
    (engine, history, model)
}

// R-O22: with every page on its server, a database whose pages are not
// all in the archive is whole there, and a base asked for gives the
// archive all of them.
#[test]
fn a_base_gives_the_archive_the_pages_it_was_left_without() {
    let vfs = MemVfs::new();
    let (engine, history, model) = left_out(&vfs, 0);
    let db = engine.database("test").unwrap();
    engine.base_copy(&["test".to_string()]).unwrap();
    verify(&db, &model);
    assert_eq!(engine.detach_database(&db, false).unwrap(), history);
    let next = server(&vfs, "/b", 0);
    assert!(next.take_up(&history, "test").unwrap());
    verify(&next.database("test").unwrap(), &model);
}

// R-O22: where the server that has it lacks them too, `check` and a base
// asked for say so, and the database is had back in its own place from
// the base before and the log.
#[test]
fn a_database_whose_pages_are_nowhere_is_restored_from_its_log() {
    let vfs = MemVfs::new();
    let (engine, history, mut model) = left_out(&vfs, 4);
    drop(engine);
    let engine = server(&vfs, "/a", 4);
    let db = engine.database("test").unwrap();
    let said = db.check().unwrap_err().to_string();
    assert!(said.contains("fails its checksum"), "{said}");
    let said = engine.base_copy(&["test".to_string()]).unwrap_err().to_string();
    assert!(said.contains("is damaged") && said.contains("fails its checksum"), "{said}");
    // It goes on committing where the pages are there, and that is had
    // back as well, once the archive has the log.
    let deleted = (1..=400).find(|id| {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.delete(&database_protocol::query::Delete::from("items").key([*id]), None).is_ok() && txn.commit().is_ok()
    });
    model.remove(&deleted.expect("a row whose pages are there")).unwrap();
    db.checkpoint().unwrap();
    engine.recover_database(&history, Moment::End, "test", true).unwrap();
    verify(&engine.database("test").unwrap(), &model);
}

// R-O22: and where another server has taken it up since: `check` there
// says so, and the history it carries on has every row as of then.
#[test]
fn a_database_taken_up_without_some_pages_is_restored_from_the_history_before() {
    for pages in [0, 4] {
        let vfs = MemVfs::new();
        let (engine, history, model) = left_out(&vfs, pages);
        assert_eq!(engine.detach_database(&engine.database("test").unwrap(), false).unwrap(), history);
        let next = server(&vfs, "/b", pages);
        assert!(next.take_up(&history, "test").unwrap());
        let said = next.database("test").unwrap().check().unwrap_err().to_string();
        assert!(said.contains("fails its checksum"), "{said}");
        next.recover_database(&history, Moment::End, "found", false).unwrap();
        verify(&next.database("found").unwrap(), &model);
    }
}
