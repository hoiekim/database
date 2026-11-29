//! The engine: every database in one directory, sharing one page cache,
//! one background thread that checkpoints them, and one that merges
//! their full-text segments beside their writers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use database_protocol::error::{DbError, ErrorCode};

use crate::cache::PageCache;
use crate::db::{Database, Options, CREATING};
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
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions { cache_bytes: 32 * 1024 * 1024, db: Options::default(), merging_paused: false }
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
    /// How many times some database has said so: what the thread
    /// compares, across a merge, to tell whether writers are making
    /// segments due as it merges.
    times: AtomicU64,
}

impl Due {
    fn say(&self) {
        self.times.fetch_add(1, Ordering::Relaxed);
        *self.said.lock().unwrap() = true;
        self.wake.notify_one();
    }
}

// ------------------------------------------------ giving way to requests

/// A merge that only tidied up, and held up requests while it ran, is
/// followed by a pause of this many times what it cost, less one: so that
/// for as long as requests keep coming such merges take at most a
/// twentieth of a CPU and of a disk.
const GIVE_WAY: u64 = 20;

/// The server's other threads were held up by a merge when they spent
/// more than this share of its time waiting for a CPU: a tenth.
const HELD_UP: u64 = 10;

/// A KiB read from the disk or written to it, counted as what it costs a
/// disk that moves 128 MiB a second, in nanoseconds.
const NANOS_PER_KIB: u64 = 7_630;

/// How often a pause looks whether the server has gone quiet, which ends
/// it: its other threads used less than a tenth of one CPU since the
/// last look.
const LOOK: Duration = Duration::from_millis(100);

/// What the kernel counts of the merging thread and of the rest of the
/// process, at one moment: the thread's CPU time and the bytes it read
/// from and wrote to the disk, and the other threads' CPU time and time
/// spent waiting for a CPU. Linux keeps these in `/proc`; elsewhere
/// there are none, and merging never gives way.
#[derive(Clone, Copy, Debug)]
struct Usage {
    at: Instant,
    /// Nanoseconds.
    cpu: u64,
    /// Bytes.
    disk: u64,
    others_cpu: u64,
    others_waited: u64,
}

impl Usage {
    /// The counts for the calling thread and its process, as they are.
    fn now() -> Option<Usage> {
        let at = Instant::now();
        // Time on a CPU, and time waiting for one, in nanoseconds.
        let times = |text: &str| -> Option<(u64, u64)> {
            let mut fields = text.split_whitespace().map(|f| f.parse::<u64>().ok());
            Some((fields.next()??, fields.next()??))
        };
        let (cpu, waited) = times(&std::fs::read_to_string("/proc/thread-self/schedstat").ok()?)?;
        let (mut all_cpu, mut all_waited) = (0u64, 0u64);
        for task in std::fs::read_dir("/proc/self/task").ok()?.flatten() {
            // A thread that ends meanwhile is simply not counted.
            if let Some((cpu, waited)) = std::fs::read_to_string(task.path().join("schedstat")).ok().as_deref().and_then(times) {
                all_cpu += cpu;
                all_waited += waited;
            }
        }
        let disk = std::fs::read_to_string("/proc/thread-self/io").map_or(0, |text| {
            text.lines()
                .filter(|line| line.starts_with("read_bytes:") || line.starts_with("write_bytes:"))
                .filter_map(|line| line.split_whitespace().nth(1)?.parse::<u64>().ok())
                .sum()
        });
        Some(Usage { at, cpu, disk, others_cpu: all_cpu.saturating_sub(cpu), others_waited: all_waited.saturating_sub(waited) })
    }
}

/// How long to pause after a merge, made between `before` and `after`,
/// that only tidied up: not at all if the server's other threads spent
/// no more than a tenth of that time waiting for a CPU; otherwise
/// `GIVE_WAY` less one times what the merge cost, its CPU time and its
/// disk traffic both.
fn give_way(before: &Usage, after: &Usage) -> Option<Duration> {
    let took = u64::try_from(after.at.duration_since(before.at).as_nanos()).unwrap_or(u64::MAX);
    let waited = after.others_waited.saturating_sub(before.others_waited);
    if waited.saturating_mul(HELD_UP) <= took {
        return None;
    }
    let cost = after.cpu.saturating_sub(before.cpu) + after.disk.saturating_sub(before.disk) / 1024 * NANOS_PER_KIB;
    Some(Duration::from_nanos(cost.saturating_mul(GIVE_WAY - 1)))
}

