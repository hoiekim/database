//! The engine: every database in one directory, sharing one page cache,
//! one background thread that checkpoints them, and one that merges
//! their full-text segments beside their writers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use database_protocol::error::{DbError, ErrorCode};

use crate::archive::{self, Archive, Moment};
use crate::cache::PageCache;
use crate::db::{data_path, random_uuid, Database, Options, CREATING};
use crate::store::Store;
use crate::wal;
use crate::error::{Error, Result};
use crate::vfs::{DiskVfs, Vfs};

#[derive(Clone, Debug)]
pub struct EngineOptions {
    /// Memory for cached pages, shared by all databases.
    pub cache_bytes: usize,
    pub db: Options,
    /// Whether the engine's thread starts with full-text segments left
    /// unmerged, as `Engine::pause_merging(true)` leaves them: for tests
    /// that merge by hand, at moments of their choosing, from the start.
    pub merging_paused: bool,
    /// A directory to keep the log in beyond its checkpoints, on the
    /// engine's own file system: see `archive.rs`.
    pub archive: Option<PathBuf>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions { cache_bytes: 32 * 1024 * 1024, db: Options::default(), merging_paused: false, archive: None }
    }
}

/// How the databases tell the merging thread that one of them has
/// full-text segments due to be merged. It is theirs and the engine's
/// both, and holds neither.
#[derive(Default)]
struct Due {
    /// Whether some database has said so since the thread last looked.
    said: Mutex<bool>,
    wake: Condvar,
    /// Set to have the thread leave segments be: tests then merge by
    /// hand, at moments of their choosing.
    paused: AtomicBool,
}

impl Due {
    fn say(&self) {
        *self.said.lock().unwrap() = true;
        self.wake.notify_one();
    }
}

struct Inner {
    vfs: Arc<dyn Vfs>,
    dir: PathBuf,
    cache: Arc<PageCache>,
    options: EngineOptions,
    dbs: Mutex<HashMap<String, Arc<Database>>>,
    next_store: AtomicU32,
    stopping: Mutex<bool>,
    wake: Condvar,
    due: Arc<Due>,
    /// Held while a database is restored from the archive: one at a
    /// time.
    recovering: Mutex<()>,
    /// Held for as long as the engine lives, so that two processes never
    /// open one directory.
    _lock: Option<std::fs::File>,
}

impl Inner {
    /// Takes a database into the engine's care: the merging of its
    /// full-text segments is left to the engine's thread from here on.
    /// The thread looks at it once now: segments left due when the
    /// engine last stopped, with a merge given up on or not yet begun,
    /// are merged without waiting for a write to make more due.
    /// Removes from the archive every history that ended longer ago
    /// than the archive keeps.
    fn forget_ended_histories(&self) -> Result<usize> {
        let (Some(archive), keep) = (&self.options.db.archive, self.options.db.archive_keep) else { return Ok(0) };
        if keep.is_zero() {
            return Ok(0);
        }
        let horizon = database_protocol::time::now_micros().saturating_sub(keep.as_micros() as i64);
        let mut removed = 0;
        for history in archive.histories()? {
            if archive.ended(&history)?.is_some_and(|ended| ended <= horizon) {
                archive.remove_history(&history)?;
                removed += 1;
            }
        }
        Ok(removed)
    }

    /// How a database of this name is opened. One that is being built
    /// under a temporary name keeps no log: it has no history until it
    /// is given its own name.
    fn options_for(&self, name: &str) -> Options {
        let mut options = self.options.db.clone();
        if name.contains(RESTORING) {
            options.archive = None;
        }
        options
    }

    fn mark_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}{MARK}"))
    }

    /// What the database's mark says, if it has one: see `MARK`.
    fn mark(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let path = self.mark_path(name);
        if !self.vfs.exists(&path) {
            return Ok(None);
        }
        let file = self.vfs.open(&path, false)?;
        let mut said = vec![0u8; file.len()? as usize];
        crate::vfs::read_exact_at(&*file, &mut said, 0)?;
        Ok(Some(said))
    }

    /// Writes the database's mark, so that it says `what` or what it
    /// said before and nothing between.
    fn set_mark(&self, name: &str, what: &[u8]) -> Result<()> {
        let writing = self.dir.join(format!("{name}{CREATING}{MARK}"));
        let file = self.vfs.open(&writing, true)?;
        file.set_len(0)?;
        file.write_at(what, 0)?;
        file.sync()?;
        drop(file);
        self.vfs.rename(&writing, &self.mark_path(name))?;
        Ok(self.vfs.sync_dir(&self.dir)?)
    }

    /// Opens a database as its mark says: one that follows, as a
    /// follower; one whose promotion a stop interrupted, once that is
    /// finished; any other, as its own.
    fn open(&self, name: &str) -> Result<Arc<Database>> {
        let id = self.next_store.fetch_add(1, Ordering::Relaxed);
        match self.mark(name)?.as_deref() {
            None => Database::open(self.vfs.clone(), &self.dir, name, self.cache.clone(), id, self.options_for(name)),
            Some(PROMOTING) => {
                self.finish_promotion(name)?;
                Database::open(self.vfs.clone(), &self.dir, name, self.cache.clone(), id, self.options_for(name))
            }
            Some(_) => Database::open_following(self.vfs.clone(), &self.dir, name, self.cache.clone(), id, self.options_for(name)),
        }
    }

    /// Makes a database that followed another its own: recovery of the
    /// log it holds, as after a crash, which leaves it whole at the last
    /// commit it had been sent; then a new uuid, since what is committed
    /// to it from here is not what its primary commits from here; and
    /// then its mark goes. The mark says `PROMOTING` all the while, so
    /// that a stop at any step is followed by this again, from its
    /// start, and never by following: recovery has begun a log file of
    /// this server's own, and the copy is no longer the primary's.
    fn finish_promotion(&self, name: &str) -> Result<()> {
        let mut options = self.options.db.clone();
        (options.archive, options.keep_log_bytes) = (None, 0);
        let id = self.next_store.fetch_add(1, Ordering::Relaxed);
        let db = Database::open(self.vfs.clone(), &self.dir, name, self.cache.clone(), id, options)?;
        db.checkpoint()?;
        db.retire();
        drop(db);
        Store::rebrand(&*self.vfs.open(&data_path(&self.dir, name), false)?, random_uuid())?;
        wal::remove_logs(&*self.vfs, &self.dir, name, |_| true)?;
        self.vfs.remove(&self.mark_path(name))?;
        Ok(self.vfs.sync_dir(&self.dir)?)
    }

    fn adopt(&self, db: Arc<Database>) -> Arc<Database> {
        let due = self.due.clone();
        db.merge_beside(Box::new(move || due.say()));
        self.due.say();
        db
    }
}

