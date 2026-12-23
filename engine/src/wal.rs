//! The write-ahead log: what makes a commit durable.
//!
//! A transaction's changes are appended here as one record and synced
//! before the commit is acknowledged; the data file catches up later, at a
//! checkpoint. After a crash the data file is as of its last checkpoint
//! and the records after it are applied again.
//!
//! The log is a sequence of files, one per checkpoint interval, named by a
//! generation number. A checkpoint starts a new file, and once it is on
//! disk lets go of the older files: one is kept, written over with zeros,
//! to be the next file begun (`let_go`), and any other is deleted.
//!
//! ```text
//! file    header (36 bytes): magic, generation, the data file's uuid, CRC
//! record  length (u32), CRC-32 (u32), bytes
//! ```
//!
//! A record's CRC covers the generation and the record's offset as well as
//! its bytes, so nothing left over from another file or another place can
//! pass for a record. Reading stops at the first record that does not
//! check: that is the torn tail of a crash, and nothing after it was ever
//! acknowledged. That is said only of bytes that were read. A read that
//! fails says nothing about what the file holds, and is an error.
//!
//! A file is synced whole before the next is begun, so only the newest
//! can end short. To hold a disk to that, the first record written to a
//! file that follows one with records is preceded by a record of the
//! log's own, a **link**, that says where those records ended. A file
//! that ends anywhere else has lost records since, to a sync that lied or
//! to damage, and what the next file holds must not be applied over the
//! gap. A file that never gets a record needs no link and has none: a
//! server stopped in good order leaves a log that says nothing new.
//!
//! A file that grows with every record makes every sync slow: the file
//! system must then commit the file's new length as well as its bytes,
//! which here took four times as long as the bytes alone. So a busy log
//! is grown ahead of its records, by zeros, in steps that double to a
//! megabyte, and a record is then written over room the file already
//! has. A record is never empty, so the zeros end the log for a reader.
//!
//! A log that is kept beyond its checkpoint (see `archive.rs`) is asked
//! what the database held at a moment, which the changes alone do not
//! say. Such a log **stamps** its records: each begins with a byte no
//! change begins with, and the time of the commit after it. A log that
//! is not kept writes its records as it always did.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::error::{Error, Result};
use crate::vfs::{read_exact_at, File, Vfs};

const MAGIC: &[u8; 8] = b"dbwal001";
const HEADER_LEN: u64 = 36;
/// No record is longer than this. A length beyond it is damage.
const MAX_RECORD: u32 = 1 << 30;
/// How far ahead of its records a log file is grown: nothing at first,
/// so that a file which gets one record costs no more than the record,
/// then from the least of these to the most, doubling.
const GROW_LEAST: u64 = 16 * 1024;
const GROW_MOST: u64 = 1024 * 1024;
/// The first byte of a link. No transaction's record begins with it
/// (`write.rs` numbers what a record holds from 1), and a build that
/// knows nothing of links refuses the record rather than pass it over.
const LINK: u8 = 0xF0;
/// A link: that byte, and where the records of the file before ended.
const LINK_LEN: usize = 9;
/// The first byte of a stamped record: a commit's time, in microseconds
/// since the epoch, and then its changes. Like a link's, it is a byte no
/// change begins with, so a build that knows nothing of stamps refuses
/// the record rather than read a time as a change.
const STAMP: u8 = 0xF1;
/// The first byte of a seal: the record that ends a log file's copy in
/// the archive, with a time no commit in the file was made after and
/// every commit in a later file was. A file in the data directory has
/// none.
const SEAL: u8 = 0xF2;
/// What a stamp adds to a record: that byte and the time.
pub const STAMP_LEN: usize = 9;
/// Where a file's first record begins.
pub const FIRST_RECORD: u64 = HEADER_LEN;

pub fn wal_path(dir: &Path, name: &str, generation: u64) -> PathBuf {
    dir.join(format!("{name}.wal-{generation:010}"))
}

/// The generation in a log file's name, if `file` is one of `name`'s.
pub fn wal_generation(name: &str, file: &str) -> Option<u64> {
    file.strip_prefix(name)?.strip_prefix(".wal-")?.parse().ok()
}

fn header(generation: u64, uuid: &[u8; 16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN as usize);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&generation.to_le_bytes());
    out.extend_from_slice(uuid);
    let crc = crc32fast::hash(&out);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

fn record_crc(generation: u64, offset: u64, bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&generation.to_le_bytes());
    hasher.update(&offset.to_le_bytes());
    hasher.update(bytes);
    hasher.finalize()
}

/// The CRC of a record that is `stamp` and then `bytes`.
fn stamped_crc(generation: u64, offset: u64, stamp: &[u8], bytes: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&generation.to_le_bytes());
    hasher.update(&offset.to_le_bytes());
    hasher.update(stamp);
    hasher.update(bytes);
    hasher.finalize()
}

struct Tail {
    file: Arc<dyn File>,
    generation: u64,
    /// Where the records of the file before this one ended, to be said
    /// with this file's first record: 0 once said, or with nothing to
    /// say.
    link: u64,
    offset: u64,
    /// How long the file is: records are written before this where they
    /// can be.
    allocated: u64,
    /// How far past a record the file is grown when next it must grow.
    grow: u64,
    /// The newest version whose record is fully appended.
    appended: u64,
    /// The newest version that has a record at all.
    last_record: u64,
    /// The time the newest stamp gave, which the next will not be
    /// before: a clock set back does not put a later commit earlier.
    stamped: i64,
}

struct Synced {
    /// Every version up to this one is on disk.
    version: u64,
    syncing: bool,
    failed: bool,
}

pub struct Wal {
    vfs: Arc<dyn Vfs>,
    dir: PathBuf,
    name: String,
    uuid: [u8; 16],
    tail: Mutex<Tail>,
    synced: Mutex<Synced>,
    wake: Condvar,
    /// Syncs of the log made for commits: how many commits each covered
    /// is the commits over this. None are made, and none counted, while
    /// `sync` is false.
    pub syncs: AtomicU64,
    /// When false, `sync_to` returns at once: commits are then only as
    /// durable as the operating system makes them.
    pub sync: bool,
    /// Whether each record says when its commit was made.
    stamp: bool,
    /// Where the log is kept beside this server's disk, if it is: asked
    /// after each sync, with the file and how far its records go, and
    /// answered once they are there too. A record counts as on disk
    /// only then (`docs/SCALING.md`, section 4). An error is the log's:
    /// it has then failed, as after a sync that did.
    #[cfg(feature = "cluster")]
    kept_elsewhere: std::sync::OnceLock<Kept>,
}

/// Has the log's records, up to a place in a file, kept elsewhere.
#[cfg(feature = "cluster")]
pub type Kept = Arc<dyn Fn(u64, u64) -> std::io::Result<()> + Send + Sync>;

