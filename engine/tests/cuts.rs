//! Power cuts to a server of a cluster that keeps its databases' pages
//! in an archive: wherever the power goes, the server starts again, and
//! every committed row is there (R-X10, R-O23). What says which pages of
//! a data file are here lies beside it, in `<name>.pages`, whose first
//! block is written over itself in place (`cached.rs`).
#![cfg(feature = "cluster")]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::*;
use database_protocol::query::{Query, Update};
use hoie_database_engine::archive::{Archive, Moment};
use hoie_database_engine::cached::Budget;
use hoie_database_engine::db::Database;
use hoie_database_engine::engine::Engine;
use hoie_database_engine::error::Result;
use hoie_database_engine::layer::Pages;
use hoie_database_engine::page::PAGE_SIZE;
use hoie_database_engine::vfs::{read_exact_at, Fate, Fault, MemVfs, Op, OpKind, Rng, Unsynced, Vfs};

const SIDE: &str = "/a/test.pages";
/// The bytes of the block that says what the archive holds of the file.
const BLOCK: usize = 4096;

/// A server that keeps no more than `pages` pages on its disk (0: all).
fn try_server(vfs: &MemVfs, dir: &str, pages: u64) -> Result<Engine> {
    let mut options = options();
    options.db.checkpoint_bytes = u64::MAX;
    options.archive = Some(PathBuf::from("/archive"));
    options.db.layers = Some(Arc::new(Budget::new(pages * PAGE_SIZE as u64)));
    Engine::open_with(Arc::new(vfs.clone()), Path::new(dir), options, None)
}

fn server(vfs: &MemVfs, dir: &str, pages: u64) -> Engine {
    try_server(vfs, dir, pages).expect("the engine starts")
}

/// Commits `rows` more rows, and adds them to the model once they are.
fn add(db: &Arc<Database>, model: &mut Model, rng: &mut Rng, rows: i64) -> Result<()> {
    let first = model.keys().next_back().map_or(1, |last| last + 1);
    let mut txn = db.begin_write(WAIT, false)?;
    let mut new = Model::new();
    for id in first..first + rows {
        let item = random_item(rng, id);
        txn.insert(&insert_of(id, &item), None)?;
        new.insert(id, item);
    }
    txn.commit()?;
    model.extend(new);
    Ok(())
}

// R-X10: a power cut after a checkpoint keeps no server from starting,
// whether every page is kept here or some are not.
#[test]
fn a_power_cut_after_a_checkpoint_keeps_no_server_from_starting() {
    for pages in [0, 40] {
        let vfs = MemVfs::new();
        let engine = server(&vfs, "/a", pages);
        let db = create(&engine);
        let (mut rng, mut model) = (Rng::new(1), Model::new());
        for round in 0..20u64 {
            add(&db, &mut model, &mut rng, 40).unwrap();
            db.checkpoint().unwrap();
            for seed in 0..40 {
                let image = vfs.crash_image(seed + round * 1000);
                let again = try_server(&image, "/a", pages).unwrap_or_else(|e| panic!("{pages} pages, round {round}, seed {seed}: {e}"));
                // All of it is read for some, as that takes a while.
                if seed % 10 == 0 {
                    verify(&again.database("test").unwrap(), &model);
                }
            }
        }
    }
}

