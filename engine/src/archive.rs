//! The archive: the log kept beyond its checkpoints, in a directory the
//! operator names, so that a database can be had again as it stood at a
//! moment.
//!
//! A checkpoint makes the log files before it unnecessary for recovery
//! and removes them. With an archive, each is first copied there. The
//! log is logical (`wal.rs`), so its records apply to one thing only: the
//! data file they were logged against, as it stood where they begin. A
//! copy of the data file as of a checkpoint is a **base**; a base and the
//! log files that follow it without a break are a database at every
//! commit from the base on.
//!
//! ```text
//! <archive>/shop.5f0c…e1/              one history: a name and a data file's uuid
//!     base-0000000012                  the data file as log file 12 begins
//!     wal-0000000012                   log file 12, as far as its records go
//!     wal-0000000013
//! ```
//!
//! **A history** is the commits made to one data file, which its uuid
//! names. A database dropped and made again under its name is another
//! history; so is a database restored from an archive, which is given a
//! new uuid: what is committed to it after the restore is not what was
//! committed after that moment the first time, and the two must not be
//! taken for one log.
//!
//! **A file is in the archive whole or not at all.** Each is written
//! under another name, synced, and given its own; then the directory is
//! synced. Only then does the data directory let go of the log file it
//! copies. A file whose name ends in `--writing` was being written
//! when the server stopped, and is written again. A file whose sync
//! failed is not taken for written, whatever the directory then shows:
//! it is written again from the log file, which is still there.
//!
//! **A base** is the data file's bytes up to the last page its checkpoint
//! knows of, and after them a trailer: which log file continues from it,
//! a time no commit in it was made after, its length and a CRC of its
//! bytes. It is copied while the server runs, with checkpoints held off:
//! nothing a checkpoint names is written again before the next one, so
//! the bytes copied are that checkpoint, whatever transactions write
//! meanwhile to pages it does not name. Each page the checkpoint names
//! is checked as it is copied, and again whenever a base is read: the
//! trailer's CRC says the base is the bytes that were copied, and only
//! the pages say those were not a damaged data file's.
//!
//! **A log file's copy** is its header and its records: the room the file
//! was grown by is left out, and so is a tail a crash tore, which was
//! never acknowledged. After them comes a **seal**: a time that no
//! commit in this file was made after and every commit in a later file
//! was. It is the moment the next file was begun, where the copy is made
//! by the checkpoint that began it, and otherwise the time of the file's
//! own last commit. The archive ends with a seal, and so
//! knows up to what time it is the whole of what was committed, which
//! its last commit's time alone would not say. The copy reads as the
//! file does (`wal::replay_file`).
//!
//! **The archive does not grow without end.** It keeps what restores any
//! moment of the last while, a week unless told otherwise, and lets go
//! of what is older. A database whose newest base is older than that is
//! given a new one at its next checkpoint, and then everything from
//! before the newest base that is itself that old is removed: what is
//! left is a base at least that old, the log since, and the base just
//! written. So a history holds between one and two such periods of log
//! and two or three bases, however long the database lives. A history
//! whose database was dropped or replaced is marked as ended, and is
//! removed whole once it ended that long ago. A history nobody marked,
//! another server's or one whose server never came back, is not
//! touched.
//!
//! Restoring is recovery (`Database::open`) on a base and copies of the
//! log files after it, the last cut after the commit the moment names:
//! see `Engine::recover_database`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use database_protocol::time::format_timestamp;

use crate::error::{Error, Result};
use crate::store::{Named, ReadAt};
use crate::vfs::{read_exact_at, File, Vfs};
use crate::wal::{self, Commit, End, Replayed};

/// Ends the name a file of the archive is written under, before it is
/// whole.
const WRITING: &str = "--writing";
/// The file that says a history has ended, and when.
const ENDED: &str = "ended";
const BASE_MAGIC: &[u8; 8] = b"dbbase01";
const TRAILER_LEN: u64 = 40;
/// What a seal says of a file that holds no commit with a time, when
/// nobody knows when it was closed: a time before any commit, by which
/// nothing is claimed.
const NO_TIME: i64 = 1;
/// How much of a file is read and written at a time.
const CHUNK: usize = 1 << 20;

pub use database_protocol::message::Moment;

/// A place in a history's log, written as it is read back: `12:4096`.
pub fn position_text(generation: u64, offset: u64) -> String {
    format!("{generation}:{offset}")
}

/// Reads a position written by `position_text`.
pub fn parse_position(text: &str) -> Option<(u64, u64)> {
    let (generation, offset) = text.split_once(':')?;
    Some((generation.parse().ok()?, offset.parse().ok()?))
}