/// Whether the server's other threads used less than a tenth of one CPU
/// between two looks.
fn quiet(before: &Usage, after: &Usage) -> bool {
    let took = u64::try_from(after.at.duration_since(before.at).as_nanos()).unwrap_or(u64::MAX);
    after.others_cpu.saturating_sub(before.others_cpu).saturating_mul(10) < took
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
    fn adopt(&self, db: Arc<Database>) -> Arc<Database> {
        let due = self.due.clone();
        db.merge_beside(Box::new(move || due.say()));
        self.due.say();
        db
    }

    /// What makes merges urgent, as counts that only rise: commits that
    /// leave segments due, and searches that meet segments due. A merge
    /// made while neither rose only tidies up.
    fn urgency(&self) -> (u64, u64) {
        (self.due.times.load(Ordering::Relaxed), crate::fts::searches_behind())
    }

    /// The merging thread's pause after a merge that gave way: up to
    /// `longest`, and over as soon as the engine stops or is paused,
    /// merges become urgent again (`urgency` is no longer `was`), or
    /// the server goes quiet.
    fn give_way(&self, longest: Duration, was: (u64, u64), mut last: Usage, measure: fn() -> Option<Usage>) {
        let until = Instant::now().checked_add(longest);
        loop {
            {
                // Looked at under the lock that commits say so under:
                // one that says so after the look still wakes the wait.
                let said = self.due.said.lock().unwrap();
                if *self.stopping.lock().unwrap() || self.due.paused.load(Ordering::Relaxed) || self.urgency() != was {
                    return;
                }
                let now = Instant::now();
                let left = match until {
                    Some(until) if now >= until => return,
                    Some(until) => until - now,
                    None => LOOK,
                };
                // Woken early by a commit that leaves segments due, or
                // by the engine stopping.
                drop(self.due.wake.wait_timeout(said, left.min(LOOK)).unwrap());
            }
            let Some(usage) = measure() else { return };
            if usage.at.duration_since(last.at) >= LOOK / 2 {
                if quiet(&last, &usage) {
                    return;
                }
                last = usage;
            }
        }
    }
}

pub struct Engine {
    inner: Arc<Inner>,
    checkpointer: Option<std::thread::JoinHandle<()>>,
    merger: Option<std::thread::JoinHandle<()>>,
}