/// The life of a database on one server, up to where the power goes:
/// checkpoints, pages let go, let go of and had back, had from the
/// archive again. `model` holds what was committed.
fn life(vfs: &MemVfs, pages: u64, model: &mut Model, history: &mut String) -> Result<()> {
    let mut rng = Rng::new(1);
    let engine = try_server(vfs, "/a", pages)?;
    let db = engine.database("test")?;
    for _ in 0..2 {
        add(&db, model, &mut rng, 30)?;
        db.checkpoint()?;
        // Read whole: pages come from the archive, and others go.
        db.begin_read().query(&Query::table("items").whole(), None)?;
    }
    // Let go with its file kept, and had back.
    *history = db.archive_history().unwrap().to_string();
    engine.detach_database(&db, true)?;
    drop(db);
    engine.resume_database("test")?;
    let db = engine.database("test")?;
    add(&db, model, &mut rng, 30)?;
    db.checkpoint()?;
    // Let go, and had from the archive.
    engine.detach_database(&db, false)?;
    drop(db);
    engine.take_up(history, "test")?;
    let db = engine.database("test")?;
    *history = db.archive_history().unwrap().to_string();
    add(&db, model, &mut rng, 30)?;
    db.checkpoint()?;
    // Restored in its own place.
    add(&db, model, &mut rng, 30)?;
    drop(db);
    engine.checkpoint_all()?;
    engine.recover_database(history, Moment::End, "test", true)?;
    let db = engine.database("test")?;
    *history = db.archive_history().unwrap().to_string();
    add(&db, model, &mut rng, 30)?;
    db.checkpoint()?;
    Ok(())
}

/// The file system as it is, every write of it made: to begin several
/// runs from one state.
fn copy_of(vfs: &MemVfs) -> MemVfs {
    vfs.crash_image_with(&mut |_: &Unsynced| Fate::Kept)
}

/// Cuts the power at every operation of `life`, on a server that keeps
/// `pages` pages, and starts it again.
fn cut_anywhere(pages: u64) {
    let begun = MemVfs::new();
    let engine = server(&begun, "/a", pages);
    let db = create(&engine);
    let mut before = Model::new();
    add(&db, &mut before, &mut Rng::new(7), 60).unwrap();
    db.checkpoint().unwrap();
    drop((db, engine));
    let mut cuts = 0;
    for at in 0.. {
        let vfs = copy_of(&begun);
        let (mut model, mut history) = (before.clone(), String::new());
        vfs.crash_after(at, at + pages * 10_000);
        let lived = life(&vfs, pages, &mut model, &mut history);
        let Some(image) = vfs.take_crash_image() else {
            lived.unwrap();
            break;
        };
        cuts += 1;
        let what = format!("{pages} pages, cut at operation {at}");
        let again = try_server(&image, "/a", pages).unwrap_or_else(|e| panic!("{what}: {e}"));
        let db = again.database("test").unwrap_or_else(|_| {
            // Let go of: all of it is in the archive, or it is had back.
            if !again.resume_database("test").unwrap_or_else(|e| panic!("{what}: had back: {e}")) {
                assert!(again.take_up(&history, "test").unwrap_or_else(|e| panic!("{what}: taken up: {e}")), "{what}");
            }
            again.database("test").unwrap()
        });
        // One commit may be there that was cut before it was answered.
        let got = read_model(&db);
        for (id, item) in &model {
            assert_eq!(got.get(id), Some(item), "{what}: row {id}");
        }
        assert!(got.len() == model.len() || got.len() == model.len() + 30, "{what}: {} rows of {}", got.len(), model.len());
        db.check().unwrap_or_else(|e| panic!("{what}: {e}"));
    }
    assert!(cuts > 300, "{cuts}");
}

// R-X10, R-O23: wherever in a database's life on a server the power
// goes, the server starts again. Every committed row is in the database
// if it is there, and else in the archive. Where every page is kept;
// where some are, and where hardly any is.
#[test]
fn a_power_cut_anywhere_keeps_no_server_that_keeps_every_page_from_starting() {
    cut_anywhere(0);
}

#[test]
fn a_power_cut_anywhere_keeps_no_server_that_keeps_some_pages_from_starting() {
    cut_anywhere(40);
}

#[test]
fn a_power_cut_anywhere_keeps_no_server_that_keeps_few_pages_from_starting() {
    cut_anywhere(4);
}