pub struct Engine {
    inner: Arc<Inner>,
    checkpointer: Option<std::thread::JoinHandle<()>>,
    merger: Option<std::thread::JoinHandle<()>>,
}

/// Ends the name of a database's mark: a file beside the data file of a
/// database that follows another server's. It is what makes the
/// database a standby's, whatever the server is started as: a copy of a
/// primary's history takes no writes until it has been promoted, which
/// gives it a history of its own. Two servers therefore never both
/// write to one history because one was started without being told
/// that it is a standby.
const MARK: &str = ".standby";
const FOLLOWING: &[u8] = b"following";
/// What a mark says while its database is being promoted.
const PROMOTING: &[u8] = b"promoting";

/// How long a drop, with an archive, waits for a transaction that holds
/// the database before it gives up: the database's log goes to the
/// archive first, and that takes the writer's place for a moment.
const LAST_CHECKPOINT_WAIT: Duration = Duration::from_secs(30);

/// Ends the name a database is built under while a dump is loaded.
pub const RESTORING: &str = "--restoring";
/// Ends the name a database is built under while it is restored from
/// the archive. It holds the other, so that what a server stopped in
/// the middle of either leaves is swept the same way.
const RECOVERING: &str = "--restoring-a-moment";

/// A name that is safe as part of a file name.
pub fn check_database_name(name: &str) -> Result<()> {
    // Two dashes in a row are kept for the engine's own temporary names.
    let ok = !name.is_empty() && name.len() <= 64 && !name.contains("--") && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !ok {
        return Err(Error::Db(DbError::invalid(format!("{name:?} is not a valid database name: use a-z, 0-9, _ and -, at most 64 of them"))));
    }
    Ok(())
}