fn failed() -> Error {
    Error::Io(std::io::Error::other("an earlier write to the log failed"))
}

impl Wal {
    /// The file being written, and how far its records are on disk.
    ///
    /// A panic while one of these was held (under a write or a sync of
    /// the log, in whatever the file system is made of) leaves a log
    /// whose state in memory is half changed. It has stopped: `stopped`
    /// says so to whoever would write to it or wait on it, as after a
    /// write that failed. Whoever only asks where it stands (its size
    /// for `stats`) is answered from what is there, and does not panic
    /// in its turn.
    fn tail(&self) -> MutexGuard<'_, Tail> {
        self.tail.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn synced(&self) -> MutexGuard<'_, Synced> {
        self.synced.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopped(&self) -> bool {
        self.tail.is_poisoned() || self.synced.is_poisoned()
    }

    /// Starts a new log file of the given generation, replacing any file
    /// of that name. `version` is the newest committed version so far.
    pub fn create(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, uuid: [u8; 16], generation: u64, version: u64, sync: bool) -> Result<Wal> {
        Self::create_after(vfs, dir, name, uuid, generation, version, sync, 0)
    }

    /// The same, for a file that follows another: `previous` is where
    /// the records of the file before it ended, or 0 if it held none or
    /// there is none. The file will say so with its first record.
    #[allow(clippy::too_many_arguments)]
    pub fn create_after(vfs: Arc<dyn Vfs>, dir: &Path, name: &str, uuid: [u8; 16], generation: u64, version: u64, sync: bool, previous: u64) -> Result<Wal> {
        let (file, room) = Self::start_file(&*vfs, dir, name, &uuid, generation)?;
        Ok(Wal {
            vfs,
            dir: dir.to_path_buf(),
            name: name.to_string(),
            uuid,
            tail: Mutex::new(Tail { file, generation, link: previous, offset: HEADER_LEN, allocated: room, grow: 0, appended: version, last_record: version, stamped: 0 }),
            synced: Mutex::new(Synced { version, syncing: false, failed: false }),
            wake: Condvar::new(),
            syncs: AtomicU64::new(0),
            sync,
            stamp: false,
            #[cfg(feature = "cluster")]
            kept_elsewhere: std::sync::OnceLock::new(),
        })
    }

    /// Has every sync from now on followed by `keep`: see
    /// `kept_elsewhere`. Once, for the log's life.
    #[cfg(feature = "cluster")]
    pub fn keep_elsewhere(&self, keep: Kept) {
        let _ = self.kept_elsewhere.set(keep);
    }

    /// Whether a sync of the log waits for another server as well.
    #[cfg(feature = "cluster")]
    pub fn is_kept_elsewhere(&self) -> bool {
        self.kept_elsewhere.get().is_some()
    }

    /// Has every record from now on say when its commit was made, none
    /// earlier than `floor`: the newest time the log already holds.
    pub fn stamping(mut self, floor: i64) -> Wal {
        self.stamp = true;
        self.tail.get_mut().unwrap().stamped = floor;
        self
    }

    /// A time no commit made so far is stamped after, and every commit
    /// made from now on is stamped after: the two sides of it share no
    /// time, so that "the commits made up to this time" is exactly one
    /// side. The caller holds the write lock, so that no commit is being
    /// made. 0 for a log that does not stamp.
    pub fn moment(&self) -> i64 {
        if !self.stamp {
            return 0;
        }
        let mut tail = self.tail();
        let moment = tail.stamped.max(database_protocol::time::now_micros());
        tail.stamped = moment + 1;
        moment
    }

    /// Where the newest record ends: the file and the byte.
    pub fn position(&self) -> (u64, u64) {
        let tail = self.tail();
        (tail.generation, tail.offset)
    }

    /// Begins the log file `generation`: the spare, if there is one
    /// (`let_go`), or else a new file. Returns it, and how long it is:
    /// past the header, the spare is zeros, room records are written
    /// over.
    fn start_file(vfs: &dyn Vfs, dir: &Path, name: &str, uuid: &[u8; 16], generation: u64) -> Result<(Arc<dyn File>, u64)> {
        let path = wal_path(dir, name, generation);
        let spare = spare_path(dir, name);
        let (file, room) = if vfs.exists(&spare) {
            vfs.rename(&spare, &path)?;
            let file = vfs.open(&path, false)?;
            let room = file.len()?.max(HEADER_LEN);
            (file, room)
        } else {
            let file = vfs.open(&path, true)?;
            file.set_len(0)?;
            (file, HEADER_LEN)
        };
        file.write_at(&header(generation, uuid), 0)?;
        // The file must exist, under its name, before any commit relies
        // on it.
        file.sync()?;
        vfs.sync_dir(dir)?;
        Ok((file, room))
    }

    pub fn generation(&self) -> u64 {
        self.tail().generation
    }

    /// Bytes in the current file.
    pub fn size(&self) -> u64 {
        self.tail().offset
    }

    /// Appends the record that commits `version`. The caller holds the
    /// database's write lock, so appends never interleave.
    pub fn append(&self, version: u64, bytes: &[u8]) -> Result<()> {
        debug_assert!(!bytes.is_empty(), "an empty record would read as the end of the log");
        // What a reader would take for damage must not be written: the
        // commit fails here, whole, instead of being lost at recovery.
        let stamp_len = if self.stamp { STAMP_LEN } else { 0 };
        if bytes.len() + stamp_len > MAX_RECORD as usize {
            return Err(Error::db(
                database_protocol::error::ErrorCode::OutOfRange,
                format!("the transaction's changes take {} bytes of log, and one transaction may take {MAX_RECORD}: commit it in parts", bytes.len() + stamp_len),
            ));
        }
        if self.synced().failed || self.stopped() {
            return Err(failed());
        }
        let mut tail = self.tail();
        let mut frame = Vec::with_capacity(bytes.len() + 16 + LINK_LEN + stamp_len);
        if tail.link > 0 {
            // The file's first record: the link goes before it, in the
            // same write.
            let mut link = [LINK; LINK_LEN];
            link[1..].copy_from_slice(&tail.link.to_le_bytes());
            frame.extend_from_slice(&(LINK_LEN as u32).to_le_bytes());
            frame.extend_from_slice(&record_crc(tail.generation, tail.offset, &link).to_le_bytes());
            frame.extend_from_slice(&link);
        }
        let at = tail.offset + frame.len() as u64;
        if self.stamp {
            let mut stamp = [STAMP; STAMP_LEN];
            tail.stamped = tail.stamped.max(database_protocol::time::now_micros());
            stamp[1..].copy_from_slice(&tail.stamped.to_le_bytes());
            frame.extend_from_slice(&((bytes.len() + STAMP_LEN) as u32).to_le_bytes());
            frame.extend_from_slice(&stamped_crc(tail.generation, at, &stamp, bytes).to_le_bytes());
            frame.extend_from_slice(&stamp);
        } else {
            frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            frame.extend_from_slice(&record_crc(tail.generation, at, bytes).to_le_bytes());
        }
        frame.extend_from_slice(bytes);
        let end = tail.offset + frame.len() as u64;
        let mut written = tail.file.write_at(&frame, tail.offset);
        if written.is_ok() && end > tail.allocated {
            // The file grew: grow it further, for the records to come.
            if tail.grow > 0 {
                written = tail.file.write_at(&vec![0u8; tail.grow as usize], end);
            }
            tail.allocated = end + tail.grow;
            tail.grow = (tail.grow * 2).clamp(GROW_LEAST, GROW_MOST);
        }
        if let Err(e) = written {
            self.synced().failed = true;
            return Err(e.into());
        }
        tail.offset = end;
        tail.link = 0;
        tail.appended = version;
        tail.last_record = version;
        Ok(())
    }