/// Stops a server at every operation of `what` it is asked, each a few
/// ways, and starts it again: `begun` is what is on its disk before, all
/// of it in the archive's `history`.
fn cut_in(begun: &MemVfs, history: &str, model: &Model, what: &str, asked: impl Fn(&Engine) -> Result<()>) {
    let mut cuts = 0;
    for at in 0.. {
        for seed in 0..16 {
            let vfs = copy_of(begun);
            let engine = server(&vfs, "/a", 4);
            vfs.crash_after(at, at * 100 + seed);
            let done = asked(&engine);
            let Some(image) = vfs.take_crash_image() else {
                done.unwrap();
                assert!(cuts > 100, "{what}: {cuts}");
                return;
            };
            cuts += 1;
            let what = format!("{what}, cut at operation {at}, seed {seed}");
            let again = try_server(&image, "/a", 4).unwrap_or_else(|e| panic!("{what}: {e}"));
            // There, or had back from the file kept, or from the archive.
            if again.database("test").is_err() && !again.resume_database("test").unwrap_or_else(|e| panic!("{what}: had back: {e}")) {
                assert!(again.take_up(history, "test").unwrap_or_else(|e| panic!("{what}: taken up: {e}")), "{what}");
            }
            let got = read_model(&again.database("test").unwrap());
            assert!(got == *model, "{what}: {} rows of {}", got.len(), model.len());
        }
    }
}

// R-X10, R-O23: a data file that lacks pages is never found without what
// says so, wherever a cut leaves the two files as a database is let go
// with its file kept, had back, taken up, or restored in its place.
#[test]
fn a_power_cut_as_the_files_change_names_leaves_none_that_lacks_pages_unsaid() {
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 4);
    let db = create(&engine);
    let (mut rng, mut model) = (Rng::new(3), Model::new());
    for _ in 0..3 {
        add(&db, &mut model, &mut rng, 40).unwrap();
        db.checkpoint().unwrap();
        read_model(&db);
    }
    let history = engine.history_of("test").unwrap();
    let begun = copy_of(&vfs);
    drop((db, engine));
    let let_go = |engine: &Engine, keep: bool| engine.detach_database(&engine.database("test")?, keep).map(drop);
    cut_in(&begun, &history, &model, "restored in its place", |engine| engine.recover_database(&history, Moment::End, "test", true).map(drop));
    cut_in(&begun, &history, &model, "let go, its file kept", |engine| let_go(engine, true));
    let kept = copy_of(&begun);
    let_go(&server(&kept, "/a", 4), true).unwrap();
    cut_in(&copy_of(&kept), &history, &model, "had back", |engine| engine.resume_database("test").map(|back| assert!(back)));
    let gone = copy_of(&begun);
    let_go(&server(&gone, "/a", 4), false).unwrap();
    cut_in(&copy_of(&gone), &history, &model, "taken up", |engine| engine.take_up(&history, "test").map(|up| assert!(up)));
}

/// Has the archive refuse every file whose name begins so.
fn refuse(vfs: &MemVfs, name: &'static str) {
    vfs.set_plan(Some(Box::new(move |op: &Op| if op.path.to_string_lossy().contains(name) && matches!(op.kind, OpKind::Create) { Fault::Fail(std::io::ErrorKind::StorageFull) } else { Fault::None })));
}