impl Engine {
    /// Opens the databases in a directory on disk, creating the directory
    /// if need be and recovering each database.
    pub fn open(dir: &Path, options: EngineOptions) -> Result<Engine> {
        std::fs::create_dir_all(dir)?;
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("LOCK"))?;
        if lock.try_lock().is_err() {
            return Err(Error::db(ErrorCode::Unavailable, format!("{} is in use by another server", dir.display())));
        }
        Self::open_with(Arc::new(DiskVfs), dir, options, Some(lock))
    }

    /// Opens on any file system: tests pass one that can simulate a crash.
    pub fn open_with(vfs: Arc<dyn Vfs>, dir: &Path, mut options: EngineOptions, lock: Option<std::fs::File>) -> Result<Engine> {
        vfs.create_dir_all(dir)?;
        if let Some(archive) = &options.archive {
            // An archive that is not there now is no reason not to
            // start: the log is kept in the data directory until it is.
            let _ = vfs.create_dir_all(archive);
            options.db.archive = Some(Arc::new(Archive::new(vfs.clone(), archive)));
        }
        let paused = options.merging_paused;
        let inner = Arc::new(Inner {
            vfs: vfs.clone(),
            dir: dir.to_path_buf(),
            cache: Arc::new(PageCache::new(options.cache_bytes)),
            options,
            dbs: Mutex::new(HashMap::new()),
            next_store: AtomicU32::new(1),
            stopping: Mutex::new(false),
            wake: Condvar::new(),
            due: Arc::new(Due { paused: AtomicBool::new(paused), ..Due::default() }),
            recovering: Mutex::new(()),
            _lock: lock,
        });
        // What a restore was building when the server stopped is no use,
        // nor is a data file that was still being made.
        let mut swept = false;
        for file in vfs.list(dir)? {
            if file.contains(RESTORING) || file.contains(CREATING) {
                vfs.remove(&dir.join(&file))?;
                swept = true;
            }
        }
        if swept {
            vfs.sync_dir(dir)?;
        }
        let files = vfs.list(dir)?;
        // A mark without its database is what a standby's seeding left
        // when the server stopped in the middle of it.
        let mut unmarked = false;
        for file in &files {
            if file.strip_suffix(MARK).is_some_and(|name| !files.contains(&format!("{name}.db"))) {
                vfs.remove(&dir.join(file))?;
                unmarked = true;
            }
        }
        if unmarked {
            vfs.sync_dir(dir)?;
        }
        for file in &files {
            if let Some(name) = file.strip_suffix(".db") {
                if check_database_name(name).is_ok() {
                    let db = inner.adopt(inner.open(name)?);
                    inner.dbs.lock().unwrap().insert(name.to_string(), db);
                }
            }
        }
        let background = inner.clone();
        // Histories that ended long ago go from the archive when the
        // engine starts and about every ten minutes after: seldom,
        // since it reads the archive's directory.
        let mut looks = 0u32;
        let checkpointer = std::thread::Builder::new().name("checkpointer".into()).spawn(move || loop {
            if looks.is_multiple_of(2400) {
                // An archive that cannot be read now is read later.
                let _ = background.forget_ended_histories();
            }
            looks = looks.wrapping_add(1);
            {
                // Told to stop before it first waited, it would otherwise
                // sleep through the wake-up it was sent.
                let stopping = background.stopping.lock().unwrap();
                if *stopping {
                    return;
                }
                let (stopping, _) = background.wake.wait_timeout(stopping, Duration::from_millis(250)).unwrap();
                if *stopping {
                    return;
                }
            }
            let dbs: Vec<Arc<Database>> = background.dbs.lock().unwrap().values().cloned().collect();
            for db in dbs {
                if db.checkpoint_due() {
                    // A failure marks the database failed; the next
                    // request reports it.
                    let _ = db.checkpoint_when_due();
                }
            }
        })?;
        // Merges wait for a database to say that segments are due: an
        // engine nobody writes to merges nothing and wakes for nothing.
        let merging = inner.clone();
        let merger = std::thread::Builder::new().name("merger".into()).spawn(move || loop {
            let stopping = || *merging.stopping.lock().unwrap();
            {
                let mut said = merging.due.said.lock().unwrap();
                loop {
                    if stopping() {
                        return;
                    }
                    if *said && !merging.due.paused.load(Ordering::Relaxed) {
                        break;
                    }
                    said = merging.due.wake.wait(said).unwrap();
                }
                *said = false;
            }
            let dbs: Vec<Arc<Database>> = merging.dbs.lock().unwrap().values().cloned().collect();
            for db in dbs {
                // A failure marks the database failed, or it was dropped
                // meanwhile: either way there is nothing more to do here.
                let mut more = true;
                while more && !stopping() && !merging.due.paused.load(Ordering::Relaxed) {
                    more = db.merge_text_segments(&stopping).unwrap_or(false);
                }
            }
        })?;
        Ok(Engine { inner, checkpointer: Some(checkpointer), merger: Some(merger) })
    }

    /// Has the engine's thread leave full-text segments unmerged, or
    /// take them up again. While it is paused, writers still leave their
    /// merges to be made beside them, and whoever paused it makes them,
    /// with `Database::merge_text_segments`: tests do, to merge at
    /// moments of their choosing.
    pub fn pause_merging(&self, paused: bool) {
        self.inner.due.paused.store(paused, Ordering::Relaxed);
        if !paused {
            self.inner.due.say();
        }
    }

    pub fn create_database(&self, name: &str) -> Result<Arc<Database>> {
        check_database_name(name)?;
        self.create_database_unchecked(name)
    }

    /// Creates a database under a name clients cannot use.
    pub(crate) fn create_database_unchecked(&self, name: &str) -> Result<Arc<Database>> {
        let mut dbs = self.inner.dbs.lock().unwrap();
        if dbs.contains_key(name) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} already exists")));
        }
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let db = self.inner.adopt(Database::create(self.inner.vfs.clone(), &self.inner.dir, name, self.inner.cache.clone(), id, self.inner.options_for(name))?);
        dbs.insert(name.to_string(), db.clone());
        Ok(db)
    }

    /// Removes a database and its files. A transaction still open on it
    /// fails at its next statement or at its commit.
    pub fn drop_database(&self, name: &str) -> Result<()> {
        let db = self.database(name)?;
        // With an archive, the log goes there before the files go: a
        // database dropped by mistake is then in the archive up to its
        // last commit. One that has failed has no checkpoint to make.
        if self.has_archive() && !db.has_failed() {
            db.checkpoint_archived(LAST_CHECKPOINT_WAIT)?;
        }
        self.take(name, &db)?;
        db.retire();
        self.end_history(&db);
        Database::destroy(&*self.inner.vfs, &self.inner.dir, name)?;
        let mark = self.inner.mark_path(name);
        if self.inner.vfs.exists(&mark) {
            self.inner.vfs.remove(&mark)?;
            self.inner.vfs.sync_dir(&self.inner.dir)?;
        }
        Ok(())
    }

    /// Notes in the archive that a database's history has ended, so
    /// that it is removed from there once it is older than the archive
    /// keeps. A note that cannot be written leaves a history that stays:
    /// that is no reason to keep the database.
    fn end_history(&self, db: &Database) {
        if let (Some(archive), Some((history, _))) = (&self.inner.options.db.archive, db.archive_progress()) {
            let _ = archive.end(&history, database_protocol::time::now_micros());
        }
    }

    /// Removes from the archive every history that ended longer ago
    /// than the archive keeps: of databases that were dropped, restored
    /// over or replaced on this server. Returns how many.
    pub fn forget_ended_histories(&self) -> Result<usize> {
        self.inner.forget_ended_histories()
    }

    /// Puts the database built as `temp` in the place of `name`, which
    /// goes if it exists. A crash at any point leaves `name` as either
    /// the old database or the new one.
    pub(crate) fn replace_database(&self, temp: &str, name: &str) -> Result<()> {
        check_database_name(name)?;
        let _one = self.inner.recovering.lock().unwrap();
        let built = self.inner.dbs.lock().unwrap().remove(temp).ok_or_else(|| Error::Db(DbError::not_found(format!("no database {temp:?}"))))?;
        built.checkpoint()?;
        built.retire();
        drop(built);
        self.install(temp, name)
    }

    /// Gives the data file built as `temp`, whole and with nothing in
    /// its log, the name `name`, and opens it.
    fn install(&self, temp: &str, name: &str) -> Result<()> {
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        let old = self.inner.dbs.lock().unwrap().get(name).cloned();
        if old.as_ref().is_some_and(|old| old.followed().is_some()) {
            return Err(Error::db(ErrorCode::ReadOnly, format!("database {name:?} follows another server's and is not replaced: promote it or drop it first")));
        }
        if let Some(old) = old {
            // Its log emptied into its file, the old database is whole
            // on disk until the rename replaces it; and with an archive,
            // its history is there to its last commit.
            old.checkpoint_archived(Duration::from_secs(3600))?;
            self.take(name, &old)?;
            old.retire();
            self.end_history(&old);
        }
        crate::wal::remove_logs(vfs, dir, name, |_| true)?;
        vfs.rename(&dir.join(format!("{temp}.db")), &dir.join(format!("{name}.db")))?;
        crate::wal::remove_logs(vfs, dir, temp, |_| true)?;
        vfs.sync_dir(dir)?;
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let _ = id;
        let db = self.inner.adopt(self.inner.open(name)?);
        self.inner.dbs.lock().unwrap().insert(name.to_string(), db);
        Ok(())
    }

    // ------------------------------------------------------- a standby

    /// Begins a database that follows another server's, from a base of
    /// it that the caller feeds in as the primary sends it: see `Seed`.
    ///
    /// For as long as the base arrives, no database is restored from
    /// the archive and none is promoted: those are the other things
    /// that give a data file a name, and one of them at a time does.
    pub fn seed(&self, name: &str) -> Result<Seed<'_>> {
        check_database_name(name)?;
        let one = self.inner.recovering.lock().unwrap();
        if self.inner.dbs.lock().unwrap().contains_key(name) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} already exists")));
        }
        let temp = format!("{name}{RECOVERING}");
        let file = self.inner.vfs.open(&data_path(&self.inner.dir, &temp), true)?;
        file.set_len(0)?;
        Ok(Seed { engine: self, name: name.to_string(), temp, file, written: 0, hasher: crc32fast::Hasher::new(), held: Vec::new(), _one: one })
    }

    /// Begins a database that follows another server's from the
    /// archive, if the archive holds the history `uuid` of it: its
    /// newest base and every log file after it. Returns whether it did.
    /// What the archive does not hold yet the primary sends.
    pub fn seed_from_archive(&self, name: &str, uuid: &[u8; 16]) -> Result<bool> {
        let Some(archive) = self.inner.options.db.archive.clone() else { return Ok(false) };
        check_database_name(name)?;
        let history = archive::history_name(name, uuid);
        if archive.list(&history)?.bases.is_empty() {
            return Ok(false);
        }
        let _one = self.inner.recovering.lock().unwrap();
        if self.inner.dbs.lock().unwrap().contains_key(name) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} already exists")));
        }
        let temp = format!("{name}{RECOVERING}");
        self.build_from_archive(&archive, &history, Moment::End, &temp, false)?;
        self.install_following(&temp, name, None)?;
        Ok(true)
    }

    /// Gives the data file built as `temp` the name `name`, marked as a
    /// database that follows, and opens it so. `log` is the log file
    /// that continues from it and the uuid it is of, where the copy of
    /// the primary's log is to begin at a file of that number; without
    /// it the copy begins where the data file says.
    ///
    /// The name must be free, and is looked at here, with the engine's
    /// list of databases held until the copy is in it: a base takes a
    /// while to arrive, and a database made under the name meanwhile,
    /// by `create` or by anything else, is not a standby's to replace.
    fn install_following(&self, temp: &str, name: &str, log: Option<(u64, [u8; 16])>) -> Result<()> {
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        let mut dbs = self.inner.dbs.lock().unwrap();
        if dbs.contains_key(name) || vfs.exists(&data_path(dir, name)) {
            drop(dbs);
            let _ = vfs.remove(&data_path(dir, temp));
            let _ = wal::remove_logs(vfs, dir, temp, |_| true);
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} was made on this server while a copy of the primary's was on its way, and is left as it is")));
        }
        // Log files left by an earlier database of this name are not
        // the primary's.
        wal::remove_logs(vfs, dir, name, |_| true)?;
        if let Some((generation, uuid)) = log {
            let file = vfs.open(&wal::wal_path(dir, name, generation), true)?;
            file.set_len(0)?;
            file.write_at(&wal::file_header(generation, &uuid), 0)?;
            file.sync()?;
        }
        // The mark before the name: without it the file would be a
        // database of this server's own, that takes writes.
        self.inner.set_mark(name, FOLLOWING)?;
        vfs.rename(&data_path(dir, temp), &data_path(dir, name))?;
        wal::remove_logs(vfs, dir, temp, |_| true)?;
        vfs.sync_dir(dir)?;
        let db = self.inner.adopt(self.inner.open(name)?);
        dbs.insert(name.to_string(), db);
        Ok(())
    }

    /// Drops a database if it is a copy of another server's, and says
    /// whether it was: for a standby that begins a copy again. The
    /// check and the removal are of one database: a copy that was
    /// promoted meanwhile, or dropped and made anew, is not touched.
    pub fn drop_copy(&self, name: &str) -> Result<bool> {
        let _one = self.inner.recovering.lock().unwrap();
        let Ok(db) = self.database(name) else { return Ok(false) };
        if db.followed().is_none() {
            return Ok(false);
        }
        self.take(name, &db)?;
        db.retire();
        Database::destroy(&*self.inner.vfs, &self.inner.dir, name)?;
        self.inner.vfs.remove(&self.inner.mark_path(name))?;
        self.inner.vfs.sync_dir(&self.inner.dir)?;
        Ok(true)
    }

    /// Gives a following database what the archive holds of its
    /// primary's log beyond where it has got to: for a standby that was
    /// away for longer than its primary keeps the log. Returns whether
    /// the archive held anything more.
    pub fn catch_up_from_archive(&self, name: &str) -> Result<bool> {
        let Some(archive) = self.inner.options.db.archive.clone() else { return Ok(false) };
        let db = self.database(name)?;
        let uuid = db.uuid();
        let history = archive::history_name(name, &uuid);
        let mut more = false;
        loop {
            let Some(followed) = db.followed() else { return Ok(more) };
            let (generation, offset) = followed.received;
            let Some((bytes, sealed)) = archive.log_bytes(&history, &uuid, generation, offset)? else { return Ok(more) };
            if !bytes.is_empty() {
                db.receive(generation, offset, &bytes)?;
                more = true;
            }
            if !sealed {
                return Ok(more);
            }
            // A sealed copy is the whole file: the primary went on.
            db.receive(generation + 1, wal::FIRST_RECORD, &[])?;
            more = true;
        }
    }

    /// Makes a database that follows another this server's own, at the
    /// last commit it was sent, under a new uuid: from here it takes
    /// writes and follows nothing. Returns what it was and is.
    pub fn promote(&self, name: &str) -> Result<String> {
        // The database is out of the engine's list while it is
        // recovered. Nothing that would give the name to another data
        // file meanwhile (a standby's new copy, a restore) runs beside.
        let _one = self.inner.recovering.lock().unwrap();
        let db = self.database(name)?;
        let Some(followed) = db.followed() else {
            return Err(Error::db(ErrorCode::InvalidRequest, format!("database {name:?} follows no other: there is nothing to promote")));
        };
        let was = archive::history_name(name, &db.uuid());
        // Still the database of that name: not dropped, or promoted by
        // another, since it was looked up.
        self.take(name, &db)?;
        if let Err(e) = self.inner.set_mark(name, PROMOTING) {
            // Nothing was changed: it is the copy it was.
            self.inner.dbs.lock().unwrap().insert(name.to_string(), db);
            return Err(e);
        }
        db.retire();
        drop(db);
        let db = self.inner.adopt(self.inner.open(name)?);
        let now = archive::history_name(name, &db.uuid());
        self.inner.dbs.lock().unwrap().insert(name.to_string(), db);
        Ok(format!("{name}: promoted at {} of {was}; it is now {now}\n", archive::position_text(followed.received.0, followed.applied)))
    }

    /// Takes `db` out of the engine's care, if it is still the database
    /// of that name. Whoever looked a database up and then waited (for
    /// its last checkpoint, which may take long) finds out here whether
    /// the name was meanwhile dropped by another, and perhaps given to
    /// a new database, which is not theirs to remove.
    fn take(&self, name: &str, db: &Arc<Database>) -> Result<()> {
        let mut dbs = self.inner.dbs.lock().unwrap();
        if !dbs.get(name).is_some_and(|now| Arc::ptr_eq(now, db)) {
            return Err(Error::Db(DbError::not_found(format!("database {name:?} was dropped or replaced meanwhile"))));
        }
        dbs.remove(name);
        Ok(())
    }

    fn archive(&self) -> Result<&Arc<Archive>> {
        self.inner.options.db.archive.as_ref().ok_or_else(|| Error::db(ErrorCode::InvalidRequest, "the server has no archive: it was started without DATABASE_ARCHIVE"))
    }

    /// Writes a base of each named database to the archive, or of every
    /// database when none is named, and says where each begins.
    pub fn base_copy(&self, names: &[String]) -> Result<String> {
        self.archive()?;
        let names = if names.is_empty() { self.names() } else { names.to_vec() };
        let mut report = String::new();
        for name in names {
            let db = self.database(&name)?;
            let generation = db.base_copy()?;
            let history = db.archive_progress().map(|(history, _)| history).unwrap_or_default();
            report.push_str(&format!("{history}: base {generation} written\n"));
        }
        Ok(report)
    }

    /// The histories in the archive that `name` names: the one of that
    /// very name, or every one of a database of that name; all of them
    /// for an empty name.
    fn histories(&self, name: &str) -> Result<Vec<String>> {
        let all = self.archive()?.histories()?;
        if name.is_empty() {
            return Ok(all);
        }
        Ok(all.into_iter().filter(|history| history == name || archive::parse_history(history).is_some_and(|(of, _)| of == name)).collect())
    }

    /// Reads the archive of every history `name` names (see
    /// `histories`) and reports what each holds; fails at the first that
    /// is not whole. With `commits`, lists every commit.
    pub fn archive_report(&self, name: &str, commits: bool) -> Result<String> {
        let histories = self.histories(name)?;
        if histories.is_empty() && !name.is_empty() {
            return Err(Error::Db(DbError::not_found(format!("the archive holds no history of {name:?}"))));
        }
        let archive = self.archive()?;
        histories.iter().map(|history| archive.report(history, commits)).collect()
    }

    /// Makes database `target` what the history `from` held at the
    /// moment `to`: a base from the archive, and the commits after it up
    /// to that moment, applied as recovery applies them.
    ///
    /// `from` is a history's name in the archive, or a database's name
    /// if the archive holds one history of it, or holds the history of
    /// the database of that name now on the server. `target` must not
    /// exist unless `replace` is given; it is built under another name
    /// and takes `target` only when it is whole, so that a failure or a
    /// crash at any point leaves the server as it was. The restored
    /// database is a new history, under a new uuid.
    ///
    /// Refused, with nothing changed: a moment before the oldest base; a
    /// time after the one up to which the archive is known to be whole,
    /// which is when its last log file was closed; a position at which
    /// no commit ends; a position the archive does not reach; a base or
    /// a log file on the way that is missing, damaged, or does not end
    /// where the next says it ended.
    pub fn recover_database(&self, from: &str, to: Moment, target: &str, replace: bool) -> Result<String> {
        let archive = self.archive()?.clone();
        check_database_name(target)?;
        let _one = self.inner.recovering.lock().unwrap();
        let mut histories = self.histories(from)?;
        if histories.len() > 1 {
            // Of several histories of one name, the one that name has
            // on the server now.
            let current = self.database(from).ok().and_then(|db| db.archive_progress()).map(|(history, _)| history);
            match current.filter(|current| histories.contains(current)) {
                Some(current) => histories = vec![current],
                None => return Err(Error::Db(DbError::invalid(format!("the archive holds {} histories of {from:?}: name one of {}", histories.len(), histories.join(", "))))),
            }
        }
        let Some(history) = histories.pop() else {
            return Err(Error::Db(DbError::not_found(format!("the archive holds no history of {from:?}"))));
        };
        if !replace && self.inner.dbs.lock().unwrap().contains_key(target) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {target:?} already exists")));
        }
        let temp = format!("{target}{RECOVERING}");
        let (vfs, dir) = (&self.inner.vfs, &self.inner.dir);
        let sweep = || -> Result<()> {
            let path = data_path(dir, &temp);
            if vfs.exists(&path) {
                vfs.remove(&path)?;
            }
            wal::remove_logs(&**vfs, dir, &temp, |_| true)?;
            Ok(vfs.sync_dir(dir)?)
        };
        sweep()?;
        let built = self.build_from_archive(&archive, &history, to, &temp, true);
        let restored = match built {
            Ok(restored) => restored,
            Err(e) => {
                let _ = sweep();
                return Err(e);
            }
        };
        self.install(&temp, target)?;
        Ok(format!("{target}: restored from {history}: base {}, {restored}\n", restored.base))
    }

    /// Builds, under the name `temp`, the data file of `history` at the
    /// moment `to`, with nothing in its log and a uuid of its own.
    fn build_from_archive(&self, archive: &Archive, history: &str, to: Moment, temp: &str, new_history: bool) -> Result<Restored> {
        let (vfs, dir) = (&self.inner.vfs, &self.inner.dir);
        let (_, uuid) = archive::parse_history(history).expect("a history's name");
        let refused = |what: String| Error::Db(DbError::invalid(format!("{history} cannot be restored to that moment: {what}")));
        let listing = archive.list(history)?;
        // The newest base that is not past the moment.
        let mut chosen = None;
        for generation in listing.bases.iter().rev() {
            let base = archive.base(history, *generation)?;
            let before = match to {
                Moment::End => true,
                Moment::Time(time) => base.time <= time,
                Moment::Position { generation, .. } => base.generation <= generation,
            };
            if before {
                chosen = Some(base);
                break;
            }
        }
        let Some(base) = chosen else {
            return Err(refused(match listing.bases.first() {
                Some(oldest) => format!("its oldest base, {oldest}, was taken after it"),
                None => "the archive holds no base of it".to_string(),
            }));
        };
        let file = vfs.open(&data_path(dir, temp), true)?;
        file.set_len(0)?;
        archive.copy_base(history, &base, Some(&*file))?;
        file.sync()?;
        drop(file);

        let mut restored = Restored { base: base.generation, commits: 0, last: None };
        // The time up to which the files read so far are known to be
        // all that was committed: the base's, then each file's seal.
        let mut whole_until = base.time;
        // Where the file before ended, if it held records.
        let mut before: Option<u64> = None;
        let mut generation = base.generation;
        loop {
            if listing.logs.binary_search(&generation).is_err() {
                // The archive ends here, as far as it is whole.
                if let Some(later) = listing.logs.iter().find(|g| **g > generation) {
                    return Err(refused(format!("log file {generation} is missing from the archive, and log file {later} is there")));
                }
                let ends = match restored.last {
                    Some((g, end, time)) => format!("the archive ends with the commit at {}, made {}", archive::position_text(g, end), archive::time_text(time.unwrap_or(0))),
                    None => format!("the archive holds no commit after base {}", base.generation),
                };
                match to {
                    Moment::End => break,
                    // Nothing was committed between the last commit
                    // and the last seal, and the time is no later.
                    Moment::Time(time) if time <= whole_until => break,
                    Moment::Time(_) => return Err(refused(format!("{ends}, and is the whole of what was committed up to {}, which is before the time asked for; a checkpoint of the running database brings its archive up to the moment it is made", archive::time_text(whole_until)))),
                    Moment::Position { .. } => return Err(refused(format!("{ends}, before the position asked for"))),
                }
            }
            let mut cut = wal::FIRST_RECORD;
            let mut passed = false;
            // Whether the position asked for is one: where a commit
            // ends, or where a file's commits begin, which is the last
            // commit before that file.
            let mut exact = matches!(to, Moment::Position { offset, .. } if offset == wal::FIRST_RECORD);
            let read = archive.read_log(history, &uuid, generation, &mut |commit| {
                exact |= matches!(to, Moment::Position { generation: g, offset } if (g, offset) == (generation, commit.end));
                let within = !passed
                    && match to {
                        Moment::End => true,
                        // A commit without a time was made no later than
                        // the next that has one.
                        Moment::Time(time) => commit.time.is_none_or(|made| made <= time),
                        Moment::Position { generation: g, offset } => (generation, commit.end) <= (g, offset),
                    };
                if within {
                    cut = commit.end;
                    restored.commits += 1;
                    restored.last = Some((generation, commit.end, commit.time));
                } else {
                    passed = true;
                }
                Ok(())
            })?;
            whole_until = whole_until.max(read.sealed);
            if !passed && (read.end == wal::End::Torn || read.at == 0 || read.sealed == 0) {
                return Err(refused(format!("log file {generation} in the archive is damaged after byte {}", read.at)));
            }
            if let Moment::Position { generation: g, offset } = to {
                // A position names a commit, by where its record ends.
                // One that names none is a mistake, and would otherwise
                // be taken for the commit before it.
                if g == generation && !exact {
                    return Err(refused(format!("no commit ends at byte {offset} of log file {g}, nor do its commits begin there: the commits of the archive and their positions are listed by `database archive --commits`")));
                }
            }
            if before.is_some_and(|ended| read.after > 0 && ended != read.after) {
                return Err(refused(format!("log file {} in the archive ends at byte {}, and log file {generation} says it ended at byte {}", generation - 1, before.unwrap_or(0), read.after)));
            }
            let log = vfs.open(&wal::wal_path(dir, temp, generation), true)?;
            log.set_len(0)?;
            archive.copy_log(history, generation, cut, &*log)?;
            log.sync()?;
            if passed || matches!(to, Moment::Position { generation: g, .. } if g == generation) {
                break;
            }
            before = (read.at > wal::FIRST_RECORD).then_some(read.at);
            generation += 1;
        }
        vfs.sync_dir(dir)?;
        // Recovery, as after a crash: the base is the checkpoint, the
        // copies are its log.
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let db = Database::open(vfs.clone(), dir, temp, self.inner.cache.clone(), id, self.inner.options_for(temp))?;
        db.checkpoint()?;
        db.retire();
        drop(db);
        // A new history from here: what is committed to it next is not
        // what the old one holds after this moment. A standby's copy
        // stays the history it copies.
        if new_history {
            Store::rebrand(&*vfs.open(&data_path(dir, temp), false)?, random_uuid())?;
        }
        Ok(restored)
    }

    /// Whether the engine keeps its log in an archive.
    pub fn has_archive(&self) -> bool {
        self.inner.options.db.archive.is_some()
    }

    pub fn database(&self, name: &str) -> Result<Arc<Database>> {
        self.inner.dbs.lock().unwrap().get(name).cloned().ok_or_else(|| Error::Db(DbError::not_found(format!("no database {name:?}"))))
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.dbs.lock().unwrap().keys().filter(|n| !n.contains(RESTORING)).cloned().collect();
        names.sort();
        names
    }

    pub fn checkpoint_all(&self) -> Result<()> {
        let dbs: Vec<Arc<Database>> = self.inner.dbs.lock().unwrap().values().cloned().collect();
        for db in dbs {
            db.checkpoint()?;
        }
        Ok(())
    }

    /// Pages the shared cache holds, and how many it may.
    pub fn cache_usage(&self) -> (usize, usize) {
        (self.inner.cache.len(), self.inner.cache.capacity())
    }

    /// Stops the engine's two threads. A merge under way gives up.
    fn stop_checkpointer(&mut self) {
        *self.inner.stopping.lock().unwrap() = true;
        self.inner.wake.notify_all();
        // Told with what it waits on held, so that it is either before
        // its look at `stopping` or already waiting.
        drop(self.inner.due.said.lock().unwrap());
        self.inner.due.wake.notify_all();
        for thread in [self.checkpointer.take(), self.merger.take()].into_iter().flatten() {
            let _ = thread.join();
        }
    }

    /// Checkpoints every database and stops. After this the log files
    /// hold nothing and the next start is immediate.
    pub fn close(mut self) -> Result<()> {
        self.stop_checkpointer();
        self.checkpoint_all()
    }
}