pub struct Archive {
    vfs: Arc<dyn Vfs>,
    dir: PathBuf,
    /// Whether the log files it is given are kept packed (`packed.rs`).
    #[cfg(feature = "cluster")]
    packs: bool,
}

impl std::fmt::Debug for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Archive({})", self.dir.display())
    }
}

/// The directory of a history: the database's name and its data file's
/// uuid.
pub fn history_name(name: &str, uuid: &[u8; 16]) -> String {
    let hex: String = uuid.iter().map(|b| format!("{b:02x}")).collect();
    format!("{name}.{hex}")
}

/// The name and uuid a history's directory is named by.
pub fn parse_history(history: &str) -> Option<(&str, [u8; 16])> {
    let (name, hex) = history.rsplit_once('.')?;
    if hex.len() != 32 || !hex.is_ascii() || crate::engine::check_stored_name(name).is_err() {
        return None;
    }
    let mut uuid = [0u8; 16];
    for (i, byte) in uuid.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some((name, uuid))
}

pub(crate) fn base_file(generation: u64) -> String {
    format!("base-{generation:010}")
}

fn log_file(generation: u64) -> String {
    format!("wal-{generation:010}")
}

/// What a history's directory holds, ascending.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Listing {
    pub bases: Vec<u64>,
    pub logs: Vec<u64>,
    /// Its layers, each by the first and the last checkpoint it holds
    /// the pages of, and how many pages (`layer.rs`).
    #[cfg(feature = "cluster")]
    pub layers: Vec<crate::layer::Named>,
    /// The history it carries on, and the log file of that one it
    /// begins at, if it was taken up from another's pages.
    #[cfg(feature = "cluster")]
    pub from: Option<(u64, String)>,
    /// The histories that carry this one on and have yet to say they need
    /// it no more: two, of a shard that was split (`layer.rs`).
    #[cfg(feature = "cluster")]
    pub carried: Vec<String>,
    /// Its files of columns (`columns.rs`), by name.
    #[cfg(feature = "cluster")]
    pub columns: Vec<String>,
}

impl Listing {
    /// The log file the archive lacks next: the first after its newest
    /// base that is not there. `None` without a base, since log files
    /// apply to nothing then.
    pub fn next(&self) -> Option<u64> {
        #[cfg(not(feature = "cluster"))]
        let mut next = *self.bases.last()?;
        // A history that carries on another's pages begins with its
        // first layer, which made them its own: at the log file that
        // follows it. That is the file it took the pages up at, or a
        // later one where commits of a copy of the other's log were
        // applied to them first, and are in that layer.
        #[cfg(feature = "cluster")]
        let mut next = match (self.bases.last(), &self.from) {
            (Some(base), _) => *base,
            (None, Some((taken_at, _))) => self.layers.first().map_or(*taken_at, |(first, ..)| *first),
            (None, None) => return None,
        };
        while self.logs.binary_search(&next).is_ok() {
            next += 1;
        }
        Some(next)
    }
}

/// The trailer of the base `name` of `history`, at the end of `file`.
#[inline(always)]
fn trailer_of(file: &dyn File, name: &str, history: &str, generation: u64) -> Result<Base> {
    let len = file.len()?;
    let bad = || damaged(format!("{name} of {history} in the archive is damaged: it does not end as a base ends"));
    if len < TRAILER_LEN {
        return Err(bad());
    }
    let mut trailer = vec![0u8; TRAILER_LEN as usize];
    read_exact_at(file, &mut trailer, len - TRAILER_LEN)?;
    let field = |at: usize| u64::from_le_bytes(trailer[at..at + 8].try_into().unwrap());
    let base = Base { generation: field(8), time: field(16) as i64, len: field(24), crc: u32::from_le_bytes(trailer[32..36].try_into().unwrap()) };
    if trailer != base.trailer() || base.generation != generation || base.len != len - TRAILER_LEN {
        return Err(bad());
    }
    Ok(base)
}

/// What a base's trailer says of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Base {
    /// The log file that continues from it.
    pub generation: u64,
    /// A time no commit it holds was made after, and none in the log
    /// files from `generation` on before. 0 if the log was not stamping.
    pub time: i64,
    /// The bytes of the data file it holds.
    pub len: u64,
    crc: u32,
}

impl Base {
    fn trailer(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(TRAILER_LEN as usize);
        out.extend_from_slice(BASE_MAGIC);
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&self.time.to_le_bytes());
        out.extend_from_slice(&self.len.to_le_bytes());
        out.extend_from_slice(&self.crc.to_le_bytes());
        let crc = crc32fast::hash(&out);
        out.extend_from_slice(&crc.to_le_bytes());
        out
    }
}