// R-O23: a server stopped before the archive had its last checkpoint's
// pages does not know, once it is back, which of the pages here those
// are. It lets go of none until the archive has been given all of them,
// however long that takes, though it has more than it may keep.
#[test]
fn pages_the_archive_was_not_given_before_a_stop_are_not_let_go() {
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = create(&engine);
    let (mut rng, mut model) = (Rng::new(3), Model::new());
    for _ in 0..3 {
        add(&db, &mut model, &mut rng, 60).unwrap();
        db.checkpoint().unwrap();
    }
    refuse(&vfs, "/layer-");
    let mut txn = db.begin_write(WAIT, false).unwrap();
    for id in 1..=180 {
        txn.update(&Update::table("items").key([id]).set("body", "written since"), None).unwrap();
        model.get_mut(&id).unwrap().body = "written since".into();
    }
    txn.commit().unwrap();
    db.checkpoint().unwrap();
    let begun = copy_of(&vfs);
    drop((db, engine));
    refuse(&begun, "/base-");
    let engine = server(&begun, "/a", 4);
    let db = engine.database("test").unwrap();
    add(&db, &mut model, &mut rng, 200).unwrap();
    db.checkpoint().unwrap();
    verify(&db, &model);
    assert_eq!(db.cached_pages().unwrap().2, 0, "none was let go of");
    // The archive takes the base, and pages go.
    begun.set_plan(None);
    db.checkpoint().unwrap();
    add(&db, &mut model, &mut rng, 10).unwrap();
    db.checkpoint().unwrap();
    assert!(db.cached_pages().unwrap().2 > 0);
    verify(&db, &model);
    let handed = engine.detach_database(&db, false).unwrap();
    let other = server(&begun, "/b", 0);
    assert!(other.take_up(&handed, "test").unwrap());
    verify(&other.database("test").unwrap(), &model);
}

// R-X10, R-O23: the first time pages are let go of, their bits are on
// disk before the file is said to lack any: a cut in between takes no
// page here for one to be had from the archive, which lacks the last
// checkpoint's.
#[test]
fn a_power_cut_as_the_first_pages_are_let_go_loses_nothing() {
    let vfs = MemVfs::new();
    let mut cuts = 0;
    let engine = server(&vfs, "/a", 0);
    let db = create(&engine);
    let (mut rng, mut model) = (Rng::new(3), Model::new());
    add(&db, &mut model, &mut rng, 100).unwrap();
    db.checkpoint().unwrap();
    let held = db.cached_pages().unwrap().0;
    let begun = copy_of(&vfs);
    drop((db, engine));
    for at in 0.. {
        for seed in 0..60 {
            let (vfs, mut model, mut rng) = (copy_of(&begun), model.clone(), Rng::new(9));
            let engine = server(&vfs, "/a", held + 40);
            let db = engine.database("test").unwrap();
            refuse(&vfs, "/layer-");
            add(&db, &mut model, &mut rng, 5).unwrap();
            db.checkpoint().unwrap();
            assert_eq!(db.cached_pages().unwrap().2, 0, "it keeps what it may");
            vfs.crash_after(at, at * 10 + seed);
            let mut done = Ok(());
            while done.is_ok() && db.cached_pages().unwrap().2 == 0 {
                done = add(&db, &mut model, &mut rng, 20);
            }
            let Some(image) = vfs.take_crash_image() else {
                done.unwrap();
                assert!(cuts > 60, "{cuts}");
                return;
            };
            cuts += 1;
            let again = try_server(&image, "/a", held + 40).unwrap_or_else(|e| panic!("cut at operation {at}, seed {seed}: {e}"));
            let got = read_model(&again.database("test").unwrap());
            assert!(model.iter().all(|(id, item)| got.get(id) == Some(item)), "cut at operation {at}, seed {seed}: {} rows of {}", got.len(), model.len());
        }
    }
}

// R-X10, R-O23: a data file of before anything was kept beside it, a
// server's that comes to be one of a cluster, is given that file, and it
// is there from before a page goes.
#[test]
fn a_power_cut_as_a_data_file_is_first_kept_in_part_loses_nothing() {
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 0);
    let db = create(&engine);
    let (mut rng, mut model) = (Rng::new(3), Model::new());
    add(&db, &mut model, &mut rng, 100).unwrap();
    db.checkpoint().unwrap();
    drop((db, engine));
    vfs.remove(Path::new(SIDE)).unwrap();
    let begun = copy_of(&vfs);
    let mut let_go = 0;
    for at in 0.. {
        for seed in 0..6 {
            let (vfs, mut model) = (copy_of(&begun), model.clone());
            vfs.crash_after(at, at * 10 + seed);
            let mut run = || -> Result<u64> {
                let engine = try_server(&vfs, "/a", 4)?;
                let db = engine.database("test")?;
                db.checkpoint()?;
                add(&db, &mut model, &mut Rng::new(9), 20)?;
                Ok(db.cached_pages().unwrap().2)
            };
            let done = run();
            let Some(image) = vfs.take_crash_image() else {
                let_go += done.unwrap();
                assert!(at > 20 && let_go > 0, "{at} operations, {let_go} let go of");
                return;
            };
            let again = try_server(&image, "/a", 4).unwrap_or_else(|e| panic!("cut at operation {at}, seed {seed}: {e}"));
            let got = read_model(&again.database("test").unwrap());
            assert!(model.iter().all(|(id, item)| got.get(id) == Some(item)), "cut at operation {at}, seed {seed}: {} rows of {}", got.len(), model.len());
        }
    }
}

