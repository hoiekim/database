//! The engine: every database in one directory, sharing one page cache,
//! one background thread that checkpoints them, and one that merges
//! their full-text segments beside their writers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use database_protocol::error::{DbError, ErrorCode};

use crate::archive::{self, Archive, Moment};
use crate::cache::PageCache;
use crate::db::{data_path, random_uuid, Database, Options, CREATING};
use crate::store::Store;
use crate::wal;
use crate::error::{Error, Result};
use crate::vfs::{DiskVfs, Vfs};

#[derive(Clone)]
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
    /// Where `archive` is, if not on the engine's own file system: a
    /// store that is spoken to as one, as far as the archive speaks.
    pub archive_vfs: Option<Arc<dyn Vfs>>,
}

impl std::fmt::Debug for EngineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineOptions")
            .field("cache_bytes", &self.cache_bytes)
            .field("db", &self.db)
            .field("merging_paused", &self.merging_paused)
            .field("archive", &self.archive)
            .field("archive_vfs", &self.archive_vfs.is_some())
            .finish()
    }
}

impl Default for EngineOptions {
    fn default() -> Self {
        EngineOptions { cache_bytes: 32 * 1024 * 1024, db: Options::default(), merging_paused: false, archive: None, archive_vfs: None }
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

/// How the databases tell the checkpointing thread that one of them may
/// have a checkpoint to wait for where it had none: its first commit
/// since the last one, or something its archive refused. Between two
/// such moments no checkpoint comes due that the thread does not already
/// wait for, and with none to wait for it sleeps until it is told: a
/// server nobody writes to wakes for nothing. Theirs and the engine's
/// both, and holds neither.
#[derive(Default)]
struct Stir {
    /// Whether some database has said so since the thread last looked.
    said: Mutex<bool>,
    wake: Condvar,
    /// How many times the thread has looked at the databases.
    looks: AtomicU64,
}

impl Stir {
    fn say(&self) {
        *self.said.lock().unwrap() = true;
        self.wake.notify_one();
    }
}

/// Who makes columns of the rows that scans have found due for it
/// (`columns.rs`): one thread for all the engine's databases, begun when
/// one asks and gone when none has more. So an engine nobody scans has
/// no such thread, and one that has many databases makes the columns of
/// one at a time.
#[cfg(feature = "cluster")]
#[derive(Default)]
struct Makers {
    asked: Mutex<std::collections::VecDeque<std::sync::Weak<Database>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Whether the thread is there and will look at `asked` again:
    /// changed only with `asked` held.
    running: AtomicBool,
    stopping: AtomicBool,
    /// Whether the last that was made could not be.
    failing: AtomicBool,
}

#[cfg(feature = "cluster")]
impl Makers {
    fn ask(self: &Arc<Self>, db: std::sync::Weak<Database>) {
        let mut asked = self.asked.lock().unwrap();
        if self.stopping.load(Ordering::Relaxed) || asked.iter().any(|other| other.ptr_eq(&db)) {
            return;
        }
        asked.push_back(db);
        if self.running.swap(true, Ordering::Relaxed) {
            return;
        }
        let makers = self.clone();
        let begun = std::thread::Builder::new().name("columns".into()).spawn(move || makers.run());
        // The thread before this one has ended, or is about to: it has
        // said that it looks at nothing more.
        *self.thread.lock().unwrap() = begun.ok();
        if self.thread.lock().unwrap().is_none() {
            self.running.store(false, Ordering::Relaxed);
        }
    }

    fn run(&self) {
        // Behind the threads that answer requests.
        crate::fast::lower();
        loop {
            let db = {
                let mut asked = self.asked.lock().unwrap();
                match asked.pop_front().filter(|_| !self.stopping.load(Ordering::Relaxed)) {
                    Some(db) => db,
                    None => {
                        self.running.store(false, Ordering::Relaxed);
                        return;
                    }
                }
            };
            let Some(db) = db.upgrade() else { continue };
            match db.make_columns(&|| self.stopping.load(Ordering::Relaxed)) {
                Ok(_) => self.failing.store(false, Ordering::Relaxed),
                Err(_) if db.has_failed() => {}
                // Said once: each scan asks again.
                Err(_) if self.failing.swap(true, Ordering::Relaxed) => {}
                Err(e) => eprintln!("database: {:?}: columns of its tables could not be kept, and its rows are read instead: {e}. This is tried again as scans ask for it, and not said again until it has worked", db.name()),
            }
        }
    }

    fn stop(&self) {
        {
            let _asked = self.asked.lock().unwrap();
            self.stopping.store(true, Ordering::Relaxed);
        }
        let thread = self.thread.lock().unwrap().take();
        if let Some(thread) = thread {
            let _ = thread.join();
        }
    }
}

/// How often the checkpointing thread looks at the databases while one
/// of them has a checkpoint to wait for: what makes one due is then the
/// passing of time.
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// How often histories that ended long ago go from the archive: seldom,
/// since it reads the archive's directory.
const FORGET_EVERY: Duration = Duration::from_secs(600);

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
    stir: Arc<Stir>,
    due: Arc<Due>,
    #[cfg(feature = "cluster")]
    makers: Arc<Makers>,
    /// Held while a database is restored from the archive: one at a
    /// time.
    recovering: Mutex<()>,
    /// Held for as long as the engine lives, so that two processes never
    /// open one directory.
    _lock: Option<std::fs::File>,
}

impl Inner {
    /// The databases by name. The map is whole whenever it is let go
    /// of, also by a panic: one is made while it is held
    /// (`create_database_unchecked`) and put in only once it is made.
    /// So a panic there is that request's alone, and does not take the
    /// names of the others, nor the thread that checkpoints them, with
    /// it.
    fn databases(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Database>>> {
        self.dbs.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Removes from the archive every history that ended longer ago
    /// than the archive keeps.
    fn forget_ended_histories(&self) -> Result<usize> {
        let (Some(archive), keep) = (&self.options.db.archive, self.options.db.archive_keep) else { return Ok(0) };
        if keep.is_zero() {
            return Ok(0);
        }
        let horizon = archive::horizon(keep);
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

    /// Takes a database into the engine's care: its checkpoints and
    /// the merging of its full-text segments are left to the engine's
    /// threads from here on. Each looks at it once now: segments left
    /// due when the engine last stopped, with a merge given up on or
    /// not yet begun, are merged without waiting for a write to make
    /// more due, and what the archive refused as the database was
    /// opened is offered it again in its time.
    fn adopt(&self, db: Arc<Database>) -> Arc<Database> {
        let due = self.due.clone();
        db.merge_beside(Box::new(move || due.say()));
        self.due.say();
        let stir = self.stir.clone();
        db.stir_with(Box::new(move || stir.say()));
        #[cfg(feature = "cluster")]
        {
            let (makers, asks) = (self.makers.clone(), Arc::downgrade(&db));
            db.make_columns_with(Box::new(move || makers.ask(asks.clone())));
        }
        self.stir.say();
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
    /// When `tend` last forgot ended histories: WebAssembly's stand-in
    /// for what the checkpointing thread keeps.
    #[cfg(target_family = "wasm")]
    forgot: Mutex<Option<Instant>>,
}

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

/// What the data file of a database is named while it is kept on a
/// server that has let it go: see `Engine::detach_database`. Two dashes,
/// so that it is no database's name and a start does not open it.
#[cfg(feature = "cluster")]
const ASLEEP: &str = "--asleep";

/// A name that is safe as part of a file name.
pub fn check_database_name(name: &str) -> Result<()> {
    // Two dashes in a row are kept for the engine's own temporary names.
    let ok = !name.is_empty() && name.len() <= 64 && !name.contains("--") && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if !ok {
        return Err(Error::Db(DbError::invalid(format!("{name:?} is not a valid database name: use a-z, 0-9, _ and -, at most 64 of them"))));
    }
    Ok(())
}

/// What stands between a sharded database's name and the number of one
/// of its shards, or the word for its order: `shop--3`, `shop--order`.
/// Two dashes are no name a client can give (`check_database_name`), so
/// no database a client makes can be taken for a shard.
#[cfg(feature = "cluster")]
pub const SHARD_SEPARATOR: &str = "--";

/// The name of shard `n` of the sharded database `database`.
#[cfg(feature = "cluster")]
pub fn shard_name(database: &str, n: u32) -> String {
    format!("{database}{SHARD_SEPARATOR}{n}")
}

/// The name of the order of the sharded database `database`.
#[cfg(feature = "cluster")]
pub fn order_name(database: &str) -> String {
    format!("{database}{SHARD_SEPARATOR}order")
}

/// The sharded database a shard's or an order's name is of, if it is
/// one's: the name before the separator, followed by a number with no
/// leading zero, or by `order`.
#[cfg(feature = "cluster")]
pub fn sharded_of(name: &str) -> Option<&str> {
    let (database, rest) = name.split_once(SHARD_SEPARATOR)?;
    let shard = !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) && (rest == "0" || !rest.starts_with('0')) && rest.len() <= 9;
    (check_database_name(database).is_ok() && (shard || rest == "order")).then_some(database)
}

/// Whether a database can be kept under `name`: a name a client can give,
/// and in a cluster also a shard's or an order's (`sharded_of`).
pub fn check_stored_name(name: &str) -> Result<()> {
    #[cfg(feature = "cluster")]
    if sharded_of(name).is_some() {
        return Ok(());
    }
    check_database_name(name)
}

impl Engine {
    /// Opens the databases in a directory on disk, creating the directory
    /// if need be and recovering each database.
    pub fn open(dir: &Path, options: EngineOptions) -> Result<Engine> {
        std::fs::create_dir_all(dir)?;
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("LOCK"))?;
        let held = match lock.try_lock() {
            Ok(()) => false,
            // WASI has no locks on files: built for WebAssembly, the
            // directory is not held against another process, and its
            // host is to keep to one (bindings/wasm).
            #[cfg(target_family = "wasm")]
            Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Unsupported => false,
            Err(_) => true,
        };
        if held {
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
    fn open_measured(vfs: Arc<dyn Vfs>, dir: &Path, mut options: EngineOptions, lock: Option<std::fs::File>, measure: fn() -> Option<Usage>) -> Result<Engine> {
        vfs.create_dir_all(dir)?;
        if let Some(archive) = &options.archive {
            // An archive that is not there now is no reason not to
            // start: the log is kept in the data directory until it is.
            let within = options.archive_vfs.clone().unwrap_or_else(|| vfs.clone());
            let _ = within.create_dir_all(archive);
            let archive = Archive::new(within, archive);
            // One that is given the pages as well keeps its log packed.
            #[cfg(feature = "cluster")]
            let archive = archive.packing(options.db.layers.is_some());
            options.db.archive = Some(Arc::new(archive));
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
            stir: Arc::default(),
            due: Arc::new(Due { paused: AtomicBool::new(paused), ..Due::default() }),
            #[cfg(feature = "cluster")]
            makers: Arc::default(),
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
        for file in vfs.list(dir)? {
            if let Some(name) = file.strip_suffix(".db") {
                if check_stored_name(name).is_ok() {
                    let id = inner.next_store.fetch_add(1, Ordering::Relaxed);
                    let db = inner.adopt(Database::open(vfs.clone(), dir, name, inner.cache.clone(), id, inner.options_for(name))?);
                    inner.databases().insert(name.to_string(), db);
                }
            }
        }
        Self::start(inner, measure)
    }

    /// The engine on `inner`, with no thread of its own: WebAssembly has
    /// none, and there whoever holds the engine calls `tend` for what
    /// the two threads do elsewhere.
    #[cfg(target_family = "wasm")]
    fn start(inner: Arc<Inner>, _measure: fn() -> Option<Usage>) -> Result<Engine> {
        Ok(Engine { inner, checkpointer: None, merger: None, forgot: Mutex::new(None) })
    }

    /// The engine on `inner`, with its two threads: one makes the
    /// checkpoints, the other merges full-text segments, giving way to
    /// the process's other threads as `measure` tells it.
    #[cfg(not(target_family = "wasm"))]
    fn start(inner: Arc<Inner>, measure: fn() -> Option<Usage>) -> Result<Engine> {
        let background = inner.clone();
        // Histories that ended long ago go from the archive when the
        // engine starts and about every ten minutes after. Without an
        // archive, or with one that keeps everything, there are none.
        let forgets = background.options.db.archive.is_some() && !background.options.db.archive_keep.is_zero();
        let mut forgot: Option<Instant> = None;
        // Whether some database had a checkpoint to wait for when the
        // thread last looked.
        let mut pending = false;
        let checkpointer = std::thread::Builder::new().name("checkpointer".into()).spawn(move || loop {
            if forgets && forgot.is_none_or(|at| at.elapsed() >= FORGET_EVERY) {
                // An archive that cannot be read now is read later.
                let _ = background.forget_ended_histories();
                forgot = Some(Instant::now());
            }
            {
                // Looked at with what it waits on held: whoever stirs or
                // stops the thread finds it either before this look or
                // already waiting, and it sleeps through neither.
                let mut said = background.stir.said.lock().unwrap();
                if !*said && !*background.stopping.lock().unwrap() {
                    let wait = match (pending, forgot) {
                        (true, _) => Some(LOOK_EVERY),
                        (false, Some(at)) => Some(FORGET_EVERY.saturating_sub(at.elapsed())),
                        // Nothing to wait for but being told.
                        (false, None) => None,
                    };
                    said = match wait {
                        Some(wait) => background.stir.wake.wait_timeout(said, wait).unwrap().0,
                        None => background.stir.wake.wait(said).unwrap(),
                    };
                }
                if *background.stopping.lock().unwrap() {
                    return;
                }
                *said = false;
            }
            background.stir.looks.fetch_add(1, Ordering::Relaxed);
            let dbs: Vec<Arc<Database>> = background.databases().values().cloned().collect();
            pending = false;
            for db in dbs {
                if db.checkpoint_due() {
                    // A failure marks the database failed; the next
                    // request reports it. So does a panic, which is
                    // that database's alone: this thread makes every
                    // database's checkpoints, and goes on to the others.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.checkpoint_when_due()));
                }
                pending |= db.checkpoint_pending();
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
            let dbs: Vec<Arc<Database>> = merging.databases().values().cloned().collect();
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

    /// Does, in the caller's thread, what the engine's two threads do
    /// elsewhere: the checkpoints that are due, the merges of full-text
    /// segments that databases have said are due, and, with an archive,
    /// forgetting histories that ended long ago. WebAssembly has no
    /// threads, so there whoever holds the engine calls this between
    /// requests (bindings/wasm). Each part is done whole: a long merge
    /// holds the caller until it ends.
    #[cfg(target_family = "wasm")]
    pub fn tend(&self) {
        let inner = &self.inner;
        if *inner.stopping.lock().unwrap() {
            return;
        }
        let forgets = inner.options.db.archive.is_some() && !inner.options.db.archive_keep.is_zero();
        {
            let mut forgot = self.forgot.lock().unwrap();
            if forgets && forgot.is_none_or(|at| at.elapsed() >= FORGET_EVERY) {
                // An archive that cannot be read now is read later.
                let _ = inner.forget_ended_histories();
                *forgot = Some(Instant::now());
            }
        }
        *inner.stir.said.lock().unwrap() = false;
        inner.stir.looks.fetch_add(1, Ordering::Relaxed);
        let dbs: Vec<Arc<Database>> = inner.databases().values().cloned().collect();
        for db in &dbs {
            if db.checkpoint_due() {
                // A failure, or a panic, marks that database failed;
                // its next request reports it.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| db.checkpoint_when_due()));
            }
        }
        let due = std::mem::take(&mut *inner.due.said.lock().unwrap());
        if !due || inner.due.paused.load(Ordering::Relaxed) {
            return;
        }
        let stopping = || false;
        for db in dbs {
            while !inner.due.paused.load(Ordering::Relaxed) && db.merge_text_segments(&stopping).unwrap_or(false) {}
        }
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

    /// Creates a shard of a sharded database, or its order: a database
    /// under a name no client can give (`sharded_of`).
    #[cfg(feature = "cluster")]
    pub fn create_shard(&self, name: &str, shards: u32) -> Result<Arc<Database>> {
        let Some(number) = sharded_of(name).map(|database| &name[database.len() + SHARD_SEPARATOR.len()..]) else {
            return Err(Error::Db(DbError::invalid(format!("{name:?} is not the name of a shard or an order"))));
        };
        let db = self.create_database_unchecked(name)?;
        // A shard is told which it is, of how many: it then takes the
        // rows whose key is its own and no other. The order is told
        // nothing: it is a database like any.
        if let Ok(number) = number.parse::<u32>() {
            let mut txn = db.begin_write(std::time::Duration::from_secs(30), false)?;
            txn.raw()?.set_shard(number, shards.trailing_zeros() as u8);
            txn.commit()?;
        }
        Ok(db)
    }

    /// Creates a database under a name clients cannot use.
    pub(crate) fn create_database_unchecked(&self, name: &str) -> Result<Arc<Database>> {
        let mut dbs = self.inner.databases();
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
        Database::destroy(&*self.inner.vfs, &self.inner.dir, name)
    }

    /// Takes a database off this server and leaves all of it in the
    /// archive, as a history that has not ended: another server, or
    /// this one, restores it from there (`recover_database`) and carries
    /// it on. Returns the history's name. The caller holds `db`
    /// (`Database::hold`), so that nothing is committed between the
    /// checkpoint that hands the last of the log over and the files'
    /// going. Refused, with the database still here, if the archive did
    /// not take every log file.
    ///
    /// With `keep`, the data file stays on this server under a name
    /// that is no database's. It is the database as the archive has it,
    /// to the byte, for as long as no server takes the history up: then
    /// `resume_database` has it back without reading the archive.
    #[cfg(feature = "cluster")]
    pub fn detach_database(&self, db: &Arc<Database>, keep: bool) -> Result<String> {
        self.detach_database_with(db, || keep).map(|(history, _)| history)
    }

    /// `detach_database`, which asks `keep` once the database is here for
    /// nobody who does not have it yet, and says with the history whether
    /// the file was kept. Whoever says it reads a database before it has
    /// it is so either seen by `keep`, or finds the database gone: a kept
    /// file may be written again, and must have no reader from before.
    #[cfg(feature = "cluster")]
    pub fn detach_database_with(&self, db: &Arc<Database>, keep: impl FnOnce() -> bool) -> Result<(String, bool)> {
        self.archive()?;
        // The database the caller holds, and no other: the name may have
        // been given to another since, which was never held, and whose
        // commits are not this call's to hand over or to remove.
        let name = db.name();
        if !self.inner.databases().get(name).is_some_and(|now| Arc::ptr_eq(now, db)) {
            return Err(Error::Db(DbError::not_found(format!("database {name:?} was dropped or replaced meanwhile"))));
        }
        if db.has_failed() {
            return Err(Error::db(ErrorCode::Unavailable, format!("database {name:?} has stopped after a disk error, and is not handed over as it is: restart the server")));
        }
        db.checkpoint_archived(LAST_CHECKPOINT_WAIT)?;
        let Some((history, _)) = db.archive_progress() else {
            return Err(Error::db(ErrorCode::Internal, format!("database {name:?} has no history in the archive")));
        };
        self.take(name, db)?;
        db.retire();
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        let keep = keep();
        if keep {
            // With its log file, which the checkpoint left empty: found
            // again, the database carries on from it as after a stop in
            // good order, and the archive's copy of its log continues.
            let kept = format!("{name}{ASLEEP}");
            // The data file first, and what says which pages it lacks
            // once that is on disk: a power cut leaves no file under the
            // database's name without it, and one kept without it is not
            // had back (`resume_database`).
            vfs.rename(&data_path(dir, name), &data_path(dir, &kept))?;
            vfs.sync_dir(dir)?;
            crate::cached::rename_side(vfs, dir, name, Some(&kept))?;
            let (newest, end) = db.log_kept();
            for generation in wal::list_logs(vfs, dir, name)? {
                let path = wal::wal_path(dir, name, generation);
                // The file being written was begun with the room of the
                // one before it, zeros up to its length. That room is
                // not kept through the sleep: the server that has the
                // database back lets this file go at once, which writes
                // zeros over all of it again (`wal::let_go`).
                if generation == newest {
                    vfs.open(&path, false)?.set_len(end)?;
                }
                vfs.rename(&path, &wal::wal_path(dir, &kept, generation))?;
            }
            wal::remove_spare(vfs, dir, name)?;
            vfs.sync_dir(dir)?;
        } else {
            Database::destroy(vfs, dir, name)?;
        }
        Ok((history, keep))
    }

    /// Removes from this server a database it holds a copy of that is
    /// not its to have, and that nobody wrote to: the files go, and the
    /// archive is not touched. Unlike `drop_database`, the history is
    /// not ended, as it is still the database's, on whichever server
    /// has it now.
    #[cfg(feature = "cluster")]
    pub fn abandon_database(&self, db: &Arc<Database>) -> Result<()> {
        let name = db.name();
        self.take(name, db)?;
        db.retire();
        Database::destroy(&*self.inner.vfs, &self.inner.dir, name)
    }

    /// Has the database of `history` here as `name` without copying it:
    /// its data file begins with no page, and each is read from the
    /// archive when it is first asked for (`cached.rs`). It is a new
    /// history that carries the old one on (`layer.rs`), so that what
    /// its last server may still write to the old one is none of its.
    ///
    /// False, with nothing changed, where that cannot be done and the
    /// database is restored whole instead (`recover_database`): the
    /// engine writes no layers, the archive holds none of `history`, or
    /// its log holds commits after its newest pages.
    #[cfg(feature = "cluster")]
    pub fn take_up(&self, history: &str, name: &str) -> Result<bool> {
        self.take_up_with(history, name, None)
    }

    /// `take_up`, with the log that follows the archive's pages: the
    /// files of `copy`, a directory that holds the history's log files
    /// from some file on, each under `wal-<its number>` and as far as
    /// its records go, as a server that kept a copy of the log has them
    /// (`docs/SCALING.md`, section 4). What they hold is applied, and
    /// is the new history's from its first layer on. A log file the
    /// directory lacks is had from the archive; a gap between the two
    /// is refused, since the commits in it would be lost.
    #[cfg(feature = "cluster")]
    pub fn take_up_with(&self, history: &str, name: &str, copy: Option<&Path>) -> Result<bool> {
        self.take_up_from(history, name, copy, None)
    }

    /// `take_up`, as of the checkpoint that log file `upto` follows and
    /// with none of the log after it: the database as it was then, as a
    /// new history that carries `history` on from there. False, with
    /// nothing made, if the archive does not hold the pages of that
    /// checkpoint itself. For a shard that is split (`docs/SCALING.md`,
    /// section 7): whoever splits it gives each half what was committed
    /// since (`read_log_since`, `Tx::replay_held`).
    #[cfg(feature = "cluster")]
    pub fn take_up_at(&self, history: &str, name: &str, upto: u64) -> Result<bool> {
        self.take_up_from(history, name, None, Some(upto))
    }

    #[cfg(feature = "cluster")]
    fn take_up_from(&self, history: &str, name: &str, copy: Option<&Path>, upto: Option<u64>) -> Result<bool> {
        use crate::cached::Cached;
        use crate::layer::Pages;
        let archive = self.archive()?.clone();
        let Some(budget) = self.inner.options.db.layers.clone() else { return Ok(false) };
        check_stored_name(name)?;
        let Some((_, old)) = archive::parse_history(history) else { return Ok(false) };
        let _one = self.inner.recovering.lock().unwrap();
        if self.inner.databases().contains_key(name) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} already exists")));
        }
        // Listed once, for its pages: as far as its log files, which are
        // looked for by name below.
        let listing = archive.list_pages(history)?;
        let Some(pages) = Pages::open_listed(&archive, history, upto, listing.clone())?.filter(|pages| upto.is_none_or(|upto| pages.generation == upto)) else { return Ok(false) };
        let with_log = upto.is_none();
        // Opened once for all of this: in an object store each layer
        // is a request every time.
        let pages = Arc::new(pages);
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        let temp = format!("{name}{RECOVERING}");
        let sweep = || -> Result<()> {
            let path = data_path(dir, &temp);
            if vfs.exists(&path) {
                vfs.remove(&path)?;
            }
            crate::cached::rename_side(vfs, dir, &temp, None)?;
            wal::remove_all_logs(vfs, dir, &temp)?;
            Ok(vfs.sync_dir(dir)?)
        };
        sweep()?;
        let built = (|| -> Result<Option<(crate::layer::Layer, String)>> {
            let file = vfs.open(&data_path(dir, &temp), true)?;
            let cached = Cached::open(vfs, dir, &temp, file, budget.clone())?;
            // As of the checkpoint found above, however often they are
            // opened: a server that still writes the history, not
            // knowing it is being carried on, may add to it meanwhile.
            let (from, of, upto) = (archive.clone(), history.to_string(), pages.generation);
            cached.read_from_opened(Box::new(move || Pages::open(&from, &of, Some(upto))), pages.clone());
            cached.forget_all(u64::from(pages.pages))?;
            // The header is the first of it here. Its checkpoint may have
            // an earlier number than the pages: a server that is in no
            // cluster numbers a base by the log file being written, and
            // leaves the data file's own number as it was, where nothing
            // was committed in between. The archive may hold no log file
            // from before the base any more. The log goes on from the
            // base, and so does this.
            let mut meta = Store::peek(&*cached)?;
            if meta.wal_gen < pages.generation {
                meta = Store::renumber(&*cached, pages.generation)?;
            }
            // The log from there on, file by file: the archive's, where
            // it has the file whole, and else the copy's. With a copy,
            // the archive is listed again now: the server that had the
            // history may have handed it a file since, which holds more
            // than the copy (a takeover). Without, it let the database
            // go, and the archive holds what it did above.
            let listing = match copy {
                Some(_) => archive.list(history)?,
                None => listing.clone(),
            };
            let (mut generation, mut commits) = (meta.wal_gen, 0u64);
            // Without a copy, the archive's log files from there on are
            // read only to find whether any holds a commit: two at a
            // time, by name, until one is not there. In an object store
            // a listing of a history with many log files is several
            // requests one after another; this is one, or two where the
            // database was let go and its last file holds nothing.
            //
            // And the names of those from there on are listed, at the
            // same time as the first two are read: one that is there
            // after one that is not says commits are missing, and the
            // database is not taken up without them.
            let mut listed: Vec<u64> = listing.logs.clone();
            if with_log && copy.is_none() {
                let (archive, old, first) = (&archive, &old, generation);
                'files: loop {
                    let mut jobs: Vec<crate::layer::Job<Result<(u64, Vec<u64>)>>> = Vec::new();
                    for at in [generation, generation + 1] {
                        jobs.push(Box::new(move || {
                            let mut found = 0;
                            archive.read_log(history, old, at, &mut |_| {
                                found += 1;
                                Ok(())
                            })?;
                            Ok((found, Vec::new()))
                        }));
                    }
                    if generation == first {
                        jobs.push(Box::new(move || Ok((0, archive.logs_from(history, first)?))));
                    }
                    let mut read = crate::layer::at_once(archive.slow(), jobs);
                    if generation == first {
                        listed = read.pop().expect("the listing")?.1;
                    }
                    for read in read {
                        match read {
                            // Restored whole, as before.
                            Ok((found, _)) if found > 0 => return Ok(None),
                            Ok(_) => generation += 1,
                            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => break 'files,
                            Err(e) => return Err(e),
                        }
                    }
                }
            }
            // As of that checkpoint: what follows is the caller's.
            loop {
                if !with_log || copy.is_none() {
                    break;
                }
                let out = wal::wal_path(dir, &temp, generation);
                let kept = copy.map(|copy| copy.join(format!("wal-{generation}"))).filter(|path| vfs.exists(path));
                if listing.logs.binary_search(&generation).is_ok() {
                    let read = archive.read_log(history, &old, generation, &mut |_| {
                        commits += 1;
                        Ok(())
                    })?;
                    let out = vfs.open(&out, true)?;
                    out.set_len(0)?;
                    archive.copy_log(history, generation, read.at.max(wal::FIRST_RECORD), &*out)?;
                    out.sync()?;
                } else if let Some(kept) = kept {
                    let from = vfs.open(&kept, false)?;
                    let read = wal::replay_file(&*from, &old, generation, &mut |_| {
                        commits += 1;
                        Ok(())
                    })?;
                    let mut bytes = vec![0u8; read.at.max(wal::FIRST_RECORD).min(from.len()?) as usize];
                    crate::vfs::read_exact_at(&*from, &mut bytes, 0)?;
                    let out = vfs.open(&out, true)?;
                    out.set_len(0)?;
                    out.write_at(&bytes, 0)?;
                    out.sync()?;
                } else {
                    break;
                }
                generation += 1;
            }
            // A copy that goes on after a file neither has leaves
            // commits in between that nobody here holds.
            let later = copy.and_then(|copy| vfs.list(copy).ok()).unwrap_or_default().iter().filter_map(|file| file.strip_prefix("wal-")?.parse::<u64>().ok()).filter(|kept| *kept > generation).min();
            // Nor does the archive's log go on after a file it lacks.
            if let Some(later) = listed.iter().filter(|_| with_log).find(|later| **later > generation) {
                return Err(Error::db(ErrorCode::Unavailable, format!("the archive holds log file {later} of {history} and not log file {generation}, which the pages it holds are followed by: the commits in it would be left out")));
            }
            if let Some(later) = later {
                return Err(Error::db(ErrorCode::Unavailable, format!("the log of {history} is here from file {later} on and up to file {generation}: the commits between are with the server that had the database, or in an archive that has not been given them")));
            }
            // Without a copy of the log, a history whose log holds
            // commits after its pages is restored whole, as before.
            if commits > 0 && copy.is_none() {
                return Ok(None);
            }
            let mut changed = Vec::new();
            if commits > 0 {
                vfs.sync_dir(dir)?;
                // Opened as what it is until then: the old history's
                // pages as of its newest checkpoint, some of them here.
                cached.set_history(history)?;
                cached.set_layered(meta.wal_gen)?;
                drop(cached);
                // Recovery, as after a crash: the archive's pages are the
                // checkpoint, the files are its log. What it writes is
                // noted, and is this history's first layer below.
                let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
                let mut options = self.inner.options_for(&temp);
                options.archive = Some(archive.clone());
                options.archive_read_only = true;
                let db = Database::open(self.inner.vfs.clone(), dir, &temp, self.inner.cache.clone(), id, options)?;
                db.checkpoint()?;
                changed = db.changed_pages();
                meta = db.checkpointed();
                db.retire();
                drop(db);
                wal::remove_all_logs(vfs, dir, &temp)?;
            } else {
                drop(cached);
                wal::remove_all_logs(vfs, dir, &temp)?;
            }
            let file = vfs.open(&data_path(dir, &temp), false)?;
            let cached = Cached::open(vfs, dir, &temp, file, budget)?;
            let (from, of, upto) = (archive.clone(), history.to_string(), pages.generation);
            cached.read_from_opened(Box::new(move || Pages::open(&from, &of, Some(upto))), pages.clone());
            // What the log changed is in no layer yet, and stays here
            // until it is.
            cached.keep(&changed);
            let uuid = random_uuid();
            let child = archive::history_name(name, &uuid);
            Store::rebrand(&*cached, uuid)?;
            crate::vfs::File::sync(&*cached)?;
            // The new history: where it begins, and the one layer that
            // makes these pages its own: the header under its uuid, and
            // what the log changed.
            changed.extend(cached.changed(crate::page::PageId::MAX));
            changed.sort_unstable();
            changed.dedup();
            // No commit in it was made after now, where the log gave
            // it any; and else after the pages it was taken up with.
            let time = if commits > 0 { database_protocol::time::now_micros() } else { pages.time };
            let len = meta.next_page.max(pages.pages);
            let layer = Box::new(|| archive.put_layer_opened(&child, meta.wal_gen, time, len, &changed, &|buf, at| crate::vfs::read_exact_at(&*cached, buf, at)));
            let put = archive.put_from_with(&child, pages.generation, history, &pages.carried(), layer);
            cached.archived(matches!(put, Ok(Ok(_))));
            let first = put??;
            cached.set_history(&child)?;
            cached.set_layered(meta.wal_gen)?;
            // The new history's pages: its one layer, as written, over
            // those opened above. The database is opened with them, and
            // does not open them again.
            Ok(Some((first, child)))
        })();
        let (first, child) = match built {
            Ok(Some(made)) => made,
            Ok(None) => {
                let _ = sweep();
                return Ok(false);
            }
            Err(e) => {
                let _ = sweep();
                return Err(e);
            }
        };
        wal::remove_all_logs(vfs, dir, name)?;
        // What says which pages are here is on disk under the name before
        // the data file has it: a power cut leaves no file that lacks
        // pages with nothing to say so.
        crate::cached::rename_side(vfs, dir, &temp, Some(name))?;
        vfs.sync_dir(dir)?;
        vfs.rename(&data_path(dir, &temp), &data_path(dir, name))?;
        vfs.sync_dir(dir)?;
        let mut opened = Arc::try_unwrap(pages).unwrap_or_else(|shared| (*shared).clone());
        opened.histories.insert(0, child);
        opened.uptos.insert(0, u64::MAX);
        opened.add(first);
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let db = self.inner.adopt(Database::open_taken_up(self.inner.vfs.clone(), dir, name, self.inner.cache.clone(), id, self.inner.options_for(name), Arc::new(opened))?);
        self.inner.databases().insert(name.to_string(), db);
        Ok(true)
    }

    /// Reads the commits of database `name`'s log, whose history is
    /// `history`, after position `end` of log file `generation` and on to
    /// the last that is whole: from the data directory where this server
    /// has the file, and from the archive where it has let it go. Calls
    /// `on_commit` with each and the log file it is in.
    #[cfg(feature = "cluster")]
    pub fn read_log_since(&self, name: &str, history: &str, generation: u64, end: u64, on_commit: &mut dyn FnMut(u64, wal::Commit) -> Result<()>) -> Result<()> {
        let archive = self.archive()?.clone();
        let Some((_, uuid)) = archive::parse_history(history) else { return Err(Error::db(ErrorCode::InvalidRequest, format!("{history:?} is not a history"))) };
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        // The file read, where the commits read of it end, and whether
        // it is read again for what was written to it after it was read.
        let (mut at, mut after, mut again) = (generation, end, false);
        loop {
            // Read from where what was read of it ends.
            let from = after.max(wal::FIRST_RECORD);
            let mut on = |commit: wal::Commit| {
                if commit.end <= after {
                    return Ok(());
                }
                after = commit.end;
                on_commit(at, commit)
            };
            let read = if vfs.exists(&wal::wal_path(dir, name, at)) {
                match wal::replay_from(vfs, dir, name, &uuid, at, from, &mut on) {
                    // Let go to the archive meanwhile.
                    Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => archive.read_log_from(history, &uuid, at, from, &mut on)?,
                    read => read?,
                }
            } else if archive.list(history)?.logs.binary_search(&at).is_ok() {
                archive.read_log_from(history, &uuid, at, from, &mut on)?
            } else {
                // The log ends here, unless it goes on after a file that
                // is nowhere: what that held is not passed over.
                let later = wal::list_logs(vfs, dir, name)?.into_iter().chain(archive.logs_from(history, at)?).filter(|later| *later > at).min();
                return match later {
                    None => Ok(()),
                    Some(later) => Err(Error::db(ErrorCode::Unavailable, format!("log file {at} of {history} is neither here nor in the archive, and log file {later} is: the commits in it would be left out"))),
                };
            };
            // A file that is not sealed is the one written now, or the
            // last: nothing follows it yet. Once the next is begun,
            // nothing is written to it again, and it is read once more
            // for what it was given while it was read: a read ends where
            // the file ended when it began.
            if read.sealed == 0 {
                if !vfs.exists(&wal::wal_path(dir, name, at + 1)) {
                    return Ok(());
                }
                if !again {
                    again = true;
                    continue;
                }
            }
            (at, after, again) = (at + 1, 0, false);
        }
    }

    /// Has back a database this server let go of and kept the file of
    /// (`detach_database`), as it was then. The caller knows that no
    /// server has had it since. False if no file was kept.
    #[cfg(feature = "cluster")]
    pub fn resume_database(&self, name: &str) -> Result<bool> {
        check_stored_name(name)?;
        let _one = self.inner.recovering.lock().unwrap();
        let kept = format!("{name}{ASLEEP}");
        if !self.inner.vfs.exists(&data_path(&self.inner.dir, &kept)) {
            return Ok(false);
        }
        // Without what says which pages it lacks, as a power cut in the
        // middle of keeping it or of having it back leaves it, it is not
        // known to be the database.
        if self.inner.options.db.layers.is_some() && !self.inner.vfs.exists(&crate::cached::side_path(&self.inner.dir, &kept)) {
            return Ok(false);
        }
        if self.inner.databases().contains_key(name) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} already exists")));
        }
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        wal::remove_all_logs(vfs, dir, name)?;
        for generation in wal::list_logs(vfs, dir, &kept)? {
            vfs.rename(&wal::wal_path(dir, &kept, generation), &wal::wal_path(dir, name, generation))?;
        }
        crate::cached::rename_side(vfs, dir, &kept, Some(name))?;
        vfs.sync_dir(dir)?;
        vfs.rename(&data_path(dir, &kept), &data_path(dir, name))?;
        vfs.sync_dir(dir)?;
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let db = self.inner.adopt(Database::open(self.inner.vfs.clone(), dir, name, self.inner.cache.clone(), id, self.inner.options_for(name))?);
        self.inner.databases().insert(name.to_string(), db);
        Ok(true)
    }

    /// Removes the file kept of a database that was let go, if there is one.
    #[cfg(feature = "cluster")]
    pub fn forget_kept(&self, name: &str) -> Result<()> {
        let kept = format!("{name}{ASLEEP}");
        let path = data_path(&self.inner.dir, &kept);
        if self.inner.vfs.exists(&path) {
            self.inner.vfs.remove(&path)?;
            self.inner.vfs.sync_dir(&self.inner.dir)?;
        }
        crate::cached::rename_side(&*self.inner.vfs, &self.inner.dir, &kept, None)?;
        wal::remove_logs(&*self.inner.vfs, &self.inner.dir, &kept, |_| true)
    }

    /// The databases whose files are kept, though this server has let
    /// them go.
    #[cfg(feature = "cluster")]
    pub fn kept(&self) -> Result<Vec<String>> {
        let suffix = format!("{ASLEEP}.db");
        Ok(self.inner.vfs.list(&self.inner.dir)?.into_iter().filter_map(|file| file.strip_suffix(&suffix).map(str::to_string)).collect())
    }

    /// The history a database is being archived as, if it is.
    #[cfg(feature = "cluster")]
    pub fn history_of(&self, name: &str) -> Option<String> {
        self.database(name).ok()?.archive_history().map(str::to_string)
    }

    /// Notes that a history has ended, by its name: one a database was
    /// restored from and carried on under another.
    #[cfg(feature = "cluster")]
    pub fn end_history_named(&self, history: &str) -> Result<()> {
        self.archive()?.end(history, database_protocol::time::now_micros())
    }

    /// Notes in the archive that a database's history has ended, so
    /// that it is removed from there once it is older than the archive
    /// keeps. A note that cannot be written leaves a history that stays:
    /// that is no reason to keep the database.
    fn end_history(&self, db: &Database) {
        if let (Some(archive), Some((history, _))) = (&self.inner.options.db.archive, db.archive_progress()) {
            let now = database_protocol::time::now_micros();
            let _ = archive.end(&history, now);
            // And those it carried on, which were kept for it alone.
            #[cfg(feature = "cluster")]
            archive.end_parents(&history, now);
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
        let built = self.inner.databases().remove(temp).ok_or_else(|| Error::Db(DbError::not_found(format!("no database {temp:?}"))))?;
        built.checkpoint()?;
        built.retire();
        drop(built);
        self.install(temp, name)
    }

    /// Gives the data file built as `temp`, whole and with nothing in
    /// its log, the name `name`, and opens it.
    fn install(&self, temp: &str, name: &str) -> Result<()> {
        let (vfs, dir) = (&*self.inner.vfs, &self.inner.dir);
        let old = self.inner.databases().get(name).cloned();
        if let Some(old) = old {
            // Its log emptied into its file, the old database is whole
            // on disk until the rename replaces it; and with an archive,
            // its history is there to its last commit.
            old.checkpoint_archived(Duration::from_secs(3600))?;
            self.take(name, &old)?;
            old.retire();
            self.end_history(&old);
        }
        crate::wal::remove_all_logs(vfs, dir, name)?;
        vfs.rename(&dir.join(format!("{temp}.db")), &dir.join(format!("{name}.db")))?;
        // What says which pages the old file lacked goes once that file
        // has gone on disk. Left beside the new one by a power cut, it
        // names another history, and is not taken for the new one's
        // (`Told::is_of`).
        #[cfg(feature = "cluster")]
        {
            vfs.sync_dir(dir)?;
            crate::cached::rename_side(vfs, dir, temp, Some(name))?;
        }
        crate::wal::remove_all_logs(vfs, dir, temp)?;
        vfs.sync_dir(dir)?;
        let id = self.inner.next_store.fetch_add(1, Ordering::Relaxed);
        let db = self.inner.adopt(Database::open(self.inner.vfs.clone(), dir, name, self.inner.cache.clone(), id, self.inner.options_for(name))?);
        self.inner.databases().insert(name.to_string(), db);
        Ok(())
    }

    /// Takes `db` out of the engine's care, if it is still the database
    /// of that name. Whoever looked a database up and then waited (for
    /// its last checkpoint, which may take long) finds out here whether
    /// the name was meanwhile dropped by another, and perhaps given to
    /// a new database, which is not theirs to remove.
    fn take(&self, name: &str, db: &Arc<Database>) -> Result<()> {
        let mut dbs = self.inner.databases();
        if !dbs.get(name).is_some_and(|now| Arc::ptr_eq(now, db)) {
            return Err(Error::Db(DbError::not_found(format!("database {name:?} was dropped or replaced meanwhile"))));
        }
        dbs.remove(name);
        Ok(())
    }

    /// The archive the engine keeps its databases' histories in, if it
    /// has one: where a database no server has is read
    /// (`asleep::Asleep`).
    #[cfg(feature = "cluster")]
    pub fn shared_archive(&self) -> Option<Arc<Archive>> {
        self.inner.options.db.archive.clone()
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
        check_stored_name(target)?;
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
        if !replace && self.inner.databases().contains_key(target) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {target:?} already exists")));
        }
        let temp = format!("{target}{RECOVERING}");
        let (vfs, dir) = (&self.inner.vfs, &self.inner.dir);
        let sweep = || -> Result<()> {
            let path = data_path(dir, &temp);
            if vfs.exists(&path) {
                vfs.remove(&path)?;
            }
            #[cfg(feature = "cluster")]
            crate::cached::rename_side(&**vfs, dir, &temp, None)?;
            wal::remove_all_logs(&**vfs, dir, &temp)?;
            Ok(vfs.sync_dir(dir)?)
        };
        sweep()?;
        let built = self.build_from_archive(&archive, &history, to, &temp);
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
    fn build_from_archive(&self, archive: &Archive, history: &str, to: Moment, temp: &str) -> Result<Restored> {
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
        let file = vfs.open(&data_path(dir, temp), true)?;
        file.set_len(0)?;
        // Where the restore begins: the log file that follows the pages
        // it starts from, and a time no commit in them was made after.
        let (began, began_at) = match chosen {
            Some(base) => {
                archive.copy_base(history, &base, Some(&*file))?;
                (base.generation, base.time)
            }
            // A history that carries another's pages on and has no base
            // yet begins with the pages it took up: read here whole,
            // from wherever they are.
            #[cfg(feature = "cluster")]
            None if listing.from.is_some() && !listing.layers.is_empty() => {
                let first = listing.layers.iter().map(|(_, to, _)| *to).min().expect("it has a layer");
                let pages = crate::layer::Pages::open(archive, history, Some(first))?.ok_or_else(|| refused("the archive holds no pages of it".to_string()))?;
                let before = match to {
                    Moment::End => true,
                    Moment::Time(time) => pages.time <= time,
                    Moment::Position { generation, .. } => pages.generation <= generation,
                };
                if !before {
                    return Err(refused(format!("it carries on {} from log file {first}, and the moment is before that: restore that history", pages.histories.get(1).map_or("another history", String::as_str))));
                }
                let mut page = vec![0u8; crate::page::PAGE_SIZE];
                file.set_len(u64::from(pages.pages) * crate::page::PAGE_SIZE as u64)?;
                for n in 0..pages.pages {
                    if pages.read(n, &mut page)? {
                        file.write_at(&page, u64::from(n) * crate::page::PAGE_SIZE as u64)?;
                    }
                }
                (pages.generation, pages.time)
            }
            None => {
                return Err(refused(match listing.bases.first() {
                    Some(oldest) => format!("its oldest base, {oldest}, was taken after it"),
                    None => "the archive holds no base of it".to_string(),
                }))
            }
        };
        file.sync()?;
        drop(file);

        let mut restored = Restored { base: began, commits: 0, last: None };
        // The time up to which the files read so far are known to be
        // all that was committed: the base's, then each file's seal.
        let mut whole_until = began_at;
        // Where the file before ended, if it held records.
        let mut before: Option<u64> = None;
        let mut generation = began;
        loop {
            if listing.logs.binary_search(&generation).is_err() {
                // The archive ends here, as far as it is whole.
                if let Some(later) = listing.logs.iter().find(|g| **g > generation) {
                    return Err(refused(format!("log file {generation} is missing from the archive, and log file {later} is there")));
                }
                let ends = match restored.last {
                    Some((g, end, time)) => format!("the archive ends with the commit at {}, made {}", archive::position_text(g, end), archive::time_text(time.unwrap_or(0))),
                    None => format!("the archive holds no commit after base {began}"),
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
        // what the old one holds after this moment.
        Store::rebrand(&*vfs.open(&data_path(dir, temp), false)?, random_uuid())?;
        Ok(restored)
    }

    /// Whether the engine keeps its log in an archive.
    pub fn has_archive(&self) -> bool {
        self.inner.options.db.archive.is_some()
    }

    pub fn database(&self, name: &str) -> Result<Arc<Database>> {
        self.inner.databases().get(name).cloned().ok_or_else(|| Error::Db(DbError::not_found(format!("no database {name:?}"))))
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.inner.databases().keys().filter(|n| !n.contains(RESTORING)).cloned().collect();
        names.sort_unstable();
        names
    }

    /// Every database there is now, in the order of their names: but for
    /// one that is being restored, which is none yet.
    pub fn all(&self) -> Vec<Arc<Database>> {
        let mut all: Vec<Arc<Database>> = self.inner.databases().iter().filter(|(name, _)| !name.contains(RESTORING)).map(|(_, db)| db.clone()).collect();
        all.sort_unstable_by(|a, b| a.name().cmp(b.name()));
        all
    }

    /// Makes a checkpoint of every database, one after the other. What
    /// one of them fails with is returned once the others have theirs.
    pub fn checkpoint_all(&self) -> Result<()> {
        let mut outcome = Ok(());
        for db in self.all() {
            let made = db.checkpoint();
            // One that was dropped, replaced or let go of since refuses
            // in the words of one that a disk error stopped. That one is
            // still the engine's; the other was taken from it before it
            // refused anything, and has nothing left to write here.
            let gone = || !self.inner.databases().get(db.name()).is_some_and(|now| Arc::ptr_eq(now, &db));
            if matches!(made, Err(Error::Db(_))) && gone() {
                continue;
            }
            outcome = outcome.and(made);
        }
        outcome
    }

    /// How many times the checkpointing thread has looked at the
    /// databases: for tests, which hold it to looking only while there
    /// is something to look for.
    #[doc(hidden)]
    pub fn checkpointer_looks(&self) -> u64 {
        self.inner.stir.looks.load(Ordering::Relaxed)
    }

    /// Pages the shared cache holds, and how many it may.
    pub fn cache_usage(&self) -> (usize, usize) {
        (self.inner.cache.len(), self.inner.cache.capacity())
    }

    /// Stops the engine's two threads. A merge under way gives up.
    fn stop_checkpointer(&mut self) {
        *self.inner.stopping.lock().unwrap() = true;
        #[cfg(feature = "cluster")]
        self.inner.makers.stop();
        // Each told with what it waits on held, so that it is either
        // before its look at `stopping` or already waiting.
        drop(self.inner.stir.said.lock().unwrap());
        self.inner.stir.wake.notify_all();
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

#[cfg(test)]
mod tests {
    #[cfg(feature = "cluster")]
    #[test]
    fn a_shard_s_name_is_one_no_client_can_give_and_names_its_database() {
        assert_eq!(super::shard_name("shop", 12), "shop--12");
        assert_eq!(super::order_name("shop"), "shop--order");
        for (name, of) in [("shop--0", Some("shop")), ("shop--12", Some("shop")), ("shop--order", Some("shop")), ("my-shop--3", Some("my-shop"))] {
            assert_eq!(super::sharded_of(name), of, "{name}");
            assert!(super::check_stored_name(name).is_ok(), "{name}");
            assert!(super::check_database_name(name).is_err(), "{name} is no name a client gives");
        }
        // The engine's own names, and shards' that are not well formed.
        for name in ["shop--creating", "shop--asleep", "shop--0--creating", "shop--01", "shop--", "--0", "shop--1234567890", "Shop--0", "shop--orders"] {
            assert_eq!(super::sharded_of(name), None, "{name}");
            assert!(super::check_stored_name(name).is_err(), "{name}");
        }
        assert!(super::check_stored_name("shop").is_ok());
    }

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

    // The rule rests on the kernel's counts: where they cannot be read,
    // merging never gives way, and nothing else says so.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_kernels_counts_are_read_and_a_threads_time_on_a_cpu_rises_as_it_works() {
        let work = || {
            let started = Instant::now();
            let mut n = 0u64;
            while started.elapsed() < Duration::from_millis(50) {
                n = std::hint::black_box(n.wrapping_mul(31).wrapping_add(7));
            }
        };
        work();
        let before = Usage::now().expect("the kernel's counts of this thread and of the process");
        assert!(before.cpu > 0, "{before:?}");
        work();
        let after = Usage::now().expect("the kernel's counts, read again");
        assert!(after.cpu > before.cpu, "{before:?}, then {after:?}");
        assert!(after.at > before.at);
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

    // R-O5
    #[test]
    fn the_checkpointer_looks_only_while_a_database_has_a_checkpoint_to_wait_for() {
        // A log of any length is a long one: a checkpoint is due as soon
        // as something is committed.
        let mut options = EngineOptions::default();
        options.db.checkpoint_bytes = 0;
        let engine = Engine::open_with(Arc::new(MemVfs::new()), Path::new("/data"), options, None).unwrap();
        let db = engine.create_database("test").unwrap();
        // Whether the thread has stopped looking: across four of the
        // intervals at which it looks while it has something to wait
        // for, it did not look once.
        let sleeps = || {
            let started = Instant::now();
            loop {
                let looks = engine.checkpointer_looks();
                std::thread::sleep(4 * LOOK_EVERY);
                if engine.checkpointer_looks() == looks {
                    return true;
                }
                if started.elapsed() > Duration::from_secs(20) {
                    return false;
                }
            }
        };
        assert!(sleeps(), "the checkpointer goes on looking at a database nothing was committed to");
        let asleep = engine.checkpointer_looks();

        // A commit wakes it, and the checkpoint the commit makes due is
        // made without anything else being asked of the database.
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        let def = TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]);
        txn.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        // (Nothing is asserted of the database between the commit and
        // the checkpoint: the thread was woken inside the commit, and may
        // have made the checkpoint before this one runs again.)
        let started = Instant::now();
        while db.checkpoint_pending() {
            assert!(started.elapsed() < Duration::from_secs(20), "a commit did not wake the checkpointer: {}", db.stats());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(engine.checkpointer_looks() > asleep);

        // With that made there is nothing to wait for again.
        assert!(sleeps(), "the checkpointer goes on looking after the last checkpoint was made");
    }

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