/// Ends the name a database is built under while a dump is loaded.
pub const RESTORING: &str = "--restoring";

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
    pub fn open_with(vfs: Arc<dyn Vfs>, dir: &Path, options: EngineOptions, lock: Option<std::fs::File>) -> Result<Engine> {
        Self::open_measured(vfs, dir, options, lock, Usage::now)
    }

    /// Opens with `measure` for what the merging thread reads of the
    /// process when it decides whether to give way: tests pass counts of
    /// their own making.
    fn open_measured(vfs: Arc<dyn Vfs>, dir: &Path, options: EngineOptions, lock: Option<std::fs::File>, measure: fn() -> Option<Usage>) -> Result<Engine> {
        vfs.create_dir_all(dir)?;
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
        for file in vfs.list(dir)? {
            if let Some(name) = file.strip_suffix(".db") {
                if check_database_name(name).is_ok() {
                    let id = inner.next_store.fetch_add(1, Ordering::Relaxed);
                    let db = inner.adopt(Database::open(vfs.clone(), dir, name, inner.cache.clone(), id, inner.options.db.clone())?);
                    inner.dbs.lock().unwrap().insert(name.to_string(), db);
                }
            }
        }
        let background = inner.clone();
        let checkpointer = std::thread::Builder::new().name("checkpointer".into()).spawn(move || loop {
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
                    let _ = db.checkpoint();
                }
            }
        })?;
        // Merges wait for a database to say that segments are due: an
        // engine nobody writes to merges nothing and wakes for nothing.
        //
        // Merges are urgent while writers are making segments due, or
        // searches are meeting them: then each follows the last as soon
        // as it is made. Otherwise what is due is a backlog that nothing
        // adds to, as a bulk load leaves, and merging it is only tidying
        // up: after a merge that held up the server's other threads (they
        // waited for a CPU while it ran), the thread gives way to them
        // before it makes the next. It pauses between merges and never
        // inside one: a merge holds the version it reads, and with it
        // every page freed meanwhile.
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
                    let was = merging.urgency();
                    let before = measure();
                    more = db.merge_text_segments(&stopping).unwrap_or(false);
                    if !more || merging.urgency() != was {
                        continue;
                    }
                    if let (Some(before), Some(after)) = (before, measure()) {
                        if let Some(longest) = give_way(&before, &after) {
                            merging.give_way(longest, was, after, measure);
                        }
                    }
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
        let db = self.inner.adopt(Database::create(self.inner.vfs.clone(), &self.inner.dir, name, self.inner.cache.clone(), id, self.inner.options.db.clone())?);
        dbs.insert(name.to_string(), db.clone());
        Ok(db)
    }

    /// Removes a database and its files. A transaction still open on it
    /// fails at its next statement or at its commit.
    pub fn drop_database(&self, name: &str) -> Result<()> {
        let db = self.inner.dbs.lock().unwrap().remove(name).ok_or_else(|| Error::Db(DbError::not_found(format!("no database {name:?}"))))?;
        db.retire();
        Database::destroy(&*self.inner.vfs, &self.inner.dir, name)
    }

    /// Puts the database built as `temp` in the place of `name`, which
    /// goes if it exists. A crash at any point leaves `name` as either
    /// the old database or the new one.
    pub(crate) fn replace_database(&self, temp: &str, name: &str) -> Result<()> {
        check_database_name(name)?;
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        let built = self.inner.dbs.lock().unwrap().remove(temp).ok_or_else(|| Error::Db(DbError::not_found(format!("no database {temp:?}"))))?;
        built.checkpoint()?;
        built.retire();
        drop(built);
        if let Some(old) = self.inner.dbs.lock().unwrap().remove(name) {
            // Its log emptied into its file, the old database is whole
            // on disk until the rename replaces it.
            old.checkpoint()?;
            old.retire();
        }
        crate::wal::remove_logs(vfs, dir, name, |_| true)?;
        vfs.rename(&dir.join(format!("{temp}.db")), &dir.join(format!("{name}.db")))?;
        crate::wal::remove_logs(vfs, dir, temp, |_| true)?;
        vfs.sync_dir(dir)?;
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let db = self.inner.adopt(Database::open(self.inner.vfs.clone(), dir, name, self.inner.cache.clone(), id, self.inner.options.db.clone())?);
        self.inner.dbs.lock().unwrap().insert(name.to_string(), db);
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MemVfs;
    use database_protocol::expr::col;
    use database_protocol::message::Ddl;
    use database_protocol::query::{Insert, Query};
    use database_protocol::schema::{ColumnDef, IndexDef, TableDef, TextConfig};
    use database_protocol::value::Type;

    const MS: u64 = 1_000_000;

    fn usage(at: Instant, cpu_ms: u64, disk_kib: u64, others_cpu_ms: u64, others_waited_ms: u64) -> Usage {
        Usage { at, cpu: cpu_ms * MS, disk: disk_kib * 1024, others_cpu: others_cpu_ms * MS, others_waited: others_waited_ms * MS }
    }

    #[test]
    fn a_merge_gives_way_only_when_other_threads_waited_for_a_cpu_while_it_ran() {
        let start = Instant::now();
        let before = usage(start, 0, 0, 0, 0);
        let later = start + Duration::from_millis(100);
        // A merge of 100 ms, 20 of them on a CPU, that read and wrote a
        // MiB, beside threads that waited 5 ms for a CPU: it held up
        // nobody.
        assert_eq!(give_way(&before, &usage(later, 20, 1024, 300, 5)), None);
        // Beside threads that waited 30 ms, it held them up: it is
        // followed by nineteen times what it cost.
        let cost = 20 * MS + 1024 * NANOS_PER_KIB;
        assert_eq!(give_way(&before, &usage(later, 20, 1024, 300, 30)), Some(Duration::from_nanos(19 * cost)));
    }

    #[test]
    fn a_server_is_quiet_when_its_other_threads_used_less_than_a_tenth_of_a_cpu() {
        let start = Instant::now();
        let before = usage(start, 0, 0, 0, 0);
        let later = start + Duration::from_millis(100);
        assert!(quiet(&before, &usage(later, 50, 0, 9, 0)));
        assert!(!quiet(&before, &usage(later, 0, 0, 11, 0)));
    }

    /// Counts of a server whose other threads are always waiting for a
    /// CPU, and using one unless `QUIET`: each look finds a second more
    /// of everything, so that each merge seems to have cost a second.
    static QUIET: AtomicBool = AtomicBool::new(false);
    static LOOKS: AtomicU64 = AtomicU64::new(0);

    fn held_up() -> Option<Usage> {
        let n = LOOKS.fetch_add(1, Ordering::Relaxed) + 1;
        let others_cpu = if QUIET.load(Ordering::Relaxed) { 0 } else { n * 4000 };
        Some(usage(Instant::now(), n * 1000, 0, others_cpu, n * 4000))
    }

    #[test]
    fn a_merge_that_only_tidies_up_gives_way_until_merges_are_wanted_or_the_server_is_quiet() {
        let _small = crate::fts::tests::segments_of(600);
        let options = EngineOptions { merging_paused: true, ..EngineOptions::default() };
        let engine = Engine::open_measured(Arc::new(MemVfs::new()), Path::new("/data"), options, None, held_up).unwrap();
        let db = engine.create_database("test").unwrap();
        let wait = Duration::from_secs(5);
        let notes = TableDef::new("notes")
            .column(ColumnDef::new("id", Type::Int))
            .column(ColumnDef::new("body", Type::Text))
            .primary_key(["id"])
            .index(IndexDef::new("notes_search").full_text(TextConfig::Simple, [(col("body"), 1.0)]));
        let mut txn = db.begin_write(wait, false).unwrap();
        txn.ddl(&Ddl::CreateTable { def: notes, if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let add = |ids: std::ops::Range<i64>| {
            let mut txn = db.begin_write(wait, false).unwrap();
            for id in ids {
                let body = (0..20).map(|k| format!("w{}", (id * 7 + k) % 50)).collect::<Vec<_>>().join(" ");
                txn.insert(&Insert::into("notes").set("id", id).set("body", body), None).unwrap();
            }
            txn.commit().unwrap();
        };
        // Segments left due by writers that have stopped: a backlog,
        // several merges long, that nothing adds to.
        for n in 0..150 {
            add(n..n + 1);
        }
        let made = || db.merges_beside.load(Ordering::Relaxed);
        let until_made = |count: u64| {
            let deadline = Instant::now() + wait;
            while made() < count && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(made() >= count, "{} merges were made, where {count} were expected", made());
        };

        // The first merge only tidies up, and the server's threads were
        // waiting for a CPU meanwhile: the thread pauses after it.
        engine.pause_merging(false);
        until_made(1);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(made(), 1, "the thread gave way after a merge that only tidied up");

        // A commit that leaves segments due ends the pause.
        add(1000..1020);
        until_made(2);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(made(), 2, "and gave way again after the next merge");

        // So does a search that meets segments due.
        db.begin_read().query(&Query::table("notes").search("notes_search", Vec::<database_protocol::expr::Expr>::new(), "w3"), None).unwrap();
        until_made(3);

        // And a server gone quiet: the rest is merged.
        QUIET.store(true, Ordering::Relaxed);
        let deadline = Instant::now() + wait;
        loop {
            let before = made();
            std::thread::sleep(Duration::from_millis(400));
            if made() == before || Instant::now() > deadline {
                break;
            }
        }
        engine.pause_merging(true);
        assert!(!db.merge_text_segments(&|| false).unwrap(), "nothing was left due");
        assert!(made() > 4, "{} merges were made", made());
    }
}

