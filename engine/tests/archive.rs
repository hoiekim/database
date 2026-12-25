//! The archive of the log, and restoring from it to a moment, through
//! the faults a disk can show either.
//!
//! The data directory and the archive are on one simulated disk here, so
//! that a power cut takes both at the same moment. A workload commits,
//! checkpoints and takes bases while every operation it makes on the
//! disk is kept; each commit is noted with what the table then held and
//! where its record ended in the log. Then the disk is rebuilt as it
//! stood before each operation, the power is cut there, and the engine
//! started again. What must hold, each time:
//!
//! - the database holds every commit that was acknowledged (R-X10, as
//!   without an archive);
//! - every acknowledged commit is in the archive or in a log file the
//!   data directory keeps: after one more checkpoint the archive is
//!   whole, and restores the table as it stood at any of them (R-O8);
//! - a restore to a moment holds exactly the commits made up to it
//!   (R-O9).
//!
//! The same for an archive that fails: every operation on it once, a
//! disk with no room, a directory that cannot be reached at all. And a
//! restore is itself cut before each of its operations.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use hoie_database_engine::archive::{parse_history, position_text, Archive, Moment};
use hoie_database_engine::cache::PageCache;
use hoie_database_engine::db::{Database, Options};
use hoie_database_engine::engine::{Engine, EngineOptions};
use hoie_database_engine::error::Error;
use hoie_database_engine::vfs::{Fate, Fault, MemVfs, Op, OpKind, Rng, Vfs};
use hoie_database_engine::wal;
use database_protocol::error::ErrorCode;
use database_protocol::message::Ddl;
use database_protocol::query::*;

const ARCHIVE: &str = "/archive";

/// The engine as these tests run it: with an archive, and with nothing
/// checkpointing by itself, so that a workload makes the same operations
/// on the disk every time it runs.
fn archiving() -> EngineOptions {
    let mut options = options();
    options.db.checkpoint_bytes = u64::MAX;
    options.archive = Some(PathBuf::from(ARCHIVE));
    options
}

fn start(vfs: &MemVfs) -> Engine {
    try_open_with(vfs, archiving()).expect("the engine starts")
}

fn in_archive(op: &Op) -> bool {
    op.path.starts_with(ARCHIVE)
}

fn archive_of(vfs: &MemVfs) -> Archive {
    Archive::new(Arc::new(vfs.clone()), Path::new(ARCHIVE))
}

/// The one history the archive holds of `test`.
fn history(vfs: &MemVfs) -> String {
    let histories: Vec<String> = archive_of(vfs).histories().unwrap().into_iter().filter(|h| parse_history(h).unwrap().0 == "test").collect();
    assert_eq!(histories.len(), 1, "one history of the database: {histories:?}");
    histories[0].clone()
}

/// A commit the engine acknowledged: what the table held with it, and
/// where its record ends in the log.
#[derive(Clone)]
struct Made {
    model: Model,
    position: (u64, u64),
    at: std::time::Instant,
}

fn moment(made: &Made) -> Moment {
    Moment::Position { generation: made.position.0, offset: made.position.1 }
}

/// One change to the table, in a transaction of its own. Returns false,
/// with the model as it was, if the engine refused it.
fn change(db: &Arc<Database>, rng: &mut Rng, model: &mut Model, next_id: &mut i64) -> bool {
    let mut after = model.clone();
    let result = (|| {
        let mut txn = db.begin_write(WAIT, false)?;
        for _ in 0..1 + rng.below(3) {
            let existing: Vec<i64> = after.keys().copied().collect();
            match rng.below(4) {
                0 | 1 => {
                    let item = random_item(rng, *next_id);
                    txn.insert(&insert_of(*next_id, &item), None)?;
                    after.insert(*next_id, item);
                    *next_id += 1;
                }
                2 if !existing.is_empty() => {
                    let id = existing[rng.below(existing.len() as u64) as usize];
                    let owner = rng.below(4) as i64;
                    txn.update(&Update::table("items").key([id]).set("owner", owner), None)?;
                    after.get_mut(&id).unwrap().owner = owner;
                }
                3 if !existing.is_empty() => {
                    let id = existing[rng.below(existing.len() as u64) as usize];
                    txn.delete(&Delete::from("items").key([id]), None)?;
                    after.remove(&id);
                }
                _ => {}
            }
        }
        txn.commit()
    })();
    match result {
        Ok(()) => {
            *model = after;
            true
        }
        Err(_) => false,
    }
}

/// Commits `commits` changes, with a checkpoint now and then and a base
/// once, noting each commit that was acknowledged.
fn workload(db: &Arc<Database>, seed: u64, commits: usize, model: &mut Model, made: &mut Vec<Made>, noted: &mut dyn FnMut()) {
    let mut rng = Rng::new(seed);
    let mut next_id = model.keys().next_back().map_or(1, |id| id + 1);
    for n in 0..commits {
        let before = std::time::Instant::now();
        if change(db, &mut rng, model, &mut next_id) {
            made.push(Made { model: model.clone(), position: db.log_position(), at: before });
            noted();
        }
        if n % 5 == 4 {
            let _ = db.checkpoint();
        }
        if n == commits / 2 {
            let _ = db.base_copy();
        }
    }
}

/// Restores `test` at `to` as the database `name` and returns it.
fn restore(engine: &Engine, to: Moment, name: &str) -> Arc<Database> {
    engine.recover_database("test", to, name, true).unwrap_or_else(|e| panic!("the restore to {to:?} fails: {e}"));
    engine.database(name).unwrap()
}

/// The archive is whole, and restores the table as it stood at each of
/// `sample` and at its end, which is `last`.
fn verify_archive(engine: &Engine, sample: &[&Made], last: &Model) {
    engine.archive_report("test", false).unwrap_or_else(|e| panic!("the archive is not whole: {e}"));
    for made in sample {
        let at = restore(engine, moment(made), "then");
        verify(&at, &made.model);
    }
    verify(&restore(engine, Moment::End, "then"), last);
}

/// A disk with a database, an archive of it, and the commits made.
fn written(seed: u64, commits: usize) -> (MemVfs, Model, Vec<Made>) {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), vec![Made { model: Model::new(), position: db.log_position(), at: std::time::Instant::now() }]);
    workload(&db, seed, commits, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    drop(db);
    drop(engine);
    (vfs, model, made)
}

// R-O8
#[test]
fn a_checkpoint_hands_its_log_to_the_archive_before_letting_it_go() {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 1, 12, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    // The data directory keeps the log file being written and no other,
    // and one it let go of as the spare.
    let (current, _) = db.log_position();
    assert_eq!(wal::list_logs(&vfs, Path::new(DIR), "test").unwrap(), [current]);
    assert!(vfs.exists(&Path::new(DIR).join("test.wal-spare")));
    // The archive has a base from the database's first moment, and every
    // log file from it to the one being written.
    let listing = archive_of(&vfs).list(&history(&vfs)).unwrap();
    assert_eq!(listing.bases.first(), Some(&1), "{listing:?}");
    assert_eq!(listing.logs, (1..current).collect::<Vec<_>>());
    assert!(listing.bases.len() >= 2, "and the base that was asked for: {listing:?}");
    let report = engine.archive_report("test", false).unwrap();
    assert!(report.contains("whole"), "{report}");
    // And says so in the database's statistics.
    let stats = db.stats();
    assert!(stats.contains(&format!("whole up to log file {current}")), "{stats}");
}

// R-O9
#[test]
fn a_database_is_restored_as_it_stood_at_each_commit_it_made() {
    let (vfs, model, made) = written(2, 30);
    let engine = start(&vfs);
    for made in &made {
        let then = restore(&engine, moment(made), "then");
        verify(&then, &made.model);
    }
    verify(&restore(&engine, Moment::End, "then"), &model);
    let left: Vec<String> = vfs.list(Path::new(DIR)).unwrap().into_iter().filter(|file| file.contains("--")).collect();
    assert!(left.is_empty(), "the restores left {left:?}");
    // The database itself is as it was, and takes commits.
    let db = engine.database("test").unwrap();
    verify(&db, &model);
    // A position at which no commit ends names no moment: between two
    // commits, or past the last of its file.
    let (generation, offset) = made[made.len() - 2].position;
    for nowhere in [offset + 1, offset - 1, u64::MAX] {
        let refused = engine.recover_database("test", Moment::Position { generation, offset: nowhere }, "nowhere", false).unwrap_err().to_string();
        assert!(refused.contains("no commit ends at byte"), "{refused}");
    }
    assert!(engine.database("nowhere").is_err());
}

