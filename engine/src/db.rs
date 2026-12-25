//! A database: one data file, its log, and the transactions on them.
//!
//! **Versions.** Each commit makes a new version: a catalog whose trees
//! share every unchanged page with the version before. Readers hold a
//! version and read it undisturbed for as long as they like.
//!
//! **One writer.** A writing transaction takes the database's write lock
//! and works on a private copy of the newest catalog. Nothing it does is
//! visible, or even reachable, until it commits; a rollback just drops
//! the copy and the pages it wrote.
//!
//! **Commit.** The transaction's record is appended to the log, its pages
//! join the store, and the write lock is released at once, so the next
//! writer can start. Then the committer waits for the log to be synced
//! (one sync serves every commit appended meanwhile), and only then is
//! the version published to readers and the client told. So a reader
//! never sees, and a client is never told of, a commit that a crash could
//! take back.
//!
//! **Forks.** A transaction that talks to its owner between statements
//! would hold the write lock while it waits for the network. It may run
//! as a fork instead: on a private copy of the newest durable catalog,
//! without the lock, beside the writer and other forks. Nobody sees what
//! it writes. To commit it takes the lock, and if no commit was made
//! since it began, its copy is simply the next version (`attach`). If
//! one was, the fork is dropped, and its owner runs the same statements
//! again in an ordinary transaction, checking that each answers as it
//! did: then nothing the owner was told has changed, and committing is
//! the same as having run alone at that moment. The values statements
//! draw rather than derive (random ids, counters) are kept for that
//! second run: see `eval::Tape`.
//!
//! **Recovery.** Open the data file as of its last checkpoint, apply the
//! log's records in order, checkpoint. A torn record at the log's end was
//! never acknowledged and is ignored.
//!
//! **Failures.** From a commit's record reaching the log to the commit
//! being the version the next writer builds on, and all through a
//! checkpoint, the files and this struct say different things. Whatever
//! fails there, an error from the disk (`fatal`) or a panic that passes
//! through (`Critical`), marks the database failed: it takes no more
//! writes, readers go on, and a restart decides from the files what was
//! committed.
//!
//! **The archive.** With one configured (`archive.rs`), a checkpoint does
//! not let go of the log files it has passed: it copies each to the
//! archive first, and lets go of it once the copy is whole there. A copy that fails
//! leaves the file where it is, to be tried again by the next
//! checkpoint, so that every acknowledged commit is in the archive or in
//! a log file of the data directory. Nothing of this is on a commit's
//! way but the time its record is stamped with.
//!
//! **Merges beside the writers.** A full-text index is kept in segments
//! that are merged as they gather (`fts.rs`), and merging reads nothing
//! that changes. So it is done beside the writers, as a fork's work is:
//! on a version held as a reader holds one, into pages lent by the
//! store. Only putting the merged tree in place is a commit, made as
//! the writer, and it is made only if the segments read are still as
//! they were. It changes no row, puts nothing in the log, and after a
//! crash is simply not there: the log's rows are indexed again as they
//! are replayed, and their segments merged again.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use database_protocol::error::{DbError, ErrorCode};
use database_protocol::message::{Ddl, RowSet};
use database_protocol::query::{Delete, Insert, Query, Update};
use database_protocol::schema::TableDef;
use database_protocol::time::now_micros;
use database_protocol::value::Value;

use crate::archive::{self, Archive, Chain, Progress};
use crate::btree::{self, Pages};
use crate::cache::PageCache;
use crate::catalog::{Catalog, Role, Roles};
use crate::error::{Error, Result};
use crate::eval::{Cost, Ctx, Drawn, Read, Scope};
use crate::exec;
use crate::page::{PageId, FIRST_DATA_PAGE};
use crate::row::Row;
use crate::store::{Limits, Mark, Store, Writer};
use crate::vfs::Vfs;
use crate::wal::{self, Wal};
use crate::write::Tx;

#[derive(Clone, Debug)]
pub struct Options {
    /// Whether a commit waits for the disk before it is acknowledged.
    pub sync: bool,
    pub limits: Limits,
    /// A checkpoint is due once the log is this long.
    pub checkpoint_bytes: u64,
    /// Where log files are copied before a checkpoint removes them, and
    /// bases written: see `archive.rs`. `None` keeps no log.
    pub archive: Option<Arc<Archive>>,
    /// With an archive: a checkpoint is due once the oldest commit of
    /// the current log file has waited this long, so that a commit is
    /// not much longer than this in the data directory alone. Zero
    /// leaves checkpoints to come when they otherwise would.
    pub archive_every: Duration,
    /// How far back the archive restores to. What is older than the
    /// newest base that is itself this old is removed from it, and a
    /// base is written whenever the newest is this old, so that there is
    /// one to remove up to. Zero keeps everything, for ever.
    pub archive_keep: Duration,
    /// With an archive: how long after it refused a file the file is
    /// offered again, with a checkpoint made for that alone. The
    /// archive may be back at any moment.
    pub archive_retry: Duration,
    /// How long after a base was refused for the data file's damage the
    /// file is read through again, unless a base is asked for. Reading
    /// it is the whole cost of a base, and a damaged page mends only by
    /// being written anew.
    pub damaged_retry: Duration,
    /// Whether a query that names no way in has one chosen for it
    /// (`plan.rs`). Where not, such a query reads its whole table, as
    /// one that asks for it with `Access::Whole` always does.
    pub plan: bool,
    /// With an archive: each checkpoint's pages are written there as a
    /// layer, and the data file keeps on this disk only the pages this
    /// allows it (`cached.rs`). `None` writes no layers.
    #[cfg(feature = "cluster")]
    pub layers: Option<Arc<crate::cached::Budget>>,
    /// The archive is read, for the pages the data file does not keep,
    /// and given nothing: for a database being built from it, which is
    /// no history's yet.
    #[cfg(feature = "cluster")]
    pub archive_read_only: bool,
    /// The columns that scans of whole tables read are kept a second
    /// time, apart from the rows (`columns.rs`).
    #[cfg(feature = "cluster")]
    pub columns: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            sync: true,
            limits: Limits::default(),
            checkpoint_bytes: 8 * 1024 * 1024,
            plan: true,
            archive: None,
            archive_every: Duration::from_secs(60),
            archive_keep: Duration::from_secs(7 * 24 * 3600),
            archive_retry: ARCHIVE_RETRY,
            damaged_retry: DAMAGED_RETRY,
            #[cfg(feature = "cluster")]
            layers: None,
            #[cfg(feature = "cluster")]
            archive_read_only: false,
            #[cfg(feature = "cluster")]
            columns: false,
        }
    }
}

/// A database's place in the archive, and how far its log has got there.
struct Archiving {
    archive: Arc<Archive>,
    history: String,
    progress: Mutex<Progress>,
}

/// One version of the database.
pub struct Snapshot {
    pub version: u64,
    pub catalog: Arc<Catalog>,
}

/// Says whether a database may still remove from the archive what it
/// has written there anew: see `Database::tidy_archive_if`.
#[cfg(feature = "cluster")]
pub type Tidies = Arc<dyn Fn() -> bool + Send + Sync>;

pub struct Database {
    name: String,
    dir: PathBuf,
    vfs: Arc<dyn Vfs>,
    store: Arc<Store>,
    wal: Wal,
    /// Whether a writing transaction holds the database, and how many
    /// threads wait for it to let go.
    writing: Mutex<(bool, usize)>,
    write_free: Condvar,
    /// The newest committed version, durable or not: what the next
    /// writer builds on.
    latest: Mutex<Arc<Snapshot>>,
    /// The newest durable version: what readers see.
    published: Mutex<Arc<Snapshot>>,
    /// Its number, for a reader to compare, without the lock, with the
    /// number of the version its thread read last (`published_now`).
    /// Written with the lock held, after `published` and before the store
    /// is told: so it is never behind the version the store has readers
    /// hold.
    published_version: AtomicU64,
    /// Versions committed and not yet durable, oldest first.
    pending: Mutex<VecDeque<Arc<Snapshot>>>,
    /// Commits whose owners asked to be told when they are durable.
    waiters: Mutex<Waiters>,
    checkpointing: Mutex<()>,
    /// Set when the disk failed under a commit or a checkpoint. Nothing
    /// more is accepted: what is on disk is still consistent, and a
    /// restart recovers it.
    failed: AtomicBool,
    /// Set while the database is held for a move to another server: no
    /// write begins and none commits. Reads, checkpoints and the archive
    /// go on. It is in memory alone: a restart lets go of it, as it ends
    /// the connection that held it.
    #[cfg(feature = "cluster")]
    held: AtomicBool,
    /// Set when the database is dropped or replaced: see `retire`.
    retired: AtomicBool,
    options: Options,
    last_commit: Mutex<Instant>,
    commits_since_checkpoint: AtomicU64,
    pub commits: AtomicU64,
    /// Set by whoever merges full-text segments beside this database's
    /// writers, and called when a commit leaves segments due. Until it
    /// is set, writers merge what they make due themselves.
    merger: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Set by whoever makes this database's checkpoints when they are
    /// due, and called when one may have become due where none could
    /// before, or has become due at once: the first commit since a
    /// checkpoint, the commit that takes the log past the size one is
    /// made at, and something the archive refused. Between those there
    /// is nothing to look for, and whoever looks may sleep.
    stirrer: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    /// Held while segments are merged beside the writers: one merge at
    /// a time, and none once the database is retired.
    merging: Mutex<()>,
    /// Held while columns are made (`make_columns`): by one thread at a
    /// time, and by none once the database is retired.
    #[cfg(feature = "cluster")]
    making: Mutex<()>,
    /// Merges made beside the writers and put in place; and merges
    /// dropped, because the segments they read had changed meanwhile.
    pub merges_beside: AtomicU64,
    pub merges_dropped: AtomicU64,
    archiving: Option<Archiving>,
    /// A time no commit in the data file's checkpoint was made after,
    /// and none in the log since before: what a base taken of that
    /// checkpoint says of itself.
    moment: AtomicI64,
    /// When the first commit since the last checkpoint was made.
    first_commit: Mutex<Instant>,
    /// When something was last refused the archive, and how long after
    /// that a checkpoint is due for trying again: see `settle_logs`.
    archive_failed: Mutex<Option<(Instant, Duration)>>,
    /// The data file as a cache of its pages in the archive, where the
    /// archive is given each checkpoint's pages.
    #[cfg(feature = "cluster")]
    cached: std::sync::OnceLock<Arc<crate::cached::Cached>>,
    /// Whether the archive is next given a base and not a layer: it is
    /// not known to hold every page of the last checkpoint.
    #[cfg(feature = "cluster")]
    base_due: AtomicBool,
    /// Asked before anything is removed from the archive: see
    /// `tidy_archive_if`.
    #[cfg(feature = "cluster")]
    tidies: std::sync::OnceLock<Tidies>,
    /// Set while nothing is to be removed from the archive whatever
    /// `tidies` says: see `keep_archive`.
    #[cfg(feature = "cluster")]
    keeping: AtomicBool,
}

pub(crate) fn data_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.db"))
}

/// How long after the archive refused a file it is offered again, unless
/// `Options::archive_retry` says otherwise.
const ARCHIVE_RETRY: Duration = Duration::from_secs(5);
/// How long after a base was refused for the data file's damage the file
/// is read through again, unless `Options::damaged_retry` says otherwise.
const DAMAGED_RETRY: Duration = Duration::from_secs(3600);

/// Ends the name a data file is made under, before it is whole.
pub const CREATING: &str = "--creating";

pub fn random_uuid() -> [u8; 16] {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok();
    if !filled {
        let mut rng = crate::vfs::Rng::new(now_micros() as u64 ^ (&bytes as *const _ as u64));
        bytes[..8].copy_from_slice(&rng.next().to_le_bytes());
        bytes[8..].copy_from_slice(&rng.next().to_le_bytes());
    }
    bytes
}

/// Called with a commit's fate, once, by whichever thread learns it.
pub type Done = Box<dyn FnOnce(std::result::Result<(), DbError>) + Send>;

struct Waiters {
    list: Vec<(u64, Done)>,
    /// Whether someone has taken on syncing the log for them.
    syncing: bool,
}

/// A commit that is in the log, though perhaps not yet on disk. Readers
/// cannot see it, and its owner must not be told of it, until `wait`
/// returns or `Database::when_durable` calls back.
#[must_use]
pub struct Committed {
    db: Arc<Database>,
    version: u64,
}

impl Committed {
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Blocks until the commit is on disk and visible to every reader.
    pub fn wait(self) -> Result<()> {
        let synced = self.db.fatal(self.db.wal.sync_to(self.version))?;
        self.db.publish_up_to(synced);
        // Synced into a file that was deleted meanwhile is not durable.
        self.db.check_failed()
    }
}

/// Held across the steps of a commit or a checkpoint between which the
/// files and what the database holds in memory say different things. A
/// panic that passes through stops the database, as an error from the
/// disk there does (`Database::fatal`): the files are what was written,
/// and a restart decides from them what was committed.
///
/// Without this, a panic under a commit whose record has reached the log
/// would leave a database that goes on from the version before: the next
/// commit is then logged after a record its version does not hold, and
/// the log no longer says what any client was told. Where the two
/// records cannot both apply (the same row inserted twice, by a client
/// that tried again), no start can replay it.
struct Critical<'a> {
    db: &'a Database,
    what: &'static str,
    /// Whether the thread was panicking already when this began: then
    /// what ends it is no panic of these steps.
    unwinding: bool,
}

impl<'a> Critical<'a> {
    fn new(db: &'a Database, what: &'static str) -> Critical<'a> {
        Critical { db, what, unwinding: std::thread::panicking() }
    }
}

impl Drop for Critical<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() && !self.unwinding && !self.db.failed.swap(true, Ordering::Relaxed) {
            eprintln!(
                "database: {:?}: a panic inside {}: the database takes no more writes until the server is restarted, and then holds every commit that was acknowledged",
                self.db.name, self.what
            );
        }
    }
}

/// Takes a lock whatever a panic has made of it. The locks taken so are
/// held across a checkpoint, and a panic there has stopped the database
/// (`Critical`): what is asked of it afterwards (its statistics, another
/// checkpoint, its removal) is then answered or refused as of a database
/// that has stopped, and does not panic in its turn.
fn held<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct WriteGuard(Arc<Database>);

impl Drop for WriteGuard {
    fn drop(&mut self) {
        let mut writing = self.0.writing.lock().unwrap();
        writing.0 = false;
        // Waking is a call into the kernel: only when someone waits,
        // which between writers that queue for their turn is seldom.
        if writing.1 > 0 {
            self.0.write_free.notify_one();
        }
    }
}

impl Database {
    /// Makes a new, empty database in `dir`.
    pub fn create(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, cache: Arc<PageCache>, store_id: u32, options: Options) -> Result<Arc<Database>> {
        let path = data_path(dir, name);
        if vfs.exists(&path) {
            return Err(Error::db(ErrorCode::AlreadyExists, format!("database {name:?} already exists")));
        }
        let uuid = random_uuid();
        // Log files left by an earlier database of this name are not ours.
        wal::remove_all_logs(&*vfs, dir, name)?;
        // The data file is made under another name and given its own
        // only when it is whole and on disk. A process killed before
        // that leaves a file the next start sweeps away; under its own
        // name, a file without a header would be a database that cannot
        // be opened, and a server that cannot start.
        let making = dir.join(format!("{name}{CREATING}.db"));
        if vfs.exists(&making) {
            vfs.remove(&making)?;
        }
        let file = vfs.open(&making, true)?;
        #[cfg(feature = "cluster")]
        let (file, cached) = Self::cached(&*vfs, dir, name, file, &options, true, None)?;
        #[cfg(feature = "cluster")]
        let page_cache = cache.clone();
        let store = Arc::new(Store::create(file, cache, store_id, uuid, options.limits)?);
        #[cfg(feature = "cluster")]
        Self::keep_columns(&store, &vfs, dir, name, page_cache, &options, None);
        let mut wal = Wal::create(vfs.clone(), dir, name, uuid, 1, 0, options.sync)?;
        if options.archive.is_some() {
            wal = wal.stamping(0);
        }
        vfs.rename(&making, &path)?;
        vfs.sync_dir(dir)?;
        let catalog = Catalog { next_table_id: 1, ..Catalog::default() };
        let db = Self::assemble(vfs, dir, name, store, wal, 0, catalog, options);
        #[cfg(feature = "cluster")]
        db.keep_cached(cached)?;
        // The archive begins with the database: a base of it empty.
        db.moment.store(db.wal.moment(), Ordering::Relaxed);
        db.fatal(db.settle_logs(1, false))?;
        Ok(db)
    }