    /// Notes that `version` committed without a record of its own: it
    /// changed only what need not survive a crash. If every record before
    /// it is on disk already, so is it, without a sync.
    pub fn skip(&self, version: u64) {
        let mut tail = self.tail();
        tail.appended = version;
        let mut synced = self.synced();
        if synced.version >= tail.last_record {
            synced.version = version;
        }
    }

    /// Returns once `version` is on disk. Callers arriving together share
    /// one sync: the first does it for everything appended so far, the
    /// rest wait for it. Returns the newest version now durable.
    pub fn sync_to(&self, version: u64) -> Result<u64> {
        /// Whoever syncs for the others, should it panic under the sync:
        /// the log has then failed, and those who wait on it are told,
        /// who would otherwise wait for a sync nobody is making.
        struct Syncing<'a>(&'a Wal, bool);
        impl Drop for Syncing<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() && !self.1 {
                    let mut synced = self.0.synced();
                    synced.syncing = false;
                    synced.failed = true;
                    self.0.wake.notify_all();
                }
            }
        }
        let mut synced = self.synced();
        loop {
            if synced.failed || self.stopped() {
                return Err(failed());
            }
            if synced.version >= version {
                return Ok(synced.version);
            }
            if synced.syncing {
                synced = self.wake.wait(synced).unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            synced.syncing = true;
            drop(synced);
            let syncing = Syncing(self, std::thread::panicking());
            #[cfg(not(feature = "cluster"))]
            let (file, appended) = {
                let tail = self.tail();
                (tail.file.clone(), tail.appended)
            };
            #[cfg(feature = "cluster")]
            let (file, appended, at) = {
                let tail = self.tail();
                (tail.file.clone(), tail.appended, (tail.generation, tail.offset))
            };
            let result = if self.sync { file.sync() } else { Ok(()) };
            // On this disk, and then wherever else it is kept: only
            // then is it what a commit waits for.
            #[cfg(feature = "cluster")]
            let result = match (result, self.kept_elsewhere.get()) {
                (Ok(()), Some(keep)) => keep(at.0, at.1),
                (result, _) => result,
            };
            drop(syncing);
            if self.sync {
                self.syncs.fetch_add(1, Ordering::Relaxed);
            }
            synced = self.synced();
            synced.syncing = false;
            match result {
                // Unless the log failed meanwhile, under a rotation.
                Ok(()) if !synced.failed => synced.version = synced.version.max(appended),
                Ok(()) => {}
                Err(_) => synced.failed = true,
            }
            self.wake.notify_all();
        }
    }

    /// The newest version known to be on disk.
    pub fn synced_version(&self) -> u64 {
        self.synced().version
    }

    /// Starts the next file. Everything appended so far is synced first,
    /// so a checkpoint that later deletes the old file loses nothing.
    /// Called with the write lock held. Returns the new generation.
    pub fn rotate(&self) -> Result<u64> {
        // A sync of this file that failed is never tried again: the
        // system may have dropped what it was to write, and this one
        // would then report success without it, and call every commit
        // in the file durable.
        if self.stopped() || self.synced().failed {
            return Err(failed());
        }
        let mut tail = self.tail();
        let result = (|| {
            tail.file.sync()?;
            // All of the file that ends here is kept wherever the log
            // is, before the next is begun.
            #[cfg(feature = "cluster")]
            if let Some(keep) = self.kept_elsewhere.get() {
                keep(tail.generation, tail.offset)?;
            }
            let generation = tail.generation + 1;
            let (file, room) = Self::start_file(&*self.vfs, &self.dir, &self.name, &self.uuid, generation)?;
            Ok::<_, Error>((generation, file, room))
        })();
        let mut synced = self.synced();
        // A commit's sync of the same file may have failed while this
        // one ran, and taken the error this one would have been given.
        if synced.failed {
            return Err(failed());
        }
        match result {
            Ok((generation, file, room)) => {
                synced.version = synced.version.max(tail.appended);
                self.wake.notify_all();
                // A file that holds a record holds a transaction's.
                tail.link = if tail.offset > HEADER_LEN { tail.offset } else { 0 };
                tail.file = file;
                tail.generation = generation;
                tail.offset = HEADER_LEN;
                tail.allocated = room;
                tail.grow = 0;
                Ok(generation)
            }
            Err(e) => {
                synced.failed = true;
                self.wake.notify_all();
                Err(e)
            }
        }
    }

    /// Deletes the log files older than `generation`, once a checkpoint
    /// has made them unnecessary.
    pub fn remove_before(&self, generation: u64) -> Result<()> {
        remove_logs(&*self.vfs, &self.dir, &self.name, |g| g < generation)
    }
}

/// What the spare is named after the database (`let_go`).
const SPARE: &str = ".wal-spare";
/// The spare while it is being overwritten.
const ZEROING: &str = "--zeroing";
/// The longest file kept as the spare. A file begun with the spare is as
/// long as it at least, so the spare keeps its length from one file to
/// the next, and holds that much of the disk between them.
const SPARE_MOST: u64 = 64 << 20;
/// How much of the spare is overwritten at a time.
const ZERO_PIECE: u64 = 1 << 20;

fn spare_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{SPARE}"))
}

fn zeroing_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}{SPARE}{ZEROING}"))
}