/// What reading one archived log file found.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogSummary {
    pub commits: u64,
    /// The times of its first and last stamped commits.
    pub first: Option<i64>,
    pub last: Option<i64>,
}

fn damaged(what: String) -> Error {
    Error::corrupt(what)
}

impl Archive {
    pub fn new(vfs: Arc<dyn Vfs>, dir: &Path) -> Archive {
        Archive {
            vfs,
            dir: dir.to_path_buf(),
            #[cfg(feature = "cluster")]
            packs: false,
        }
    }

    /// The same, keeping the log files it is given packed or not: for
    /// a server that gives it its pages as well, whose archive a build
    /// without `cluster` could not use anyway (`packed.rs`).
    #[cfg(feature = "cluster")]
    pub fn packing(mut self, packs: bool) -> Archive {
        self.packs = packs;
        self
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    #[cfg(feature = "cluster")]
    pub(crate) fn vfs(&self) -> &dyn Vfs {
        &*self.vfs
    }

    /// Whether what is asked of the archive waits long (`Vfs::slow`).
    #[cfg(feature = "cluster")]
    pub(crate) fn slow(&self) -> bool {
        self.vfs.slow()
    }

    #[cfg(feature = "cluster")]
    pub(crate) fn vfs_arc(&self) -> Arc<dyn Vfs> {
        self.vfs.clone()
    }

    pub(crate) fn history_dir(&self, history: &str) -> PathBuf {
        self.dir.join(history)
    }

    /// The histories the archive holds, by name.
    pub fn histories(&self) -> Result<Vec<String>> {
        let mut names: Vec<String> = self.vfs.list_dirs(&self.dir)?.into_iter().filter(|name| parse_history(name).is_some()).collect();
        names.sort_unstable();
        Ok(names)
    }

    /// The bases and log files of a history. A file still being written
    /// is not one yet.
    pub fn list(&self, history: &str) -> Result<Listing> {
        self.list_with(history, |vfs, dir| vfs.list(dir))
    }

    /// `list`, as far as the log files, which it does not list: what a
    /// history's pages are found by (`Pages::open`). A history that
    /// keeps many days of its log has thousands of log files, and in an
    /// object store a listing of them takes a request for each thousand,
    /// one after another; the names of its other files all come before
    /// theirs.
    #[cfg(feature = "cluster")]
    pub fn list_pages(&self, history: &str) -> Result<Listing> {
        self.list_with(history, |vfs, dir| vfs.list_before(dir, "wal-"))
    }

    /// The log files the archive holds of a history from `generation` on,
    /// ascending: one request of an object store, but where there are
    /// more than a thousand.
    #[cfg(feature = "cluster")]
    pub fn logs_from(&self, history: &str, generation: u64) -> Result<Vec<u64>> {
        let Some(before) = generation.checked_sub(1) else { return Ok(self.list(history)?.logs) };
        Ok(self.list_with(history, |vfs, dir| vfs.list_after(dir, &log_file(before)))?.logs)
    }

    #[inline(always)]
    fn list_with(&self, history: &str, list: impl Fn(&dyn Vfs, &Path) -> std::io::Result<Vec<String>>) -> Result<Listing> {
        let mut listing = Listing::default();
        let files = match list(&*self.vfs, &self.history_dir(history)) {
            Ok(files) => files,
            // No directory of that name in an archive that can be read
            // is a history with nothing in it yet. An archive that
            // cannot be read says nothing of what it holds.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.vfs.list_dirs(&self.dir)?;
                Vec::new()
            }
            Err(e) => return Err(e.into()),
        };
        for file in files {
            if let Some(generation) = file.strip_prefix("base-").and_then(|g| g.parse().ok()) {
                listing.bases.push(generation);
            } else if let Some(generation) = file.strip_prefix("wal-").and_then(|g| g.parse().ok()) {
                listing.logs.push(generation);
            } else {
                #[cfg(feature = "cluster")]
                if let Some(layer) = crate::layer::parse_layer(&file) {
                    listing.layers.push(layer);
                } else if let Some(from) = crate::layer::parse_from(&file) {
                    listing.from = Some(from);
                } else if let Some(child) = file.strip_prefix(crate::layer::CARRIED).filter(|child| parse_history(child).is_some()) {
                    listing.carried.push(child.to_string());
                } else if file.starts_with(crate::columns::FILES) && !file.ends_with(WRITING) {
                    listing.columns.push(file);
                }
            }
        }
        listing.bases.sort_unstable();
        listing.logs.sort_unstable();
        #[cfg(feature = "cluster")]
        listing.layers.sort_unstable();
        Ok(listing)
    }