    /// Opens a database, replaying whatever its log holds beyond the
    /// last checkpoint.
    pub fn open(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, cache: Arc<PageCache>, store_id: u32, options: Options) -> Result<Arc<Database>> {
        Self::open_with(vfs, dir, name, cache, store_id, options, None)
    }

    /// `open`, of a database just taken up from the archive
    /// (`Engine::take_up`), with its history's pages as they were just
    /// opened there: they are not opened again. Nor is the archive read
    /// for what it holds of the history's log before the first request
    /// is answered: there is no log file here to give it, and what it
    /// holds is read when the engine's checkpoints first look at the
    /// database. In an object store each is a request.
    #[cfg(feature = "cluster")]
    pub(crate) fn open_taken_up(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, cache: Arc<PageCache>, store_id: u32, options: Options, pages: Arc<crate::layer::Pages>) -> Result<Arc<Database>> {
        Self::open_with(vfs, dir, name, cache, store_id, options, Some(pages))
    }

    // Inlined into `open`, so that a build without `cluster` is what it
    // was before there was a second way in.
    #[cfg_attr(not(feature = "cluster"), inline(always))]
    fn open_with(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, cache: Arc<PageCache>, store_id: u32, options: Options, #[cfg(feature = "cluster")] opened: Option<Arc<crate::layer::Pages>>, #[cfg(not(feature = "cluster"))] _opened: Option<()>) -> Result<Arc<Database>> {
        let file = vfs.open(&data_path(dir, name), false)?;
        #[cfg(feature = "cluster")]
        let taken_up = opened.is_some();
        #[cfg(feature = "cluster")]
        let (file, cached) = Self::cached(&*vfs, dir, name, file, &options, false, opened)?;
        #[cfg(feature = "cluster")]
        let page_cache = cache.clone();
        let (store, meta, catalog_bytes, unchecked) = Store::open(file, cache, store_id, options.limits)?;
        let store = Arc::new(store);
        // Before the log is replayed, which writes pages.
        #[cfg(feature = "cluster")]
        Self::keep_columns(&store, &vfs, dir, name, page_cache, &options, cached.as_ref().filter(|cached| cached.layered() == Some(meta.wal_gen)));
        if let Some(copy) = unchecked {
            // Not an error for a file this build checkpointed last: the
            // other copy is the same checkpoint, or the one before with
            // its log. For a file an earlier build did, the other copy
            // may be a checkpoint whose log is gone (`Store::open`), and
            // this line is then all that marks it. Either way a disk
            // that damaged this page may have damaged others, and
            // nothing else says so until they are read.
            eprintln!(
                "database: {name:?}: the {} copy of the data file's header did not check and was written again from the other: a stop in the middle of a checkpoint leaves it so, and so does a damaged disk (`database check` reads every page). If a build from before both copies were written alike last checkpointed this file, the other copy may be an older checkpoint than the one that was damaged: compare the database with its archive or a dump",
                ["first", "second"][copy]
            );
        }
        let catalog = Catalog::decode(&catalog_bytes)?;
        // Log files from before the checkpoint were only not yet deleted,
        // or, with an archive, not yet copied there: those are kept, and
        // are no part of recovery.
        #[cfg(not(feature = "cluster"))]
        let kept = options.archive.is_some();
        #[cfg(feature = "cluster")]
        let kept = options.archive.is_some() && !options.archive_read_only;
        if !kept {
            wal::remove_logs(&*vfs, dir, name, |g| g < meta.wal_gen)?;
        }
        let generations: Vec<u64> = wal::list_logs(&*vfs, dir, name)?.into_iter().filter(|g| *g >= meta.wal_gen).collect();

        let mut tx = Tx::new(Writer::new(store.clone()), catalog, now_micros());
        tx.logging = false;
        let mut changed = false;
        // Tables that need not survive a restart start empty.
        let volatile: Vec<String> = tx.catalog.tables.values().filter(|t| t.volatile && (t.rows > 0 || t.root != 0)).map(|t| t.name.clone()).collect();
        for table in volatile {
            tx.truncate(&table)?;
            changed = true;
        }
        // A log file is synced whole before the next is begun, so only
        // the newest can end in a torn record, or short of where its
        // records ended when the next was begun, which the next one
        // says. Records in a file after one that did mean commits were
        // lost in between, and applying the later ones without them
        // would give a database that never existed.
        let gap = |damaged: u64| Error::corrupt(format!("log file {damaged} of database {name:?} is damaged before its end, and commits were made after it"));
        let mut torn: Option<u64> = None;
        // The file before: its generation, and where its records ended
        // if it held any.
        let mut before: Option<(u64, u64)> = None;
        // The newest time a record says its commit was made.
        let mut stamped = 0i64;
        // Where the newest file's records end, if it ends in something
        // that is not one.
        let mut tail: Option<(u64, u64)> = None;
        for generation in &generations {
            let mut records = 0u64;
            let read = wal::replay(&*vfs, dir, name, &meta.uuid, *generation, &mut |record| {
                if let Some(damaged) = torn {
                    return Err(gap(damaged));
                }
                records += 1;
                changed = true;
                stamped = stamped.max(record.time.unwrap_or(0));
                // A record applied once when it was committed. If it does
                // not apply now, the data file is not the one it was
                // logged against: a disk lost pages it said were synced.
                tx.replay(record.changes).map_err(|e| match e {
                    Error::Io(_) | Error::Corrupt(_) => e,
                    other => Error::corrupt(format!("log file {generation} of database {name:?} does not apply to its data file: {other}")),
                })
            })?;
            if read.after > 0 {
                let whole = match before {
                    Some((it, ended)) if it + 1 == *generation => ended == read.after,
                    // Not there: removed, if the checkpoint covers it.
                    _ => *generation <= meta.wal_gen,
                };
                if !whole {
                    if records > 0 {
                        return Err(gap(generation - 1));
                    }
                    torn.get_or_insert(generation - 1);
                }
            }
            if read.end == wal::End::Torn {
                torn.get_or_insert(*generation);
                tail = Some((*generation, read.at));
            }
            before = Some((*generation, if records > 0 { read.at } else { 0 }));
        }
        if let Some((generation, at)) = tail {
            // The log ends in something that is not a record, and what
            // follows it is let go of: the tail of a stop, which nobody
            // was told of. A record the disk damaged after it was synced
            // reads the same, and the commits after it are then let go
            // of with it. Nothing in the file tells the two apart, so
            // the start is not refused; but it is said, with how much
            // lies beyond, which for a torn write is little.
            // What lies beyond was not read by the replay and is about
            // to go: if it cannot be read now, it is only not counted.
            let beyond = match wal::beyond(&*vfs, dir, name, generation, at) {
                Ok((left, written)) => format!("the {left} bytes after that, {written} of them written to,"),
                Err(_) => "what follows it".to_string(),
            };
            eprintln!(
                "database: {name:?}: log file {generation} ends at byte {at} with something that is not a whole record, and {beyond} are taken for the tail a stop tore: no commit in them was acknowledged, unless the disk has damaged a record since it was synced"
            );
        }
        let mut version = meta.version;
        let Tx { writer, catalog, .. } = tx;
        if changed {
            version += 1;
            writer.commit(version)?;
            store.publish(version);
        } else {
            writer.rollback();
        }
        let next_generation = generations.last().map_or(meta.wal_gen, |g| g + 1).max(meta.wal_gen);
        let previous = before.filter(|(it, _)| it + 1 == next_generation).map_or(0, |(_, ended)| ended);
        let mut wal = Wal::create_after(vfs.clone(), dir, name, meta.uuid, next_generation, version, options.sync, previous)?;
        if options.archive.is_some() {
            wal = wal.stamping(stamped);
        }
        let db = Self::assemble(vfs.clone(), dir, name, store, wal, version, catalog, options);
        #[cfg(feature = "cluster")]
        {
            // A file with every page here, whose last checkpoint the
            // archive is not known to hold the pages of: it is given
            // all of them, as a base.
            let behind = cached.as_ref().is_some_and(|cached| !cached.is_sparse() && cached.layered() != Some(meta.wal_gen));
            db.base_due.store(behind, Ordering::Relaxed);
            if let Some(cached) = cached.as_ref().filter(|_| behind) {
                cached.keep_all();
            }
            db.keep_cached(cached)?;
        }
        db.moment.store(db.wal.moment(), Ordering::Relaxed);
        if changed {
            // Put what was replayed into the data file now, so the log
            // it came from can go.
            let latest = db.latest.lock().unwrap().clone();
            let capture = db.store.capture(version, &latest.catalog.encode(), next_generation)?;
            db.store.write_checkpoint(capture)?;
        }
        // A base is every page of the file, and takes as long to give
        // the archive as the file is large: the first checkpoint gives
        // it, as soon as the checkpointer looks, while the database is
        // served. The log stays here until the archive has it.
        #[cfg(feature = "cluster")]
        if db.base_due.load(Ordering::Relaxed) || taken_up {
            *held(&db.archive_failed) = Some((Instant::now(), Duration::ZERO));
            return Ok(db);
        }
        db.settle_logs(next_generation, false)?;
        Ok(db)
    }

    /// Has columns kept of a store's tables, where that is asked for.
    /// `known`: the data file as the cache of the archive's pages, if
    /// its last checkpoint is the one whose pages the archive holds:
    /// the columns the archive keeps of those are then of this file's.
    #[cfg(feature = "cluster")]
    fn keep_columns(store: &Store, vfs: &Arc<dyn Vfs>, dir: &Path, name: &str, cache: Arc<PageCache>, options: &Options, known: Option<&Arc<crate::cached::Cached>>) {
        if !options.columns || options.archive_read_only {
            return;
        }
        let home = options.archive.clone().filter(|_| options.layers.is_some()).map(|archive| (archive, archive::history_name(name, &store.meta().uuid)));
        let unread = known.filter(|_| home.is_some()).map(|cached| -> Box<dyn Fn() -> Result<Option<Arc<crate::layer::Pages>>> + Send + Sync> {
            let cached = cached.clone();
            Box::new(move || Ok(Some(cached.archive_pages()?)))
        });
        let columns = crate::columns::Columns::new(vfs.clone(), dir.join(format!("{name}.columns")), cache, store.id(), options.layers.clone(), home, unread);
        store.keep_columns(Arc::new(columns));
    }

    /// Has `ask` called when a scan has found leaves that columns are to
    /// be made of, for whoever calls `make_columns` then. Once, for as
    /// long as the database is open.
    #[cfg(feature = "cluster")]
    pub fn make_columns_with(&self, ask: Box<dyn Fn() + Send + Sync>) {
        if let Some(columns) = self.store.kept_columns() {
            columns.ask_with(ask);
        }
    }

    /// Makes columns of the leaves that scans have found due, and gives
    /// them to the archive: `columns.rs`. Whether any were made. An
    /// error is this server's disk's, or the archive's, and stops
    /// nothing but this: the rows are read as before. Asked by `stop`
    /// between one segment and the next whether to end.
    #[cfg(feature = "cluster")]
    pub fn make_columns(self: &Arc<Self>, stop: &dyn Fn() -> bool) -> Result<bool> {
        let Some(columns) = self.store.kept_columns() else { return Ok(false) };
        let _one = held(&self.making);
        // Gives way to a move, which ends the database here.
        let stop = || stop() || self.has_failed() || self.held.load(Ordering::Relaxed);
        let mut any = false;
        for table in columns.wanting() {
            // A version is held for as long as some are made, and not
            // for all of a large table.
            loop {
                if stop() {
                    return Ok(any);
                }
                let txn = self.begin_read();
                let Some(table) = txn.snapshot.catalog.tables.values().find(|known| known.id == table) else {
                    columns.forget_table(table);
                    break;
                };
                let made = columns.make(&self.store, table, &stop)?;
                drop(txn);
                any |= made;
                // Also what the archive refused the last time.
                if columns.put_files(false, &stop)? {
                    let _one = held(&self.checkpointing);
                    // Of the checkpoint the archive's pages are of, and
                    // only while that is this file's last.
                    if !stop() && self.cached.get().is_some_and(|cached| cached.layered() == Some(self.store.meta().wal_gen)) {
                        columns.put_map(0, &|| self.may_tidy())?;
                    }
                }
                if !made {
                    break;
                }
            }
        }
        Ok(any)
    }

    /// What is kept of its columns.
    #[cfg(feature = "cluster")]
    pub fn columns_kept(&self) -> Option<crate::columns::Kept> {
        self.store.kept_columns().map(|columns| columns.kept())
    }

    /// The data file as the store is given it: itself, or where the
    /// archive is given each checkpoint's pages, a cache of them
    /// (`cached.rs`). One with pages missing, whose last checkpoint the
    /// archive is not known to hold, is first emptied and given the log
    /// files the archive has from its newest pages on: it is then
    /// opened as of those, and recovery brings it to its last commit.
    ///
    /// One that is being built from the archive (`archive_read_only`)
    /// reads a history that is not its own, as of the checkpoint it was
    /// begun with and no later one: the server that had the history
    /// may be adding to it still, and a page read from a checkpoint it
    /// wrote meanwhile, among pages of the one before, is a page of
    /// another moment than theirs.
    #[cfg(feature = "cluster")]
    fn cached(vfs: &dyn Vfs, dir: &Path, name: &str, file: Arc<dyn crate::vfs::File>, options: &Options, new: bool, opened: Option<Arc<crate::layer::Pages>>) -> Result<(Arc<dyn crate::vfs::File>, Option<Arc<crate::cached::Cached>>)> {
        use crate::cached::{side_path, Cached};
        let (Some(archive), Some(budget)) = (&options.archive, &options.layers) else { return Ok((file, None)) };
        if new && vfs.exists(&side_path(dir, name)) {
            vfs.remove(&side_path(dir, name))?;
        }
        let cached = Cached::open(vfs, dir, name, file, budget.clone())?;
        if cached.is_sparse() {
            let history = cached.history().ok_or_else(|| Error::corrupt(format!("the data file of database {name:?} keeps only some of its pages, and {name}.pages, which says where the others are, does not read as one. Move {name}.db, {name}.pages and every {name}.wal-* out of {} and keep them: the server then starts without the database, and `database attach {name} --force` has it as the archive does, without what was committed since the archive was last given its log", dir.display())))?;
            let (from, of) = (archive.clone(), history.clone());
            let upto = cached.layered().filter(|_| options.archive_read_only);
            let source: crate::cached::Source = Box::new(move || crate::layer::Pages::open(&from, &of, upto));
            match opened {
                Some(pages) => cached.read_from_opened(source, pages),
                None => cached.read_from(source),
            }
            let whole = cached.layered().is_some() && crate::store::Store::peek(&*cached).is_ok_and(|meta| cached.layered() == Some(meta.wal_gen));
            if !whole {
                let pages = crate::layer::Pages::open(archive, &history, upto)?.ok_or_else(|| Error::corrupt(format!("the data file of database {name:?} keeps only some of its pages, and the archive holds none of {history}")))?;
                eprintln!("database: {name:?}: the archive does not hold the pages of this server's last checkpoint of it: its pages are read again from {history} as of log file {}, and the log since is applied", pages.generation);
                cached.forget_all(u64::from(pages.pages))?;
                // The log from there on: what this server still has of
                // it, and before that what the archive took.
                let (_, uuid) = archive::parse_history(&history).ok_or_else(|| Error::corrupt(format!("{history:?} is not a history's name")))?;
                let local = wal::list_logs(vfs, dir, name)?;
                let listing = archive.list(&history)?;
                let mut generation = pages.generation;
                // Each has its name only once it is whole and on disk: a
                // server that stops here does this again, and finds some
                // of them here and others not.
                let copy = wal::wal_path(dir, &format!("{name}{}", crate::engine::RESTORING), 0);
                while local.contains(&generation) || listing.logs.binary_search(&generation).is_ok() {
                    if local.contains(&generation) {
                        generation += 1;
                        continue;
                    }
                    let read = archive.read_log(&history, &uuid, generation, &mut |_| Ok(()))?;
                    let log = vfs.open(&copy, true)?;
                    log.set_len(0)?;
                    archive.copy_log(&history, generation, read.at.max(wal::FIRST_RECORD), &*log)?;
                    log.sync()?;
                    drop(log);
                    vfs.rename(&copy, &wal::wal_path(dir, name, generation))?;
                    generation += 1;
                }
                // A file that is nowhere, with a later one after it, held
                // commits that would be passed over.
                if let Some(later) = local.iter().chain(&listing.logs).filter(|later| **later > generation).min() {
                    return Err(Error::corrupt(format!("the data file of database {name:?} is to be filled again from {history}, and log file {generation} of it is neither here nor in the archive, where log file {later} follows it")));
                }
                wal::remove_logs(vfs, dir, name, |g| g < pages.generation)?;
                vfs.sync_dir(dir)?;
                cached.set_layered(pages.generation)?;
            }
        }
        Ok((cached.clone(), Some(cached)))
    }