/// Lets go of the log file `generation`, which a checkpoint has passed:
/// keeps it as the spare if there is none, and otherwise removes it.
/// The caller syncs the directory after a removal, and holds what makes
/// it the only one letting go of log files.
///
/// A file kept is renamed out of the log, written over with zeros a
/// megabyte at a time, each sent to the disk as it is written (as the
/// archive's copies are), synced, and only then renamed to be the spare,
/// which the next file begun is (`Wal::start_file`). Its zeros are room
/// the records are written over, as a grown file's are, and end the log
/// for a reader. It is never read as a log under a log's name: the
/// rename out is synced before the zeros are written. A file left half
/// written over by a stop is replaced by the next one renamed out.
///
/// Kept rather than removed because where the file system discards what
/// a file held as it lets go of it (Linux's `discard`), removing a file
/// of megabytes held up every sync of the log until it was done.
pub fn let_go(vfs: &dyn Vfs, dir: &Path, name: &str, generation: u64) -> Result<()> {
    let path = wal_path(dir, name, generation);
    let (spare, zeroing) = (spare_path(dir, name), zeroing_path(dir, name));
    let file = vfs.open(&path, false)?;
    let len = file.len()?;
    if len > SPARE_MOST || vfs.exists(&spare) {
        drop(file);
        return Ok(vfs.remove(&path)?);
    }
    vfs.rename(&path, &zeroing)?;
    vfs.sync_dir(dir)?;
    let zeros = vec![0u8; ZERO_PIECE as usize];
    let mut at = 0;
    while at < len {
        let n = (len - at).min(ZERO_PIECE);
        file.write_at(&zeros[..n as usize], at)?;
        file.write_back(at, n)?;
        at += n;
    }
    file.sync()?;
    drop(file);
    Ok(vfs.rename(&zeroing, &spare)?)
}

/// Lets go of the log files before `generation` (`let_go`), and syncs
/// the directory.
pub fn let_go_before(vfs: &dyn Vfs, dir: &Path, name: &str, generation: u64) -> Result<()> {
    let old: Vec<u64> = list_logs(vfs, dir, name)?.into_iter().filter(|g| *g < generation).collect();
    for &g in &old {
        let_go(vfs, dir, name, g)?;
    }
    if !old.is_empty() {
        vfs.sync_dir(dir)?;
    }
    Ok(())
}

/// Deletes all of `name`'s log files, its spare among them.
pub fn remove_all_logs(vfs: &dyn Vfs, dir: &Path, name: &str) -> Result<()> {
    if remove_spare(vfs, dir, name)? {
        vfs.sync_dir(dir)?;
    }
    remove_logs(vfs, dir, name, |_| true)
}

/// Removes `name`'s spare, and one half made, if it has them. True if
/// it removed one: the caller syncs the directory.
pub fn remove_spare(vfs: &dyn Vfs, dir: &Path, name: &str) -> Result<bool> {
    let mut removed = false;
    for path in [spare_path(dir, name), zeroing_path(dir, name)] {
        if vfs.exists(&path) {
            vfs.remove(&path)?;
            removed = true;
        }
    }
    Ok(removed)
}

/// Deletes the log files of `name` whose generation `which` selects.
pub fn remove_logs(vfs: &dyn Vfs, dir: &Path, name: &str, which: impl Fn(u64) -> bool) -> Result<()> {
    let mut removed = false;
    for file in vfs.list(dir)? {
        if wal_generation(name, &file).is_some_and(&which) {
            vfs.remove(&dir.join(&file))?;
            removed = true;
        }
    }
    if removed {
        vfs.sync_dir(dir)?;
    }
    Ok(())
}

/// The generations of `name`'s log files in `dir`, ascending.
pub fn list_logs(vfs: &dyn Vfs, dir: &Path, name: &str) -> Result<Vec<u64>> {
    let mut generations: Vec<u64> = vfs.list(dir)?.iter().filter_map(|file| wal_generation(name, file)).collect();
    generations.sort_unstable();
    Ok(generations)
}

/// How the reading of a log file ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// At the end of what was written: the end of the file, or room the
    /// file was grown by and never written over.
    Clean,
    /// At something that is not a whole record. In the newest file that
    /// is the tail a crash tore, and nothing after it was acknowledged.
    /// In any older file it is damage: the file was synced whole before
    /// the next was begun.
    Torn,
}

/// What reading one log file found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Replayed {
    pub end: End,
    /// Where its records ended: 0 for a file that holds none of this
    /// data file's, for want of a header.
    pub at: u64,
    /// Where the file says the records of the file before it ended: 0
    /// if it says nothing, for having no records of its own or because
    /// that file had none.
    pub after: u64,
    /// The time the file's seal gives, for a copy that has one: 0 if
    /// it has none.
    pub sealed: i64,
}

/// One transaction's record, as a reader of the log is given it.
#[derive(Clone, Copy, Debug)]
pub struct Commit<'a> {
    /// Where the record ends in its file: with the file's generation,
    /// the commit's position in the log.
    pub end: u64,
    /// When the commit was made, if the log was stamping.
    pub time: Option<i64>,
    /// What the transaction changed: see `write.rs`.
    pub changes: &'a [u8],
}

/// Reads one log file, calling `on_record` with each transaction's record
/// that checks, in order, and stops at the first that does not, saying
/// how and where. A file whose header is missing or torn holds nothing
/// and ends torn; a whole file of another data file holds nothing of this
/// one's.
///
/// A file ends where its length says it does, or at bytes that were read
/// and do not check. A read that fails is neither: the records may all
/// be there, so it is returned as the error it is, and the caller must
/// not go on to delete the file.
pub fn replay(vfs: &dyn Vfs, dir: &Path, name: &str, uuid: &[u8; 16], generation: u64, on_record: &mut dyn FnMut(Commit) -> Result<()>) -> Result<Replayed> {
    replay_from(vfs, dir, name, uuid, generation, HEADER_LEN, on_record)
}

/// `replay`, from byte `from` of the file on: see `replay_file_from`.
pub fn replay_from(vfs: &dyn Vfs, dir: &Path, name: &str, uuid: &[u8; 16], generation: u64, from: u64, on_record: &mut dyn FnMut(Commit) -> Result<()>) -> Result<Replayed> {
    let file = vfs.open(&wal_path(dir, name, generation), false)?;
    replay_file_from(&*file, uuid, generation, from, on_record)
}

/// `replay`, of a log file under whatever name it was opened by: a copy
/// of one reads as the file it was copied from.
pub fn replay_file(file: &dyn File, uuid: &[u8; 16], generation: u64, on_record: &mut dyn FnMut(Commit) -> Result<()>) -> Result<Replayed> {
    replay_file_from(file, uuid, generation, HEADER_LEN, on_record)
}