impl Drop for Engine {
    /// Dropped without `close`, the engine stops as a crash would leave
    /// it: nothing is flushed, and the next open replays the log.
    fn drop(&mut self) {
        self.stop_checkpointer();
    }
}

/// What a restore from the archive applied.
struct Restored {
    base: u64,
    commits: u64,
    /// The last commit applied: its log file, where its record ends,
    /// and its time if it has one.
    last: Option<(u64, u64, Option<i64>)>,
}

impl std::fmt::Display for Restored {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.last {
            Some((generation, end, time)) => write!(f, "{} commits after it, the last at {}, made {}", self.commits, archive::position_text(generation, end), archive::time_text(time.unwrap_or(0))),
            None => write!(f, "no commit after it"),
        }
    }
}

/// A base arriving from a primary, to begin a database that follows it.
/// The bytes are those of a base in the archive: the data file, then a
/// trailer with their CRC and the log file that continues from them.
/// Nothing bears the database's name until `finish` has checked them.
pub struct Seed<'a> {
    engine: &'a Engine,
    name: String,
    temp: String,
    file: Arc<dyn crate::vfs::File>,
    written: u64,
    hasher: crc32fast::Hasher,
    /// The last bytes fed, which may be the trailer.
    held: Vec<u8>,
    _one: std::sync::MutexGuard<'a, ()>,
}

