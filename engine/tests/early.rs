//! Pages that commits write to the data file early, while a checkpoint
//! is still giving the archive its files (`Store::flush_dirty_if_many`):
//! the archive comes to hold each, whichever of its files it is being
//! given then (R-O23).
#![cfg(feature = "cluster")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use common::*;
use hoie_database_engine::cached::Budget;
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::Engine;
use hoie_database_engine::page::PAGE_SIZE;
use hoie_database_engine::vfs::{Fault, MemVfs, Op, OpKind, Rng};

/// A server that keeps no more than `pages` pages on its disk (0: all).
fn server(vfs: &MemVfs, dir: &str, pages: u64) -> Engine {
    let mut options = options();
    options.db.checkpoint_bytes = u64::MAX;
    options.archive = Some(PathBuf::from("/archive"));
    options.db.layers = Some(Arc::new(Budget::new(pages * PAGE_SIZE as u64)));
    Engine::open_with(Arc::new(vfs.clone()), Path::new(dir), options, None).expect("the engine starts")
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