/// `replay_file`, from byte `from` on, where a record of the file ends
/// (a commit's `end`): the records before it are not read, and where
/// the file before ended (`after`) is not known, and said as 0.
pub fn replay_file_from(file: &dyn File, uuid: &[u8; 16], generation: u64, from: u64, on_record: &mut dyn FnMut(Commit) -> Result<()>) -> Result<Replayed> {
    let len = file.len()?;
    let nothing = |end| Replayed { end, at: 0, after: 0, sealed: 0 };
    let mut head = vec![0u8; HEADER_LEN as usize];
    if len < HEADER_LEN {
        return Ok(nothing(End::Torn));
    }
    read_exact_at(file, &mut head, 0)?;
    if head != header(generation, uuid) {
        // Whole, but another data file's: left from a database that had
        // this name before. Anything else in a header's place is damage.
        let whole = head[..8] == MAGIC[..] && crc32fast::hash(&head[..32]).to_le_bytes() == head[32..];
        return Ok(nothing(if whole { End::Clean } else { End::Torn }));
    }
    let mut offset = from.clamp(HEADER_LEN, len);
    let mut after = 0;
    // Where the records end, and the seal after them if there is one.
    let (mut at, mut sealed) = (offset, 0);
    loop {
        let ended = |end| Replayed { end, at, after, sealed };
        if offset == len {
            return Ok(ended(End::Clean));
        }
        let mut prefix = [0u8; 8];
        if offset + 8 > len {
            // Too few bytes for a record to begin. A record may end that
            // close to the end of the room its file was grown by, and
            // those bytes are then that room's zeros: the end of what
            // was written. Anything else there is a record cut short.
            // (A file cut inside a record whose first bytes are zero
            // reads the same, and is told apart where it matters: an
            // older file by where the next says it ended, and the
            // newest by nothing, since either way the record is not
            // there.)
            let left = (len - offset) as usize;
            read_exact_at(file, &mut prefix[..left], offset)?;
            return Ok(ended(if prefix[..left].iter().all(|byte| *byte == 0) { End::Clean } else { End::Torn }));
        }
        read_exact_at(file, &mut prefix, offset)?;
        let size = u32::from_le_bytes(prefix[..4].try_into().unwrap());
        let crc = u32::from_le_bytes(prefix[4..].try_into().unwrap());
        // No record is empty: a length of zero is the room a file was
        // grown by and not yet written over.
        if size == 0 {
            return Ok(ended(if crc == 0 { End::Clean } else { End::Torn }));
        }
        if size > MAX_RECORD || offset + 8 + u64::from(size) > len {
            return Ok(ended(End::Torn));
        }
        let mut bytes = vec![0u8; size as usize];
        read_exact_at(file, &mut bytes, offset + 8)?;
        if record_crc(generation, offset, &bytes) != crc {
            return Ok(ended(End::Torn));
        }
        let end = offset + 8 + u64::from(size);
        if bytes[0] == SEAL && bytes.len() == STAMP_LEN {
            sealed = i64::from_le_bytes(bytes[1..].try_into().unwrap());
            offset = end;
            continue;
        }
        if offset == HEADER_LEN && bytes.len() == LINK_LEN && bytes[0] == LINK {
            after = u64::from_le_bytes(bytes[1..].try_into().unwrap());
        } else if bytes[0] == STAMP && bytes.len() >= STAMP_LEN {
            let time = i64::from_le_bytes(bytes[1..STAMP_LEN].try_into().unwrap());
            on_record(Commit { end, time: Some(time), changes: &bytes[STAMP_LEN..] })?;
        } else {
            on_record(Commit { end, time: None, changes: &bytes })?;
        }
        offset = end;
        at = end;
    }
}

/// What a log file holds beyond the byte `at`, where its records end:
/// how many bytes, and how many of them are not the zeros a file is
/// grown by. For saying how much is let go of with a tail that does not
/// check.
pub fn beyond(vfs: &dyn Vfs, dir: &Path, name: &str, generation: u64, at: u64) -> Result<(u64, u64)> {
    let file = vfs.open(&wal_path(dir, name, generation), false)?;
    let len = file.len()?;
    let mut written = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    let mut offset = at.min(len);
    while offset < len {
        let n = (len - offset).min(buf.len() as u64) as usize;
        read_exact_at(&*file, &mut buf[..n], offset)?;
        written += buf[..n].iter().filter(|byte| **byte != 0).count() as u64;
        offset += n as u64;
    }
    Ok((len - at.min(len), written))
}

/// A seal to follow the records of a copy of log file `generation` that
/// end at `at`: see `SEAL`.
pub fn seal(generation: u64, at: u64, time: i64) -> Vec<u8> {
    let mut record = [SEAL; STAMP_LEN];
    record[1..].copy_from_slice(&time.to_le_bytes());
    let mut out = Vec::with_capacity(8 + STAMP_LEN);
    out.extend_from_slice(&(STAMP_LEN as u32).to_le_bytes());
    out.extend_from_slice(&record_crc(generation, at, &record).to_le_bytes());
    out.extend_from_slice(&record);
    out
}