    /// Writes one file of a history, so that it is there whole or not at
    /// all: under another name, synced, then renamed, and the directory
    /// synced.
    pub(crate) fn put(&self, history: &str, name: &str, write: &mut dyn FnMut(&dyn File) -> Result<()>) -> Result<()> {
        let dir = self.history_dir(history);
        self.vfs.create_dir_all(&dir)?;
        let writing = dir.join(format!("{name}{WRITING}"));
        let file = self.vfs.open(&writing, true)?;
        file.set_len(0)?;
        if let Err(e) = write(&*file) {
            // Not the archive's failure: what was to be copied is
            // damaged where it lies (`put_base`). The part that was
            // written is taken away again, as well as that can be done.
            // The next try is made at another checkpoint and so under
            // another name, and would leave its own beside this one.
            drop(file);
            if matches!(e, Error::Corrupt(_)) {
                let _ = self.vfs.remove(&writing);
            } else {
                self.vfs.abandon(&writing);
            }
            return Err(e);
        }
        if let Err(e) = file.sync() {
            drop(file);
            self.vfs.abandon(&writing);
            return Err(e.into());
        }
        drop(file);
        self.vfs.rename(&writing, &dir.join(name))?;
        // The directory itself is an entry of the archive's.
        let synced = self.vfs.sync_dir(&dir).and_then(|()| self.vfs.sync_dir(&self.dir));
        if let Err(e) = synced {
            // The file has its name and may not keep it. It is taken
            // away again, as well as that can be done, so that whoever
            // lists the directory is not shown a file a power cut may
            // take back: what is listed is what a sync has answered for.
            let _ = self.vfs.remove(&dir.join(name));
            return Err(e.into());
        }
        Ok(())
    }

    /// Copies a log file of the data directory into the history: its
    /// header and the records that check. What follows them is room the
    /// file was grown by, or the tail of a crash.
    ///
    /// The copy ends with a seal: a time no commit in the file was made
    /// after, and every commit in a later file was. It is how the
    /// archive knows, of a time after its last commit, that nothing was
    /// committed between the two. `closed` is the moment the next file
    /// was begun, for whoever knows it: that is the latest time a seal
    /// can say. Without it the seal is the time of the file's own last
    /// commit, which says less and is as true: a later file's commits
    /// are all after the moment this one was closed (`Wal::moment`).
    pub fn put_log(&self, history: &str, uuid: &[u8; 16], generation: u64, local: &dyn File, closed: Option<i64>) -> Result<()> {
        let mut last = NO_TIME;
        let read = wal::replay_file(local, uuid, generation, &mut |commit| {
            last = last.max(commit.time.unwrap_or(NO_TIME));
            Ok(())
        })?;
        let sealed = closed.unwrap_or(last).max(NO_TIME);
        self.put(history, &log_file(generation), &mut |out| {
            #[cfg(feature = "cluster")]
            let packing = if self.packs { Some(crate::packed::Packing::new(out)?) } else { None };
            #[cfg(feature = "cluster")]
            let out = packing.as_ref().map_or(out, |packing| packing as &dyn File);
            let mut at = read.at;
            if at == 0 {
                // It holds nothing of this data file's. The copy says as
                // much, and keeps the place in the sequence.
                at = wal::FIRST_RECORD;
                out.write_at(&wal::file_header(generation, uuid), 0)?;
            } else {
                copy(local, out, at, &mut |_| {})?;
            }
            out.write_at(&wal::seal(generation, at, sealed), at)?;
            #[cfg(feature = "cluster")]
            if let Some(packing) = packing {
                packing.finish()?;
            }
            Ok(())
        })
    }