// R-O9
#[test]
fn an_archive_that_took_part_of_what_was_kept_for_it_restores_no_time_it_does_not_hold() {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let put = |id: i64| {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.insert(&insert_of(id, &Item { owner: 0, name: format!("row {id}"), body: String::new(), tags: Vec::new() }), None).unwrap();
        txn.commit().unwrap();
        db.log_position()
    };
    let ids = |db: &Arc<Database>| read_model(db).keys().copied().collect::<Vec<i64>>();
    put(1);
    db.checkpoint().unwrap();
    // The archive is away while two log files fill and are passed.
    vfs.set_plan(Some(Box::new(|op| if in_archive(op) { Fault::Fail(std::io::ErrorKind::NotConnected) } else { Fault::None })));
    let second = put(2);
    db.checkpoint().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let third = put(3);
    std::thread::sleep(std::time::Duration::from_millis(2));
    let after_third = database_protocol::time::now_micros();
    std::thread::sleep(std::time::Duration::from_millis(2));
    db.checkpoint().unwrap();
    // It comes back and takes the first of them, and not the second.
    let refused = format!("{}/wal-{:010}", history(&vfs), third.0);
    vfs.set_plan(Some(Box::new(move |op| if in_archive(op) && op.path.to_string_lossy().contains(&refused) { Fault::Fail(std::io::ErrorKind::NotConnected) } else { Fault::None })));
    db.checkpoint().unwrap();
    let listing = archive_of(&vfs).list(&history(&vfs)).unwrap();
    assert!(listing.logs.contains(&second.0) && !listing.logs.contains(&third.0), "{listing:?}");
    // A time after the third row was committed is not one the archive
    // can give: it does not hold that row, and does not say it does.
    let refused = engine.recover_database("test", Moment::Time(after_third), "then", false).unwrap_err().to_string();
    assert!(refused.contains("is the whole of what was committed up to"), "{refused}");
    // What it holds, it gives.
    assert_eq!(ids(&restore(&engine, Moment::End, "then")), [1, 2]);
    assert_eq!(ids(&restore(&engine, Moment::Position { generation: second.0, offset: second.1 }, "then")), [1, 2]);
    // Whole again, it gives that time with the row.
    vfs.set_plan(None);
    db.checkpoint().unwrap();
    assert_eq!(ids(&restore(&engine, Moment::Time(after_third), "then")), [1, 2, 3]);
}

// R-O2
#[test]
fn of_two_drops_that_waited_for_one_database_one_removes_it() {
    let vfs = MemVfs::new();
    let engine = Arc::new(start(&vfs));
    let db = create(&engine);
    // A transaction holds the database, so that a drop waits to make
    // the database's last checkpoint for the archive.
    let holding = db.begin_write(WAIT, false).unwrap();
    drop(db);
    let waiting: Vec<_> = (0..2)
        .map(|_| {
            let engine = engine.clone();
            std::thread::spawn(move || engine.drop_database("test"))
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(100));
    drop(holding);
    let outcomes: Vec<_> = waiting.into_iter().map(|drop| drop.join().unwrap()).collect();
    // One of the two dropped it. The other finds the name gone, or
    // given away, and removes nothing.
    assert_eq!(outcomes.iter().filter(|outcome| outcome.is_ok()).count(), 1, "{outcomes:?}");
    assert!(engine.database("test").is_err());
    let new = create(&engine);
    verify(&new, &Model::new());
}

/// Every commit the archive holds of `test`: where its record ends and
/// when it was made.
fn commits(vfs: &MemVfs) -> Vec<((u64, u64), i64)> {
    let (archive, history) = (archive_of(vfs), history(vfs));
    let uuid = parse_history(&history).unwrap().1;
    let mut out = Vec::new();
    for generation in archive.list(&history).unwrap().logs {
        archive
            .read_log(&history, &uuid, generation, &mut |commit| {
                out.push(((generation, commit.end), commit.time.expect("a log that is archived stamps its records")));
                Ok(())
            })
            .unwrap();
    }
    out
}

// R-O9
#[test]
fn a_restore_to_a_time_holds_the_commits_made_up_to_it_and_no_other() {
    let (vfs, _, made) = written(3, 30);
    let engine = start(&vfs);
    let times = commits(&vfs);
    // The table's own commit comes first in the log and is not in `made`.
    let model_at = |position: (u64, u64)| &made.iter().rev().find(|made| made.position <= position).expect("a commit at or before it").model;
    assert!(times.windows(2).all(|pair| pair[0].1 <= pair[1].1), "times never go back");
    for (i, (position, time)) in times.iter().enumerate() {
        // The last commit made at this time, and the last made before it.
        if times.get(i + 1).is_none_or(|(_, next)| next > time) && i + 1 < times.len() {
            verify(&restore(&engine, Moment::Time(*time), "then"), model_at(*position));
        }
        if i > 0 && times[i - 1].1 < *time {
            verify(&restore(&engine, Moment::Time(time - 1), "then"), model_at(times[i - 1].0));
        }
    }
    // A time after the last commit and before the last log file was
    // closed is the end of the archive: nothing was committed between.
    let last = times.last().unwrap();
    verify(&restore(&engine, Moment::Time(last.1), "then"), model_at(last.0));
    // A time after that is refused: the archive does not say what was
    // committed by then, and the database may have gone on.
    let refused = engine.recover_database("test", Moment::Time(last.1 + 3_600_000_000), "later", false).unwrap_err();
    assert!(refused.to_string().contains("is the whole of what was committed up to"), "{refused}");
    assert!(engine.database("later").is_err());
    // After a checkpoint it does say, up to the checkpoint.
    let closed = database_protocol::time::now_micros();
    std::thread::sleep(std::time::Duration::from_millis(2));
    engine.database("test").unwrap().checkpoint().unwrap();
    verify(&restore(&engine, Moment::Time(closed), "then"), model_at(last.0));
}

fn refusal(engine: &Engine, to: Moment, target: &str, replace: bool) -> String {
    match engine.recover_database("test", to, target, replace) {
        Ok(report) => panic!("the restore to {to:?} was not refused: {report}"),
        Err(e) => e.to_string(),
    }
}

/// Whatever a refused restore was building is gone, and the database is
/// as it was.
fn untouched(vfs: &MemVfs, engine: &Engine, model: &Model) {
    assert_eq!(engine.names(), ["test"]);
    let left: Vec<String> = vfs.list(Path::new(DIR)).unwrap().into_iter().filter(|file| file.contains("--")).collect();
    assert!(left.is_empty(), "left in the data directory: {left:?}");
    verify(&engine.database("test").unwrap(), model);
}

// R-O9
#[test]
fn a_restore_the_archive_cannot_make_whole_is_refused_and_changes_nothing() {
    let (vfs, model, made) = written(4, 30);
    let history = history(&vfs);
    let dir = Path::new(ARCHIVE).join(&history);
    let listing = archive_of(&vfs).list(&history).unwrap();
    let last = *listing.logs.last().unwrap();
    let late = made.iter().rev().find(|made| made.position.0 > listing.bases[1]).expect("a commit after the second base");
    {
        let engine = start(&vfs);
        // A database that exists is not written over unasked.
        let refused = refusal(&engine, Moment::End, "test", false);
        assert!(refused.contains("already exists"), "{refused}");
        // A position past the end of the archive.
        let refused = refusal(&engine, Moment::Position { generation: last + 5, offset: 0 }, "then", false);
        assert!(refused.contains("before the position asked for"), "{refused}");
        // A name that is no database's.
        assert!(engine.recover_database("other", Moment::End, "then", false).unwrap_err().to_string().contains("no history"));
        untouched(&vfs, &engine, &model);
    }
    // A log file gone from the middle: no moment after it, from a base
    // before it. A moment before it is restored as ever, and so is one
    // after the base that follows the gap.
    let gone = listing.bases[1] - 1;
    let broken = vfs.snapshot();
    broken.remove(&dir.join(format!("wal-{gone:010}"))).unwrap();
    {
        let engine = start(&broken);
        let early = made.iter().rev().find(|made| made.position.0 < gone).unwrap();
        verify(&restore(&engine, moment(early), "then"), &early.model);
        verify(&restore(&engine, moment(late), "then"), &late.model);
        engine.drop_database("then").unwrap();
        let lost = made.iter().find(|made| made.position.0 == gone).unwrap();
        let refused = refusal(&engine, moment(lost), "then", false);
        assert!(refused.contains(&format!("log file {gone} is missing")), "{refused}");
        untouched(&broken, &engine, &model);
        let unwhole = engine.archive_report("test", false).unwrap_err().to_string();
        assert!(unwhole.contains("not whole") && unwhole.contains(&format!("log file {gone} is missing")), "{unwhole}");
    }
    // A log file with a bit flipped: nothing after the flip, from a base
    // before it.
    let damaged = vfs.snapshot();
    let hit = made.iter().rev().find(|made| made.position.1 > 300).expect("a commit well into a log file");
    let last = hit.position.0;
    damaged.corrupt(&dir.join(format!("wal-{last:010}")), 100);
    {
        let engine = start(&damaged);
        let refused = refusal(&engine, moment(hit), "then", false);
        assert!(refused.contains(&format!("log file {last} in the archive is damaged")), "{refused}");
        untouched(&damaged, &engine, &model);
        assert!(engine.archive_report("test", false).unwrap_err().to_string().contains("damaged"));
    }
    // A base with a bit flipped is not restored from.
    let damaged = vfs.snapshot();
    damaged.corrupt(&dir.join(format!("base-{:010}", listing.bases[1])), 8192 * 2 + 77);
    {
        let engine = start(&damaged);
        let refused = refusal(&engine, moment(late), "then", false);
        assert!(refused.contains("its bytes are not the ones that were written"), "{refused}");
        untouched(&damaged, &engine, &model);
        assert!(engine.archive_report("test", false).is_err());
    }
    // A moment before the oldest base the archive still has.
    let pruned = vfs.snapshot();
    pruned.remove(&dir.join(format!("base-{:010}", listing.bases[0]))).unwrap();
    {
        let engine = start(&pruned);
        let refused = refusal(&engine, moment(&made[1]), "then", false);
        assert!(refused.contains("was taken after it"), "{refused}");
        untouched(&pruned, &engine, &model);
    }
}

// R-O9
#[test]
fn a_restore_leaves_no_spare_log_file_of_what_it_built_when_it_fails_nor_of_the_database_it_replaces() {
    let (vfs, model, _) = written(6, 30);
    let engine = start(&vfs);
    let dir = Path::new(DIR);
    // The build checkpoints what it restored, and so keeps a log file it
    // passes as its spare; then a write to what it built fails.
    let (spare, built) = (dir.join("then--restoring-a-moment.wal-spare"), dir.join("then--restoring-a-moment.db"));
    let kept = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = kept.clone();
    vfs.set_plan(Some(Box::new(move |op: &Op| match &op.kind {
        OpKind::Rename { to } if *to == spare => {
            seen.store(true, std::sync::atomic::Ordering::Relaxed);
            Fault::None
        }
        OpKind::Write { .. } if op.path == built && seen.load(std::sync::atomic::Ordering::Relaxed) => Fault::Fail(std::io::ErrorKind::Other),
        _ => Fault::None,
    })));
    let refused = refusal(&engine, Moment::End, "then", false);
    vfs.set_plan(None);
    assert!(kept.load(std::sync::atomic::Ordering::Relaxed), "the restore failed before it kept a spare: {refused}");
    untouched(&vfs, &engine, &model);
    verify(&restore(&engine, Moment::End, "then"), &model);

    // A database restored over goes with its spare, which is as long as
    // a log file of its was: the one restored in its place begins its
    // log as one restored where there was no database does.
    assert!(vfs.exists(&dir.join("test.wal-spare")));
    verify(&restore(&engine, Moment::End, "test"), &model);
    let begun = |name: &str| wal::list_logs(&vfs, dir, name).unwrap().into_iter().map(|generation| vfs.file_len(&wal::wal_path(dir, name, generation))).collect::<Vec<_>>();
    assert_eq!(begun("test"), begun("then"), "the log of the database restored over begins with its spare");
}

// R-O9
#[test]
fn a_restored_database_is_a_history_of_its_own() {
    let (vfs, model, made) = written(5, 20);
    let engine = start(&vfs);
    let was = history(&vfs);
    let then = &made[made.len() / 2];
    // Over the database itself: the commits after the moment are gone
    // from it, and still in the archive under the history they were made
    // in.
    engine.recover_database("test", moment(then), "test", true).unwrap();
    let db = engine.database("test").unwrap();
    verify(&db, &then.model);
    let now = db.archive_progress().unwrap().0;
    assert_ne!(now, was, "a restore begins a new history");
    // What is committed now goes to the new history, from a base of its
    // own, and the old one is as it was: whole, to its last commit.
    let (mut model_now, mut made_now) = (then.model.clone(), Vec::new());
    workload(&db, 6, 8, &mut model_now, &mut made_now, &mut || {});
    db.checkpoint().unwrap();
    let archive = archive_of(&vfs);
    assert!(archive.report(&was, false).unwrap().contains("whole"));
    assert!(archive.report(&now, false).unwrap().contains("whole"));
    // Each is restored by its own name; the database's name alone means
    // the history it has now.
    engine.recover_database(&was, Moment::End, "first", false).unwrap();
    verify(&engine.database("first").unwrap(), &model);
    engine.recover_database("test", Moment::End, "second", false).unwrap();
    verify(&engine.database("second").unwrap(), &model_now);
    // With the database gone, the name alone no longer says which.
    engine.drop_database("test").unwrap();
    let refused = engine.recover_database("test", Moment::End, "third", false).unwrap_err().to_string();
    assert!(refused.contains("histories of") && refused.contains(&was) && refused.contains(&now), "{refused}");
    // Dropped, it is in the archive up to its last commit.
    engine.recover_database(&now, Moment::End, "test", false).unwrap();
    verify(&engine.database("test").unwrap(), &model_now);
}

/// What a power cut leaves of each change no sync had made durable.
type Cut = Box<dyn FnMut(&hoie_database_engine::vfs::Unsynced) -> Fate>;

/// The disk as it stood before operation `at` of a journal kept from
/// `base` on, cut there the way `fate` says.
fn cut(base: &MemVfs, journal: &[hoie_database_engine::vfs::Entry], at: usize, fate: &mut Cut) -> MemVfs {
    let disk = base.snapshot();
    for entry in &journal[..at] {
        disk.apply(entry);
    }
    disk.crash_image_with(fate)
}

// R-O8, R-O9, R-X10
#[test]
fn a_kill_before_any_operation_loses_no_commit_from_the_database_or_from_its_archive() {
    let vfs = MemVfs::new();
    let base = vfs.snapshot();
    vfs.start_journal();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), vec![Made { model: Model::new(), position: db.log_position(), at: std::time::Instant::now() }]);
    // How many operations had been made when each commit was acknowledged.
    let mut told: Vec<usize> = vec![vfs.journal_len()];
    workload(&db, 7, 24, &mut model, &mut made, &mut || told.push(vfs.journal_len()));
    db.checkpoint().unwrap();
    drop(db);
    engine.close().unwrap();
    let journal = vfs.take_journal();
    assert!(journal.iter().any(|entry| in_archive(&entry.op)), "the workload wrote to the archive");

    let mut rng = Rng::new(11);
    for at in told[0]..=journal.len() {
        // Nothing unsynced lost; all of it lost; and each change kept or
        // lost on its own, the last write torn.
        let last = journal[..at].iter().rposition(|entry| matches!(entry.op.kind, OpKind::Write { .. })).map(|i| journal[i].op.index);
        let seed = rng.next();
        let fates: [Cut; 3] = [
            Box::new(|_| Fate::Kept),
            Box::new(|_| Fate::Lost),
            Box::new(move |change| {
                let mut rng = Rng::new(seed ^ change.op);
                match (Some(change.op) == last, rng.below(3)) {
                    (true, _) => Fate::Torn(1),
                    (false, 0) => Fate::Lost,
                    _ => Fate::Kept,
                }
            }),
        ];
        for (way, mut fate) in fates.into_iter().enumerate() {
            let disk = cut(&base, &journal, at, &mut fate);
            let engine = start(&disk);
            let db = engine.database("test").unwrap_or_else(|e| panic!("killed before operation {at}, cut {way}: {e}"));
            // Every commit that was acknowledged by then, and at most
            // the one under way.
            let acknowledged = told.iter().filter(|ops| **ops <= at).count();
            let got = read_model(&db);
            let held = (acknowledged - 1..made.len().min(acknowledged + 1)).find(|i| made[*i].model == got).unwrap_or_else(|| panic!("killed before operation {at}, cut {way}: the database holds neither what was acknowledged nor that and the commit under way"));
            verify_indexes(&db, &got);
            // One more checkpoint, and the archive has it all: it is
            // whole, and restores the table as it stood at commits made
            // before the kill, the last of them among these.
            db.checkpoint().unwrap();
            let sample = [&made[rng.below(held as u64 + 1) as usize], &made[held]];
            verify_archive(&engine, &sample, &got);
        }
    }
}