/// A server that keeps few pages, stopped with its last checkpoint's log
/// in the archive and its pages not: as it starts, it fills its data file
/// again from the archive.
fn to_be_filled_again() -> (MemVfs, Model) {
    let vfs = MemVfs::new();
    let engine = server(&vfs, "/a", 4);
    let db = create(&engine);
    let (mut rng, mut model) = (Rng::new(3), Model::new());
    for _ in 0..3 {
        add(&db, &mut model, &mut rng, 40).unwrap();
        db.checkpoint().unwrap();
        read_model(&db);
    }
    refuse(&vfs, "/layer-");
    for _ in 0..2 {
        add(&db, &mut model, &mut rng, 40).unwrap();
        db.checkpoint().unwrap();
    }
    vfs.set_plan(None);
    (copy_of(&vfs), model)
}

// R-X10, R-O23: a server stopped again as it fills a data file from the
// archive does so again, and takes no part of it for all.
#[test]
fn a_power_cut_while_a_data_file_is_filled_again_loses_nothing() {
    let (begun, model) = to_be_filled_again();
    let mut cuts = 0;
    for at in 0.. {
        for seed in 0..4 {
            let vfs = copy_of(&begun);
            vfs.crash_after(at, at * 10 + seed);
            let started = try_server(&vfs, "/a", 4);
            let Some(image) = vfs.take_crash_image() else {
                // It started, and nothing is cut from here on.
                vfs.crash_after(u64::MAX / 2, 0);
                verify(&started.unwrap().database("test").unwrap(), &model);
                assert!(cuts > 60, "{cuts}");
                return;
            };
            cuts += 1;
            let again = try_server(&image, "/a", 4).unwrap_or_else(|e| panic!("cut at operation {at}, seed {seed}: {e}"));
            let got = read_model(&again.database("test").unwrap());
            assert!(got == model, "cut at operation {at}, seed {seed}: {} rows of {}", got.len(), model.len());
        }
    }
}

/// The first block of the file beside the data file.
fn block(vfs: &MemVfs) -> Vec<u8> {
    let mut block = vec![0u8; BLOCK];
    read_exact_at(&*vfs.open(Path::new(SIDE), false).unwrap(), &mut block, 0).unwrap();
    block
}

fn put_block(vfs: &MemVfs, block: &[u8]) {
    let file = vfs.open(Path::new(SIDE), false).unwrap();
    file.write_at(block, 0).unwrap();
    file.sync().unwrap();
}

/// The block as builds before this one wrote it: with one checksum, of
/// all of it, at its end.
fn before(mut block: Vec<u8>) -> Vec<u8> {
    block[508..512].fill(0);
    let crc = crc32fast::hash(&block[..BLOCK - 4]);
    block[BLOCK - 4..].copy_from_slice(&crc.to_le_bytes());
    block
}