    /// Writes a base: `len` bytes that `read` gives, and the trailer.
    ///
    /// `named` is the checkpoint those bytes are, and every page it
    /// names is checked on its way: a page that is not the one that was
    /// written stops the base, which is then not in the archive. The
    /// trailer's checksum is of the bytes as they were read, and would
    /// answer for a damaged page as for any other.
    pub fn put_base(&self, history: &str, generation: u64, time: i64, len: u64, read: ReadAt, named: &Named) -> Result<()> {
        self.put(history, &base_file(generation), &mut |out| {
            let mut hasher = crc32fast::Hasher::new();
            let mut buf = vec![0u8; CHUNK];
            let mut at = 0u64;
            while at < len {
                let n = (len - at).min(CHUNK as u64) as usize;
                // A file that ends before its checkpoint does is damage
                // of the file, like a page that does not check, and is
                // not the disk failing to read.
                read(&mut buf[..n], at).map_err(|e| match e.kind() {
                    std::io::ErrorKind::UnexpectedEof => Error::corrupt(format!("it ends within the {n} bytes at {at}, before the end of its checkpoint's {len}")),
                    _ => Error::Io(e),
                })?;
                named.check(at, &buf[..n])?;
                hasher.update(&buf[..n]);
                out.write_at(&buf[..n], at)?;
                out.write_back(at, n as u64)?;
                at += n as u64;
            }
            let base = Base { generation, time, len, crc: hasher.finalize() };
            out.write_at(&base.trailer(), len)?;
            Ok(())
        })
    }

    /// Removes what a history holds from before log file `generation`:
    /// the bases and log files a restore that begins at the base of
    /// that number has no use for.
    ///
    /// The bases go first, and the directory is synced before any log
    /// file goes. A power cut keeps or loses each removal that was not
    /// synced on its own, whatever order they were made in. Of bases
    /// alone, any that are left are followed by every log file there
    /// ever was. Once they are gone for good, the log files before the
    /// oldest base that is left apply to nothing, and any of them may
    /// be there or not: whoever reads the history begins at a base.
    pub fn remove_before(&self, history: &str, generation: u64) -> Result<usize> {
        let listing = self.list(history)?;
        let dir = self.history_dir(history);
        let bases: Vec<String> = listing.bases.iter().filter(|g| **g < generation).map(|g| base_file(*g)).collect();
        let logs: Vec<String> = listing.logs.iter().filter(|g| **g < generation).map(|g| log_file(*g)).collect();
        // A layer from before the base holds pages the base has, or
        // newer ones of them.
        #[cfg(feature = "cluster")]
        let logs: Vec<String> = logs.into_iter().chain(listing.layers.iter().filter(|(_, to, _)| *to <= generation).map(|named| crate::layer::layer_file(*named))).collect();
        for names in [&bases, &logs] {
            for name in names {
                self.vfs.remove(&dir.join(name))?;
            }
            if !names.is_empty() {
                self.vfs.sync_dir(&dir)?;
            }
        }
        Ok(bases.len() + logs.len())
    }

    /// Notes that a history has ended at `time`: its database was
    /// dropped, or replaced. Nothing more will be written to it, and
    /// once it is older than the archive keeps, all of it may go.
    pub fn end(&self, history: &str, time: i64) -> Result<()> {
        self.put(history, ENDED, &mut |out| Ok(out.write_at(&time.to_le_bytes(), 0)?))
    }

    /// When a history ended, if it has.
    pub fn ended(&self, history: &str) -> Result<Option<i64>> {
        let file = match self.vfs.open(&self.history_dir(history).join(ENDED), false) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut time = [0u8; 8];
        read_exact_at(&*file, &mut time, 0)?;
        Ok(Some(i64::from_le_bytes(time)))
    }

    /// Removes a history whole: every file of it, then its directory.
    pub fn remove_history(&self, history: &str) -> Result<()> {
        let dir = self.history_dir(history);
        // The note that it ended goes last: until then it is still a
        // history that may be removed, however far this got.
        let mut files = self.vfs.list(&dir)?;
        if let Some(at) = files.iter().position(|name| name == ENDED) {
            let ended = files.remove(at);
            files.push(ended);
        }
        for name in files {
            self.vfs.remove(&dir.join(name))?;
        }
        self.vfs.sync_dir(&dir)?;
        self.vfs.remove_dir(&dir)?;
        Ok(self.vfs.sync_dir(&self.dir)?)
    }

    /// Whether the history has a base under this number, as far as the
    /// directory shows.
    pub fn has_base(&self, history: &str, generation: u64) -> bool {
        self.vfs.exists(&self.history_dir(history).join(base_file(generation)))
    }

    pub(crate) fn open(&self, history: &str, name: &str) -> Result<Arc<dyn File>> {
        Ok(self.vfs.open(&self.history_dir(history).join(name), false)?)
    }

    /// `open`, of a file whose last `tail` bytes are read next
    /// (`Vfs::open_with_tail`).
    #[cfg(feature = "cluster")]
    pub(crate) fn open_with_tail(&self, history: &str, name: &str, tail: u64, most: u64) -> Result<Arc<dyn File>> {
        Ok(self.vfs.open_with_tail(&self.history_dir(history).join(name), tail, most)?)
    }