/// The workload over an archive that fails as `plan` says, and what must
/// hold of it afterwards: nothing acknowledged is lost from the database
/// while the archive fails, and once it works again it is made whole from
/// the log files the data directory kept.
fn through_a_failing_archive(seed: u64, plan: impl FnMut(&Op) -> Fault + Send + 'static) {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), vec![Made { model: Model::new(), position: db.log_position(), at: std::time::Instant::now() }]);
    workload(&db, seed, 6, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    vfs.set_plan(Some(Box::new(plan)));
    let before = made.len();
    workload(&db, seed + 1, 20, &mut model, &mut made, &mut || {});
    assert_eq!(made.len(), before + 20, "a failing archive refuses no commit");
    let _ = db.checkpoint();
    assert!(!db.has_failed(), "a failing archive does not fail the database");
    verify(&db, &model);
    // The power goes while the archive still fails: the database comes
    // back whole, and so does what it kept for the archive.
    let crashed = vfs.crash_image(seed);
    vfs.set_plan(None);
    for disk in [vfs.clone(), crashed] {
        let engine = start(&disk);
        let db = engine.database("test").unwrap();
        verify(&db, &model);
        db.checkpoint().unwrap();
        assert_eq!(db.archive_progress().unwrap().1.kept, 0, "nothing is kept once the archive has it");
        let sample: Vec<&Made> = made.iter().step_by(5).collect();
        verify_archive(&engine, &sample, &model);
    }
}

// R-O10
#[test]
fn an_archive_that_cannot_be_reached_keeps_the_log_in_the_data_directory() {
    through_a_failing_archive(20, |op| if in_archive(op) { Fault::Fail(std::io::ErrorKind::NotConnected) } else { Fault::None });

    // While it cannot be reached the log files stay, each checkpoint
    // adding its own, and `stats` says why.
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    vfs.set_plan(Some(Box::new(|op| if in_archive(op) { Fault::Fail(std::io::ErrorKind::NotConnected) } else { Fault::None })));
    workload(&db, 21, 10, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    let kept = wal::list_logs(&vfs, Path::new(DIR), "test").unwrap();
    assert!(kept.len() >= 3, "the log files a checkpoint passed are kept: {kept:?}");
    let stats = db.stats();
    assert!(stats.contains("refused") && stats.contains("simulated fault"), "{stats}");
    // A database whose last commits are nowhere else is not dropped.
    let refused = engine.drop_database("test").unwrap_err().to_string();
    assert!(refused.contains("the only copy of its last commits"), "{refused}");
    verify(&engine.database("test").unwrap(), &model);
    // Started without an archive, the server lets the kept files go:
    // that is how an operator gives the archive up.
    drop(db);
    drop(engine);
    vfs.set_plan(None);
    let mut without = archiving();
    without.archive = None;
    let engine = try_open_with(&vfs, without).unwrap();
    verify(&engine.database("test").unwrap(), &model);
    assert_eq!(wal::list_logs(&vfs, Path::new(DIR), "test").unwrap().len(), 1);
}

// R-O10
#[test]
fn an_archive_with_no_room_keeps_the_log_in_the_data_directory() {
    through_a_failing_archive(30, |op| match &op.kind {
        OpKind::Write { len, .. } if in_archive(op) => Fault::Short(len / 2),
        OpKind::Create if in_archive(op) => Fault::Fail(std::io::ErrorKind::StorageFull),
        _ => Fault::None,
    });
}

// R-O10
#[test]
fn an_archive_whose_every_operation_fails_once_is_whole_in_the_end() {
    // Count the operations a clean run makes on the archive, then fail
    // each of them in a run of its own.
    let count = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counting = count.clone();
    through_a_failing_archive(40, move |op| {
        if in_archive(op) {
            counting.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        Fault::None
    });
    let operations = count.load(std::sync::atomic::Ordering::Relaxed);
    assert!(operations > 20, "the workload wrote to the archive {operations} times");
    for failing in 0..operations {
        let mut seen = 0;
        through_a_failing_archive(40, move |op| {
            if !in_archive(op) {
                return Fault::None;
            }
            seen += 1;
            match (&op.kind, seen - 1 == failing) {
                (_, false) => Fault::None,
                // A sync that fails as a real one does: what it was to
                // make durable is on the disk or is not.
                (OpKind::Sync | OpKind::SyncDir, true) => Fault::SyncLoses(failing),
                (_, true) => Fault::Fail(std::io::ErrorKind::Other),
            }
        });
    }
}

// R-O9
#[test]
fn a_restore_cut_before_any_of_its_operations_leaves_the_database_as_it_was() {
    let (vfs, model, made) = written(50, 16);
    let then = &made[made.len() / 2];
    let base = vfs.snapshot();
    vfs.start_journal();
    {
        let engine = start(&vfs);
        engine.recover_database("test", moment(then), "test", true).unwrap();
        engine.recover_database("test", Moment::End, "copy", false).unwrap();
        drop(engine);
    }
    let journal = vfs.take_journal();
    let mut rng = Rng::new(51);
    for at in 0..=journal.len() {
        let seed = rng.next();
        let fates: [Cut; 3] = [
            Box::new(|_| Fate::Kept),
            Box::new(|_| Fate::Lost),
            Box::new(move |change| if Rng::new(seed ^ change.op).chance(2) { Fate::Lost } else { Fate::Kept }),
        ];
        for (way, mut fate) in fates.into_iter().enumerate() {
            let disk = cut(&base, &journal, at, &mut fate);
            let engine = try_open_with(&disk, archiving()).unwrap_or_else(|e| panic!("cut before operation {at} of a restore, way {way}: {e}"));
            // The database is what it was or what it was restored to,
            // whole either way, and nothing half built is left.
            let db = engine.database("test").unwrap();
            let got = read_model(&db);
            assert!(got == model || got == then.model, "cut before operation {at} of a restore, way {way}: the database is neither as it was nor as it was restored");
            verify_indexes(&db, &got);
            if let Ok(copy) = engine.database("copy") {
                verify(&copy, &then.model);
            }
            let left: Vec<String> = disk.list(Path::new(DIR)).unwrap().into_iter().filter(|file| file.contains("--")).collect();
            assert!(left.is_empty(), "cut before operation {at} of a restore, way {way}: left {left:?}");
            // The archive was only read: the first history restores still.
            let first = engine.archive_report("", false).unwrap();
            assert!(first.contains("whole"), "{first}");
        }
    }
}

// R-O8
#[test]
fn a_log_that_is_archived_says_when_each_commit_was_made_and_an_older_build_refuses_it() {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let before = database_protocol::time::now_micros();
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 60, 3, &mut model, &mut made, &mut || {});
    let after = database_protocol::time::now_micros();
    let (generation, _) = db.log_position();
    let uuid = db.store().meta().uuid;
    let mut records = Vec::new();
    wal::replay(&vfs, Path::new(DIR), "test", &uuid, generation, &mut |commit| {
        let time = commit.time.expect("a time");
        assert!((before..=after).contains(&time));
        records.push(commit.changes.to_vec());
        Ok(())
    })
    .unwrap();
    assert!(!records.is_empty());
    // A build from before the stamp gives a record's bytes, as they lie
    // in the file, to the code that applies changes: which takes the
    // stamp for a change it does not know, and stops. It never reads a
    // time as a change.
    let file = vfs.open(&wal::wal_path(Path::new(DIR), "test", generation), false).unwrap();
    let mut raw = vec![0u8; file.len().unwrap() as usize];
    hoie_database_engine::vfs::read_exact_at(&*file, &mut raw, 0).unwrap();
    let first = records[0].as_slice();
    let at = raw.windows(first.len()).position(|window| window == first).expect("the record's changes are in the file");
    let stamped = &raw[at - wal::STAMP_LEN..at + first.len()];
    let mut tx = hoie_database_engine::write::Tx::new(hoie_database_engine::store::Writer::new(db.store().clone()), (**db.begin_read().catalog()).clone(), 0);
    let refused = tx.replay(stamped).unwrap_err();
    assert!(matches!(&refused, Error::Corrupt(what) if what.contains("unknown operation 241")), "{refused}");
    tx.writer.rollback();

    // Without an archive nothing is stamped: the log is byte for byte
    // what it was before there were stamps.
    let plain = MemVfs::new();
    let mut options = archiving();
    options.archive = None;
    let engine = try_open_with(&plain, options).unwrap();
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 60, 3, &mut model, &mut made, &mut || {});
    let (generation, _) = db.log_position();
    wal::replay(&plain, Path::new(DIR), "test", &db.store().meta().uuid, generation, &mut |commit| {
        assert_eq!(commit.time, None);
        Ok(())
    })
    .unwrap();
    assert!(db.stats().lines().all(|line| !line.starts_with("archive")));
    assert!(matches!(db.base_copy(), Err(Error::Db(e)) if e.code == ErrorCode::InvalidRequest));
}

// R-O8
#[test]
fn an_archive_begun_on_a_database_with_rows_begins_with_a_base_of_them() {
    // A database written without an archive, then started with one.
    let vfs = MemVfs::new();
    let mut without = archiving();
    without.archive = None;
    let (mut model, mut made) = (Model::new(), Vec::new());
    {
        let engine = try_open_with(&vfs, without.clone()).unwrap();
        let db = create(&engine);
        workload(&db, 70, 10, &mut model, &mut made, &mut || {});
    }
    {
        let engine = start(&vfs);
        let db = engine.database("test").unwrap();
        workload(&db, 71, 5, &mut model, &mut made, &mut || {});
        db.checkpoint().unwrap();
        verify_archive(&engine, &[made.last().unwrap()], &model);
        // What was committed before the archive began cannot be had.
        let refused = refusal(&engine, Moment::Position { generation: 1, offset: 0 }, "before", false);
        assert!(refused.contains("was taken after it"), "{refused}");
    }
    // Stopped, run without the archive for a while, and started with it
    // again: the log between is in no archive, and a base begins anew.
    // The archive then says which moments it cannot give, until what is
    // older than the new base is removed from it.
    {
        let engine = try_open_with(&vfs, without).unwrap();
        let db = engine.database("test").unwrap();
        workload(&db, 72, 5, &mut model, &mut made, &mut || {});
        db.checkpoint().unwrap();
    }
    let engine = start(&vfs);
    let db = engine.database("test").unwrap();
    workload(&db, 73, 5, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    verify(&restore(&engine, Moment::End, "then"), &model);
    verify(&restore(&engine, moment(made.last().unwrap()), "then"), &model);
    let unwhole = engine.archive_report("test", false).unwrap_err().to_string();
    assert!(unwhole.contains("not whole") && unwhole.contains("is missing"), "{unwhole}");
    let (history, archive) = (history(&vfs), archive_of(&vfs));
    let listing = archive.list(&history).unwrap();
    let newest = *listing.bases.last().unwrap();
    for (kind, generation) in listing.bases.iter().map(|g| ("base", g)).chain(listing.logs.iter().map(|g| ("wal", g))) {
        if *generation < newest {
            vfs.remove(&Path::new(ARCHIVE).join(&history).join(format!("{kind}-{generation:010}"))).unwrap();
        }
    }
    let report = engine.archive_report("test", true).unwrap();
    assert!(report.contains("whole"), "{report}");
    // Each commit is listed by where it ends, which is what a restore
    // is asked for.
    let (generation, offset) = made.last().unwrap().position;
    assert!(report.contains(&position_text(generation, offset)), "{report}");
}

// R-O8
#[test]
fn an_archive_emptied_under_a_running_server_begins_again_with_a_base() {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 80, 8, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    let history = history(&vfs);
    for file in vfs.list(&Path::new(ARCHIVE).join(&history)).unwrap() {
        vfs.remove(&Path::new(ARCHIVE).join(&history).join(file)).unwrap();
    }
    // Log files alone would apply to nothing. The next checkpoint sees
    // the base gone and writes one, and what follows is whole again.
    workload(&db, 81, 8, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    verify_archive(&engine, &[made.last().unwrap()], &model);
    let refused = refusal(&engine, moment(&made[0]), "before", false);
    assert!(refused.contains("was taken after it"), "{refused}");
}

/// An engine whose archive keeps what restores the last `keep`.
fn keeping(vfs: &MemVfs, keep: std::time::Duration) -> Engine {
    let mut options = archiving();
    options.db.archive_keep = keep;
    try_open_with(vfs, options).expect("the engine starts")
}

// R-O11
#[test]
fn an_archive_keeps_what_restores_the_last_while_and_lets_go_of_what_is_older() {
    let keep = std::time::Duration::from_millis(40);
    let vfs = MemVfs::new();
    let engine = keeping(&vfs, keep);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    let mut most = 0;
    let mut bases = std::collections::BTreeSet::new();
    let mut checkpointed = std::time::Instant::now();
    for round in 0..12 {
        // A while of commits and checkpoints, some of it longer ago
        // than the archive keeps by the time the next begins.
        workload(&db, 100 + round, 6, &mut model, &mut made, &mut || {});
        std::thread::sleep(keep / 2);
        db.checkpoint().unwrap();
        checkpointed = std::time::Instant::now();
        let listing = archive_of(&vfs).list(&history(&vfs)).unwrap();
        bases.extend(listing.bases.iter().copied());
        most = most.max(listing.bases.len() + listing.logs.len());
        // It is whole from its oldest base on, whatever was removed.
        engine.archive_report("test", false).unwrap_or_else(|e| panic!("round {round}: {e}"));
        // And holds few bases: one old enough to restore the whole of
        // what it keeps from, and what was written since.
        assert!(listing.bases.len() <= 3, "round {round}: {listing:?}");
    }
    // Bases were written as the newest aged, without being asked for,
    // and the archive did not grow with the rounds.
    assert!(bases.len() >= 4, "bases at {bases:?}");
    let now = archive_of(&vfs).list(&history(&vfs)).unwrap();
    assert!(now.bases[0] > 1, "the first base is gone: {now:?}");
    assert!(now.logs.first().unwrap() >= &now.bases[0], "and the log before the oldest base it keeps: {now:?}");
    assert!(most < 60 && db.stats().contains("files removed for their age"), "{most} files at most\n{}", db.stats());
    // What it keeps, it restores: every commit begun within what it
    // keeps of the last time it let go, however long a round took; any
    // commit since its oldest base; and the end.
    for made in &made {
        let within = made.at + keep >= checkpointed;
        assert!(!within || made.position.0 >= now.bases[0], "a commit of the last while is before the oldest base, {now:?}");
        if made.position.0 >= now.bases[0] {
            verify(&restore(&engine, moment(made), "then"), &made.model);
        }
    }
    verify(&restore(&engine, Moment::End, "then"), &model);
    // What it let go of, it refuses, and says why.
    let refused = refusal(&engine, moment(&made[0]), "long-ago", false);
    assert!(refused.contains("was taken after it"), "{refused}");

    // With nothing to keep it to, the archive keeps everything.
    let vfs = MemVfs::new();
    let engine = keeping(&vfs, std::time::Duration::ZERO);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    for round in 0..4 {
        workload(&db, 200 + round, 6, &mut model, &mut made, &mut || {});
        std::thread::sleep(keep);
        db.checkpoint().unwrap();
    }
    let all = archive_of(&vfs).list(&history(&vfs)).unwrap();
    assert!(all.bases[0] == 1 && all.logs[0] == 1 && db.stats().contains(" 0 files removed"), "{all:?}");
    verify(&restore(&engine, moment(&made[0]), "then"), &made[0].model);
}

// R-O11
#[test]
fn a_dropped_databases_history_goes_from_the_archive_once_it_is_older_than_the_archive_keeps() {
    let keep = std::time::Duration::from_millis(60);
    let vfs = MemVfs::new();
    let engine = keeping(&vfs, keep);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 300, 8, &mut model, &mut made, &mut || {});
    let dropped = history(&vfs);
    drop(db);
    engine.drop_database("test").unwrap();
    // Dropped a moment ago, it is still there to be restored.
    assert_eq!(engine.forget_ended_histories().unwrap(), 0);
    engine.recover_database(&dropped, Moment::End, "back", false).unwrap();
    verify(&engine.database("back").unwrap(), &model);
    // The database that was restored from it is another history, which
    // has not ended.
    std::thread::sleep(keep * 2);
    assert_eq!(engine.forget_ended_histories().unwrap(), 1);
    let left = archive_of(&vfs).histories().unwrap();
    assert!(!left.contains(&dropped) && left.len() == 1 && left[0].starts_with("back."), "{left:?}");
    engine.archive_report("back", false).unwrap();
    // A history nobody ended is never removed, however old: it may be
    // another server's.
    let (archive, other) = (archive_of(&vfs), "other.00112233445566778899aabbccddeeff");
    vfs.open(&Path::new(ARCHIVE).join(other).join("base-0000000001"), true).unwrap().write_at(b"another server's", 0).unwrap();
    std::thread::sleep(keep * 2);
    assert_eq!(engine.forget_ended_histories().unwrap(), 0);
    assert!(archive.histories().unwrap().contains(&other.to_string()));
}

// R-O8, R-O11
#[test]
fn a_kill_while_the_archive_lets_go_of_what_is_old_leaves_it_whole() {
    let keep = std::time::Duration::from_millis(30);
    let vfs = MemVfs::new();
    let base = vfs.snapshot();
    vfs.start_journal();
    let engine = keeping(&vfs, keep);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    for round in 0..5 {
        workload(&db, 400 + round, 5, &mut model, &mut made, &mut || {});
        std::thread::sleep(keep);
        db.checkpoint().unwrap();
    }
    drop(db);
    drop(engine);
    let journal = vfs.take_journal();
    let removals = journal.iter().filter(|entry| in_archive(&entry.op) && matches!(entry.op.kind, OpKind::Remove)).count();
    assert!(removals > 5, "the archive let go of {removals} files");
    let mut rng = Rng::new(401);
    for at in 0..=journal.len() {
        // Around the archive's own operations, where a removal or a new
        // base may be half made.
        if at < journal.len() && !in_archive(&journal[at].op) && !rng.chance(8) {
            continue;
        }
        let seed = rng.next();
        let fates: [Cut; 2] = [Box::new(|_| Fate::Lost), Box::new(move |change| if Rng::new(seed ^ change.op).chance(2) { Fate::Lost } else { Fate::Kept })];
        for (way, mut fate) in fates.into_iter().enumerate() {
            let disk = cut(&base, &journal, at, &mut fate);
            // Started with an archive that keeps everything, so that
            // what the kill left is what is looked at.
            let engine = keeping(&disk, std::time::Duration::ZERO);
            let Ok(db) = engine.database("test") else { continue };
            // Killed before the table was made, there is nothing to read.
            if db.begin_read().describe().is_empty() {
                continue;
            }
            let got = read_model(&db);
            db.checkpoint().unwrap();
            engine.archive_report("test", false).unwrap_or_else(|e| panic!("killed before operation {at}, cut {way}: {e}"));
            verify(&restore(&engine, Moment::End, "then"), &got);
        }
    }
}

// R-O10, R-O11
#[test]
fn what_the_archive_cannot_remove_is_said_and_refuses_no_log_and_no_drop() {
    let keep = std::time::Duration::from_millis(250);
    let vfs = MemVfs::new();
    let engine = keeping(&vfs, keep);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 500, 3, &mut model, &mut made, &mut || {});
    std::thread::sleep(keep + keep / 10);
    db.checkpoint().unwrap();
    // Two bases by now, and the older one loses its last bytes: it no
    // longer says when it was taken.
    let (archive, history) = (archive_of(&vfs), history(&vfs));
    let before = archive.list(&history).unwrap();
    assert!(before.bases.len() >= 2, "{before:?}");
    let damaged = Path::new(ARCHIVE).join(&history).join(format!("base-{:010}", before.bases[0]));
    let file = vfs.open(&damaged, false).unwrap();
    file.write_at(&[0xEE; 8], file.len().unwrap() - 8).unwrap();
    // The newest base is not old yet, so the next checkpoint looks at
    // the one before it, and cannot read it. It passes it over: the log
    // goes on being taken, and nothing is refused.
    workload(&db, 510, 3, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    assert!(db.stats().contains("whole up to log file") && !db.stats().contains("could not be removed"), "{}", db.stats());
    assert!(archive.list(&history).unwrap().bases.contains(&before.bases[0]));
    // It goes with what is before a later base, once that one is old.
    std::thread::sleep(keep + keep / 10);
    workload(&db, 511, 3, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    let after = archive.list(&history).unwrap();
    assert!(after.bases[0] > before.bases[0], "{before:?} then {after:?}");
    assert!(db.stats().contains("whole up to log file"), "{}", db.stats());
    verify(&restore(&engine, Moment::End, "then"), &model);

    // A removal that fails outright is said, and tried again; the log
    // is in the archive all the same, and the database can be dropped.
    workload(&db, 520, 3, &mut model, &mut made, &mut || {});
    std::thread::sleep(keep * 2);
    vfs.set_plan(Some(Box::new(|op| if in_archive(op) && op.kind == OpKind::Remove { Fault::Fail(std::io::ErrorKind::PermissionDenied) } else { Fault::None })));
    db.checkpoint().unwrap();
    let stats = db.stats();
    assert!(stats.contains("whole up to log file") && stats.contains("could not be removed"), "{stats}");
    drop(db);
    engine.drop_database("test").unwrap();
    vfs.set_plan(None);
    engine.recover_database(&history, Moment::End, "back", false).unwrap();
    verify(&engine.database("back").unwrap(), &model);
}

// R-O11
#[test]
fn an_archive_told_to_keep_longer_than_there_has_been_time_keeps_everything() {
    for keep in [std::time::Duration::MAX, std::time::Duration::from_secs(200_000_000 * 24 * 3600)] {
        assert!(hoie_database_engine::archive::horizon(keep) < 0, "{keep:?}");
        let vfs = MemVfs::new();
        let engine = keeping(&vfs, keep);
        let db = create(&engine);
        let (mut model, mut made) = (Model::new(), Vec::new());
        for round in 0..3 {
            workload(&db, 600 + round, 6, &mut model, &mut made, &mut || {});
            db.checkpoint().unwrap();
        }
        let all = archive_of(&vfs).list(&history(&vfs)).unwrap();
        assert!(all.bases[0] == 1 && all.logs[0] == 1 && db.stats().contains(" 0 files removed"), "{all:?}\n{}", db.stats());
        assert_eq!(engine.forget_ended_histories().unwrap(), 0);
    }
}

// --------------------------------------------- the data file that is damaged

/// A page of a tree that the data file's checkpoint names, and a page it
/// does not name, read off a database that has just been checkpointed
/// and committed nothing since.
fn a_page_in_use_and_one_free(db: &Arc<Database>) -> (u32, u32) {
    let (free, pages, chain) = db.store().free_pages();
    let used = (2..pages).rev().find(|page| !free.contains(page) && !chain.contains(page)).expect("a page in use");
    let free = *free.iter().max().expect("a free page");
    (used, free)
}

/// A base is a copy of the data file, and a copy of a damaged file is a
/// damaged base with a good checksum of its own. Were it taken, the
/// archive would say it is whole and restore the damage; and once the
/// bases before it are as old as the archive keeps, they and the log
/// that could have rebuilt the page would be removed for it.
// R-O8
#[test]
fn a_base_is_not_taken_of_a_data_file_with_a_damaged_page() {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 90, 24, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    let (history, archive) = (history(&vfs), archive_of(&vfs));
    let data = Path::new(DIR).join("test.db");
    let page = hoie_database_engine::page::PAGE_SIZE as u64;
    let (used, free) = a_page_in_use_and_one_free(&db);

    // A page no checkpoint names is nobody's: transactions write such
    // pages while a base is copied, and a base holds whatever lay there.
    vfs.corrupt(&data, u64::from(free) * page + 100);
    db.base_copy().expect("a base of a file whose free page does not check");
    let before = archive.list(&history).unwrap();

    // A page the checkpoint uses, with one bit flipped where it lies.
    vfs.corrupt(&data, u64::from(used) * page + 100);
    let refused = db.base_copy().expect_err("a base was taken of a damaged data file").to_string();
    assert!(refused.contains(&format!("page {used} fails its checksum")) && refused.contains("damaged"), "{refused}");
    assert_eq!(archive.list(&history).unwrap().bases, before.bases, "no base was added");
    let left: Vec<String> = vfs.list(&Path::new(ARCHIVE).join(&history)).unwrap().into_iter().filter(|file| file.contains("--")).collect();
    assert!(left.is_empty(), "left in the archive by the base that was refused: {left:?}");
    let stats = db.stats();
    assert!(stats.contains(&format!("page {used} fails its checksum")), "{stats}");
    // Asked for again, it is looked at again, and refused again.
    assert!(db.base_copy().is_err());

    // The database goes on, and so does its log's way to the archive:
    // what is refused is the base and nothing else.
    let mut rng = Rng::new(91);
    for id in 10_000..10_006 {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let item = random_item(&mut rng, id);
        txn.insert(&insert_of(id, &item), None).unwrap();
        txn.commit().unwrap();
        model.insert(id, item);
    }
    db.checkpoint().unwrap();
    let (current, _) = db.log_position();
    let after = archive.list(&history).unwrap();
    assert_eq!(after.bases, before.bases);
    assert_eq!(after.logs.last(), Some(&(current - 1)), "the log is in the archive up to the file being written: {after:?}");
    // The file is damaged for as long as it is, not for as long as it
    // takes the next checkpoint to find the archive willing: it is
    // still said, checkpoint after checkpoint, until a base is taken.
    db.checkpoint().unwrap();
    let stats = db.stats();
    assert!(stats.contains("is damaged, and no base is taken of it"), "{stats}");

    // So the archive is whole, holds no damage, and gives the database
    // back with every commit, from the bases taken before and the log
    // since: the page is made again from what was committed to it.
    engine.archive_report("test", false).unwrap_or_else(|e| panic!("the archive is not whole: {e}"));
    let back = restore(&engine, Moment::End, "back");
    verify(&back, &model);
}

/// A base written before bases were checked, of a data file that was
/// damaged then: its own checksum is of the bytes it was given.
// R-O9
#[test]
fn a_base_that_holds_a_damaged_page_is_said_and_is_not_restored_from() {
    let vfs = MemVfs::new();
    let engine = start(&vfs);
    let db = create(&engine);
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 95, 24, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    let newest = db.base_copy().unwrap();
    let (used, _) = a_page_in_use_and_one_free(&db);
    let history = history(&vfs);
    let dir = Path::new(ARCHIVE).join(&history);
    let name = format!("base-{newest:010}");

    // The base as such a build would have written it: the page with a
    // bit flipped, and the trailer's checksum of the bytes as they are.
    let file = vfs.open(&dir.join(&name), false).unwrap();
    let mut bytes = vec![0u8; file.len().unwrap() as usize];
    hoie_database_engine::vfs::read_exact_at(&*file, &mut bytes, 0).unwrap();
    let len = bytes.len() - 40;
    bytes[used as usize * hoie_database_engine::page::PAGE_SIZE + 100] ^= 0x40;
    let crc = crc32fast::hash(&bytes[..len]);
    bytes[len + 32..len + 36].copy_from_slice(&crc.to_le_bytes());
    let crc = crc32fast::hash(&bytes[len..len + 36]);
    bytes[len + 36..].copy_from_slice(&crc.to_le_bytes());
    file.write_at(&bytes, 0).unwrap();
    file.sync().unwrap();

    // Whoever checks the archive is told, by the base's name and the
    // page's number.
    let unwhole = engine.archive_report("test", false).unwrap_err().to_string();
    assert!(unwhole.contains(&name) && unwhole.contains(&format!("page {used} fails its checksum")), "{unwhole}");
    // And a restore that would begin at it is refused, with nothing
    // changed.
    let refused = refusal(&engine, Moment::End, "then", false);
    assert!(refused.contains(&name) && refused.contains(&format!("page {used} fails its checksum")), "{refused}");
    untouched(&vfs, &engine, &model);
    // Without that base, the one before it and the log restore the same
    // moment.
    vfs.remove(&dir.join(&name)).unwrap();
    engine.archive_report("test", false).unwrap_or_else(|e| panic!("the archive is not whole: {e}"));
    verify(&restore(&engine, Moment::End, "then"), &model);
}

/// The checkpoint's own pages, its header and the list of what it leaves
/// free, are pages it names like any other.
// R-O8
#[test]
fn a_base_is_not_taken_of_a_data_file_whose_checkpoint_is_damaged() {
    let page = hoie_database_engine::page::PAGE_SIZE as u64;
    let data = Path::new(DIR).join("test.db");
    for which in ["its free list", "both copies of its header", "one copy of its header"] {
        let vfs = MemVfs::new();
        let engine = start(&vfs);
        let db = create(&engine);
        let (mut model, mut made) = (Model::new(), Vec::new());
        workload(&db, 97, 12, &mut model, &mut made, &mut || {});
        db.checkpoint().unwrap();
        let (history, archive) = (history(&vfs), archive_of(&vfs));
        let before = archive.list(&history).unwrap();
        let (_, _, chain) = db.store().free_pages();
        match which {
            "its free list" => vfs.corrupt(&data, u64::from(*chain.last().unwrap()) * page + 100),
            "both copies of its header" => {
                vfs.corrupt(&data, 100);
                vfs.corrupt(&data, page + 100);
            }
            _ => vfs.corrupt(&data, page + 100),
        }
        let taken = db.base_copy();
        if which == "one copy of its header" {
            // The other copy is the same checkpoint, and the base is of
            // it: restored, it starts from the copy that checks.
            taken.unwrap_or_else(|e| panic!("{which} is damaged, and no base is taken: {e}"));
            verify(&restore(&engine, Moment::End, "then"), &model);
            continue;
        }
        let refused = taken.expect_err(which).to_string();
        assert!(refused.contains("is damaged, and no base is taken of it"), "{which}: {refused}");
        assert_eq!(archive.list(&history).unwrap().bases, before.bases, "{which}");
        verify(&restore(&engine, Moment::End, "then"), &model);
    }
}

/// The archive lets go of what is older than it keeps once a newer base
/// stands in for it. A base that cannot be taken, because the data file
/// is damaged, stands in for nothing: what the archive holds is then the
/// only whole copy there is, and stays, however old.
// R-O11
#[test]
fn what_would_restore_a_damaged_database_is_not_removed_for_its_age() {
    use database_protocol::message::Ddl;
    use database_protocol::schema::{ColumnDef, TableDef};
    use database_protocol::value::{Type, Value};
    let keep = std::time::Duration::from_millis(40);
    let vfs = MemVfs::new();
    let engine = keeping(&vfs, keep);
    let db = create(&engine);
    // A second table, for the commits made after the damage: the pages
    // of the first are then written by nobody, and stay the pages every
    // later checkpoint names.
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::CreateTable { def: TableDef::new("later").column(ColumnDef::new("n", Type::Int)).primary_key(["n"]), if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 300, 12, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    let (history, archive) = (history(&vfs), archive_of(&vfs));
    let held = archive.list(&history).unwrap();
    let (used, _) = a_page_in_use_and_one_free(&db);
    vfs.corrupt(&Path::new(DIR).join("test.db"), u64::from(used) * hoie_database_engine::page::PAGE_SIZE as u64 + 100);

    let mut later = 0i64;
    for round in 0..6 {
        // Commits, and the newest base as old as the archive keeps: a
        // new one is due at each of these checkpoints.
        for _ in 0..3 {
            let mut txn = db.begin_write(WAIT, false).unwrap();
            txn.insert(&Insert::into("later").set("n", later), None).unwrap();
            txn.commit().unwrap();
            later += 1;
        }
        std::thread::sleep(keep * 2);
        db.checkpoint().unwrap();
        let listing = archive.list(&history).unwrap();
        assert_eq!(listing.bases, held.bases, "round {round}: a base was written or removed");
        assert_eq!(listing.logs.first(), held.logs.first(), "round {round}: log files were removed");
        assert_eq!(listing.logs.last(), Some(&(db.log_position().0 - 1)), "round {round}: the log is in the archive");
    }
    let stats = db.stats();
    assert!(stats.contains("is damaged, and no base is taken of it") && stats.contains(" 0 files removed"), "{stats}");
    // All of it is still there to restore the database from, whole:
    // both tables, to the last commit.
    engine.archive_report("test", false).unwrap_or_else(|e| panic!("the archive is not whole: {e}"));
    let back = restore(&engine, Moment::End, "back");
    verify(&back, &model);
    let count = back.begin_read().query(&Query::table("later").whole().select("n", database_protocol::expr::count()), None).unwrap();
    assert_eq!(count.rows[0][0], Value::Int(later));
    verify(&restore(&engine, moment(&made[1]), "then"), &made[1].model);
    // And to restore it over the damaged database itself, which is what
    // the archive is then for. A database is not replaced while the
    // archive refuses its log, and a base that was refused is not that:
    // every log file is there.
    drop(db);
    engine.recover_database("test", Moment::End, "test", true).unwrap_or_else(|e| panic!("the damaged database is not restored over: {e}"));
    let db = engine.database("test").unwrap();
    verify(&db, &model);
    // It is a new data file, whole, and gets its base.
    db.base_copy().unwrap();
}

/// A database with an archive and no engine around it: no thread makes
/// its checkpoints as they fall due, so what `checkpoint_due` says is
/// the test's alone to read and to act on. `retry` is how soon the
/// archive is offered again what it refused, and `again` how soon a data
/// file found damaged is read again. A checkpoint is due for a commit
/// as soon as one is made.
fn alone(vfs: &MemVfs, retry: Duration, again: Duration) -> Arc<Database> {
    let disk: Arc<dyn Vfs> = Arc::new(vfs.clone());
    disk.create_dir_all(Path::new(DIR)).unwrap();
    disk.create_dir_all(Path::new(ARCHIVE)).unwrap();
    let archive = Arc::new(Archive::new(disk.clone(), Path::new(ARCHIVE)));
    let options = Options { archive: Some(archive), archive_retry: retry, damaged_retry: again, checkpoint_bytes: 0, ..archiving().db };
    let db = Database::create(disk, Path::new(DIR), "test", Arc::new(PageCache::new(64 * 8192)), 1, options).unwrap();
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::CreateTable { def: items(), if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
    let (mut model, mut made) = (Model::new(), Vec::new());
    workload(&db, 700, 12, &mut model, &mut made, &mut || {});
    db.checkpoint().unwrap();
    db
}

/// One more row, in a transaction of its own.
fn one_more(db: &Arc<Database>, id: i64) {
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.insert(&insert_of(id, &random_item(&mut Rng::new(id as u64), id)), None).unwrap();
    txn.commit().unwrap();
}

/// Flips one bit of a page the data file's checkpoint uses, in a
/// database just checkpointed, and has a base asked for and refused.
/// Returns the page and the place: flipped there again, the page is the
/// one that was written, which the server learns when it next reads it.
fn refused_a_base(vfs: &MemVfs, db: &Arc<Database>) -> (u32, u64) {
    let (used, _) = a_page_in_use_and_one_free(db);
    let place = u64::from(used) * hoie_database_engine::page::PAGE_SIZE as u64 + 100;
    vfs.corrupt(&Path::new(DIR).join("test.db"), place);
    let refused = db.base_copy().expect_err("a base was taken of a damaged data file").to_string();
    assert!(refused.contains(&format!("page {used} fails its checksum")), "{refused}");
    (used, place)
}

fn damage_said(db: &Arc<Database>) -> bool {
    db.stats().contains("is damaged, and no base is taken of it")
}

/// The archive a database wrote `alone` is whole, and restores what the
/// database held at its last checkpoint, which is where it stands.
fn restores_what_it_held(vfs: &MemVfs, db: Arc<Database>) {
    let held = read_model(&db);
    drop(db);
    let engine = start(vfs);
    engine.archive_report("test", false).unwrap_or_else(|e| panic!("the archive is not whole: {e}"));
    verify(&restore(&engine, Moment::End, "then"), &held);
}

const HOUR: Duration = Duration::from_secs(3600);

/// What the archive refused is offered to it again every few seconds,
/// by a checkpoint made for that alone: the archive may be back at any
/// moment. A base refused because the data file is damaged is another
/// matter. That refusal is the server's own, said from memory until the
/// file is read again, and a checkpoint made sooner takes the write
/// lock and looks at the archive to be told what it knew: every few
/// seconds, on a server with nothing else to do, for as long as the
/// damage lasts.
// R-O5
#[test]
fn a_base_refused_for_damage_is_not_offered_again_as_a_log_file_the_archive_refused_is() {
    let retry = Duration::from_millis(25);
    let vfs = MemVfs::new();
    let db = alone(&vfs, retry, HOUR);
    let (history, archive) = (history(&vfs), archive_of(&vfs));
    assert!(!db.checkpoint_due(), "nothing was committed, and nothing refused");

    // A log file the archive refuses: offered again, by itself.
    vfs.set_plan(Some(Box::new(|op| if in_archive(op) { Fault::Fail(std::io::ErrorKind::NotConnected) } else { Fault::None })));
    one_more(&db, 10_000);
    db.checkpoint().unwrap();
    assert!(db.stats().contains("refused, 1 log files kept for it"), "{}", db.stats());
    std::thread::sleep(retry * 2);
    assert!(db.checkpoint_due(), "a log file the archive refused is not offered to it again");
    vfs.set_plan(None);
    db.checkpoint_when_due().unwrap();
    assert!(db.stats().contains("whole up to log file"), "{}", db.stats());
    assert!(!db.checkpoint_due(), "the archive has the log, and nothing was committed since");

    // A base refused for the data file's damage, with every log file in
    // the archive: there is nothing to offer the archive, and nothing
    // to learn until the file is read again.
    let (_, place) = refused_a_base(&vfs, &db);
    let before = archive.list(&history).unwrap();
    std::thread::sleep(retry * 2);
    assert!(!db.checkpoint_due(), "a checkpoint is due for a base that would be refused from memory");
    assert!(damage_said(&db), "{}", db.stats());

    // A checkpoint that is due for what was committed is made as ever,
    // and hands the archive its log. The base is refused again without
    // the file being read: the bit is flipped back by now, and the
    // server has not looked.
    vfs.corrupt(&Path::new(DIR).join("test.db"), place);
    one_more(&db, 10_001);
    assert!(db.checkpoint_due(), "a commit makes no checkpoint due while the data file is damaged");
    db.checkpoint_when_due().unwrap();
    let after = archive.list(&history).unwrap();
    assert_eq!(after.logs.last(), Some(&(db.log_position().0 - 1)), "the log is in the archive up to the file being written: {after:?}");
    assert_eq!(after.bases, before.bases, "a base was written, or removed");
    assert!(damage_said(&db), "{}", db.stats());
    std::thread::sleep(retry * 2);
    assert!(!db.checkpoint_due(), "a checkpoint is due for a base that would be refused from memory");

    // Asked for, a base is of the file as it is read then.
    db.base_copy().expect("the file is whole, and a base was asked for");
    assert!(!damage_said(&db) && db.stats().contains("whole up to log file"), "{}", db.stats());
    assert!(!db.checkpoint_due());
    restores_what_it_held(&vfs, db);
}

/// The damaged file's longer wait is for a refusal that is the base's
/// alone. A log file the archive did not take, or log files kept for an
/// archive that has lost its base, wait for the archive, which may be
/// back at any moment: they are offered again as soon as ever, whatever
/// is remembered of the data file.
// R-O8, R-O10
#[test]
fn what_the_archive_lacks_is_offered_to_it_again_soon_though_the_data_file_is_damaged() {
    let retry = Duration::from_millis(25);
    let vfs = MemVfs::new();
    let db = alone(&vfs, retry, HOUR);
    let history = history(&vfs);
    let (_, place) = refused_a_base(&vfs, &db);
    // The bit is flipped back, so that the rows written below read no
    // damaged page. The server goes by what it remembers for its hour.
    vfs.corrupt(&Path::new(DIR).join("test.db"), place);

    // The archive refuses a log file.
    vfs.set_plan(Some(Box::new(|op| if in_archive(op) { Fault::Fail(std::io::ErrorKind::NotConnected) } else { Fault::None })));
    one_more(&db, 10_000);
    db.checkpoint().unwrap();
    assert!(db.stats().contains("refused, 1 log files kept for it") && !damage_said(&db), "{}", db.stats());
    std::thread::sleep(retry * 2);
    assert!(db.checkpoint_due(), "a log file the archive refused waits for the damaged data file to be read again");
    // The archive is back and takes it. What is then refused is the
    // base, from memory, and that waits.
    vfs.set_plan(None);
    db.checkpoint_when_due().unwrap();
    assert!(db.stats().contains("refused, 0 log files kept for it") && damage_said(&db), "{}", db.stats());
    std::thread::sleep(retry * 2);
    assert!(!db.checkpoint_due(), "a checkpoint is due for a base that would be refused from memory");

    // The archive is emptied: the log files are kept for a base that
    // cannot be taken, and the archive is read again at each try, since
    // it may hold again what it did.
    for file in vfs.list(&Path::new(ARCHIVE).join(&history)).unwrap() {
        vfs.remove(&Path::new(ARCHIVE).join(&history).join(file)).unwrap();
    }
    one_more(&db, 10_001);
    db.checkpoint().unwrap();
    assert!(db.stats().contains("refused, 1 log files kept for it") && damage_said(&db), "{}", db.stats());
    std::thread::sleep(retry * 2);
    assert!(db.checkpoint_due(), "log files kept for an archive without a base wait for the damaged data file to be read again");
    db.checkpoint_when_due().unwrap();
    assert!(db.stats().contains("refused, 1 log files kept for it") && damage_said(&db), "{}", db.stats());

    // Asked for, the base is taken of the file as it is, and the
    // archive begins again with it.
    db.base_copy().expect("the file is whole, and a base was asked for");
    assert!(db.stats().contains("whole up to log file"), "{}", db.stats());
    assert!(!db.checkpoint_due());
    restores_what_it_held(&vfs, db);
}

/// The server looks again at a data file it found damaged, by itself,
/// when the time for that has come: not sooner because the archive
/// would be offered a log file sooner, not later because it would be
/// offered one later, and not only once. When the file is whole, the
/// base is taken.
// R-O5, R-O8
#[test]
fn a_data_file_found_damaged_is_read_again_in_its_own_time_and_gets_its_base_once_it_is_whole() {
    let again = Duration::from_millis(60);
    let vfs = MemVfs::new();
    // An archive that would be offered a log file again in an hour: the
    // damaged file's time is its own.
    let db = alone(&vfs, HOUR, again);
    let (history, archive) = (history(&vfs), archive_of(&vfs));
    let (used, place) = refused_a_base(&vfs, &db);
    let before = archive.list(&history).unwrap();

    // Still damaged when it is read again: said again, and nothing
    // written.
    std::thread::sleep(again * 2);
    assert!(db.checkpoint_due(), "the damaged file is not looked at again by itself");
    db.checkpoint_when_due().unwrap();
    assert!(db.stats().contains(&format!("page {used} fails its checksum")), "{}", db.stats());
    assert_eq!(archive.list(&history).unwrap().bases, before.bases);

    // Whole the time after: the base it was due.
    vfs.corrupt(&Path::new(DIR).join("test.db"), place);
    std::thread::sleep(again * 2);
    assert!(db.checkpoint_due(), "the damaged file is looked at again once, and then no more");
    db.checkpoint_when_due().unwrap();
    assert!(db.stats().contains("whole up to log file"), "{}", db.stats());
    let after = archive.list(&history).unwrap();
    assert_eq!(after.bases.len(), before.bases.len() + 1, "{before:?} then {after:?}");
    assert!(!db.checkpoint_due(), "nothing is refused any more, and nothing was committed");
    restores_what_it_held(&vfs, db);
}

/// What a server that is one of several asks of the engine: to let a
/// database go with all of it in the archive, and to have it back from
/// there or from the file it kept.
#[cfg(feature = "cluster")]
mod let_go {
    use super::*;
    use std::time::Duration;

    // R-O18: a database let go is whole in its archive, as a history that
    // has not ended, and restored from it holds every commit; kept, its
    // file is the database and carries the same history on.
    #[test]
    fn a_database_let_go_is_whole_in_the_archive_and_in_the_file_that_was_kept() {
        for keep in [false, true] {
            let vfs = MemVfs::new();
            let engine = start(&vfs);
            let db = create(&engine);
            let (mut model, mut made) = (Model::new(), Vec::new());
            workload(&db, 3, 20, &mut model, &mut made, &mut || {});
            let version = db.hold(Duration::from_secs(1)).unwrap();
            db.settle(version).unwrap();
            let history = engine.detach_database(&db, keep).unwrap();
            assert!(engine.database("test").is_err());
            assert_eq!(engine.kept().unwrap(), if keep { vec!["test".to_string()] } else { Vec::new() });
            if keep {
                // A spare that a stop while it was let go of left is not
                // what its log goes on with when it is had back.
                vfs.open(&Path::new(DIR).join("test.wal-spare"), true).unwrap().write_at(&[7; 4096], 0).unwrap();
                assert!(engine.resume_database("test").unwrap());
                let newest = *wal::list_logs(&vfs, Path::new(DIR), "test").unwrap().last().unwrap();
                assert!(vfs.file_len(&wal::wal_path(Path::new(DIR), "test", newest)) < 4096, "log file {newest} was begun with the spare left");
                let back = engine.database("test").unwrap();
                verify(&back, &model);
                assert_eq!(engine.history_of("test").as_deref(), Some(history.as_str()), "the same history, carried on");
                // It takes commits, and they reach the archive as that history's.
                workload(&back, 4, 5, &mut model, &mut made, &mut || {});
                back.checkpoint().unwrap();
                verify(&restore(&engine, Moment::End, "then"), &model);
                assert!(!engine.resume_database("test").is_ok_and(|resumed| resumed), "there is no file to resume twice");
            } else {
                assert!(!engine.resume_database("test").unwrap());
                engine.recover_database(&history, Moment::End, "test", false).unwrap();
                verify(&engine.database("test").unwrap(), &model);
            }
            // A start does not take a kept file for a database.
            let version = engine.database("test").unwrap().hold(Duration::from_secs(1)).unwrap();
            engine.database("test").unwrap().settle(version).unwrap();
            let again = engine.database("test").unwrap();
            engine.detach_database(&again, true).unwrap();
            drop((db, again));
            engine.close().unwrap();
            let engine = start(&vfs);
            assert!(!engine.names().contains(&"test".to_string()));
            assert_eq!(engine.kept().unwrap(), ["test"]);
            engine.forget_kept("test").unwrap();
            assert!(engine.kept().unwrap().is_empty());
            let left: Vec<String> = vfs.list(Path::new(DIR)).unwrap().into_iter().filter(|file| file.starts_with("test")).collect();
            assert!(left.is_empty(), "left of the database: {left:?}");
        }
    }

    // R-O18, and what a wait is owed: the database let go is the one that
    // was held, never another that has its name by now.
    #[test]
    fn letting_go_does_not_touch_a_database_that_took_the_name_meanwhile() {
        let vfs = MemVfs::new();
        let engine = start(&vfs);
        let held = create(&engine);
        let version = held.hold(Duration::from_secs(1)).unwrap();
        held.settle(version).unwrap();
        // Dropped, and made again under the name, while its holder waited.
        engine.drop_database("test").unwrap();
        let new = create(&engine);
        let (mut model, mut made) = (Model::new(), Vec::new());
        workload(&new, 5, 10, &mut model, &mut made, &mut || {});
        for keep in [false, true] {
            assert!(engine.detach_database(&held, keep).is_err());
        }
        let still = engine.database("test").unwrap();
        assert!(Arc::ptr_eq(&still, &new));
        verify(&still, &model);
        workload(&still, 6, 3, &mut model, &mut made, &mut || {});
        verify(&still, &model);
        assert!(engine.kept().unwrap().is_empty());
    }
    // R-O18: whether a file is kept is asked once nobody can come to
    // read it any more: whoever looks the database up from then on finds
    // it gone, and whoever did before has been counted.
    #[test]
    fn a_file_is_kept_or_not_by_who_reads_it_once_the_database_is_found_no_more() {
        for keep in [false, true] {
            let vfs = MemVfs::new();
            let engine = start(&vfs);
            let db = create(&engine);
            let version = db.hold(Duration::from_secs(1)).unwrap();
            db.settle(version).unwrap();
            let mut asked = false;
            let (_, kept) = engine
                .detach_database_with(&db, || {
                    asked = true;
                    assert!(engine.database("test").is_err() && db.is_retired());
                    keep
                })
                .unwrap();
            assert!(asked && kept == keep);
            assert_eq!(engine.kept().unwrap().len(), usize::from(keep));
        }
    }

    // R-O18: a copy resumed from the kept file and then found to be
    // another server's goes without a word to the archive. Its history
    // is the database's still: ended, it would be deleted with its days.
    #[test]
    fn a_resumed_copy_that_is_given_up_does_not_end_the_history_it_shares() {
        let vfs = MemVfs::new();
        let engine = start(&vfs);
        let db = create(&engine);
        let (mut model, mut made) = (Model::new(), Vec::new());
        workload(&db, 7, 20, &mut model, &mut made, &mut || {});
        let version = db.hold(Duration::from_secs(1)).unwrap();
        db.settle(version).unwrap();
        let history = engine.detach_database(&db, true).unwrap();
        assert!(engine.resume_database("test").unwrap());
        let resumed = engine.database("test").unwrap();
        engine.abandon_database(&resumed).unwrap();
        assert_eq!(archive_of(&vfs).ended(&history).unwrap(), None);
        assert!(engine.database("test").is_err() && engine.kept().unwrap().is_empty());
        // Whoever has it now restores all of it from that history.
        engine.recover_database(&history, Moment::End, "test", false).unwrap();
        verify(&engine.database("test").unwrap(), &model);
        // Where `drop_database` ends the history of what it drops.
        let restored = engine.history_of("test").unwrap();
        engine.drop_database("test").unwrap();
        assert!(archive_of(&vfs).ended(&restored).unwrap().is_some());
        assert_eq!(archive_of(&vfs).ended(&history).unwrap(), None);
    }
}