// R-O23: what an earlier build wrote beside a data file is read, and
// what this one writes is what that one reads. The first time it is
// written over, a cut leaves one of the two.
#[test]
fn what_an_earlier_build_wrote_beside_a_data_file_is_read() {
    for pages in [0, 40] {
        let vfs = MemVfs::new();
        let engine = server(&vfs, "/a", pages);
        let db = create(&engine);
        let (mut rng, mut model) = (Rng::new(5), Model::new());
        for _ in 0..3 {
            add(&db, &mut model, &mut rng, 60).unwrap();
            db.checkpoint().unwrap();
            read_model(&db);
        }
        drop((db, engine));
        let now = block(&vfs);
        assert_eq!(now[16], u8::from(pages > 0), "with a limit, pages are missing");
        assert_eq!(crc32fast::hash(&now[..BLOCK - 4]).to_le_bytes(), now[BLOCK - 4..], "its end is what an earlier build checks");
        let old = before(now.clone());
        assert_ne!(old, now);
        put_block(&vfs, &old);
        for at in 0..12 {
            for seed in 0..8 {
                let cut = copy_of(&vfs);
                cut.crash_after(at, at * 10 + seed);
                let _ = try_server(&cut, "/a", pages);
                let image = cut.take_crash_image().expect("a start is more operations than that");
                verify(&server(&image, "/a", pages).database("test").unwrap(), &model);
            }
        }
        let again = server(&vfs, "/a", pages);
        verify(&again.database("test").unwrap(), &model);
        assert_eq!(block(&vfs)[..512], now[..512], "it says what it said, with the checksum it lacked");
    }
}

// R-X10: a server that an earlier build's torn block keeps from starting
// starts: as it is where every page is here, and else with the pages the
// archive has, which the data file's own header says where to find.
// Where that is gone too, what is refused says what to do.
#[test]
fn a_block_an_earlier_build_left_torn_keeps_no_server_from_starting() {
    for (pages, header) in [(0, true), (4, true), (4, false)] {
        let vfs = MemVfs::new();
        let engine = server(&vfs, "/a", pages);
        let db = create(&engine);
        let (mut rng, mut model) = (Rng::new(5), Model::new());
        for _ in 0..3 {
            add(&db, &mut model, &mut rng, 60).unwrap();
            db.checkpoint().unwrap();
            read_model(&db);
        }
        // Committed since, and in the log alone.
        add(&db, &mut model, &mut rng, 5).unwrap();
        let history = engine.history_of("test").unwrap();
        drop((db, engine));
        // The fields of one write and the checksum of another.
        let mut torn = before(block(&vfs));
        torn[8] ^= 1;
        put_block(&vfs, &torn);
        let file = vfs.open(Path::new("/a/test.db"), false).unwrap();
        let mut first = vec![0u8; 2 * PAGE_SIZE];
        read_exact_at(&*file, &mut first, 0).unwrap();
        if first.iter().all(|byte| *byte == 0) {
            // Let go of with the others: as it is while it was not.
            let pages = Pages::open(&Archive::new(Arc::new(vfs.clone()), Path::new("/archive")), &history, None).unwrap().unwrap();
            for n in 0..2 {
                assert!(pages.read(n, &mut first[n as usize * PAGE_SIZE..][..PAGE_SIZE]).unwrap());
            }
        }
        if !header {
            first.fill(0);
        }
        file.write_at(&first, 0).unwrap();
        match try_server(&vfs, "/a", pages) {
            Ok(engine) => {
                assert!(header);
                let db = engine.database("test").unwrap();
                verify(&db, &model);
                assert_eq!(engine.history_of("test").unwrap(), history);
                // And the archive goes on from what it has.
                add(&db, &mut model, &mut rng, 5).unwrap();
                let handed = engine.detach_database(&db, false).unwrap();
                let other = server(&vfs, "/b", 0);
                assert!(other.take_up(&handed, "test").unwrap());
                verify(&other.database("test").unwrap(), &model);
            }
            Err(e) => {
                assert!(!header, "{pages} pages: {e}");
                let said = e.to_string();
                assert!(said.contains("test.pages") && said.contains("database attach test --force"), "{said}");
            }
        }
    }
}