    /// Reads a base's trailer. The bytes before it are not read: see
    /// `copy_base`.
    pub fn base(&self, history: &str, generation: u64) -> Result<Base> {
        let name = base_file(generation);
        let file = self.open(history, &name)?;
        trailer_of(&*file, &name, history, generation)
    }

    /// `base`, and the file opened to read it, for whoever reads its
    /// pages next: in an object store each opening is a request.
    #[cfg(feature = "cluster")]
    pub fn base_opened(&self, history: &str, generation: u64) -> Result<(Base, Arc<dyn File>)> {
        let name = base_file(generation);
        let file = self.open(history, &name)?;
        Ok((trailer_of(&*file, &name, history, generation)?, file))
    }

    /// Reads a base whole, giving its bytes to `out` in order if there
    /// is one, and fails if they are not the bytes that were written, or
    /// were written of a data file that was damaged.
    ///
    /// The first is the archive's damage, and the trailer's checksum
    /// says it. The second is a base from before bases were checked as
    /// they were written (`put_base`): its bytes are the ones it was
    /// given, and among them is a page the data file's checkpoint names
    /// that is not the page the engine wrote. Only the pages can say
    /// that, so they are checked here too, each time a base is read.
    pub fn copy_base(&self, history: &str, base: &Base, out: Option<&dyn File>) -> Result<()> {
        let name = base_file(base.generation);
        let file = self.open(history, &name)?;
        // What the base's pages say is kept until its own checksum has
        // answered for its bytes: a base damaged in the archive may say
        // anything of its pages.
        let mut pages = Named::read(&|buf, at| read_exact_at(&*file, buf, at), base.len);
        let mut hasher = crc32fast::Hasher::new();
        let mut buf = vec![0u8; CHUNK];
        let mut at = 0u64;
        while at < base.len {
            let n = (base.len - at).min(CHUNK as u64) as usize;
            read_exact_at(&*file, &mut buf[..n], at)?;
            hasher.update(&buf[..n]);
            if let Some(e) = pages.as_ref().ok().and_then(|named| named.check(at, &buf[..n]).err()) {
                pages = Err(e);
            }
            if let Some(out) = out {
                out.write_at(&buf[..n], at)?;
            }
            at += n as u64;
        }
        if hasher.finalize() != base.crc {
            return Err(damaged(format!("{name} of {history} in the archive is damaged: its bytes are not the ones that were written")));
        }
        match pages {
            Ok(_) => Ok(()),
            // The disk, not the base.
            Err(Error::Io(e)) => Err(Error::Io(e)),
            Err(e) => Err(damaged(format!(
                "{name} of {history} in the archive was taken of a damaged data file, and holds the damage: {}. A base before it and the log files since restore the same moments: remove this one from the archive to restore from those",
                match &e {
                    Error::Corrupt(what) => what.clone(),
                    other => other.to_string(),
                }
            ))),
        }
    }

    /// Reads an archived log file, calling `on_commit` with each commit.
    pub fn read_log(&self, history: &str, uuid: &[u8; 16], generation: u64, on_commit: &mut dyn FnMut(Commit) -> Result<()>) -> Result<Replayed> {
        self.read_log_from(history, uuid, generation, wal::FIRST_RECORD, on_commit)
    }

    /// `read_log`, from byte `from` of the file on: see
    /// `wal::replay_file_from`.
    pub fn read_log_from(&self, history: &str, uuid: &[u8; 16], generation: u64, from: u64, on_commit: &mut dyn FnMut(Commit) -> Result<()>) -> Result<Replayed> {
        let file = self.open(history, &log_file(generation))?;
        // As the file it was copied from, where it is kept packed.
        #[cfg(feature = "cluster")]
        let file = crate::packed::unpacked(file)?;
        wal::replay_file_from(&*file, uuid, generation, from, on_commit)
    }

    /// Copies the first `len` bytes of an archived log file to `out`.
    pub fn copy_log(&self, history: &str, generation: u64, len: u64, out: &dyn File) -> Result<()> {
        let file = self.open(history, &log_file(generation))?;
        #[cfg(feature = "cluster")]
        let file = crate::packed::unpacked(file)?;
        copy(&*file, out, len, &mut |_| {})
    }