    /// Keeps the cache the data file is, and tells it its history.
    #[cfg(feature = "cluster")]
    fn keep_cached(&self, cached: Option<Arc<crate::cached::Cached>>) -> Result<()> {
        let Some(cached) = cached else { return Ok(()) };
        // One that is being built from the archive reads the history it
        // is built from, as it was told when it was opened.
        if let Some(archiving) = &self.archiving {
            let (from, of) = (archiving.archive.clone(), archiving.history.clone());
            let source: crate::cached::Source = Box::new(move || crate::layer::Pages::open(&from, &of, None));
            if cached.history().as_deref() == Some(archiving.history.as_str()) {
                // What was opened of this history to open the database
                // is what that gives, and is kept: in an object store
                // each of its layers is a request every time.
                cached.read_on_from(source);
            } else {
                cached.set_history(&archiving.history)?;
                cached.read_from(source);
            }
        }
        let _ = self.cached.set(cached);
        Ok(())
    }

    /// The pages written to the data file since the archive last took
    /// any, for whoever is about to write them there itself.
    #[cfg(feature = "cluster")]
    pub(crate) fn changed_pages(&self) -> Vec<crate::page::PageId> {
        self.cached.get().map(|cached| cached.changed(crate::page::PageId::MAX)).unwrap_or_default()
    }

    /// What the data file's last checkpoint left in its header.
    #[cfg(feature = "cluster")]
    pub(crate) fn checkpointed(&self) -> crate::store::Meta {
        self.store.meta()
    }

    /// Has the log kept elsewhere as well as on this disk: see
    /// `Wal::keep_elsewhere`.
    #[cfg(feature = "cluster")]
    pub fn keep_log_elsewhere(&self, keep: wal::Kept) {
        self.wal.keep_elsewhere(keep);
    }

    /// Has `ask` asked before anything of this database's history is
    /// removed from the archive, and nothing removed when it says no.
    ///
    /// A history whose log is kept on other servers may be carried on
    /// by one of them at any moment (`Engine::take_up_with`), and what
    /// carries it on reads the files the archive held when it began.
    /// What this server removes is always something a file it wrote
    /// earlier holds too: so if it is still the one server the
    /// database is given to after that file was written, whoever
    /// carries the history on later finds that file, and reads it and
    /// not what goes. Once, for as long as the database is open.
    /// While `keep` is set, removes nothing from the archive, whoever
    /// would allow it: for a database that is made into others from
    /// what the archive holds of one of its checkpoints (a shard split,
    /// a database made sharded), which read those files for a while.
    #[cfg(feature = "cluster")]
    pub fn keep_archive(&self, keep: bool) {
        self.keeping.store(keep, Ordering::Relaxed);
    }

    #[cfg(feature = "cluster")]
    pub fn tidy_archive_if(&self, ask: Tidies) {
        let _ = self.tidies.set(ask);
    }

    #[cfg(feature = "cluster")]
    fn may_tidy(&self) -> bool {
        !self.keeping.load(Ordering::Relaxed) && self.tidies.get().is_none_or(|ask| ask())
    }

    /// Whether a commit waits for another server as well as this disk.
    #[cfg(feature = "cluster")]
    pub fn log_is_kept_elsewhere(&self) -> bool {
        self.wal.is_kept_elsewhere()
    }

    /// Where the log's records end now. Waits for a checkpoint that is
    /// beginning the next file, which waits for the servers that keep
    /// the log (`Wal::rotate`): not for whoever sends it to them.
    #[cfg(feature = "cluster")]
    pub fn log_kept(&self) -> (u64, u64) {
        self.wal.position()
    }

    /// The newest checkpoint whose pages the archive is known to hold,
    /// by the log file after it. Waits for nothing.
    #[cfg(feature = "cluster")]
    pub fn log_layered(&self) -> Option<u64> {
        self.cached.get().and_then(|cached| cached.layered())
    }

    /// The pages of the data file that are on this server's disk, those
    /// read from the archive and those let go, where it keeps only some.
    #[cfg(feature = "cluster")]
    pub fn cached_pages(&self) -> Option<(u64, u64, u64)> {
        self.cached.get().map(|cached| cached.counts())
    }