/// A log file's first bytes, for whoever writes a copy of one.
pub fn file_header(generation: u64, uuid: &[u8; 16]) -> Vec<u8> {
    header(generation, uuid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MemVfs;

    const UUID: [u8; 16] = [7; 16];

    fn records(vfs: &MemVfs, generation: u64) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        replay(vfs, Path::new("/d"), "t", &UUID, generation, &mut |r| {
            out.push(r.changes.to_vec());
            Ok(())
        })
        .unwrap();
        out
    }

    #[test]
    fn appended_records_are_read_back_in_order() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        for v in 1..=50u64 {
            wal.append(v, &vec![v as u8; (v * 37 % 900) as usize]).unwrap();
        }
        assert_eq!(wal.sync_to(50).unwrap(), 50);
        let got = records(&vfs, 1);
        assert_eq!(got.len(), 50);
        assert!(got.iter().enumerate().all(|(i, r)| r.len() == ((i as u64 + 1) * 37 % 900) as usize));
    }

    #[test]
    fn a_crash_keeps_every_synced_record_and_a_prefix_of_the_rest() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        for v in 1..=10u64 {
            wal.append(v, &[v as u8; 600]).unwrap();
        }
        wal.sync_to(10).unwrap();
        for v in 11..=20u64 {
            wal.append(v, &[v as u8; 600]).unwrap();
        }
        for seed in 0..200 {
            let got = records(&vfs.crash_image(seed), 1);
            assert!(got.len() >= 10 && got.len() <= 20, "seed {seed}: {} records", got.len());
            for (i, r) in got.iter().enumerate() {
                assert_eq!(r, &vec![i as u8 + 1; 600], "seed {seed}: records come back whole and in order");
            }
        }
    }

    /// The bytes of the file at `path`.
    fn bytes_of(vfs: &dyn Vfs, path: &Path) -> Vec<u8> {
        let file = vfs.open(path, false).unwrap();
        let mut buf = vec![0u8; file.len().unwrap() as usize];
        read_exact_at(&*file, &mut buf, 0).unwrap();
        buf
    }

    /// Lets go of a file of the log "t" in /d, then has `begin` begin
    /// file 3, given the log writing file 2 after it, and checks that
    /// file 3 is the spare, with its records written over its room and
    /// nothing else written to it.
    fn begun_with_the_spare(begin: impl FnOnce(Wal, Arc<dyn Vfs>) -> Wal) {
        use crate::vfs::noted::{Note, NotingVfs};
        let vfs = Arc::new(NotingVfs { vfs: MemVfs::new(), notes: Default::default() });
        let dir = Path::new("/d");
        let wal = Wal::create(vfs.clone(), dir, "t", UUID, 1, 0, true).unwrap();
        // More than one piece of zeros.
        for v in 1..=200u64 {
            wal.append(v, &[v as u8; 7000]).unwrap();
        }
        assert_eq!(wal.rotate().unwrap(), 2);
        let len = bytes_of(&*vfs, &wal_path(dir, "t", 1)).len() as u64;
        assert!(len > ZERO_PIECE);
        vfs.notes.lock().unwrap().clear();
        let_go(&*vfs, dir, "t", 1).unwrap();
        // The zeros go to the disk a piece at a time as they are written,
        // and are synced before the file is the spare.
        let pieces = (0..len).step_by(ZERO_PIECE as usize).flat_map(|at| {
            let n = (len - at).min(ZERO_PIECE);
            [Note::Write { offset: at, len: n }, Note::WriteBack { offset: at, len: n }]
        });
        assert_eq!(*vfs.notes.lock().unwrap(), pieces.chain([Note::Sync]).collect::<Vec<_>>());
        assert!(!vfs.exists(&wal_path(dir, "t", 1)));
        assert_eq!(bytes_of(&*vfs, &spare_path(dir, "t")), vec![0; len as usize]);
        assert_eq!(list_logs(&*vfs, dir, "t").unwrap(), [2], "the spare is not a log file");
        wal.append(201, &[1; 700]).unwrap();
        wal.sync_to(201).unwrap();
        let wal = begin(wal, vfs.clone());
        assert_eq!(wal.generation(), 3);
        assert!(!vfs.exists(&spare_path(dir, "t")));
        vfs.notes.lock().unwrap().clear();
        for v in 202..=220u64 {
            wal.append(v, &[v as u8; 700]).unwrap();
        }
        wal.sync_to(220).unwrap();
        let written: u64 = vfs.notes.lock().unwrap().iter().map(|note| if let Note::Write { len, .. } = note { *len } else { 0 }).sum();
        assert_eq!(written, wal.size() - HEADER_LEN);
        assert_eq!(bytes_of(&*vfs, &wal_path(dir, "t", 3)).len() as u64, len);
        let mut read = Vec::new();
        let replayed = replay(&*vfs, dir, "t", &UUID, 3, &mut |r| {
            read.push(r.changes[0]);
            Ok(())
        })
        .unwrap();
        assert_eq!(read, (202..=220u64).map(|v| v as u8).collect::<Vec<_>>());
        assert_eq!(replayed.end, End::Clean);
    }

    #[test]
    fn a_file_let_go_is_kept_as_zeros_and_the_next_file_is_begun_with_it() {
        begun_with_the_spare(|wal, _| {
            wal.rotate().unwrap();
            wal
        });
    }

    #[test]
    fn a_log_begun_after_a_restart_is_begun_with_the_spare() {
        begun_with_the_spare(|wal, vfs| {
            drop(wal);
            Wal::create_after(vfs, Path::new("/d"), "t", UUID, 3, 201, true, 0).unwrap()
        });
    }

    #[test]
    fn a_spare_is_never_found_under_a_log_files_name_after_a_crash() {
        let vfs = MemVfs::new();
        let dir = Path::new("/d");
        let wal = Wal::create(Arc::new(vfs.clone()), dir, "t", UUID, 1, 0, true).unwrap();
        for v in 1..=50u64 {
            wal.append(v, &[v as u8; 700]).unwrap();
        }
        wal.rotate().unwrap();
        let_go(&vfs, dir, "t", 1).unwrap();
        for seed in 0..100 {
            let image = vfs.crash_image(seed);
            assert!(!image.exists(&wal_path(dir, "t", 1)), "seed {seed}");
            let spare = [spare_path(dir, "t"), zeroing_path(dir, "t")].into_iter().find(|path| image.exists(path)).unwrap();
            assert!(bytes_of(&image, &spare).iter().all(|byte| *byte == 0), "seed {seed}");
        }
    }

    #[test]
    fn one_file_is_kept_as_the_spare_and_any_other_is_removed() {
        let vfs = MemVfs::new();
        let dir = Path::new("/d");
        let wal = Wal::create(Arc::new(vfs.clone()), dir, "t", UUID, 1, 0, true).unwrap();
        // Files of different lengths.
        for generation in 1..=3 {
            wal.append(generation, &vec![1; 700 * generation as usize]).unwrap();
            wal.rotate().unwrap();
        }
        let first = vfs.file_len(&wal_path(dir, "t", 1));
        assert_ne!(first, vfs.file_len(&wal_path(dir, "t", 2)));
        let_go(&vfs, dir, "t", 1).unwrap();
        let_go(&vfs, dir, "t", 2).unwrap();
        assert_eq!(list_logs(&vfs, dir, "t").unwrap(), [3, 4]);
        assert_eq!(vfs.file_len(&spare_path(dir, "t")), first);
        // Nor is a file longer than a spare is let be.
        assert!(remove_spare(&vfs, dir, "t").unwrap());
        vfs.open(&wal_path(dir, "t", 3), false).unwrap().set_len(SPARE_MOST + 1).unwrap();
        let_go(&vfs, dir, "t", 3).unwrap();
        assert_eq!(list_logs(&vfs, dir, "t").unwrap(), [4]);
        assert!(!vfs.exists(&spare_path(dir, "t")));
    }

    #[test]
    fn removing_all_of_a_logs_files_removes_its_spare_and_one_half_made() {
        let vfs = MemVfs::new();
        let dir = Path::new("/d");
        let wal = Wal::create(Arc::new(vfs.clone()), dir, "t", UUID, 1, 0, true).unwrap();
        wal.append(1, &[1; 700]).unwrap();
        wal.rotate().unwrap();
        let_go(&vfs, dir, "t", 1).unwrap();
        vfs.open(&zeroing_path(dir, "t"), true).unwrap().write_at(&[1; 100], 0).unwrap();
        remove_all_logs(&vfs, dir, "t").unwrap();
        assert_eq!(vfs.list(dir).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn a_busy_log_is_grown_ahead_of_its_records() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        let file = vfs.open(&wal_path(Path::new("/d"), "t", 1), false).unwrap();
        // One record costs its own bytes and no more.
        wal.append(1, &[1; 100]).unwrap();
        assert_eq!(file.len().unwrap(), HEADER_LEN + 108);
        // From the second on, the file is longer than what it holds, and
        // its length changes for few of them.
        let mut lengths = vec![file.len().unwrap()];
        for v in 2..=3000u64 {
            wal.append(v, &[v as u8; 700]).unwrap();
            let len = file.len().unwrap();
            assert!(len >= wal.size());
            if len != *lengths.last().unwrap() {
                lengths.push(len);
            }
        }
        assert!(lengths.len() < 12, "the file changed length {} times", lengths.len());
        wal.sync_to(3000).unwrap();
        // The zeros beyond the last record end the log for a reader,
        // before a crash and after one.
        assert_eq!(records(&vfs, 1).len(), 3000);
        assert_eq!(records(&vfs.crash_image(5), 1).len(), 3000);
        // A new file starts small again: its header, the link to the
        // file before it, and the one record.
        wal.rotate().unwrap();
        wal.append(3001, &[9; 10]).unwrap();
        let next = vfs.open(&wal_path(Path::new("/d"), "t", 2), false).unwrap();
        assert_eq!(next.len().unwrap(), HEADER_LEN + 8 + LINK_LEN as u64 + 18);
    }

    #[test]
    fn a_file_says_where_the_one_before_it_ended() {
        let read = |vfs: &MemVfs, generation: u64| {
            let mut records = 0;
            let read = replay(vfs, Path::new("/d"), "t", &UUID, generation, &mut |_| {
                records += 1;
                Ok(())
            })
            .unwrap();
            (read, records)
        };
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        // A file with no records leaves the next nothing to say.
        wal.rotate().unwrap();
        for v in 1..=3u64 {
            wal.append(v, &[v as u8; 100]).unwrap();
        }
        let ended = HEADER_LEN + 3 * 108;
        assert_eq!(wal.size(), ended);
        assert_eq!(read(&vfs, 2), (Replayed { end: End::Clean, at: ended, after: 0, sealed: 0 }, 3));
        // A file that has no record yet says nothing either, and is as
        // files were before there were links.
        wal.rotate().unwrap();
        assert_eq!(vfs.file_len(&wal_path(Path::new("/d"), "t", 3)), HEADER_LEN);
        assert_eq!(read(&vfs, 3), (Replayed { end: End::Clean, at: HEADER_LEN, after: 0, sealed: 0 }, 0));
        // Its first record brings the link with it. The link is not a
        // transaction's record, and later records bring none.
        wal.append(4, &[4; 50]).unwrap();
        wal.append(5, &[5; 50]).unwrap();
        wal.sync_to(5).unwrap();
        let linked = HEADER_LEN + 8 + LINK_LEN as u64;
        assert_eq!(read(&vfs, 3), (Replayed { end: End::Clean, at: linked + 2 * 58, after: ended, sealed: 0 }, 2));
        // The same for a file begun when a database is opened.
        let wal = Wal::create_after(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 7, 5, true, 500).unwrap();
        assert_eq!(wal.size(), HEADER_LEN);
        wal.rotate().unwrap();
        assert_eq!(read(&vfs, 7), (Replayed { end: End::Clean, at: HEADER_LEN, after: 0, sealed: 0 }, 0));
        wal.append(6, &[6; 10]).unwrap();
        assert_eq!(read(&vfs, 8), (Replayed { end: End::Clean, at: HEADER_LEN + 18, after: 0, sealed: 0 }, 1));
        let wal = Wal::create_after(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 9, 6, true, 500).unwrap();
        wal.append(7, &[7; 10]).unwrap();
        assert_eq!(read(&vfs, 9), (Replayed { end: End::Clean, at: linked + 18, after: 500, sealed: 0 }, 1));
    }

    #[test]
    fn a_reader_is_told_how_a_file_ended() {
        let end = |vfs: &MemVfs| replay(vfs, Path::new("/d"), "t", &UUID, 1, &mut |_| Ok(())).unwrap().end;
        let path = wal_path(Path::new("/d"), "t", 1);
        let written = || {
            let vfs = MemVfs::new();
            let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
            for v in 1..=5u64 {
                wal.append(v, &[v as u8; 300]).unwrap();
            }
            wal.sync_to(5).unwrap();
            vfs
        };
        // Whole, with the room it was grown by still zero after it.
        let vfs = written();
        assert!(vfs.open(&path, false).unwrap().len().unwrap() > HEADER_LEN + 5 * 308);
        assert_eq!(end(&vfs), End::Clean);
        // Cut exactly after a record: nothing says it was ever longer.
        vfs.open(&path, false).unwrap().set_len(HEADER_LEN + 3 * 308).unwrap();
        assert_eq!(end(&vfs), End::Clean);
        // Cut inside a record, or inside the eight bytes before one.
        vfs.open(&path, false).unwrap().set_len(HEADER_LEN + 2 * 308 + 100).unwrap();
        assert_eq!(end(&vfs), End::Torn);
        vfs.open(&path, false).unwrap().set_len(HEADER_LEN + 2 * 308 + 5).unwrap();
        assert_eq!(end(&vfs), End::Torn);
        // A record that no longer checks.
        let vfs = written();
        vfs.open(&path, false).unwrap().write_at(&[0xFF], HEADER_LEN + 308 + 50).unwrap();
        assert_eq!(end(&vfs), End::Torn);
        // A header that is not one.
        let vfs = written();
        vfs.open(&path, false).unwrap().write_at(&[0xFF; 4], 10).unwrap();
        assert_eq!(end(&vfs), End::Torn);
        // The whole log of another data file holds nothing of this one's,
        // and is not damage: it is left from a database that had the
        // name before.
        let vfs = written();
        assert_eq!(replay(&vfs, Path::new("/d"), "t", &[9; 16], 1, &mut |_| panic!("not its records")).unwrap().end, End::Clean);
    }

    #[test]
    fn a_file_whose_last_record_ends_a_few_bytes_short_of_its_room_ends_clean() {
        // A file is grown ahead of its records, and a record may end
        // within the eight bytes before the room does: too few for the
        // next record's length and checksum, and all of them the zeros
        // the file was grown by. That is the end of what was written,
        // not a record cut short: taken for one, it would be damage in
        // any file but the newest, and a start would refuse a log that
        // has nothing wrong with it.
        for short in 1..=7usize {
            let vfs = MemVfs::new();
            let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
            wal.append(1, &[1; 100]).unwrap();
            // The second record grows the file by the least it is grown by.
            wal.append(2, &[2; 100]).unwrap();
            let room = vfs.file_len(&wal_path(Path::new("/d"), "t", 1)) - wal.size();
            assert_eq!(room, GROW_LEAST);
            wal.append(3, &vec![3; room as usize - 8 - short]).unwrap();
            wal.sync_to(3).unwrap();
            assert_eq!(vfs.file_len(&wal_path(Path::new("/d"), "t", 1)) - wal.size(), short as u64);
            let mut records = 0;
            let read = replay(&vfs, Path::new("/d"), "t", &UUID, 1, &mut |_| {
                records += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!((records, read.end, read.at), (3, End::Clean, wal.size()), "{short} bytes of room left");
            // The same bytes, with one of them written to, are a record
            // that was cut short.
            vfs.open(&wal_path(Path::new("/d"), "t", 1), false).unwrap().write_at(&[1], wal.size()).unwrap();
            assert_eq!(replay(&vfs, Path::new("/d"), "t", &UUID, 1, &mut |_| Ok(())).unwrap().end, End::Torn, "{short} bytes, one written to");
        }
    }

    #[test]
    fn a_log_whose_sync_failed_is_not_synced_again_to_begin_the_next_file() {
        use crate::vfs::{Fault, OpKind};
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        wal.append(1, &[1; 100]).unwrap();
        // The sync for that record fails, and what it covered is lost.
        vfs.set_plan(Some(Box::new(|op| if op.kind == OpKind::Sync { Fault::SyncLoses(1) } else { Fault::None })));
        assert!(wal.sync_to(1).is_err());
        vfs.set_plan(None);
        // A second sync of the file would report success without it: so
        // none is made, by a commit or by a checkpoint that begins the
        // next file, and nothing is called on disk that is not.
        let syncs = vfs.ops();
        assert!(wal.sync_to(1).is_err());
        assert!(wal.rotate().is_err(), "the log was synced again to begin its next file");
        assert_eq!(vfs.ops(), syncs, "the disk was written to");
        assert_eq!(wal.synced_version(), 0);
        assert_eq!(wal.generation(), 1);
    }

    #[test]
    fn a_record_too_long_to_read_back_is_not_written() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        // Never touched, so the gigabyte costs no memory.
        let huge = vec![0u8; MAX_RECORD as usize + 1];
        assert!(matches!(wal.append(1, &huge), Err(Error::Db(e)) if e.code == database_protocol::error::ErrorCode::OutOfRange));
        // The log is as it was, and takes the next commit.
        assert_eq!(wal.size(), HEADER_LEN);
        wal.append(1, &[7; 20]).unwrap();
        assert_eq!(wal.sync_to(1).unwrap(), 1);
        assert_eq!(records(&vfs, 1), [vec![7u8; 20]]);
    }

    #[test]
    fn a_flipped_bit_ends_the_log_there() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        for v in 1..=5u64 {
            wal.append(v, &[v as u8; 100]).unwrap();
        }
        wal.sync_to(5).unwrap();
        vfs.corrupt(&wal_path(Path::new("/d"), "t", 1), HEADER_LEN + 2 * 108 + 50);
        assert_eq!(records(&vfs, 1).len(), 2);
        // What lies beyond is three records, and the room the file was
        // grown by: bytes written to, and zeros.
        let (left, written) = beyond(&vfs, Path::new("/d"), "t", 1, HEADER_LEN + 2 * 108).unwrap();
        assert_eq!(left, vfs.file_len(&wal_path(Path::new("/d"), "t", 1)) - (HEADER_LEN + 2 * 108));
        assert!(left > 3 * 108 && (3 * 100..=3 * 108).contains(&written), "{left} bytes, {written} written to");
        // And beyond a log that ends where its records do, nothing is.
        assert_eq!(beyond(&vfs, Path::new("/d"), "t", 1, HEADER_LEN + 5 * 108).unwrap().1, 0);
    }

    #[test]
    fn a_read_that_fails_is_an_error_and_not_the_end_of_the_log() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        for v in 1..=5u64 {
            wal.append(v, &[v as u8; 300]).unwrap();
        }
        wal.sync_to(5).unwrap();
        let path = wal_path(Path::new("/d"), "t", 1);
        // The header, the eight bytes before the third record, and the
        // third record itself: wherever the disk gives no answer, the
        // reader has none either, having passed on what it read before.
        let third = HEADER_LEN + 2 * 308;
        for (unreadable, read_before) in [(0, 0), (third + 4, 2), (third + 8 + 150, 2)] {
            vfs.fail_reads_within(&path, unreadable..unreadable + 1);
            let mut read = 0;
            let end = replay(&vfs, Path::new("/d"), "t", &UUID, 1, &mut |_| {
                read += 1;
                Ok(())
            });
            assert!(matches!(end, Err(Error::Io(_))), "byte {unreadable} cannot be read: {end:?}");
            assert_eq!(read, read_before, "byte {unreadable} cannot be read");
        }
        // The same file, once it can be read, holds every record.
        vfs.fail_reads(None);
        assert_eq!(records(&vfs, 1).len(), 5);
    }

    #[test]
    fn rotation_starts_a_new_file_and_old_ones_can_go() {
        let vfs = MemVfs::new();
        let wal = Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap();
        wal.append(1, b"one").unwrap();
        assert_eq!(wal.rotate().unwrap(), 2);
        assert_eq!(wal.synced_version(), 1, "rotation syncs what was appended");
        wal.append(2, b"two").unwrap();
        wal.sync_to(2).unwrap();
        assert_eq!(list_logs(&vfs, Path::new("/d"), "t").unwrap(), vec![1, 2]);
        assert_eq!(records(&vfs, 1), vec![b"one".to_vec()]);
        assert_eq!(records(&vfs, 2), vec![b"two".to_vec()]);
        wal.remove_before(2).unwrap();
        assert_eq!(list_logs(&vfs, Path::new("/d"), "t").unwrap(), vec![2]);
        // A file of another database, or of another generation's name,
        // holds nothing for this one.
        let mut none = 0;
        replay(&vfs, Path::new("/d"), "t", &[8; 16], 2, &mut |_| {
            none += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(none, 0);
    }

    // `stats` reports these: a log that makes no syncs counts none.
    #[test]
    fn the_syncs_counted_are_the_syncs_made() {
        for sync in [true, false] {
            let wal = Wal::create(Arc::new(MemVfs::new()), Path::new("/d"), "t", UUID, 1, 0, sync).unwrap();
            for version in 1..=3 {
                wal.append(version, b"record").unwrap();
                assert_eq!(wal.sync_to(version).unwrap(), version);
            }
            assert_eq!(wal.syncs.load(Ordering::Relaxed), if sync { 3 } else { 0 }, "with sync {sync}");
        }
    }

    #[test]
    fn concurrent_committers_share_syncs() {
        let vfs = MemVfs::new();
        let wal = Arc::new(Wal::create(Arc::new(vfs.clone()), Path::new("/d"), "t", UUID, 1, 0, true).unwrap());
        let next = Arc::new(Mutex::new(0u64));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (wal, next) = (wal.clone(), next.clone());
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        let version = {
                            let mut n = next.lock().unwrap();
                            *n += 1;
                            wal.append(*n, b"record").unwrap();
                            *n
                        };
                        assert!(wal.sync_to(version).unwrap() >= version);
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(records(&vfs, 1).len(), 1600);
        assert_eq!(wal.synced_version(), 1600);
    }
}