    /// Reads every file of a history and says what it holds, or how it
    /// is not whole. With `commits`, a line for each commit as well: its
    /// position, its time and the bytes of its changes.
    ///
    /// A history is whole when every base checks, and from its oldest
    /// base on every log file is there, checks to its end, and ends
    /// where the next says it ended. Any moment from the oldest base to
    /// the last commit can then be restored.
    pub fn report(&self, history: &str, commits: bool) -> Result<String> {
        let Some((_, uuid)) = parse_history(history) else {
            return Err(Error::Db(database_protocol::error::DbError::invalid(format!("{history:?} does not name a history of the archive"))));
        };
        let listing = self.list(history)?;
        let not_whole = |what: String| damaged(format!("the archive of {history} is not whole: {what}"));
        let Some(&oldest) = listing.bases.first() else {
            return Err(not_whole("it holds no base, and log files apply to nothing without one".to_string()));
        };
        let mut out = String::new();
        for generation in &listing.bases {
            let base = self.base(history, *generation)?;
            self.copy_base(history, &base, None)?;
            out.push_str(&format!("{history}: base {generation}, {} bytes, taken {}\n", base.len, time_text(base.time)));
        }
        let mut lines = String::new();
        let mut total = LogSummary::default();
        let mut last_position = None;
        // Where the file before ended, if it held records.
        let mut before: Option<u64> = None;
        let mut generation = oldest;
        while listing.logs.binary_search(&generation).is_ok() {
            let read = self.read_log(history, &uuid, generation, &mut |commit| {
                total.commits += 1;
                if let Some(time) = commit.time {
                    total.first.get_or_insert(time);
                    total.last = Some(time);
                }
                last_position = Some((generation, commit.end));
                if commits {
                    lines.push_str(&format!("{}  {}  {} bytes\n", position_text(generation, commit.end), commit.time.map_or_else(|| "no time".to_string(), format_timestamp), commit.changes.len()));
                }
                Ok(())
            })?;
            if read.end == End::Torn || read.at == 0 || read.sealed == 0 {
                return Err(not_whole(format!("log file {generation} is damaged after byte {}", read.at)));
            }
            if let (Some(ended), true) = (before, read.after > 0) {
                if ended != read.after {
                    return Err(not_whole(format!("log file {} ends at byte {ended}, and log file {generation} says it ended at byte {}", generation - 1, read.after)));
                }
            }
            before = (read.at > wal::FIRST_RECORD).then_some(read.at);
            generation += 1;
        }
        if let Some(later) = listing.logs.iter().find(|g| **g > generation) {
            return Err(not_whole(format!("log file {generation} is missing, and log file {later} is there: no moment after log file {} can be restored from a base before it", generation.saturating_sub(1))));
        }
        if let Some(later) = listing.bases.iter().find(|g| **g > generation) {
            return Err(not_whole(format!("log file {generation} is missing before base {later}: no moment between them can be restored")));
        }
        out.push_str(&lines);
        let logs = if generation > oldest { format!("log files {oldest} to {}", generation - 1) } else { "no log files".to_string() };
        let span = match (total.first, total.last, last_position) {
            (Some(first), Some(last), Some((g, end))) => format!(", made from {} to {}, the last at {}", format_timestamp(first), format_timestamp(last), position_text(g, end)),
            _ => String::new(),
        };
        out.push_str(&format!("{history}: whole: {} bases, {logs}, {} commits{span}\n", listing.bases.len(), total.commits));
        Ok(out)
    }
}

/// A base's or a commit's time as a report shows it.
pub fn time_text(time: i64) -> String {
    if time == 0 {
        "at a time not recorded".to_string()
    } else {
        format_timestamp(time)
    }
}

/// Copies the first `len` bytes of `from` to `to`, showing each piece to
/// `seen` on its way. Each piece is sent to the disk as it is written
/// (`File::write_back`): a log file of several megabytes, copied whole
/// and then synced, was one write that the syncs of the commits being
/// made meanwhile waited behind, 60 to 140 ms each on a disk of
/// 100 MB a second.
fn copy(from: &dyn File, to: &dyn File, len: u64, seen: &mut dyn FnMut(&[u8])) -> Result<()> {
    let mut buf = vec![0u8; CHUNK.min(len as usize)];
    let mut at = 0u64;
    while at < len {
        let n = (len - at).min(CHUNK as u64) as usize;
        read_exact_at(from, &mut buf[..n], at)?;
        seen(&buf[..n]);
        to.write_at(&buf[..n], at)?;
        to.write_back(at, n as u64)?;
        at += n as u64;
    }
    Ok(())
}

/// Whether the archive of a history continues: what a database knows of
/// its own, between one checkpoint and the next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chain {
    /// The archive has not been read yet, or could not be.
    Unknown,
    /// It holds no base that the log files still in the data directory
    /// continue from: the next checkpoint begins with a base.
    Broken,
    /// It holds a base and every log file after it up to this one, which
    /// is the next to be copied.
    Next(u64),
}