impl Seed<'_> {
    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        self.held.extend_from_slice(bytes);
        let trailer = archive::BASE_TRAILER as usize;
        if self.held.len() > trailer {
            let data = self.held.len() - trailer;
            self.file.write_at(&self.held[..data], self.written)?;
            self.hasher.update(&self.held[..data]);
            self.written += data as u64;
            self.held.drain(..data);
        }
        Ok(())
    }

    /// Checks the base, and makes it the database, following. `uuid` is
    /// the history the primary said it is of.
    pub fn finish(self, uuid: &[u8; 16]) -> Result<()> {
        let (vfs, dir) = (&*self.engine.inner.vfs, &self.engine.inner.dir);
        let checked = (|| {
            let bad = || Error::corrupt(format!("the base of database {:?} did not arrive whole", self.name));
            let base = archive::read_trailer(&self.held, self.written + self.held.len() as u64).ok_or_else(bad)?;
            if self.hasher.clone().finalize() != base.crc || Store::uuid_of(&*self.file)? != *uuid {
                return Err(bad());
            }
            self.file.sync()?;
            Ok(base.generation)
        })();
        let generation = match checked {
            Ok(generation) => generation,
            Err(e) => {
                let _ = vfs.remove(&data_path(dir, &self.temp));
                return Err(e);
            }
        };
        // The log file that continues from the base, empty, is where
        // the copy of the primary's log begins.
        self.engine.install_following(&self.temp, &self.name, Some((generation, *uuid)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MemVfs;

    // R-O2
    #[test]
    fn a_database_is_taken_out_only_by_whoever_holds_that_very_database() {
        let engine = Engine::open_with(Arc::new(MemVfs::new()), Path::new("/data"), EngineOptions::default(), None).unwrap();
        // Someone looked the database up, and waited. Meanwhile it was
        // dropped and another made under its name.
        let old = engine.create_database("shop").unwrap();
        engine.drop_database("shop").unwrap();
        let new = engine.create_database("shop").unwrap();
        // The name is not theirs to take any more.
        assert!(matches!(engine.take("shop", &old), Err(Error::Db(e)) if e.code == ErrorCode::NotFound));
        assert!(Arc::ptr_eq(&engine.database("shop").unwrap(), &new));
        assert!(!new.has_failed());
        // It is the new one's holder's.
        engine.take("shop", &new).unwrap();
        assert!(engine.database("shop").is_err());
    }
}