    #[allow(clippy::too_many_arguments)]
    fn assemble(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, store: Arc<Store>, wal: Wal, version: u64, catalog: Catalog, options: Options) -> Arc<Database> {
        let snapshot = Arc::new(Snapshot { version, catalog: Arc::new(catalog) });
        let archiving = options.archive.clone().map(|archive| Archiving { history: archive::history_name(name, &store.meta().uuid), archive, progress: Mutex::new(Progress::default()) });
        #[cfg(feature = "cluster")]
        let archiving = archiving.filter(|_| !options.archive_read_only);
        Arc::new(Database {
            name: name.to_string(),
            dir: dir.to_path_buf(),
            vfs,
            store,
            wal,
            writing: Mutex::new((false, 0)),
            write_free: Condvar::new(),
            latest: Mutex::new(snapshot.clone()),
            published_version: AtomicU64::new(snapshot.version),
            published: Mutex::new(snapshot),
            pending: Mutex::new(VecDeque::new()),
            waiters: Mutex::new(Waiters { list: Vec::new(), syncing: false }),
            checkpointing: Mutex::new(()),
            failed: AtomicBool::new(false),
            #[cfg(feature = "cluster")]
            held: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            options,
            last_commit: Mutex::new(Instant::now()),
            commits_since_checkpoint: AtomicU64::new(0),
            commits: AtomicU64::new(0),
            merger: std::sync::OnceLock::new(),
            stirrer: std::sync::OnceLock::new(),
            merging: Mutex::new(()),
            #[cfg(feature = "cluster")]
            making: Mutex::new(()),
            merges_beside: AtomicU64::new(0),
            merges_dropped: AtomicU64::new(0),
            archiving,
            moment: AtomicI64::new(0),
            first_commit: Mutex::new(Instant::now()),
            archive_failed: Mutex::new(None),
            #[cfg(feature = "cluster")]
            cached: std::sync::OnceLock::new(),
            #[cfg(feature = "cluster")]
            base_due: AtomicBool::new(false),
            #[cfg(feature = "cluster")]
            tidies: std::sync::OnceLock::new(),
            #[cfg(feature = "cluster")]
            keeping: AtomicBool::new(false),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    fn check_failed(&self) -> Result<()> {
        if self.failed.load(Ordering::Relaxed) {
            return Err(Error::db(ErrorCode::Unavailable, format!("database {:?} is no longer available: it was dropped or replaced, or it stopped after a disk error", self.name)));
        }
        Ok(())
    }

    /// Marks the database failed if `result` is a disk error.
    fn fatal<T>(&self, result: Result<T>) -> Result<T> {
        if matches!(result, Err(Error::Io(_) | Error::Corrupt(_))) {
            self.failed.store(true, Ordering::Relaxed);
        }
        result
    }

    /// Refuses everything from now on: the database is being dropped or
    /// replaced.
    pub fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.failed.store(true, Ordering::Relaxed);
        // A checkpoint already under way ends by letting go of log files
        // by name: it must be done before the name can be given to another
        // database. None starts after this, the database having failed.
        drop(held(&self.checkpointing));
        // Likewise a merge beside the writers, which writes pages to the
        // data file: it gives up when it sees the database retired, and
        // must have, before the file can be another database's.
        drop(held(&self.merging));
        #[cfg(feature = "cluster")]
        drop(held(&self.making));
    }

    pub fn has_failed(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    /// Holds the database for a move to another server: from when this
    /// returns no write begins and no transaction commits, until
    /// `release`. It waits up to `wait` for the writer there is to end,
    /// and returns the newest committed version, which is the last there
    /// will be: once that is on disk, a dump holds every commit the
    /// database ever acknowledged. One holder at a time.
    #[cfg(feature = "cluster")]
    pub fn hold(self: &Arc<Self>, wait: Duration) -> Result<u64> {
        self.check_failed()?;
        let _guard = self.lock_writes(wait)?;
        self.check_failed()?;
        if self.held.swap(true, Ordering::Relaxed) {
            return Err(Error::db(ErrorCode::Unavailable, format!("database {:?} is already held for a move", self.name)));
        }
        Ok(self.latest.lock().unwrap().version)
    }

    /// Lets go of `hold`: writes are taken again.
    #[cfg(feature = "cluster")]
    pub fn release(&self) {
        self.held.store(false, Ordering::Relaxed);
    }

    /// Makes a checkpoint and says the log file that follows it, if the
    /// archive holds its pages: what a shard that is split is made from.
    #[cfg(feature = "cluster")]
    pub fn checkpoint_layered(self: &Arc<Self>) -> Result<Option<u64>> {
        self.checkpoint()?;
        let generation = self.checkpointed().wal_gen;
        Ok(self.cached.get().and_then(|cached| cached.layered()).filter(|layered| *layered == generation))
    }

    #[cfg(feature = "cluster")]
    pub fn is_held(&self) -> bool {
        self.held.load(Ordering::Relaxed)
    }

    /// Asked by a writer that has the write lock, which `hold` took to
    /// set this: so a writer that passes commits before the hold returns
    /// or not at all.
    #[cfg(feature = "cluster")]
    fn check_held(&self) -> Result<()> {
        if self.held.load(Ordering::Relaxed) {
            return Err(Error::db(ErrorCode::Unavailable, format!("database {:?} is being moved to another server and takes no writes: it takes them again if the move is given up, and is gone from this server once the move is done; reconnect", self.name)));
        }
        Ok(())
    }

    /// Without the feature nothing holds a database, and this is nothing.
    #[cfg(not(feature = "cluster"))]
    #[inline(always)]
    fn check_held(&self) -> Result<()> {
        Ok(())
    }

    /// Makes everything committed up to `version` durable and visible,
    /// on this thread: for a holder, whose dump or hand-over must hold
    /// the commits that were on their way to the disk when it took hold.
    #[cfg(feature = "cluster")]
    pub fn settle(&self, version: u64) -> Result<()> {
        let synced = self.fatal(self.wal.sync_to(version))?;
        self.publish_up_to(synced);
        Ok(())
    }

    /// Whether everything committed up to `version` is durable already:
    /// for a holder that may not wait for it (`settle`).
    #[cfg(feature = "cluster")]
    pub fn is_settled(&self, version: u64) -> bool {
        self.wal.synced_version() >= version
    }

    /// Whether the database was dropped or replaced: its name is then
    /// nobody's, or another database's. (One that stopped after a disk
    /// error has failed, and is still the database of its name.)
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn lock_writes(self: &Arc<Self>, wait: Duration) -> Result<WriteGuard> {
        let mut writing = self.writing.lock().unwrap();
        // The clock is read only by a writer that has to wait.
        let deadline = writing.0.then(|| Instant::now() + wait);
        while writing.0 {
            let deadline = deadline.expect("read when the lock was held");
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::db(ErrorCode::LockTimeout, format!("waited {wait:?} for the write lock of {:?}", self.name)));
            }
            writing.1 += 1;
            writing = self.write_free.wait_timeout(writing, left).unwrap().0;
            writing.1 -= 1;
        }
        writing.0 = true;
        Ok(WriteGuard(self.clone()))
    }

    /// Makes every pending version up to `version` visible to readers.
    fn publish_up_to(&self, version: u64) {
        let mut published = self.published.lock().unwrap();
        let mut pending = self.pending.lock().unwrap();
        while pending.front().is_some_and(|s| s.version <= version) {
            let snapshot = pending.pop_front().unwrap();
            if snapshot.version > published.version {
                // The version is here before the store has readers hold
                // it: a reader holds a version first and takes the
                // newest version there is after, and what it holds must
                // be no newer than what it reads (`begin_read`).
                let version = snapshot.version;
                *published = snapshot;
                self.published_version.store(version, Ordering::SeqCst);
                self.store.publish(version);
            }
        }
    }

    /// The newest durable version, as `published` holds it, without its
    /// lock where this thread read that very version last: every reader
    /// begins here, and a lock they all take is one they all wait for.
    ///
    /// What a thread keeps, and gives out, is a snapshot of its own
    /// making that names the same catalog: a reader takes a share in its
    /// snapshot and gives it back, and with one snapshot for all, each
    /// of those is a write to memory every reading thread writes to.
    fn published_now(&self) -> Arc<Snapshot> {
        thread_local! {
            /// The versions this thread read last, each with its
            /// database's store: of the few databases a thread serves.
            static SEEN: std::cell::RefCell<Vec<(u64, Arc<Snapshot>)>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        const KEPT: usize = 4;
        let (uid, version) = (self.store.uid(), self.published_version.load(Ordering::SeqCst));
        let seen = SEEN.try_with(|seen| {
            let mut seen = seen.borrow_mut();
            if let Some((_, snapshot)) = seen.iter().find(|(of, snapshot)| *of == uid && snapshot.version == version) {
                return snapshot.clone();
            }
            let snapshot = {
                let published = self.published.lock().unwrap();
                Arc::new(Snapshot { version: published.version, catalog: published.catalog.clone() })
            };
            seen.retain(|(of, _)| *of != uid);
            if seen.len() >= KEPT {
                seen.remove(0);
            }
            seen.push((uid, snapshot.clone()));
            snapshot
        });
        // A thread that is ending has let go of what it kept.
        seen.unwrap_or_else(|_| self.published.lock().unwrap().clone())
    }

    /// Writes the pages commits left in memory out to the data file, if
    /// more wait there than may (`Store::flush_dirty_if_many`). Whoever
    /// commits calls this once it has let go of what the next writer
    /// waits for: the write lock, and the server's turn, which a
    /// thousand pages written out held for 3 ms. A panic there leaves
    /// pages marked as being written that never will be, and their
    /// numbers never given out again: the database stops, as at a panic
    /// in a commit.
    pub fn write_out(&self) -> Result<()> {
        let _critical = Critical::new(self, "writing committed pages out");
        self.fatal(self.store.flush_dirty_if_many())
    }

    /// Whether `write_out` has pages to write. Most commits leave too
    /// few: a caller that would give up its thread for the writes asks
    /// first.
    pub fn has_pages_to_write_out(&self) -> bool {
        self.store.too_many_dirty()
    }

    /// Whether `index` of `table` is, in the newest version, a summary
    /// index: for `Explain` to say so.
    pub fn is_summary_index(&self, table: &str, index: &str) -> bool {
        let latest = self.latest.lock().unwrap().clone();
        latest.catalog.tables.get(table).and_then(|t| t.index(index).ok().map(|i| matches!(t.indexes[i].def.kind, database_protocol::schema::IndexKind::Summary { .. }))).unwrap_or(false)
    }

    /// The newest committed version, durable or not.
    pub fn latest_version(&self) -> u64 {
        self.latest.lock().unwrap().version
    }

    /// Whether `version` is on disk and visible to readers.
    pub fn is_published(&self, version: u64) -> bool {
        self.published.lock().unwrap().version >= version
    }

    /// Arranges for `done` to be called once everything up to `version`
    /// is on disk and visible to readers: at once if it already is.
    ///
    /// This is how a commit is awaited without holding a thread. Nothing
    /// syncs the log on its own, so when this returns true the caller
    /// has become the one to do it, and must call `sync_waiters`.
    pub fn when_durable(&self, version: u64, done: Done) -> bool {
        let mut waiters = self.waiters.lock().unwrap();
        if self.published.lock().unwrap().version >= version {
            drop(waiters);
            done(Ok(()));
            return false;
        }
        waiters.list.push((version, done));
        !std::mem::replace(&mut waiters.syncing, true)
    }

    /// Syncs the log and tells the waiters it covered, up to `rounds`
    /// times while some remain. Returns whether some still do: then the
    /// caller must call this again (from a thread that may block for
    /// long), for nobody else will.
    pub fn sync_waiters(&self, rounds: usize) -> bool {
        /// Whoever syncs for the waiters, should it panic under the
        /// sync. Nobody else will sync for them or tell them: they are
        /// let go of, which each takes for an outcome that was lost, and
        /// the database stops, since what that sync covered is on disk
        /// or is not and no later sync says which.
        struct Lead<'a>(&'a Database, bool);
        impl Drop for Lead<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() && !self.1 {
                    self.0.failed.store(true, Ordering::Relaxed);
                    let mut waiters = self.0.waiters.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    waiters.syncing = false;
                    let let_go = std::mem::take(&mut waiters.list);
                    drop(waiters);
                    drop(let_go);
                }
            }
        }
        let _lead = Lead(self, std::thread::panicking());
        for _ in 0..rounds {
            let target = {
                let mut waiters = self.waiters.lock().unwrap();
                match waiters.list.iter().map(|(version, _)| *version).max() {
                    Some(target) => target,
                    None => {
                        waiters.syncing = false;
                        return false;
                    }
                }
            };
            let outcome = self.fatal(self.wal.sync_to(target)).and_then(|synced| self.check_failed().map(|()| synced)).map_err(Error::into_db);
            // Published first, then told: a waiter that arrives between
            // the two finds its version published and is told at once.
            if let Ok(synced) = &outcome {
                self.publish_up_to(*synced);
            }
            let ready: Vec<(u64, Done)> = {
                let mut waiters = self.waiters.lock().unwrap();
                match &outcome {
                    Ok(synced) => {
                        let (ready, rest) = std::mem::take(&mut waiters.list).into_iter().partition(|(version, _)| version <= synced);
                        waiters.list = rest;
                        ready
                    }
                    Err(_) => std::mem::take(&mut waiters.list),
                }
            };
            for (_, done) in ready {
                done(outcome.clone().map(|_| ()));
            }
        }
        let mut waiters = self.waiters.lock().unwrap();
        if waiters.list.is_empty() {
            waiters.syncing = false;
        }
        waiters.syncing
    }

    /// Starts a transaction that reads the newest durable version.
    ///
    /// No lock is taken on the way, in a thread that reads again what it
    /// read last. The version is held first and looked up after: what is
    /// held is then the version read or an older one, which keeps as much
    /// (`store::Pin`).
    pub fn begin_read(self: &Arc<Self>) -> ReadTxn {
        let pinned = self.store.pin();
        let snapshot = self.published_now();
        debug_assert!(pinned.version() <= snapshot.version);
        ReadTxn { db: self.clone(), snapshot, pinned: Some(pinned), now: now_micros(), cost: Cost::default(), plan: self.options.plan, role: None }
    }

    /// Runs one query as a reading transaction of its own would, on the
    /// newest durable version, as `role` if one is named. Returns its
    /// rows and what it read.
    ///
    /// This is `begin_read` and `query_with` for a query that is all its
    /// transaction does, which is most of them: the database is lent for
    /// the query, where a transaction to be kept takes a share in it,
    /// and that share is one more write, per query, to memory that every
    /// thread which reads the database writes to.
    pub fn query_once(&self, role: Option<&str>, q: &Query, params: &[Value], deadline: Option<Instant>) -> (Result<RowSet>, Read) {
        struct Held<'a>(&'a Store, Option<crate::store::Pin>);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                if let Some(pin) = self.1.take() {
                    self.0.unpin(pin);
                }
            }
        }
        // As a reader begins: the hold first, then the version.
        let _held = Held(&self.store, Some(self.store.pin()));
        let snapshot = self.published_now();
        let role = role.map(|name| crate::catalog::role_in(&snapshot.catalog, name));
        let cost = Cost::default();
        let recent = Recent { store: &self.store };
        let ctx = Ctx { pages: &recent, catalog: &snapshot.catalog, now: now_micros(), deadline, tape: None, params, cost: &cost, plan: self.options.plan, role: role.as_deref(), #[cfg(feature = "cluster")] watch: None, #[cfg(feature = "cluster")] held: None, #[cfg(feature = "cluster")] given: &[] };
        let rows = exec::query(&ctx, q, &Scope::default());
        (rows, cost.take())
    }

    /// What the database keeps of its sharded database's order, as of
    /// its newest commit: the last entry it ran, and its votes on those
    /// not yet decided (`aside.rs`).
    #[cfg(feature = "cluster")]
    pub fn shard(&self) -> Arc<crate::aside::Shard> {
        self.latest.lock().unwrap().catalog.shard.clone()
    }

    /// Starts a transaction that may write, waiting up to `wait` for the
    /// write lock. `interactive` says the caller will see results before
    /// it commits: then everything it could read is made durable first.
    pub fn begin_write(self: &Arc<Self>, wait: Duration, interactive: bool) -> Result<WriteTxn> {
        self.check_failed()?;
        let guard = self.lock_writes(wait)?;
        self.check_failed()?;
        self.check_held()?;
        let base = self.latest.lock().unwrap().clone();
        if interactive {
            let synced = self.fatal(self.wal.sync_to(base.version))?;
            self.publish_up_to(synced);
        }
        let mut tx = Tx::new(self.writer(false), (*base.catalog).clone(), now_micros());
        tx.plan = self.options.plan;
        Ok(WriteTxn { db: self.clone(), tx: Some(tx), base: base.version, failed: false, savepoints: Vec::new(), guard: Some(guard), pinned: None, #[cfg(feature = "cluster")] aside: None })
    }

    /// A transaction's view of the pages, told who merges the full-text
    /// segments it leaves due.
    fn writer(&self, fork: bool) -> Writer {
        let mut writer = if fork { Writer::fork(self.store.clone()) } else { Writer::new(self.store.clone()) };
        writer.leave_beside(self.merger.get().is_some());
        writer
    }

    /// Leaves the merging of full-text segments to someone beside this
    /// database's writers: `wake` is called each time a commit leaves
    /// segments due, and whoever it wakes calls `merge_text_segments`
    /// until nothing is. Without this, and always while the log is
    /// replayed, a writer merges what it makes due before it goes on.
    pub fn merge_beside(&self, wake: Box<dyn Fn() + Send + Sync>) {
        let _ = self.merger.set(wake);
    }

    /// Merges the cheapest run of full-text segments that is due in some
    /// index, beside the writers, and puts the result in place. Returns
    /// whether there was anything to merge: the caller then asks again.
    ///
    /// The merge reads the newest committed version and writes a tree
    /// nothing refers to, as a fork writes. Then it takes the writer's
    /// place for a moment: if the segments it read are in the index as
    /// they were (see `fts::install`), the tree replaces them and that
    /// is committed, with nothing in the log; if not, the tree is
    /// dropped. `give_up` is asked now and then whether to stop.
    pub fn merge_text_segments(self: &Arc<Self>, give_up: &dyn Fn() -> bool) -> Result<bool> {
        let _one = held(&self.merging);
        self.check_failed()?;
        // A version is held as a reader holds one, and held before the
        // newest is looked up: no page of that version, nor of any made
        // since, is given out again while the merge reads.
        struct Held<'a>(&'a Store, Option<crate::store::Pin>);
        impl Drop for Held<'_> {
            fn drop(&mut self) {
                if let Some(pin) = self.1.take() {
                    self.0.unpin(pin);
                }
            }
        }
        let _held = Held(&self.store, Some(self.store.pin()));
        let read = self.latest.lock().unwrap().clone();
        let stop = || give_up() || self.has_failed();
        for table in read.catalog.tables.values() {
            for (i, index) in table.indexes.iter().enumerate() {
                if !matches!(index.def.kind, database_protocol::schema::IndexKind::FullText { .. }) {
                    continue;
                }
                let mut writer = Writer::fork(self.store.clone());
                let Some(merged) = self.fatal(crate::fts::merge_beside(&mut writer, table.index_roots[i], &stop))? else { continue };
                // Its pages go to the file now, where they will lie: the
                // commit below then has nothing to carry.
                self.fatal(writer.spill_all())?;
                // The write lock, waited for a little at a time: whoever
                // holds it may hold it long (an exclusive transaction),
                // and meanwhile the engine may be stopping or the
                // database being dropped, which wait for this merge.
                let guard = loop {
                    if stop() {
                        return Ok(false);
                    }
                    match self.lock_writes(Duration::from_millis(20)) {
                        Ok(guard) => break guard,
                        Err(Error::Db(e)) if e.code == ErrorCode::LockTimeout => continue,
                        Err(e) => return Err(e),
                    }
                };
                self.check_failed()?;
                let base = self.latest.lock().unwrap().clone();
                writer.attach();
                let mut tx = Tx::new(writer, (*base.catalog).clone(), now_micros());
                // The index as it is now: of the same table, by its
                // number, and defined as it was.
                let now = base.catalog.table_by_id(table.id).and_then(|now| Some((now, now.indexes.iter().position(|other| other.def == index.def)?)));
                let mut installed = false;
                if let Some((now, at)) = now {
                    if let Some(root) = self.fatal(crate::fts::install(&mut tx.writer, now.index_roots[at], &merged))? {
                        tx.set_index_root(&now.name, at, root)?;
                        installed = true;
                    }
                }
                if !installed {
                    // What it read has changed: its tree goes, with `tx`.
                    self.merges_dropped.fetch_add(1, Ordering::Relaxed);
                    return Ok(true);
                }
                let txn = WriteTxn { db: self.clone(), tx: Some(tx), base: base.version, failed: false, savepoints: Vec::new(), guard: Some(guard), pinned: None, #[cfg(feature = "cluster")] aside: None };
                let _ = txn.commit_start()?;
                self.write_out()?;
                self.merges_beside.fetch_add(1, Ordering::Relaxed);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Starts a transaction that may write but does not take the write
    /// lock: a fork of the newest durable version, which it holds as a
    /// reader does. It cannot commit as it is: see `WriteTxn::attach`.
    pub fn begin_fork(self: &Arc<Self>) -> Result<WriteTxn> {
        self.check_failed()?;
        // As a reader begins: the hold first, then the version.
        let pinned = self.store.pin();
        let base = self.published_now();
        let mut tx = Tx::new(self.writer(true), (*base.catalog).clone(), now_micros());
        tx.plan = self.options.plan;
        // Its owner will ask what each statement drew, to draw it again
        // if the fork has to be run a second time.
        tx.tape.record(true);
        Ok(WriteTxn {
            db: self.clone(),
            tx: Some(tx),
            base: base.version,
            failed: false,
            savepoints: Vec::new(),
            guard: None,
            pinned: Some(pinned),
            #[cfg(feature = "cluster")]
            aside: None,
        })
    }

    /// Has `stir` called whenever a checkpoint may have become due where
    /// none could before: see `stirrer`.
    pub fn stir_with(&self, stir: Box<dyn Fn() + Send + Sync>) {
        let _ = self.stirrer.set(stir);
    }

    fn stir(&self) {
        if let Some(stir) = self.stirrer.get() {
            stir();
        }
    }

    /// Whether a checkpoint can become due with the passing of time
    /// alone: something was committed since the last one, or the
    /// archive refused something that is to be offered it again. While
    /// neither holds, `checkpoint_due` stays false until this database
    /// stirs.
    pub fn checkpoint_pending(&self) -> bool {
        !self.has_failed() && (self.commits_since_checkpoint.load(Ordering::Relaxed) > 0 || held(&self.archive_failed).is_some())
    }

    /// Whether a checkpoint would do some good now.
    pub fn checkpoint_due(&self) -> bool {
        if self.has_failed() {
            return false;
        }
        // What the archive was refused is tried again now and then,
        // whether or not anything was committed since: a log file the
        // archive did not take soon, and a base that was not taken of a
        // damaged data file when the file is due to be read again.
        if held(&self.archive_failed).is_some_and(|(at, wait)| at.elapsed() > wait) {
            return true;
        }
        if self.commits_since_checkpoint.load(Ordering::Relaxed) == 0 {
            return false;
        }
        // A long log, or a quiet moment after some writes; or, with an
        // archive, commits that have waited their time to be copied.
        let waited = self.archiving.is_some() && !self.options.archive_every.is_zero() && self.first_commit.lock().unwrap().elapsed() > self.options.archive_every;
        waited || self.wal.size() > self.options.checkpoint_bytes || self.last_commit.lock().unwrap().elapsed() > Duration::from_secs(5)
    }

    /// Writes everything committed into the data file and drops the log
    /// that held it, or with an archive hands it there. Writers are held
    /// only while the new log file is started.
    ///
    /// With an archive, a checkpoint that was asked for closes the log
    /// file even if it holds nothing, so that the archive is then known
    /// to be whole up to this moment.
    pub fn checkpoint(self: &Arc<Self>) -> Result<()> {
        let _one = held(&self.checkpointing);
        self.checkpoint_held(false, true).map(|_| ())
    }

    /// `checkpoint`, as the engine makes one when it is due: with
    /// nothing committed since the last, the log file is left open.
    pub fn checkpoint_when_due(self: &Arc<Self>) -> Result<()> {
        let _one = held(&self.checkpointing);
        self.checkpoint_held(false, false).map(|_| ())
    }

    /// `checkpoint`, by whoever holds `checkpointing`. With `base`, a
    /// base is written to the archive whether or not it lacks one; with
    /// `close`, the log file is closed and handed to the archive though
    /// nothing was committed to it. Returns what the archive refused,
    /// if it refused something.
    fn checkpoint_held(self: &Arc<Self>, base: bool, close: bool) -> Result<Option<String>> {
        self.checkpoint_within(base, close, Duration::from_secs(3600))
    }

    /// `checkpoint_held`, waiting no longer than `wait` for the writer
    /// to let go.
    fn checkpoint_within(self: &Arc<Self>, base: bool, close: bool, wait: Duration) -> Result<Option<String>> {
        self.check_failed()?;
        let guard = self.lock_writes(wait)?;
        // A checkpoint half made is pages taken out of the set that
        // waits to be written, a header not yet switched, a log not yet
        // let go of: no state to make the next checkpoint from.
        let _critical = Critical::new(self, "a checkpoint");
        let latest = self.latest.lock().unwrap().clone();
        if latest.version == self.store.meta().version {
            // Nothing to write. With an archive there may still be log
            // files to hand it: the ones it refused before, and this
            // one, empty, for the time its seal will say.
            if self.archiving.is_none() {
                return Ok(None);
            }
            if close {
                self.fatal(self.wal.rotate())?;
                self.moment.store(self.wal.moment(), Ordering::Relaxed);
            }
            drop(guard);
            return self.fatal(self.settle_logs(self.wal.generation(), base));
        }
        let generation = self.fatal(self.wal.rotate())?;
        let moment = self.wal.moment();
        self.publish_up_to(latest.version);
        let capture = self.fatal(self.store.capture(latest.version, &latest.catalog.encode(), generation))?;
        self.commits_since_checkpoint.store(0, Ordering::Relaxed);
        drop(guard);
        self.fatal(self.store.write_checkpoint(capture))?;
        self.moment.store(moment, Ordering::Relaxed);
        self.fatal(self.settle_logs(generation, base))
    }

    /// Lets go of the log files before `generation`, which a checkpoint
    /// has passed: removes them, or with an archive copies each there
    /// and removes it when the copy is whole. The caller holds
    /// `checkpointing`, or is the only one to know of the database yet.
    ///
    /// An error is the data directory's. What the archive refuses is
    /// not one: the files it refused stay, the reason is kept for
    /// `stats` and returned, and the next checkpoint tries again.
    fn settle_logs(&self, generation: u64, base: bool) -> Result<Option<String>> {
        let Some(archiving) = &self.archiving else {
            wal::let_go_before(&*self.vfs, &self.dir, &self.name, generation)?;
            return Ok(None);
        };
        let mut progress = held(&archiving.progress);
        let refused = self.archive_logs(archiving, &mut progress, generation, base)?;
        let now_failing = refused.is_some();
        if now_failing != progress.error.is_some() || (now_failing && progress.error != refused) {
            match &refused {
                // The archive is not what refused here, and has the log.
                Some(why) if progress.damaged.as_ref().is_some_and(|(_, damage)| damage == why) => eprintln!("database: archive: {why}. Nothing the archive holds of {} is removed while that is so: a base from before the damage, with the log since, restores the database (`database recover`)", archiving.history),
                Some(why) => eprintln!("database: archive: {} of database {:?} is not in the archive, and its log files are kept until it is: {why}", archiving.history, self.name),
                None => eprintln!("database: archive: {} of database {:?} is in the archive again", archiving.history, self.name),
            }
        }
        progress.error = refused.clone();
        // When to try again by itself, with nothing committed. An
        // archive that refused may take what it is offered at any
        // moment, and is offered it again soon. Not so where the archive
        // has every log file and all that is refused is a base, by this
        // server, of a data file it found damaged: until the file is
        // read again (`put_base`) the answer is the one it remembers,
        // and a checkpoint made for it would hold writers off and look
        // at the archive to learn nothing. That one waits for the file's
        // next reading, counted from when the damage was found.
        *held(&self.archive_failed) = refused.as_ref().map(|why| match &progress.damaged {
            Some((found, damage)) if damage == why && progress.chain == Chain::Next(generation) => (*found, self.options.damaged_retry),
            _ => (Instant::now(), self.options.archive_retry),
        });
        if refused.is_some() {
            // To be offered again in a while: whoever makes the
            // checkpoints must be awake to see the while pass.
            self.stir();
        }
        Ok(refused)
    }

    fn archive_logs(&self, archiving: &Archiving, progress: &mut Progress, generation: u64, base: bool) -> Result<Option<String>> {
        let (archive, history) = (&archiving.archive, archiving.history.as_str());
        let uuid = self.store.meta().uuid;
        let said = |e: Error| e.to_string();
        let mut locals: Vec<u64> = wal::list_logs(&*self.vfs, &self.dir, &self.name)?.into_iter().filter(|g| *g < generation).collect();
        progress.kept = locals.len();
        if progress.base.is_some_and(|base| !archive.has_base(history, base)) {
            // The base the log files follow is not where it was: the
            // archive was emptied, or is not there at all just now.
            // Reading it again tells which.
            progress.chain = Chain::Unknown;
            progress.known = None;
        }
        if progress.chain == Chain::Unknown {
            // What the archive holds decides what it still needs. Until
            // it can be read, nothing is removed.
            match archive.list(history) {
                // No further than this server has itself seen the
                // archive take: a directory may show a file whose sync
                // failed, and a power cut would take that one back.
                Ok(listing) => {
                    progress.base = listing.bases.last().copied();
                    // A base that does not say when it was taken is
                    // taken for an old one: a new one follows it.
                    progress.base_time = progress.base.and_then(|base| archive.base(history, base).ok()).map_or(0, |base| base.time);
                    // A history that carries on another's pages has no
                    // base until it is as old as one may be: counted
                    // from its first layer.
                    #[cfg(feature = "cluster")]
                    if progress.base.is_none() && listing.from.is_some() {
                        progress.base_time = listing.layers.first().and_then(|first| archive.layer(history, *first).ok()).map_or_else(|| self.moment.load(Ordering::Relaxed), |layer| layer.time);
                    }
                    progress.chain = listing.next().map_or(Chain::Broken, |next| Chain::Next(progress.known.take().map_or(next, |known| known.min(next))));
                }
                Err(e) => return Ok(Some(said(e))),
            }
        }
        // The archive continues if the next file it needs is one the
        // data directory still has, or the one being written.
        let oldest = locals.first().copied().unwrap_or(generation);
        let continues = matches!(progress.chain, Chain::Next(next) if next >= oldest && next <= generation);
        let mut refused = None;
        // A base is of the checkpoint its number names, and so are the
        // layers after it: a data file whose checkpoint is older than
        // the log file being written, with no commit since, is first
        // given the number the base will have. Were its own left in it,
        // a history taken up from the base would begin at a log file
        // before the one its pages are followed by.
        #[cfg(feature = "cluster")]
        if self.cached.get().is_some() {
            let named = self.store.meta().wal_gen;
            let keep = self.options.archive_keep;
            let due = base || !continues || progress.damaged.is_some() || self.base_due.load(Ordering::Relaxed) || (!keep.is_zero() && progress.base_time < archive::horizon(keep));
            if named < generation && due {
                self.store.renumber_checkpoint(generation)?;
            }
        }
        // A base of the data file as its checkpoint stands. Nothing a
        // checkpoint names is written again before the next, and the
        // caller holds the next one off. The log file being written is
        // the one that continues from it: the checkpoint was made as
        // that file began, or it is older and no file since holds a
        // record, the last start having found none to replay.
        //
        // Every page the checkpoint names is checked as it is copied: a
        // base of a damaged data file would carry the damage into the
        // archive under a checksum of its own, to be restored from, and
        // in time to be the reason the bases before it are removed. A
        // file found damaged is not read through again at every
        // checkpoint that follows: it is looked at again after a while,
        // or when a base is asked for.
        let meta = self.store.meta();
        let put_base = |progress: &mut Progress| {
            if let Some((_, why)) = progress.damaged.as_ref().filter(|(found, _)| !base && found.elapsed() < self.options.damaged_retry) {
                return Err(why.clone());
            }
            let len = u64::from(meta.next_page) * crate::page::PAGE_SIZE as u64;
            // A page written from here on is not one the base is known
            // to hold as it is, nor is one past its end.
            #[cfg(feature = "cluster")]
            if let Some(cached) = self.cached.get() {
                cached.changed(meta.next_page);
            }
            let put = self.store.named().and_then(|named| archive.put_base(history, generation, self.moment.load(Ordering::Relaxed), len, &|buf, at| self.store.read_file(buf, at), &named));
            #[cfg(feature = "cluster")]
            if let Some(cached) = self.cached.get() {
                cached.archived(put.is_ok());
                if put.is_ok() {
                    if let Err(e) = cached.set_layered(meta.wal_gen) {
                        return Err(e.to_string());
                    }
                    self.base_due.store(false, Ordering::Relaxed);
                    if let Some(columns) = self.store.kept_columns() {
                        columns.checkpointed(generation, true, &|| self.may_tidy());
                    }
                    // It needs the histories it carried on no more.
                    archive.end_parents(history, self.moment.load(Ordering::Relaxed));
                }
            }
            progress.damaged = None;
            match put {
                Ok(()) => {
                    progress.bases_written += 1;
                    progress.base = Some(generation);
                    progress.base_time = self.moment.load(Ordering::Relaxed);
                    Ok(())
                }
                // The data file's damage, not the archive's.
                Err(Error::Corrupt(what)) => {
                    let why = format!("the data file of database {:?} is damaged, and no base is taken of it: {what}", self.name);
                    progress.damaged = Some((Instant::now(), why.clone()));
                    Err(why)
                }
                Err(e) => Err(said(e)),
            }
        };
        if !continues {
            // Nothing in the archive leads here: it begins again, with
            // a base, and the log files the data directory still has
            // are from before it.
            match put_base(progress) {
                Ok(()) => progress.chain = Chain::Next(generation),
                // Every log file stays until the archive takes a base,
                // and the archive is read again before the next try: it
                // may then hold what it did before it could not be
                // reached, and the files kept meanwhile continue that.
                Err(why) => {
                    progress.chain = Chain::Unknown;
                    return Ok(Some(why));
                }
            }
        }
        // The moment the file being written was begun: what the file
        // before it is sealed with. An older file was closed at a moment
        // nobody kept, and is sealed with the time of its own last
        // commit. Were it given this moment too, and the archive then
        // refused the file after it, the archive would end with a seal
        // later than commits it does not hold, and would restore a time
        // in between without them.
        let closed = self.moment.load(Ordering::Relaxed);
        let mut removed = false;
        while let Some(&local) = locals.first() {
            match progress.chain {
                // Not continued by any base: no copy of it could be
                // applied to anything.
                Chain::Broken | Chain::Unknown => {}
                // Copied already, or from before the base.
                Chain::Next(next) if local < next => {}
                Chain::Next(next) if local == next => {
                    let copied = self.vfs.open(&wal::wal_path(&self.dir, &self.name, local), false).map_err(Error::Io).and_then(|file| archive.put_log(history, &uuid, local, &*file, (local + 1 == generation).then_some(closed)));
                    if let Err(e) = copied {
                        refused = Some(said(e));
                        break;
                    }
                    progress.logs_written += 1;
                    progress.chain = Chain::Next(next + 1);
                }
                // A file the data directory lacks lies between: what
                // follows it continues from nothing.
                Chain::Next(_) => progress.chain = Chain::Broken,
            }
            wal::let_go(&*self.vfs, &self.dir, &self.name, local)?;
            removed = true;
            locals.remove(0);
        }
        if removed {
            self.vfs.sync_dir(&self.dir)?;
        }
        progress.kept = locals.len();
        // The archive keeps what restores the last while, and no more.
        // That takes a base to remove up to: one is written when the
        // newest is as old as the archive keeps.
        let keep = self.options.archive_keep;
        let horizon = archive::horizon(keep);
        let aged = !keep.is_zero() && progress.base_time < horizon;
        // A base is also due for as long as the last one was refused
        // because the data file is damaged. It is then refused here
        // again, without the file being read through each time
        // (`put_base` above): so the damage is said for as long as it
        // lasts, nothing below is let go of for its age meanwhile, and
        // once the file is whole again it gets its base.
        let damaged = progress.damaged.is_some();
        #[cfg(feature = "cluster")]
        let damaged = damaged || self.base_due.load(Ordering::Relaxed);
        if continues && (base || aged || damaged) && refused.is_none() {
            // A base that was asked for, or is due. It is written after
            // the log files before it: the archive's newest base is
            // then always one that every log file it holds leads to or
            // follows, and a server that starts on it knows from the
            // base alone which file the archive lacks next.
            refused = put_base(progress).err();
        }
        // Where the archive is given each checkpoint's pages: those
        // written since it last took any, unless a base just held them.
        #[cfg(feature = "cluster")]
        if let Some(cached) = self.cached.get().filter(|cached| refused.is_none() && cached.layered() != Some(meta.wal_gen)) {
            let pages = cached.changed(meta.next_page);
            let put = archive.put_layer(history, meta.wal_gen, self.moment.load(Ordering::Relaxed), meta.next_page, &pages, &|buf, at| self.store.read_file(buf, at));
            cached.archived(put.is_ok());
            refused = put.map_err(Error::from).and_then(|()| Ok(cached.set_layered(meta.wal_gen)?)).err().map(said);
            if refused.is_none() {
                progress.layers_written += 1;
                // Put together as they pile up. What cannot be now is
                // at the next checkpoint: the layers read as they are.
                let _ = archive.merge_layers(history, meta.next_page, &|| self.may_tidy());
                if let Some(columns) = self.store.kept_columns() {
                    columns.checkpointed(meta.wal_gen, false, &|| self.may_tidy());
                }
            }
        }
        if !keep.is_zero() && refused.is_none() && progress.chain == Chain::Next(generation) {
            // Every log file is in the archive by now. What cannot be
            // removed from it is said by `stats` and tried again at the
            // next checkpoint; it is not the archive refusing the log.
            progress.unremoved = self.forget_old(archive, history, horizon, progress).err().map(|e| e.to_string());
        }
        Ok(refused)
    }

    /// Removes from the archive what is older than it keeps: everything
    /// from before the newest base taken before `horizon`. A restore to
    /// any moment since the horizon begins at that base or a later one.
    fn forget_old(&self, archive: &Archive, history: &str, horizon: i64, progress: &mut Progress) -> Result<()> {
        let listing = archive.list(history)?;
        // Nothing to remove while one base is all there is and no log
        // file lies before it, left by a removal a stop cut short.
        if listing.bases.len() < 2 && listing.logs.first() >= listing.bases.first() {
            return Ok(());
        }
        for base in listing.bases.iter().rev() {
            // A base that cannot be read says no time: it is passed
            // over, and goes with what is before an older or a later one.
            if archive.base(history, *base).is_ok_and(|base| base.time <= horizon) {
                #[cfg(feature = "cluster")]
                if !self.may_tidy() {
                    break;
                }
                progress.removed += archive.remove_before(history, *base)? as u64;
                break;
            }
        }
        Ok(())
    }

    /// Writes a base of the database to the archive, after a checkpoint
    /// that leaves the log before it there as well. Returns the base's
    /// place: the log file that continues from it.
    pub fn base_copy(self: &Arc<Self>) -> Result<u64> {
        let Some(archiving) = &self.archiving else {
            return Err(Error::db(ErrorCode::InvalidRequest, "the server has no archive to write a base to: it was started without DATABASE_ARCHIVE"));
        };
        let _one = held(&self.checkpointing);
        // What the archive holds is read again: a base is asked for by
        // someone who may have changed it by hand.
        {
            let mut progress = held(&archiving.progress);
            if let Chain::Next(next) = progress.chain {
                progress.known = Some(next);
            }
            progress.chain = Chain::Unknown;
        }
        if let Some(why) = self.checkpoint_held(true, true)? {
            return Err(Error::db(ErrorCode::Io, format!("the archive did not take the base of {}: {why}", archiving.history)));
        }
        Ok(self.wal.generation())
    }

    /// A checkpoint that fails if the archive did not take every log
    /// file before it: for whoever is about to remove the database, and
    /// with it the only other copy of its last commits.
    /// It waits up to `wait` for a transaction that holds the database
    /// to end.
    pub fn checkpoint_archived(self: &Arc<Self>, wait: Duration) -> Result<()> {
        let _one = held(&self.checkpointing);
        match (self.checkpoint_within(false, true, wait)?, &self.archiving) {
            (Some(why), Some(archiving)) => {
                // A base that was refused because the data file is
                // damaged is not the log refused. Where every log file
                // before the one being written is in the archive, the
                // database's last commits have their other copy, and
                // the database can go: to be restored over, which is
                // what that archive is then for.
                let progress = held(&archiving.progress);
                if progress.damaged.is_some() && progress.chain == Chain::Next(self.wal.generation()) {
                    return Ok(());
                }
                let remedy = if progress.damaged.is_some() { "restore it from a dump, or start the server without the archive" } else { "make the archive writable, or start the server without it" };
                Err(Error::db(ErrorCode::Io, format!("the archive has not taken the log of {} ({why}), and removing database {:?} would remove the only copy of its last commits: {remedy}", archiving.history, self.name)))
            }
            _ => Ok(()),
        }
    }

    /// The database's history in the archive, which is set when the
    /// database is opened: read without waiting for a checkpoint that
    /// is handing the archive a base meanwhile, as `archive_progress`
    /// waits.
    #[cfg(feature = "cluster")]
    pub fn archive_history(&self) -> Option<&str> {
        self.archiving.as_ref().map(|archiving| archiving.history.as_str())
    }

    /// The database's history in the archive, and how its archiving
    /// stands.
    pub fn archive_progress(&self) -> Option<(String, Progress)> {
        self.archiving.as_ref().map(|archiving| (archiving.history.clone(), held(&archiving.progress).clone()))
    }

    /// Where the newest commit's record ends in the log: the file and
    /// the byte. A restore is asked for a moment by one of these.
    pub fn log_position(&self) -> (u64, u64) {
        self.wal.position()
    }

    /// Deletes the database's files. The caller makes sure nobody uses it.
    pub fn destroy(vfs: &dyn Vfs, dir: &Path, name: &str) -> Result<()> {
        // The data file goes first, and with it the database. Stopped
        // between the two, a server that had removed the log first would
        // start with the database back, as of its last checkpoint and
        // without the commits made since.
        let path = data_path(dir, name);
        if vfs.exists(&path) {
            vfs.remove(&path)?;
            vfs.sync_dir(dir)?;
        }
        #[cfg(feature = "cluster")]
        crate::cached::rename_side(vfs, dir, name, None)?;
        wal::remove_all_logs(vfs, dir, name)
    }

    /// Reads every page and checks that the trees, the indexes and the
    /// free list agree. Holds writers off while it runs.
    pub fn check(self: &Arc<Self>) -> Result<String> {
        let _one = held(&self.checkpointing);
        let _guard = self.lock_writes(Duration::from_secs(3600))?;
        // After a disk error the files are as the last sync left them,
        // but what is held in memory may be a commit or a checkpoint
        // half made: there is nothing here to check until a restart has
        // read the files again.
        self.check_failed()?;
        let latest = self.latest.lock().unwrap().clone();
        let pages: &dyn Pages = &*self.store;
        let mut used: HashSet<PageId> = HashSet::new();
        let mut claim = |id: PageId, what: &str| -> Result<()> {
            if !used.insert(id) {
                return Err(Error::corrupt(format!("page {id} is used twice (second by {what})")));
            }
            Ok(())
        };
        let mut report = String::new();
        let mut rows_total = 0u64;
        for table in latest.catalog.tables.values() {
            let cost = Cost::default();
            let ctx = Ctx { pages, catalog: &latest.catalog, now: 0, deadline: None, tape: None, params: &[], cost: &cost, plan: false, role: None, #[cfg(feature = "cluster")] watch: None, #[cfg(feature = "cluster")] held: None, #[cfg(feature = "cluster")] given: &[] };
            // The rows, and the large values they name.
            let mut rows = 0u64;
            let mut blob_bytes: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
            let mut keys: Vec<Vec<u8>> = Vec::new();
            btree::walk(pages, table.root, &mut |id| claim(id, &table.name), &mut |key, value| {
                rows += 1;
                keys.push(key.to_vec());
                let row = Row::parse(value.to_vec())?;
                for i in 0..row.stored() {
                    let Some(b) = row.blob(i) else { continue };
                    if blob_bytes.insert(b.id, b.stored()).is_some() {
                        return Err(Error::corrupt(format!("large value {} of table {:?} belongs to two rows", b.id, table.name)));
                    }
                    // A packed value unpacks to its length, and is a value.
                    if b.packed.is_some() {
                        row.value(pages, table.blobs, i)?;
                    }
                    // The start a row keeps of a value is the value's.
                    if let Some((start, _)) = row.kept_start(i) {
                        if start.len() as u64 > b.len || crate::blob::read_range(pages, table.blobs, b.id, b.len, 0, start.len() as u64)? != start {
                            return Err(Error::corrupt(format!("a row of table {:?} keeps a start of large value {} that is not how the value starts", table.name, b.id)));
                        }
                    }
                }
                Ok(())
            })?;
            if rows != table.rows {
                return Err(Error::corrupt(format!("table {:?} holds {rows} rows but counts {}", table.name, table.rows)));
            }
            let mut stored: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
            btree::walk(pages, table.blobs, &mut |id| claim(id, &table.name), &mut |key, value| {
                let id = u64::from_be_bytes(key.get(..8).and_then(|id| id.try_into().ok()).ok_or_else(|| Error::corrupt("a large value's key is malformed"))?);
                *stored.entry(id).or_insert(0) += value.len() as u64;
                Ok(())
            })?;
            if stored != blob_bytes {
                return Err(Error::corrupt(format!("the large values of table {:?} do not match the rows that name them", table.name)));
            }
            // Each index: exactly the entries the rows call for.
            for (i, index) in table.indexes.iter().enumerate() {
                if matches!(index.def.kind, database_protocol::schema::IndexKind::FullText { .. }) {
                    crate::fts::verify(&ctx, table, i, &mut |id| claim(id, &index.def.name))?;
                    continue;
                }
                if matches!(index.def.kind, database_protocol::schema::IndexKind::Summary { .. }) {
                    // Counted in again from the rows, by the same steps
                    // the writes take: the groups kept to be compared,
                    // each member looked up in the tree as it is made.
                    let specs = crate::summary::specs(table, i)?;
                    let mut checking = crate::summary::Checking::new(&index.def.name, pages, table.index_roots[i]);
                    for pk in &keys {
                        let row = exec::fetch(&ctx, table, pk)?.ok_or_else(|| Error::corrupt("a row vanished during the check"))?;
                        if let Some(part) = crate::summary::part_of(&ctx, table, i, &specs, &row)? {
                            crate::summary::change(&mut checking, &index.def.name, &specs, None, Some(&part), pk)?;
                        }
                    }
                    checking.compare(&specs, &mut |found| btree::walk(pages, table.index_roots[i], &mut |id| claim(id, &index.def.name), found))?;
                    continue;
                }
                let mut entries = 0u64;
                btree::walk(pages, table.index_roots[i], &mut |id| claim(id, &index.def.name), &mut |key, value| {
                    entries += 1;
                    let pk = exec::entry_pk(key, value)?;
                    if btree::get(pages, table.root, pk)?.is_none() {
                        return Err(Error::corrupt(format!("index {:?} points at a row that is not there", index.def.name)));
                    }
                    Ok(())
                })?;
                let mut expected = 0u64;
                for pk in &keys {
                    let row = exec::fetch(&ctx, table, pk)?.ok_or_else(|| Error::corrupt("a row vanished during the check"))?;
                    for key in crate::write::entry_keys(&ctx, table, i, &row, pk)? {
                        expected += 1;
                        if btree::get(pages, table.index_roots[i], &key)?.is_none() {
                            return Err(Error::corrupt(format!("index {:?} lacks an entry for a row", index.def.name)));
                        }
                    }
                }
                if entries != expected {
                    return Err(Error::corrupt(format!("index {:?} holds {entries} entries where the rows call for {expected}", index.def.name)));
                }
            }
            rows_total += rows;
            report.push_str(&format!("table {}: {rows} rows, {} indexes\n", table.name, table.indexes.len()));
        }
        // Every page is in a tree, free, or part of the checkpoint.
        let (free, next_page, chain) = self.store.free_pages();
        let reachable = used.len();
        for id in free.iter().chain(&chain) {
            if !used.insert(*id) {
                return Err(Error::corrupt(format!("page {id} is both in use and free")));
            }
        }
        let expected = (next_page - FIRST_DATA_PAGE) as usize;
        if used.len() != expected || used.iter().any(|id| *id < FIRST_DATA_PAGE || *id >= next_page) {
            return Err(Error::corrupt(format!("{} pages are accounted for, of {expected} in the file", used.len())));
        }
        report.push_str(&format!(
            "database {}: version {}, {} tables, {rows_total} rows, {reachable} pages in use, {} free, {} bytes\n",
            self.name,
            latest.version,
            latest.catalog.tables.len(),
            free.len(),
            u64::from(next_page) * crate::page::PAGE_SIZE as u64
        ));
        Ok(report)
    }

    /// How many bytes its pages hold, free ones apart: what it holds,
    /// wherever its pages are kept.
    pub fn size(&self) -> u64 {
        u64::from(self.store.file_pages()).saturating_sub(self.store.free_count() as u64) * crate::page::PAGE_SIZE as u64
    }

    /// How many transactions it has committed since it was opened.
    pub fn commits(&self) -> u64 {
        self.commits.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> String {
        let latest = self.latest.lock().unwrap().clone();
        let archive = match self.archive_progress() {
            None => String::new(),
            Some((history, progress)) => {
                let (generation, offset) = self.wal.position();
                let stands = match (&progress.error, progress.chain) {
                    (Some(why), _) => format!("refused, {} log files kept for it: {why}", progress.kept),
                    (None, Chain::Next(next)) => format!("whole up to log file {next}"),
                    (None, _) => "without a base yet".to_string(),
                };
                let unremoved = progress.unremoved.as_ref().map(|why| format!("; what is older than it keeps could not be removed: {why}")).unwrap_or_default();
                format!("archive of {}: log position {}, history {history}, {} log files and {} bases written, {} files removed for their age, {stands}{unremoved}\n", self.name, archive::position_text(generation, offset), progress.logs_written, progress.bases_written, progress.removed)
            }
        };
        // A shard says where it is in its database's order, and how many
        // transactions across shards hold rows of it now.
        // Where the data file keeps only some of its pages on this
        // server: how many, and what came and went.
        #[cfg(feature = "cluster")]
        let archive = match self.cached.get().filter(|cached| cached.is_sparse()).map(|cached| cached.counts()) {
            Some((here, brought, gone)) => format!("pages of {}: {here} on this server, {brought} read from the archive and {gone} let go since it was opened\n{archive}", self.name),
            None => archive,
        };
        // The columns kept apart of tables that are scanned, if any are.
        #[cfg(feature = "cluster")]
        let archive = match self.columns_kept().filter(|kept| *kept != Default::default()) {
            Some(kept) => format!("columns of {}: of {} rows, {} bytes on this server and {} in the archive\n{archive}", self.name, kept.rows, kept.here, kept.archived),
            None => archive,
        };
        #[cfg(feature = "cluster")]
        let archive = match &*latest.catalog.shard {
            shard if shard.is_empty() => archive,
            shard => format!("shard {} of {}: version {} of the map, the order run to {}, {} transactions across shards waiting for their outcome\n{archive}", shard.number, self.name, shard.map, shard.ran, shard.votes.len()),
        };
        format!(
            "database {}: version {}, {} tables, {} pages, {} free, {} dirty, log {} bytes, {} commits, {} syncs of the log, {} disk reads, {} disk writes, {} merges of full-text segments beside the writers and {} dropped\n{archive}",
            self.name,
            latest.version,
            latest.catalog.tables.len(),
            self.store.file_pages(),
            self.store.free_count(),
            self.store.dirty_pages(),
            self.wal.size(),
            self.commits.load(Ordering::Relaxed),
            self.wal.syncs.load(Ordering::Relaxed),
            self.store.disk_reads.load(Ordering::Relaxed),
            self.store.disk_writes.load(Ordering::Relaxed),
            self.merges_beside.load(Ordering::Relaxed),
            self.merges_dropped.load(Ordering::Relaxed),
        )
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn vfs(&self) -> &Arc<dyn Vfs> {
        &self.vfs
    }
}

/// A transaction that only reads: one version of the database, held for
/// as long as this lives.
pub struct ReadTxn {
    db: Arc<Database>,
    snapshot: Arc<Snapshot>,
    /// Its hold on a version: that of `snapshot`, or an older one.
    pinned: Option<crate::store::Pin>,
    now: i64,
    /// What its queries have read since it was last asked.
    cost: Cost,
    /// Whether its queries that name no way in have one chosen for
    /// them: the database's `Options::plan`, unless set otherwise.
    pub plan: bool,
    /// The role its queries run as: see `ReadTxn::set_role`.
    role: Option<Arc<Role>>,
}

/// The pages of a store as a reading transaction reads them: through
/// what its thread keeps at hand (`near.rs`). A query that looks up many
/// rows reads the same few upper pages of a tree for each, and so does
/// the next query on the thread: there they are found without going back
/// to the shared cache and its locks.
struct Recent<'a> {
    store: &'a Store,
}

impl Pages for Recent<'_> {
    fn page(&self, id: PageId) -> Result<crate::page::Page> {
        crate::near::page(self.store, id)
    }

    fn view(&self, id: PageId, read: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
        crate::near::view(self.store, id, read)
    }

    #[cfg(feature = "cluster")]
    fn page_once(&self, id: PageId) -> Result<crate::page::Page> {
        self.store.read(id)
    }

    /// The pages of a version that is held are read by any thread:
    /// what is kept at hand is each thread's own.
    #[cfg(feature = "cluster")]
    fn shared(&self) -> Option<&(dyn Pages + Sync)> {
        Some(self)
    }

    #[cfg(feature = "cluster")]
    fn columns(&self) -> Option<&crate::columns::Columns> {
        self.store.columns()
    }
}

impl ReadTxn {
    pub fn ctx(&self, deadline: Option<Instant>) -> Ctx<'_> {
        Ctx { pages: &*self.db.store, catalog: &self.snapshot.catalog, now: self.now, deadline, tape: None, params: &[], cost: &self.cost, plan: self.plan, role: self.role.as_deref(), #[cfg(feature = "cluster")] watch: None, #[cfg(feature = "cluster")] held: None, #[cfg(feature = "cluster")] given: &[] }
    }

    /// What its queries have read since this was last asked: see `Read`.
    pub fn take_read(&self) -> Read {
        self.cost.take()
    }

    pub fn query(&self, q: &Query, deadline: Option<Instant>) -> Result<RowSet> {
        self.query_with(q, &[], deadline)
    }

    /// Runs a query with `params` for its `Expr::Param`s.
    pub fn query_with(&self, q: &Query, params: &[Value], deadline: Option<Instant>) -> Result<RowSet> {
        // A version's pages never change, so what the thread has read
        // once it may read again from what it kept.
        let recent = Recent { store: &self.db.store };
        let ctx = Ctx { pages: &recent, catalog: &self.snapshot.catalog, now: self.now, deadline, tape: None, params, cost: &self.cost, plan: self.plan, role: self.role.as_deref(), #[cfg(feature = "cluster")] watch: None, #[cfg(feature = "cluster")] held: None, #[cfg(feature = "cluster")] given: &[] };
        exec::query(&ctx, q, &Scope::default())
    }

    /// `query_with`, for a query that brings tables of its own.
    #[cfg(feature = "cluster")]
    pub fn query_given(&self, q: &Query, params: &[Value], given: &[crate::given::Given], deadline: Option<Instant>) -> Result<RowSet> {
        let recent = Recent { store: &self.db.store };
        let ctx = Ctx { pages: &recent, params, given, ..self.ctx(deadline) };
        exec::query(&ctx, q, &Scope::default())
    }

    /// Tries a query for a moment: `None` if it has not finished by
    /// `until`.
    pub fn query_within(&self, q: &Query, params: &[Value], until: Instant) -> Result<Option<RowSet>> {
        match self.query_with(q, params, Some(until)) {
            Ok(rows) => Ok(Some(rows)),
            Err(Error::Db(e)) if e.code == ErrorCode::Timeout => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Has the queries from here on run as a role of the database, or
    /// with `None` as its owner: a role's queries read only the tables
    /// it may read. The rights are those of the version this transaction
    /// reads.
    pub fn set_role(&mut self, name: Option<&str>) {
        self.role = name.map(|name| crate::catalog::role_in(&self.snapshot.catalog, name));
    }

    /// Sets the clock its queries read: that of the order's entry
    /// whose place they read the shard at.
    #[cfg(feature = "cluster")]
    pub fn set_now(&mut self, now: i64) {
        self.now = now;
    }

    /// The role the queries run as.
    pub fn role(&self) -> Option<&Arc<Role>> {
        self.role.as_ref()
    }

    /// Every table's definition; for a role, of the tables it holds any
    /// right on, with foreign keys to tables it holds none on left out.
    pub fn describe(&self) -> Vec<TableDef> {
        described(&self.snapshot.catalog, self.role.as_deref())
    }

    pub fn catalog(&self) -> &Arc<Catalog> {
        &self.snapshot.catalog
    }

    pub fn now(&self) -> i64 {
        self.now
    }

    pub fn version(&self) -> u64 {
        self.snapshot.version
    }
}

impl Drop for ReadTxn {
    fn drop(&mut self) {
        if let Some(pinned) = self.pinned.take() {
            self.db.store.unpin(pinned);
        }
    }
}

/// The definitions a connection is shown: all of them, or for a role
/// those of the tables it holds some right on, with foreign keys to
/// tables it holds none on left out.
pub(crate) fn described(catalog: &Catalog, role: Option<&Role>) -> Vec<TableDef> {
    let mut defs = catalog.defs_in_order();
    if let Some(role) = role {
        defs.retain(|def| !role.rights_on(&def.name).is_empty());
        for def in &mut defs {
            def.foreign_keys.retain(|fk| !role.rights_on(&fk.ref_table).is_empty());
        }
    }
    defs
}

struct Savepoint {
    name: String,
    mark: Mark,
    catalog: Catalog,
    log_len: usize,
}

/// A transaction that may write. It holds the database's write lock,
/// unless it is a fork that has not been attached.
pub struct WriteTxn {
    db: Arc<Database>,
    tx: Option<Tx>,
    base: u64,
    /// A statement failed: only a rollback, whole or to a savepoint, is
    /// possible now.
    failed: bool,
    savepoints: Vec<Savepoint>,
    guard: Option<WriteGuard>,
    /// For a fork: the version it holds as a reader would.
    pinned: Option<crate::store::Pin>,
    /// See `WriteTxn::aside`.
    #[cfg(feature = "cluster")]
    aside: Option<u64>,
}

fn aborted() -> Error {
    Error::db(ErrorCode::TransactionAborted, "an earlier statement failed: the transaction can only be rolled back")
}

impl WriteTxn {
    fn tx(&mut self) -> Result<&mut Tx> {
        if self.failed {
            return Err(aborted());
        }
        Ok(self.tx.as_mut().expect("present until the transaction ends"))
    }

    /// Runs a statement, marking the transaction failed if it fails.
    fn run<T>(&mut self, deadline: Option<Instant>, f: impl FnOnce(&mut Tx) -> Result<T>) -> Result<T> {
        let tx = self.tx()?;
        tx.deadline = deadline;
        let result = f(tx);
        if result.is_err() {
            self.failed = true;
        }
        #[cfg(feature = "cluster")]
        if let Err(Error::Aside(position)) = &result {
            self.aside = Some(*position);
        }
        result
    }

    pub fn query(&mut self, q: &Query, deadline: Option<Instant>) -> Result<RowSet> {
        // A failed read changes nothing, but the caller may have acted on
        // an assumption it broke: fail the transaction as a write would.
        self.run(deadline, |tx| exec::query(&tx.ctx(), q, &Scope::default()))
    }

    /// Tries a query for a moment: `None` if it has not finished by
    /// `until`. Nothing has changed then and the transaction has not
    /// failed, so the caller may run the query again at leisure.
    pub fn query_within(&mut self, q: &Query, until: Instant) -> Result<Option<RowSet>> {
        let tx = self.tx()?;
        tx.deadline = Some(until);
        match exec::query(&tx.ctx(), q, &Scope::default()) {
            Ok(rows) => Ok(Some(rows)),
            Err(Error::Db(e)) if e.code == ErrorCode::Timeout => Ok(None),
            Err(e) => {
                self.failed = true;
                Err(e)
            }
        }
    }

    pub fn insert(&mut self, ins: &Insert, deadline: Option<Instant>) -> Result<RowSet> {
        self.run(deadline, |tx| tx.insert(ins))
    }

    /// `insert`, for an insert that is the caller's to take apart, and
    /// of which some may have been made before the transaction began
    /// (`write::Ahead`): see `Tx::insert_taking`.
    pub fn insert_taking(&mut self, ins: &mut Insert, ahead: crate::write::Ahead, deadline: Option<Instant>) -> Result<RowSet> {
        self.run(deadline, |tx| tx.insert_taking(ins, ahead))
    }

    pub fn update(&mut self, upd: &Update, deadline: Option<Instant>) -> Result<RowSet> {
        self.run(deadline, |tx| tx.update(upd))
    }

    pub fn delete(&mut self, del: &Delete, deadline: Option<Instant>) -> Result<RowSet> {
        self.run(deadline, |tx| tx.delete(del))
    }

    pub fn ddl(&mut self, ddl: &Ddl, deadline: Option<Instant>) -> Result<()> {
        self.run(deadline, |tx| tx.ddl(ddl))
    }

    /// Has the statements from here on run as a role of the database, or
    /// with `None` as its owner: see `Tx::set_role`.
    pub fn set_role(&mut self, name: Option<&str>) {
        if let Some(tx) = self.tx.as_mut() {
            tx.set_role(name);
        }
    }

    /// The role the statements run as.
    pub fn role(&self) -> Option<&Arc<Role>> {
        self.tx.as_ref().and_then(|tx| tx.role())
    }

    /// The roles of the database as this transaction has them.
    pub fn roles(&self) -> Arc<Roles> {
        self.tx.as_ref().map(|tx| tx.catalog.roles.clone()).unwrap_or_default()
    }

    /// Changes the database's roles: `change` is given the transaction
    /// to call `create_role`, `grant` and the like on.
    pub fn change_roles(&mut self, change: impl FnOnce(&mut Tx) -> Result<()>) -> Result<()> {
        self.run(None, change)
    }

    pub fn describe(&mut self) -> Result<Vec<TableDef>> {
        let tx = self.tx()?;
        Ok(described(&tx.catalog, tx.role().map(|role| &**role)))
    }

    pub fn now(&self) -> i64 {
        self.tx.as_ref().map_or(0, |tx| tx.now)
    }

    /// Sets the clock its statements read: to run again, at the same
    /// moment, what a fork ran.
    pub fn set_now(&mut self, now: i64) {
        if let Some(tx) = self.tx.as_mut() {
            tx.now = now;
        }
    }

    /// The random ids and counters' numbers its statements have drawn
    /// since this was last asked.
    pub fn take_drawn(&mut self) -> Vec<Drawn> {
        self.tx
            .as_ref()
            .map_or_else(Vec::new, |tx| tx.tape.take_drawn())
    }

    /// Has the next statement draw these, in order, where it draws.
    pub fn give(&mut self, values: &[Drawn]) {
        if let Some(tx) = self.tx.as_ref() {
            tx.tape.give(values);
        }
    }

    /// Gives the values the statements run from now on read for their
    /// `Expr::Param`s, and hands back those given before: a prepared
    /// statement's values are lent for its run and taken back after.
    pub fn bind(&mut self, params: Vec<Value>) -> Vec<Value> {
        match self.tx.as_mut() {
            Some(tx) => std::mem::replace(&mut tx.params, params),
            None => Vec::new(),
        }
    }

    /// What its statements have read since this was last asked: see
    /// `Read`.
    pub fn take_read(&self) -> Read {
        self.tx.as_ref().map_or_else(Read::default, |tx| tx.cost.take())
    }

    /// Whether this is a fork that still runs beside the writer.
    pub fn is_fork(&self) -> bool {
        self.guard.is_none()
    }

    /// Whether a statement has failed, so that only a rollback is left.
    pub fn has_failed(&self) -> bool {
        self.failed
    }

    /// Whether it has changed anything so far.
    pub fn has_written(&self) -> bool {
        self.tx
            .as_ref()
            .is_some_and(|tx| !(tx.writer.is_clean() && tx.log.buf.is_empty()))
    }

    /// Pages it holds in memory.
    pub fn private_pages(&self) -> usize {
        self.tx.as_ref().map_or(0, |tx| tx.writer.private_pages())
    }

    /// Makes a fork the database's writer, waiting up to `wait` for the
    /// write lock, if nothing has been committed since the fork began:
    /// from then on it is a transaction like any other, and may commit.
    /// Returns false, leaving the fork as it was, if something has: what
    /// it read may no longer hold, and it can only be rolled back.
    pub fn attach(&mut self, wait: Duration) -> Result<bool> {
        if self.guard.is_some() {
            return Ok(true);
        }
        self.db.check_failed()?;
        let guard = self.db.lock_writes(wait)?;
        self.db.check_held()?;
        if self.db.latest.lock().unwrap().version != self.base {
            return Ok(false);
        }
        // A fork's writes were held to nothing an entry of the order has
        // set aside: while any is, a fork is run again, by a writer
        // that is held to it.
        #[cfg(feature = "cluster")]
        if !self.db.latest.lock().unwrap().catalog.shard.votes.is_empty() {
            return Ok(false);
        }
        self.guard = Some(guard);
        if let Some(tx) = self.tx.as_mut() {
            tx.writer.attach();
            // It will not be run again: what it draws is asked for no more.
            tx.tape.record(false);
        }
        // It builds on the newest version with no other writer about:
        // nothing it can reach will be freed under it.
        if let Some(pinned) = self.pinned.take() {
            self.db.store.unpin(pinned);
        }
        Ok(true)
    }

    /// Direct access for loading a dump: writes that are already known to
    /// be valid, without a log record.
    pub fn raw(&mut self) -> Result<&mut Tx> {
        self.tx()
    }

    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        let tx = self.tx()?;
        let savepoint = Savepoint { name: name.to_string(), mark: tx.writer.savepoint(), catalog: tx.catalog.clone(), log_len: tx.log.buf.len() };
        self.savepoints.push(savepoint);
        Ok(())
    }

    fn find_savepoint(&self, name: &str) -> Result<usize> {
        self.savepoints.iter().rposition(|s| s.name == name).ok_or_else(|| Error::Db(DbError::not_found(format!("no savepoint {name:?}"))))
    }

    /// Undoes everything since the savepoint, which stays. The
    /// transaction can go on, even after a failed statement.
    pub fn rollback_to(&mut self, name: &str) -> Result<()> {
        let at = self.find_savepoint(name)?;
        self.savepoints.truncate(at + 1);
        let savepoint = &self.savepoints[at];
        let tx = self.tx.as_mut().expect("present until the transaction ends");
        tx.writer.rollback_to(savepoint.mark);
        tx.catalog = savepoint.catalog.clone();
        tx.log.buf.truncate(savepoint.log_len);
        self.failed = false;
        Ok(())
    }

    pub fn release(&mut self, name: &str) -> Result<()> {
        if self.failed {
            return Err(aborted());
        }
        let at = self.find_savepoint(name)?;
        self.savepoints.truncate(at);
        Ok(())
    }

    /// Commits. When this returns `Ok`, the changes are on disk and
    /// visible to every reader.
    pub fn commit(self) -> Result<()> {
        let (db, base) = (self.db.clone(), self.base);
        match self.commit_start()? {
            Some(committed) => {
                db.write_out()?;
                committed.wait()
            }
            // It wrote nothing, but what it read and may have answered
            // from must be on disk before its owner is told anything.
            None => {
                let synced = db.fatal(db.wal.sync_to(base))?;
                db.publish_up_to(synced);
                db.check_failed()
            }
        }
    }

    /// The version this transaction builds on: the newest committed when
    /// it began, durable or not.
    pub fn base(&self) -> u64 {
        self.base
    }

    /// Commits as far as the log, and lets the next writer in. The
    /// changes are final, but not yet on disk nor visible: see
    /// `Committed`. `None` if the transaction wrote nothing.
    ///
    /// The pages it leaves in memory are not written out here: the
    /// caller does that (`Database::write_out`) once it has let go of
    /// whatever the next writer waits for, as `commit` does.
    pub fn commit_start(mut self) -> Result<Option<Committed>> {
        if self.failed {
            return Err(aborted());
        }
        if self.guard.is_none() {
            return Err(Error::db(
                ErrorCode::Internal,
                "a fork was committed without the write lock",
            ));
        }
        // A database dropped or replaced meanwhile takes no more commits.
        self.db.check_failed()?;
        let tx = self.tx.take().expect("present until the transaction ends");
        let db = self.db.clone();
        if tx.writer.is_clean() && tx.log.buf.is_empty() && !tx.keep {
            // Nothing was written: nothing to make durable.
            return Ok(None);
        }
        let version = self.base + 1;
        let Tx { writer, catalog, log, .. } = tx;
        let left_due = writer.left_due();
        {
            // From the record in the log to the version the next writer
            // builds on: an error between them stops the database
            // (`fatal`), and so does a panic.
            let _critical = Critical::new(&db, "a commit");
            let mut grew_past = false;
            if log.buf.is_empty() {
                db.wal.skip(version);
            } else {
                let before = db.wal.size();
                db.fatal(db.wal.append(version, &log.buf))?;
                grew_past = before <= db.options.checkpoint_bytes && db.wal.size() > db.options.checkpoint_bytes;
            }
            db.fatal(writer.commit(version))?;
            let snapshot = Arc::new(Snapshot { version, catalog: Arc::new(catalog) });
            db.pending.lock().unwrap().push_back(snapshot.clone());
            *db.latest.lock().unwrap() = snapshot;
            *db.last_commit.lock().unwrap() = Instant::now();
            db.commits.fetch_add(1, Ordering::Relaxed);
            if db.commits_since_checkpoint.fetch_add(1, Ordering::Relaxed) == 0 {
                *db.first_commit.lock().unwrap() = Instant::now();
                // The first since a checkpoint: from now on one will
                // be due, in time.
                db.stir();
            } else if grew_past {
                // The log has just grown past the size a checkpoint is
                // made at: one is due now, and not when whoever makes
                // them next looks, a quarter of a second on. A bulk load
                // wrote four times that size in the while, and the
                // checkpoint's writes, four times as many at once, held
                // up the syncs of the commits beside them.
                db.stir();
            }
        }
        // A commit that put nothing in the log, with nothing before it
        // still on its way to the disk, has nothing to wait for: readers
        // may see it now.
        if db.wal.synced_version() >= version {
            db.publish_up_to(version);
        }
        // The next writer may start while this commit reaches the disk,
        // and while the pages it left in memory are written out.
        self.guard.take();
        // And whoever merges beside the writers, if it left segments due.
        if left_due {
            if let Some(wake) = db.merger.get() {
                wake();
            }
        }
        Ok(Some(Committed { db, version }))
    }

    pub fn rollback(self) {}
}

/// For a shard's part in the entries of its database's order: see
/// `aside.rs`.
#[cfg(feature = "cluster")]
impl WriteTxn {
    /// Has the transaction note what it reads and writes from here on,
    /// to run a part of an entry.
    pub fn watch(&mut self) -> Result<()> {
        self.tx()?.watch();
        Ok(())
    }

    /// What the transaction did since `watch`, as its shard's vote keeps
    /// it. The transaction is then to be rolled back.
    pub fn watched(&mut self) -> Result<crate::aside::Vote> {
        Ok(self.tx()?.watched())
    }

    /// The position of the entry that set aside what a statement of
    /// this transaction tried to write, or to read as a part: the
    /// statement failed for it, and the transaction is to be run again
    /// once that entry has its outcome.
    pub fn aside(&self) -> Option<u64> {
        self.aside
    }

    /// Has the random ids its statements draw from here on come from
    /// `seed`, or with `None` from the system: see `Tape::seed`.
    pub fn seed(&mut self, seed: Option<u64>) -> Result<()> {
        self.tx()?.tape.seed(seed);
        Ok(())
    }

    /// Records the shard's vote on the entry at `position`: see
    /// `Tx::vote`.
    pub fn vote(&mut self, position: u64, settled: u64, vote: crate::aside::Vote) -> Result<()> {
        self.run(None, |tx| tx.vote(position, settled, vote))
    }

    /// Records the outcome of the entry at `position` and returns the
    /// shard's vote on it, making the vote's writes if the entry
    /// committed.
    pub fn outcome(&mut self, position: u64, commit: bool) -> Result<Arc<crate::aside::Vote>> {
        self.run(None, |tx| tx.outcome(position, commit))
    }
}

impl Drop for WriteTxn {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            tx.writer.rollback();
        }
        if let Some(pinned) = self.pinned.take() {
            self.db.store.unpin(pinned);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::catalog::Table;
    use database_protocol::rights::Rights;
    use database_protocol::schema::{ColumnDef, OnDelete};
    use database_protocol::value::Type;

    fn catalog_with_foreign_keys() -> Catalog {
        let mut catalog = Catalog { next_table_id: 5, ..Catalog::default() };
        let add = |catalog: &mut Catalog, id: u32, def: TableDef| {
            let table = Table::create(&def, id, catalog).unwrap();
            catalog.tables.insert(Arc::from(table.name.as_str()), Arc::new(table));
        };
        add(
            &mut catalog,
            1,
            TableDef::new("customers")
                .column(ColumnDef::new("id", Type::Int))
                .column(ColumnDef::new("code", Type::Int).nullable())
                .primary_key(["id"])
                .unique("customers_code", ["code"]),
        );
        add(&mut catalog, 2, TableDef::new("Customers").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]));
        add(
            &mut catalog,
            3,
            TableDef::new("categories")
                .column(ColumnDef::new("id", Type::Int))
                .column(ColumnDef::new("parent_id", Type::Int).nullable())
                .primary_key(["id"])
                .foreign_key(["parent_id"], "categories", OnDelete::Restrict),
        );
        add(
            &mut catalog,
            4,
            TableDef::new("orders")
                .column(ColumnDef::new("id", Type::Int))
                .column(ColumnDef::new("buyer_id", Type::Int))
                .column(ColumnDef::new("category_id", Type::Int))
                .column(ColumnDef::new("dest_ref", Type::Int).nullable())
                .primary_key(["id"])
                .foreign_key(["buyer_id"], "customers", OnDelete::Cascade)
                .foreign_key(["category_id"], "categories", OnDelete::Restrict)
                .foreign_key_to(["dest_ref"], "customers", ["code"], OnDelete::Restrict),
        );
        catalog
    }

    fn role_with(everywhere: Rights, grants: &[(&str, Rights)]) -> Role {
        Role {
            name: "r".to_string(),
            secret: Vec::new(),
            everywhere,
            tables: grants.iter().map(|(table, rights)| ((*table).to_string(), *rights)).collect(),
        }
    }

    #[test]
    fn described_leaves_out_foreign_keys_to_tables_a_role_has_no_right_on() {
        let catalog = catalog_with_foreign_keys();

        // Owner / admin sees every table and every foreign key.
        let all = described(&catalog, None);
        assert_eq!(all.len(), 4);
        assert_eq!(all.iter().find(|t| t.name == "orders").unwrap().foreign_keys.len(), 3);
        assert_eq!(all.iter().find(|t| t.name == "categories").unwrap().foreign_keys.len(), 1);

        // A role with a right everywhere sees every table and every foreign key.
        let reader = role_with(Rights::READ, &[]);
        let shown = described(&catalog, Some(&reader));
        assert_eq!(shown, all);

        // A role with rights on the child only sees neither hidden parents nor their columns.
        let child_only = role_with(Rights::NONE, &[("orders", Rights::READ)]);
        let shown = described(&catalog, Some(&child_only));
        assert_eq!(shown.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["orders"]);
        assert!(shown[0].foreign_keys.is_empty());
        let rendered = format!("{shown:?}");
        assert!(!rendered.contains("customers"), "{rendered}");
        assert!(!rendered.contains("categories"), "{rendered}");
        assert!(!rendered.contains("code"), "{rendered}");

        // Mixed foreign keys: any right on one parent (even INSERT, not READ) keeps its FK,
        // while FKs to hidden parents are dropped; self-referential FKs stay.
        let mixed = role_with(Rights::NONE, &[("orders", Rights::READ), ("categories", Rights::INSERT)]);
        let shown = described(&catalog, Some(&mixed));
        let names: Vec<&str> = shown.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["categories", "orders"]);
        let categories = shown.iter().find(|t| t.name == "categories").unwrap();
        assert_eq!(categories.foreign_keys.len(), 1);
        assert_eq!(categories.foreign_keys[0].ref_table, "categories");
        let orders = shown.iter().find(|t| t.name == "orders").unwrap();
        assert_eq!(orders.foreign_keys.len(), 1);
        assert_eq!(orders.foreign_keys[0].ref_table, "categories");
        let rendered = format!("{shown:?}");
        assert!(!rendered.contains("customers"), "{rendered}");
        assert!(!rendered.contains("code"), "{rendered}");

        // Table names are case-sensitive: a right on "Customers" does not reveal "customers".
        let wrong_case = role_with(Rights::NONE, &[("orders", Rights::READ), ("Customers", Rights::READ)]);
        let shown = described(&catalog, Some(&wrong_case));
        let orders = shown.iter().find(|t| t.name == "orders").unwrap();
        assert!(orders.foreign_keys.is_empty());
        assert!(!format!("{orders:?}").contains("customers"));

        // A role with rights on the parent only sees only the parent.
        let parent_only = role_with(Rights::NONE, &[("customers", Rights::READ)]);
        let shown = described(&catalog, Some(&parent_only));
        assert_eq!(shown.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["customers"]);
        assert!(!format!("{shown:?}").contains("orders"));

        // A dropped role holds no rights and sees nothing.
        let dropped = Role::without_rights("dropped");
        assert!(described(&catalog, Some(&dropped)).is_empty());

        // Filtering never mutates the stored catalog.
        assert_eq!(catalog.table("orders").unwrap().foreign_keys.len(), 3);
        assert_eq!(described(&catalog, None), all);
    }

    /// Files of a `MemVfs`, but for the data file's: a write to it waits,
    /// once `held` is set, until `held` is cleared, and says so first.
    struct Holding {
        vfs: crate::vfs::MemVfs,
        held: Arc<(Mutex<bool>, Condvar)>,
        waiting: std::sync::mpsc::SyncSender<()>,
    }

    struct HeldFile {
        file: Arc<dyn crate::vfs::File>,
        held: Arc<(Mutex<bool>, Condvar)>,
        waiting: std::sync::mpsc::SyncSender<()>,
    }

    impl crate::vfs::File for HeldFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.file.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            let (held, freed) = &*self.held;
            let mut held = held.lock().unwrap();
            if *held {
                let _ = self.waiting.try_send(());
                while *held {
                    held = freed.wait(held).unwrap();
                }
            }
            drop(held);
            self.file.write_at(buf, offset)
        }
        fn sync(&self) -> std::io::Result<()> {
            self.file.sync()
        }
        fn len(&self) -> std::io::Result<u64> {
            self.file.len()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.file.set_len(len)
        }
    }

    impl Vfs for Holding {
        fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn crate::vfs::File>> {
            let file = self.vfs.open(path, create)?;
            if path.extension().is_some_and(|e| e == "db") {
                return Ok(Arc::new(HeldFile { file, held: self.held.clone(), waiting: self.waiting.clone() }));
            }
            Ok(file)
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

    #[test]
    fn a_commit_lets_the_next_writer_start_before_it_writes_its_pages_out() {
        let held = Arc::new((Mutex::new(false), Condvar::new()));
        let (waiting, writing) = std::sync::mpsc::sync_channel(1);
        let vfs = Arc::new(Holding { vfs: crate::vfs::MemVfs::new(), held: held.clone(), waiting });
        // Every page a commit leaves in memory is one too many, and is
        // written out; no checkpoint comes meanwhile to write them.
        let options = Options { limits: Limits { max_dirty: 0, ..Limits::default() }, checkpoint_bytes: u64::MAX, ..Options::default() };
        let db = Database::create(vfs, Path::new("/data"), "test", Arc::new(PageCache::new(1 << 20)), 1, options).unwrap();
        let wait = Duration::from_secs(10);
        let mut txn = db.begin_write(wait, false).unwrap();
        txn.ddl(&Ddl::CreateTable { def: TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]), if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();

        let mut txn = db.begin_write(wait, false).unwrap();
        txn.insert(&Insert::into("notes").set("id", 1), None).unwrap();
        *held.0.lock().unwrap() = true;
        let committing = std::thread::spawn(move || txn.commit());
        writing.recv_timeout(wait).expect("the commit writes its pages out");
        // Its pages are not all written, and the write lock is free.
        let next = db.begin_write(Duration::from_secs(2), false);
        *held.0.lock().unwrap() = false;
        held.1.notify_all();
        assert!(next.is_ok(), "the next writer waited for the pages to be written: {:?}", next.err());
        drop(next);
        committing.join().unwrap().unwrap();
        assert_eq!(db.store.dirty_pages(), 0, "the pages were written out");
    }

    #[test]
    fn a_commit_that_takes_the_log_past_the_size_of_a_checkpoint_stirs_whoever_makes_them_once() {
        let options = Options { checkpoint_bytes: 16 * 1024, ..Options::default() };
        let db = Database::create(Arc::new(crate::vfs::MemVfs::new()), Path::new("/data"), "test", Arc::new(PageCache::new(1 << 20)), 1, options).unwrap();
        let stirred = Arc::new(AtomicU64::new(0));
        let counted = stirred.clone();
        db.stir_with(Box::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        }));
        let wait = Duration::from_secs(10);
        let mut txn = db.begin_write(wait, false).unwrap();
        txn.ddl(&Ddl::CreateTable { def: TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let commit = |id: i64, bytes: usize| {
            let mut txn = db.begin_write(wait, false).unwrap();
            txn.insert(&Insert::into("notes").set("id", id).set("body", "x".repeat(bytes)), None).unwrap();
            txn.commit().unwrap();
            stirred.load(Ordering::Relaxed)
        };
        // The first commit since the database began was told of.
        assert_eq!(stirred.load(Ordering::Relaxed), 1);
        assert_eq!(commit(1, 100), 1, "a commit that leaves the log short of the size");
        assert_eq!(commit(2, 20 * 1024), 2, "the commit that takes it past");
        assert_eq!(commit(3, 100), 2, "a commit to a log past it already");
        db.checkpoint().unwrap();
        assert_eq!(commit(4, 100), 3, "the first commit since the checkpoint");
        assert_eq!(commit(5, 20 * 1024), 4, "past it again, in the next log file");
    }

    #[test]
    fn an_insert_taken_apart_stores_what_it_gives_and_gets_its_documents_back_in_their_stored_form() {
        use database_protocol::expr::{col, excluded, val, Expr};
        use database_protocol::query::InsertSource;
        use database_protocol::schema::PRIMARY;
        use database_protocol::json;

        let db = Database::create(Arc::new(crate::vfs::MemVfs::new()), Path::new("/data"), "test", Arc::new(PageCache::new(1 << 20)), 1, Options::default()).unwrap();
        let wait = Duration::from_secs(10);
        // A check: each row is made before its conflict is looked for, and
        // an upsert reads what it was made of.
        let docs = |name: &str| TableDef::new(name).column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("doc", Type::Json).nullable()).primary_key(["id"]).check("counted", col("id").ge(0));
        let mut txn = db.begin_write(wait, false).unwrap();
        for name in ["taken", "read"] {
            txn.ddl(&Ddl::CreateTable { def: docs(name), if_not_exists: false }, None).unwrap();
            txn.insert(&Insert::into(name).set("id", 1).set("doc", Value::Json(json!({"there": true}))), None).unwrap();
        }
        txn.commit().unwrap();

        // Keys out of their stored order, at more than one depth.
        let doc = |n: i64| json!({"text": format!("text {n}"), "id": n, "marks": [{"to": 2, "from": 1}]});
        let stored = |n: i64| json!({"id": n, "text": format!("text {n}"), "marks": [{"to": 2, "from": 1}]}).to_string();
        let rows = |insert: &Insert, table: &str| {
            let insert = Insert { table: table.to_string(), ..insert.clone() };
            (0..4).fold(insert, |insert, n| insert.values([val(n), val(Value::Json(doc(n)))])).values([val(9), val(Value::Null)])
        };
        let given_back = |insert: &Insert| {
            let InsertSource::Values(rows) = &insert.source else { unreachable!() };
            rows.iter().map(|row| match &row[1] {
                Expr::Value(Value::Json(json)) => json.to_string(),
                other => format!("{other:?}"),
            }).collect::<Vec<_>>()
        };
        let all_stored: Vec<String> = (0..4).map(stored).chain(["Value(Null)".to_string()]).collect();
        let read_back = |name: &str| {
            let rows = db.begin_read().query(&Query::table(name).whole(), None).unwrap().rows;
            rows.iter().map(|row| match &row[1] { Value::Json(json) => json.to_string(), other => format!("{other:?}") }).collect::<Vec<_>>()
        };
        let each = |insert: Insert| {
            let mut taken = rows(&insert, "taken");
            let mut txn = db.begin_write(wait, false).unwrap();
            let by_taking = txn.insert_taking(&mut taken, crate::write::Ahead::default(), None).unwrap();
            let by_reading = txn.insert(&rows(&insert, "read"), None).unwrap();
            txn.commit().unwrap();
            assert_eq!((by_taking.affected, &by_taking.rows), (by_reading.affected, &by_reading.rows));
            assert_eq!(read_back("taken"), read_back("read"));
            // Every document is back where it was, the passed-over one too.
            assert_eq!(given_back(&taken), all_stored);
            by_taking
        };

        // Row 1 is there: it is passed over, and keeps its document.
        let skipped = each(Insert::into("").columns(["id", "doc"]).on_conflict_do_nothing());
        assert_eq!(skipped.affected, 4);
        assert_eq!(read_back("taken"), [stored(0), r#"{"there":true}"#.to_string(), stored(2), stored(3), "Null".to_string()]);
        // Kept, to be read once the row is made: by what is returned,
        // and by an upsert's update.
        let returned = each(Insert::into("").columns(["id", "doc"]).on_conflict_update(PRIMARY).update("doc", excluded("doc")).returning(["doc"]));
        let returned: Vec<String> = returned.rows.iter().map(|row| match &row[0] { Value::Json(json) => json.to_string(), other => format!("{other:?}") }).collect();
        assert_eq!(returned, [stored(0), stored(1), stored(2), stored(3), "Null".to_string()]);
        assert_eq!(read_back("taken")[1], stored(1));
    }

    #[test]
    fn a_log_file_a_checkpoint_passes_is_kept_as_the_spare_until_the_database_is_dropped() {
        let vfs = Arc::new(crate::vfs::MemVfs::new());
        let dir = Path::new("/data");
        let cache = Arc::new(PageCache::new(1 << 20));
        let options = Options { checkpoint_bytes: u64::MAX, ..Options::default() };
        let db = Database::create(vfs.clone(), dir, "test", cache.clone(), 1, options.clone()).unwrap();
        let wait = Duration::from_secs(10);
        let mut txn = db.begin_write(wait, false).unwrap();
        txn.ddl(&Ddl::CreateTable { def: TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let spare = dir.join("test.wal-spare");
        for round in 0..3i64 {
            for id in round * 10..round * 10 + 10 {
                let mut txn = db.begin_write(wait, false).unwrap();
                txn.insert(&Insert::into("notes").set("id", id).set("body", "x".repeat(1000)), None).unwrap();
                txn.commit().unwrap();
            }
            db.checkpoint().unwrap();
            assert_eq!(wal::list_logs(&*vfs, dir, "test").unwrap(), [db.log_position().0], "round {round}");
            assert!(vfs.exists(&spare), "round {round}");
        }
        drop(db);
        let db = Database::open(vfs.clone(), dir, "test", cache, 1, options).unwrap();
        assert_eq!(db.begin_read().query(&Query::table("notes").whole(), None).unwrap().rows.len(), 30);
        drop(db);
        Database::destroy(&*vfs, dir, "test").unwrap();
        assert_eq!(vfs.list(dir).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_database_made_where_one_of_its_name_left_a_spare_log_file_begins_without_it() {
        let vfs = Arc::new(crate::vfs::MemVfs::new());
        let dir = Path::new("/data");
        let cache = Arc::new(PageCache::new(1 << 20));
        // What a stop while the earlier database was dropped, or while it
        // was making its spare, leaves.
        for left in ["test.wal-spare", "test.wal-spare--zeroing"] {
            vfs.open(&dir.join(left), true).unwrap().write_at(&[7; 4096], 0).unwrap();
        }
        let db = Database::create(vfs.clone(), dir, "test", cache, 1, Options::default()).unwrap();
        let mut files = vfs.list(dir).unwrap();
        files.sort();
        assert_eq!(files, ["test.db", "test.wal-0000000001"]);
        assert!(vfs.file_len(&wal::wal_path(dir, "test", 1)) < 4096, "the log was begun with the spare left");
        drop(db);
    }

    // Whoever sends the log to the servers that keep it asks this while
    // it has nothing to send. A checkpoint that begins the next log
    // file holds the log's end until those servers have the last one,
    // which only that sender can bring about: it must not wait for it.
    #[cfg(feature = "cluster")]
    #[test]
    fn what_a_sender_of_the_log_asks_is_answered_while_a_checkpoint_waits_for_it() {
        use std::sync::mpsc::channel;
        let db = Database::create(Arc::new(crate::vfs::MemVfs::new()), Path::new("/d"), "t", Arc::new(PageCache::new(1 << 20)), 1, Options::default()).unwrap();
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        txn.ddl(&database_protocol::message::Ddl::CreateTable { def: TableDef::new("t").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]), if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let ((waiting, waits), (sent, sends)) = (channel(), channel::<()>());
        let (waiting, sends) = (Mutex::new(waiting), Mutex::new(sends));
        db.keep_log_elsewhere(Arc::new(move |_, _| {
            let _ = waiting.lock().unwrap().send(());
            let _ = sends.lock().unwrap().recv();
            Ok(())
        }));
        let checkpointing = std::thread::spawn({
            let db = db.clone();
            move || db.checkpoint()
        });
        waits.recv().unwrap();
        let (answer, answered) = channel();
        std::thread::spawn({
            let db = db.clone();
            move || answer.send(db.log_layered())
        });
        let layered = answered.recv_timeout(Duration::from_secs(30));
        // The log has been sent: the checkpoint goes on.
        drop(sent);
        checkpointing.join().unwrap().unwrap();
        assert_eq!(layered, Ok(None), "it waited for the checkpoint that waits for its sender");
    }
}