/// How a database's archiving stands, for `stats`.
#[derive(Clone, Debug)]
pub struct Progress {
    pub chain: Chain,
    pub logs_written: u64,
    pub bases_written: u64,
    /// The layers written: each a checkpoint's pages (`layer.rs`).
    #[cfg(feature = "cluster")]
    pub layers_written: u64,
    /// Log files a checkpoint has passed that wait in the data directory
    /// to be copied.
    pub kept: usize,
    /// Why the last attempt to write to the archive failed, if it did.
    pub error: Option<String>,
    /// The file this server knew the archive to lack next, kept while
    /// the archive is read again.
    pub known: Option<u64>,
    /// The newest base the archive was seen to hold.
    pub base: Option<u64>,
    /// The time that base says it was taken at.
    pub base_time: i64,
    /// Bases and log files removed for being older than the archive
    /// keeps.
    pub removed: u64,
    /// Why the last attempt to remove what is old failed, if it did.
    /// The log is in the archive all the same: this refuses nothing.
    pub unremoved: Option<String>,
    /// When a base was last refused because the data file it would be
    /// a copy of is damaged, and how. Finding that out reads the file,
    /// so it is not looked for again at every checkpoint.
    pub damaged: Option<(std::time::Instant, String)>,
}

/// The time before which the archive lets go, for one that keeps
/// `keep`: now less that, and the beginning of time for a `keep` longer
/// than time has been counted.
pub fn horizon(keep: std::time::Duration) -> i64 {
    database_protocol::time::now_micros().saturating_sub(i64::try_from(keep.as_micros()).unwrap_or(i64::MAX))
}

impl Default for Progress {
    fn default() -> Self {
        Progress {
            chain: Chain::Unknown,
            logs_written: 0,
            bases_written: 0,
            #[cfg(feature = "cluster")]
            layers_written: 0,
            kept: 0,
            error: None,
            known: None,
            base: None,
            base_time: 0,
            removed: 0,
            unremoved: None,
            damaged: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::PageCache;
    use crate::store::{Limits, Store, Writer};
    use crate::btree::PagesMut;
    use crate::vfs::noted::{unsent, Noted, Notes, NotingVfs};
    use crate::vfs::MemVfs;

    #[test]
    fn a_copied_log_file_is_sent_to_the_disk_a_piece_at_a_time() {
        let vfs = MemVfs::new();
        let from = vfs.open(Path::new("/from"), true).unwrap();
        let len = 3 * CHUNK as u64 + 1000;
        from.write_at(&vec![7u8; len as usize], 0).unwrap();
        let notes = Notes::default();
        let to = Noted::new(vfs.open(Path::new("/to"), true).unwrap(), notes.clone());
        copy(&*from, &to, len, &mut |_| {}).unwrap();
        let unsent = unsent(&notes.lock().unwrap());
        assert!(unsent.most <= CHUNK as u64, "{} bytes written and not sent at once", unsent.most);
        assert_eq!(unsent.left, 0);
    }

    #[test]
    fn a_base_is_sent_to_the_disk_a_piece_at_a_time() {
        // A data file of a little over two megabytes, checkpointed.
        let vfs = MemVfs::new();
        let store = Arc::new(Store::create(vfs.open(Path::new("/d/test.db"), true).unwrap(), Arc::new(PageCache::new(1 << 20)), 1, [7; 16], Limits::default()).unwrap());
        let mut writer = Writer::new(store.clone());
        for n in 0..300 {
            writer.alloc(vec![n as u8; crate::page::PAGE_SIZE]).unwrap();
        }
        writer.commit(1).unwrap();
        store.publish(1);
        store.write_checkpoint(store.capture(1, b"catalog", 1).unwrap()).unwrap();
        let named = store.named().unwrap();
        let len = u64::from(named.meta.next_page) * crate::page::PAGE_SIZE as u64;
        assert!(len > 2 * CHUNK as u64);

        let notes = Notes::default();
        let archive = Archive::new(Arc::new(NotingVfs { vfs: MemVfs::new(), notes: notes.clone() }), Path::new("/archive"));
        archive.put_base("history", 1, 0, len, &|buf, at| store.read_file(buf, at), &named).unwrap();
        let unsent = unsent(&notes.lock().unwrap());
        assert!(unsent.most <= CHUNK as u64, "{} bytes written and not sent at once", unsent.most);
        // Only the trailer is left to the sync.
        assert_eq!(unsent.at_syncs, [TRAILER_LEN]);
    }
}
