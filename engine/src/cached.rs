//! A data file that keeps on this server's disk only the pages it has
//! use for, and reads the rest from the archive when they are asked for
//! (`docs/SCALING.md`, section 3).
//!
//! A database of a cluster that keeps its log in an archive writes each
//! checkpoint's pages there as well (`layer.rs`). A page that has not
//! changed since it was written there is in two places, and the one on
//! this server's disk may go: a database taken up from another server
//! begins with none of its pages here, and one that grows past what
//! this server may keep lets go of those it has not read lately.
//!
//! The file of the data directory stays what it was: every page at its
//! own place. A page that is not here is a hole in it. Which pages are
//! here is kept beside it, in `<name>.pages`:
//!
//! ```text
//! 512 bytes    what the archive holds of this file: the newest
//!              checkpoint whose pages are all there, whether any page
//!              is missing here, and the history that holds them; with
//!              a checksum
//! 4096 bytes   from byte 4096 on: a bit for each of the first 32,736
//!              pages: it is here
//! ...          and so on, each with a checksum of its own
//! ```
//!
//! **What comes first is written over itself in place, and no power cut
//! tears it.** A disk writes a sector of 512 bytes whole or not at all,
//! as the data file's header relies on too (`store.rs`), so what is
//! there after a cut is what was said before or what was said last. It is
//! synced where it must be the last (`note`).
//!
//! One that does not check, or that names another history than the data
//! file's own header, is not taken to say that pages are missing: the
//! data file is read through, and if every page its checkpoint names is
//! in it, it is whole (`Named::all_in`). A server stopped as it put a
//! database restored in the place of another leaves it so. If pages are
//! missing, the database is refused.
//!
//! **The blocks of bits are written in place as well**, and a cut may
//! tear one. It then does not check, no page is taken for here, and the
//! file is filled again from the archive and the log.
//!
//! **A bit that says a page is here is on disk only after the page.**
//! The file is synced before the bits are written, and the bits of
//! pages about to go are cleared and synced before their holes are
//! made. A bit lost with a power cut costs one read from the archive,
//! which holds every page whose bit could be lost: the bits are not
//! what makes a page safe, only what saves reading it twice.
//!
//! **A page changed since the archive last took one is never let go.**
//! Those are counted from the moment they are written (`changed`) until
//! a layer that holds them is in the archive whole. A server that stops
//! in between knows it by the number kept in the first block, and a
//! data file with pages missing is then filled again from the archive
//! and its own log, as when it was first taken up (`Database::open`).

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::layer::Pages;
use crate::page::{PageId, PAGE_SIZE};
use crate::store::{Named, Store};
use crate::vfs::{read_exact_at, File, Vfs};

const MAGIC: &[u8; 8] = b"dbpages2";
/// The bytes of one block of the file kept beside the data file.
const BLOCK: usize = 4096;
/// The bytes at its beginning that say what the archive holds, their
/// checksum in the last four: a sector, which is written whole or not at
/// all.
const TOLD: usize = 512;
/// The pages one block of bits answers for.
const PER_BLOCK: usize = (BLOCK - 4) * 8;
/// How many pages are let go of at a time, once there are too many.
const LET_GO: usize = 512;
/// No checkpoint: the archive holds nothing of this file that is known.
const NONE: u64 = u64::MAX;

/// Where the bits of a data file are kept.
pub fn side_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.pages"))
}

/// Gives what is kept beside a data file another name with it, or
/// takes it away with it.
pub fn rename_side(vfs: &dyn Vfs, dir: &Path, from: &str, to: Option<&str>) -> io::Result<()> {
    let old = side_path(dir, from);
    if !vfs.exists(&old) {
        // And none under the name it would have taken: that one would
        // be of another file.
        return match to.map(|to| side_path(dir, to)).filter(|new| vfs.exists(new)) {
            Some(stale) => vfs.remove(&stale),
            None => Ok(()),
        };
    }
    match to {
        Some(to) => vfs.rename(&old, &side_path(dir, to)),
        None => vfs.remove(&old),
    }
}

/// How many pages the databases of one engine may keep on its disk
/// together, of those the archive also holds.
#[derive(Debug, Default)]
pub struct Budget {
    /// Zero: as many as there are.
    limit: AtomicU64,
    used: AtomicU64,
}

impl Budget {
    pub fn new(bytes: u64) -> Budget {
        Budget { limit: AtomicU64::new(bytes / PAGE_SIZE as u64), used: AtomicU64::new(0) }
    }

    fn over(&self) -> bool {
        let limit = self.limit.load(Ordering::Relaxed);
        limit > 0 && self.used.load(Ordering::Relaxed) > limit
    }

    /// So many more pages' worth is kept, of something else than pages
    /// of data files (`columns.rs`): it counts as they do.
    pub(crate) fn take(&self, pages: u64) {
        self.used.fetch_add(pages, Ordering::Relaxed);
    }

    pub(crate) fn give(&self, pages: u64) {
        self.used.fetch_sub(pages, Ordering::Relaxed);
    }

    /// A quarter of what may be kept, if that is bounded.
    pub(crate) fn quarter(&self) -> Option<u64> {
        Some(self.limit.load(Ordering::Relaxed) / 4).filter(|quarter| *quarter > 0)
    }

    /// The pages kept, and how many may be.
    pub fn usage(&self) -> (u64, u64) {
        (self.used.load(Ordering::Relaxed), self.limit.load(Ordering::Relaxed))
    }
}

/// A bit for each page, set and read without a lock.
#[derive(Default)]
struct Bits {
    words: Vec<AtomicU64>,
}

impl Bits {
    fn get(&self, page: PageId) -> bool {
        self.words.get(page as usize / 64).is_some_and(|word| word.load(Ordering::Relaxed) & (1 << (page % 64)) != 0)
    }

    /// Sets the bit, and says whether it was clear. The word is there.
    fn set(&self, page: PageId) -> bool {
        self.words[page as usize / 64].fetch_or(1 << (page % 64), Ordering::Relaxed) & (1 << (page % 64)) == 0
    }

    fn clear(&self, page: PageId) {
        if let Some(word) = self.words.get(page as usize / 64) {
            word.fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
        }
    }

    fn room_for(&mut self, pages: u64) {
        let words = pages.div_ceil(64) as usize;
        if self.words.len() < words {
            self.words.resize_with(words, AtomicU64::default);
        }
    }

    fn count(&self) -> u64 {
        self.words.iter().map(|word| u64::from(word.load(Ordering::Relaxed).count_ones())).sum()
    }
}

/// Which pages are here, and which were read lately.
#[derive(Default)]
struct Here {
    have: Bits,
    lately: Bits,
}

/// Where a page that is not here is read from.
pub type Source = Box<dyn Fn() -> crate::error::Result<Option<Pages>> + Send + Sync>;

pub struct Cached {
    local: Arc<dyn File>,
    side: Arc<dyn File>,
    here: RwLock<Here>,
    /// Whether any page may be missing here. While not, every page is
    /// here and no bit is kept.
    sparse: AtomicBool,
    /// Held by whoever reads a page of the local file or marks one as
    /// here, and alone by whoever lets pages go.
    gate: RwLock<()>,
    /// Held to mark a page as here: by its writer, and by a reader that
    /// brings it from the archive, which then writes it only if no
    /// writer has.
    filling: Mutex<()>,
    /// The pages written since the archive last took any, and those of
    /// them a layer being written holds: none of either is let go.
    changed: Mutex<(BTreeSet<PageId>, BTreeSet<PageId>)>,
    /// Whether pages here may be in no layer though `changed` does not
    /// name them: those written before the file was opened, since the
    /// archive last took any. None is then let go of (`keep_all`).
    unknown: AtomicBool,
    /// The blocks of bits to write at the next sync.
    stale: Mutex<BTreeSet<usize>>,
    /// The newest checkpoint whose pages the archive holds all of.
    layered: AtomicU64,
    /// The history in the archive that holds them.
    history: Mutex<Option<String>>,
    /// The archive's pages, read when first needed.
    pages: RwLock<Option<Arc<Pages>>>,
    source: Mutex<Option<Source>>,
    budget: Arc<Budget>,
    /// The pages here that count against the budget.
    mine: AtomicU64,
    hand: AtomicU64,
    brought: AtomicU64,
    let_go: AtomicU64,
    /// What a test has happen between what a write finds and the gate
    /// it takes: once.
    #[cfg(test)]
    meanwhile: Mutex<Option<Box<dyn FnOnce(&Cached) + Send>>>,
}

fn other(what: impl std::fmt::Display) -> io::Error {
    io::Error::other(what.to_string())
}

/// What the file begins with.
struct Told {
    layered: u64,
    sparse: bool,
    history: Option<String>,
}

impl Told {
    /// Reads it. `None` if it is not what was written.
    fn read(side: &dyn File) -> io::Result<Option<Told>> {
        let mut told = vec![0u8; TOLD];
        match read_exact_at(side, &mut told, 0) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            read => read?,
        }
        if &told[..8] != MAGIC || crc32fast::hash(&told[..TOLD - 4]).to_le_bytes() != told[TOLD - 4..] {
            return Ok(None);
        }
        let named = usize::from(u16::from_le_bytes(told[17..19].try_into().unwrap()));
        Ok(Some(Told {
            layered: u64::from_le_bytes(told[8..16].try_into().unwrap()),
            sparse: told[16] != 0,
            history: told.get(19..19 + named).and_then(|name| String::from_utf8(name.to_vec()).ok()).filter(|name| !name.is_empty()),
        }))
    }

    /// Whether it is of the data file `local`, and not of one that had
    /// the name before: a server stopped as it put one in the other's
    /// place. A file whose header is not here says nothing against it.
    fn is_of(&self, local: &dyn File) -> bool {
        let named = self.history.as_deref().and_then(crate::archive::parse_history).map(|(_, uuid)| uuid);
        named.is_none_or(|uuid| Store::peek(local).map_or(true, |meta| meta.uuid == uuid))
    }
}

impl Cached {
    /// Opens the data file `local` of database `name` with what is kept
    /// beside it, or with nothing if nothing is: every page is then
    /// here.
    pub fn open(vfs: &dyn Vfs, dir: &Path, name: &str, local: Arc<dyn File>, budget: Arc<Budget>) -> io::Result<Arc<Cached>> {
        let side = vfs.open(&side_path(dir, name), true)?;
        let pages = local.len()?.div_ceil(PAGE_SIZE as u64);
        let mut here = Here::default();
        let (mut sparse, mut layered, mut history) = (false, NONE, None);
        let mut whole = true;
        let len = side.len()?;
        if len > 0 {
            match Told::read(&*side)?.filter(|told| told.is_of(&*local)) {
                Some(told) => (layered, sparse, history) = (told.layered, told.sparse, told.history),
                None if Named::all_in(&*local).map_err(other)? => {}
                // Nothing is known of the pages here, and none is taken
                // for one.
                None => (whole, sparse) = (false, true),
            }
            let mut block = vec![0u8; BLOCK];
            if sparse {
                here.have.room_for(pages);
                here.lately.room_for(pages);
                let mut damaged = !whole;
                for n in 0..pages.div_ceil(PER_BLOCK as u64) as usize {
                    let at = ((n + 1) * BLOCK) as u64;
                    // A block never written holds no page.
                    if damaged || at >= len {
                        continue;
                    }
                    if at + BLOCK as u64 > len || read_exact_at(&*side, &mut block, at).is_err() {
                        damaged = true;
                        continue;
                    }
                    // Nor does one that was passed over: only the
                    // blocks whose bits changed are written, and a
                    // later one written first leaves this one a hole
                    // in the file, which reads as zeros.
                    if block.iter().all(|byte| *byte == 0) {
                        continue;
                    }
                    if crc32fast::hash(&block[..BLOCK - 4]).to_le_bytes() != block[BLOCK - 4..] {
                        damaged = true;
                        continue;
                    }
                    for (w, word) in block[..BLOCK - 4].chunks(8).enumerate() {
                        let mut bits = [0u8; 8];
                        bits[..word.len()].copy_from_slice(word);
                        if let Some(slot) = here.have.words.get(n * PER_BLOCK / 64 + w) {
                            slot.store(u64::from_le_bytes(bits), Ordering::Relaxed);
                        }
                    }
                }
                // No bit past the file's end.
                for page in pages..(here.have.words.len() as u64 * 64) {
                    here.have.clear(page as PageId);
                }
                // Bits that do not read as they were written say
                // nothing of any page: a page taken for here that is
                // not, or for the archive's that was written since,
                // would be read as what it is not.
                if damaged {
                    here.have.words.iter().for_each(|word| word.store(0, Ordering::Relaxed));
                    layered = NONE;
                }
            }
        }
        let mine = if sparse { here.have.count() } else { pages };
        budget.used.fetch_add(mine, Ordering::Relaxed);
        Ok(Arc::new(Cached {
            local,
            side,
            here: RwLock::new(here),
            sparse: AtomicBool::new(sparse),
            gate: RwLock::new(()),
            filling: Mutex::new(()),
            changed: Mutex::new((BTreeSet::new(), BTreeSet::new())),
            unknown: AtomicBool::new(false),
            stale: Mutex::new(BTreeSet::new()),
            layered: AtomicU64::new(layered),
            history: Mutex::new(history),
            pages: RwLock::new(None),
            source: Mutex::new(None),
            budget,
            mine: AtomicU64::new(mine),
            hand: AtomicU64::new(0),
            brought: AtomicU64::new(0),
            let_go: AtomicU64::new(0),
            #[cfg(test)]
            meanwhile: Mutex::new(None),
        }))
    }

    #[cfg(test)]
    fn meanwhile(&self) {
        let then = self.meanwhile.lock().unwrap().take();
        if let Some(then) = then {
            then(self);
        }
    }

    /// Says where pages that are not here are read from.
    pub fn read_from(&self, source: Source) {
        *self.source.lock().unwrap() = Some(source);
        *self.pages.write().unwrap() = None;
    }

    /// The same, where that is where they are read from already: what
    /// is opened of it stays.
    pub fn read_on_from(&self, source: Source) {
        *self.source.lock().unwrap() = Some(source);
    }

    /// The same, by whoever has just opened them there: `pages` is
    /// what `source` gives now, and is not asked for again until what
    /// the archive holds changes.
    pub fn read_from_opened(&self, source: Source, pages: Arc<Pages>) {
        *self.source.lock().unwrap() = Some(source);
        *self.pages.write().unwrap() = Some(pages);
    }

    /// The newest checkpoint whose pages the archive is known to hold
    /// all of, by the log file that follows it.
    pub fn layered(&self) -> Option<u64> {
        Some(self.layered.load(Ordering::Relaxed)).filter(|generation| *generation != NONE)
    }

    /// The history in the archive that holds the file's pages.
    pub fn history(&self) -> Option<String> {
        self.history.lock().unwrap().clone()
    }

    pub fn set_history(&self, history: &str) -> io::Result<()> {
        *self.history.lock().unwrap() = Some(history.to_string());
        self.note()
    }

    /// Whether pages of the file may be missing here.
    pub fn is_sparse(&self) -> bool {
        self.sparse.load(Ordering::Relaxed)
    }

    /// The pages here, those brought from the archive, and those let go.
    pub fn counts(&self) -> (u64, u64, u64) {
        (self.mine.load(Ordering::Relaxed), self.brought.load(Ordering::Relaxed), self.let_go.load(Ordering::Relaxed))
    }

    /// What the file begins with, as it is now.
    fn told(&self) -> Vec<u8> {
        let mut told = vec![0u8; TOLD];
        told[..8].copy_from_slice(MAGIC);
        told[8..16].copy_from_slice(&self.layered.load(Ordering::Relaxed).to_le_bytes());
        told[16] = u8::from(self.sparse.load(Ordering::Relaxed));
        let history = self.history.lock().unwrap().clone().unwrap_or_default();
        told[17..19].copy_from_slice(&(history.len() as u16).to_le_bytes());
        told[19..19 + history.len()].copy_from_slice(history.as_bytes());
        let crc = crc32fast::hash(&told[..TOLD - 4]);
        told[TOLD - 4..].copy_from_slice(&crc.to_le_bytes());
        told
    }

    /// Writes the blocks of bits that have changed, as they are now.
    /// The caller has synced the local file, or holds the gate alone.
    fn write_bits(&self) -> io::Result<()> {
        let stale = std::mem::take(&mut *self.stale.lock().unwrap());
        let here = self.here.read().unwrap();
        for n in &stale {
            let mut block = vec![0u8; BLOCK];
            for (w, bytes) in block[..BLOCK - 4].chunks_mut(8).enumerate() {
                let word = here.have.words.get(n * PER_BLOCK / 64 + w).map_or(0, |word| word.load(Ordering::Relaxed));
                bytes.copy_from_slice(&word.to_le_bytes()[..bytes.len()]);
            }
            let crc = crc32fast::hash(&block[..BLOCK - 4]);
            block[BLOCK - 4..].copy_from_slice(&crc.to_le_bytes());
            if let Err(e) = self.side.write_at(&block, ((n + 1) * BLOCK) as u64) {
                self.stale.lock().unwrap().extend(stale.iter().copied());
                return Err(e);
            }
        }
        Ok(())
    }

    /// Notes that the archive holds every page of the checkpoint that
    /// log file `generation` follows.
    pub fn set_layered(&self, generation: u64) -> io::Result<()> {
        self.layered.store(generation, Ordering::Relaxed);
        self.note()
    }

    /// Writes what the file begins with: synced where pages of
    /// the file may be missing, since what is said is then how they
    /// are found again. With every page here it is written and no
    /// more: lost in a power cut, it is said again when the file is
    /// next opened, and the archive is given a base it may have had.
    /// Lost, and not torn: it is one sector.
    fn note(&self) -> io::Result<()> {
        self.side.write_at(&self.told(), 0)?;
        if self.sparse.load(Ordering::Relaxed) {
            self.side.sync()?;
        }
        Ok(())
    }

    /// The pages before `end` written since the archive last took any,
    /// ascending: what the next layer holds. They are kept here until
    /// `archived`.
    ///
    /// `end` is where the checkpoint ends that the layer, or the base, is
    /// of: neither gives a page from there on to whoever reads it. Such
    /// a page is one that commits since wrote out early
    /// (`Store::flush_dirty_if_many`). It stays changed, for the next
    /// checkpoint's layer: that checkpoint finds it written, and writes
    /// it no more.
    pub fn changed(&self, end: PageId) -> Vec<PageId> {
        let mut changed = self.changed.lock().unwrap();
        let later = changed.0.split_off(&end);
        let taken = std::mem::replace(&mut changed.0, later);
        changed.1.extend(taken);
        changed.1.iter().copied().collect()
    }

    /// Notes pages as written since the archive last took any, where
    /// that was through another opening of the file: this one knows
    /// only what was written through it, and would let the others go
    /// as pages the archive holds.
    pub fn keep(&self, pages: &[PageId]) {
        self.changed.lock().unwrap().0.extend(pages.iter().copied());
    }

    /// Has every page stay here until the archive has been given all of
    /// them, as a base: for a file with every page here whose last
    /// checkpoint the archive may not have the pages of. Which of them it
    /// lacks was known to the server that wrote them, before it stopped.
    pub fn keep_all(&self) {
        self.unknown.store(true, Ordering::Relaxed);
    }

    /// Told that what was to hold the pages of `changed` is in the
    /// archive, a layer or a base, or that it could not be written.
    pub fn archived(&self, done: bool) {
        let mut changed = self.changed.lock().unwrap();
        let writing = std::mem::take(&mut changed.1);
        if !done {
            changed.0.extend(writing);
        }
        drop(changed);
        if done {
            self.unknown.store(false, Ordering::Relaxed);
            // What is read from the archive is read anew, with it.
            *self.pages.write().unwrap() = None;
            // And what it now holds may go from here, if there is too
            // much. What cannot go now goes when a page is next read
            // from the archive, or written.
            let _ = self.make_room();
        }
    }

    /// Forgets every page that is here: the file is filled again from
    /// the archive, as its pages are asked for. Until `set_layered` says
    /// of which checkpoint, a server that stops has it to do again.
    pub fn forget_all(&self, pages: u64) -> io::Result<()> {
        let _alone = self.gate.write().unwrap();
        let mut here = self.here.write().unwrap();
        *here = Here::default();
        here.have.room_for(pages);
        here.lately.room_for(pages);
        drop(here);
        self.sparse.store(true, Ordering::Relaxed);
        self.budget.used.fetch_sub(self.mine.swap(0, Ordering::Relaxed), Ordering::Relaxed);
        *self.changed.lock().unwrap() = (BTreeSet::new(), BTreeSet::new());
        self.stale.lock().unwrap().clear();
        self.layered.store(NONE, Ordering::Relaxed);
        // On disk before the bits go, and those before the pages: a file
        // that is not known to miss pages must have them all.
        self.side.write_at(&self.told(), 0)?;
        self.side.sync()?;
        if self.side.len()? > BLOCK as u64 {
            self.side.set_len(BLOCK as u64)?;
            self.side.sync()?;
        }
        self.local.set_len(0)?;
        self.local.set_len(pages * PAGE_SIZE as u64)?;
        self.local.sync()
    }

    pub(crate) fn archive_pages(&self) -> io::Result<Arc<Pages>> {
        if let Some(pages) = &*self.pages.read().unwrap() {
            return Ok(pages.clone());
        }
        let source = self.source.lock().unwrap();
        let Some(open) = &*source else { return Err(other("a page of the data file is not on this server, and nothing says where it is read from")) };
        let pages = Arc::new(open().map_err(other)?.ok_or_else(|| other("a page of the data file is not on this server, and the archive holds no pages of it"))?);
        *self.pages.write().unwrap() = Some(pages.clone());
        Ok(pages)
    }

    fn room_for(&self, pages: u64) {
        if self.here.read().unwrap().have.words.len() as u64 * 64 >= pages {
            return;
        }
        let mut here = self.here.write().unwrap();
        // Grown by more than was asked, to be grown seldom.
        let pages = pages.max(here.have.words.len() as u64 * 64 * 2);
        here.have.room_for(pages);
        here.lately.room_for(pages);
    }

    /// Brings a page from the archive, unless it has come meanwhile.
    fn bring(&self, page: PageId) -> io::Result<()> {
        let pages = self.archive_pages()?;
        let mut buf = vec![0u8; PAGE_SIZE];
        let found = pages.read(page, &mut buf).map_err(other)?;
        self.room_for(u64::from(page) + 1);
        let _shared = self.gate.read().unwrap();
        let _filling = self.filling.lock().unwrap();
        let here = self.here.read().unwrap();
        if here.have.get(page) {
            return Ok(());
        }
        // A page the archive does not hold was never written: it reads
        // as the hole it is.
        if found {
            self.local.write_at(&buf, u64::from(page) * PAGE_SIZE as u64)?;
        }
        here.have.set(page);
        here.lately.set(page);
        self.stale.lock().unwrap().insert(page as usize / PER_BLOCK);
        self.mine.fetch_add(1, Ordering::Relaxed);
        self.budget.used.fetch_add(1, Ordering::Relaxed);
        self.brought.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Lets go of pages the archive holds, the ones not read lately
    /// first, while this engine keeps more than it may.
    fn make_room(&self) -> io::Result<()> {
        while self.budget.over() {
            if self.let_some_go()? == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Lets go of some pages, and says how many.
    fn let_some_go(&self) -> io::Result<usize> {
        // Read before anything is let go: every page that goes must be
        // one that can be had again.
        if self.unknown.load(Ordering::Relaxed) {
            return Ok(0);
        }
        let Ok(_) = self.archive_pages() else { return Ok(0) };
        let _alone = self.gate.write().unwrap();
        let pages = self.local.len()?.div_ceil(PAGE_SIZE as u64);
        let first = !self.sparse.load(Ordering::Relaxed);
        if first {
            // Every page is here, and the bits come to say so. The file
            // is gone by them once a page goes, and not before: until
            // then nothing says here or on disk that any is missing.
            let mut here = self.here.write().unwrap();
            here.have.room_for(pages);
            here.lately.room_for(pages);
            for page in 0..pages {
                here.have.set(page as PageId);
            }
        }
        let mut going = Vec::new();
        {
            let here = self.here.read().unwrap();
            let changed = self.changed.lock().unwrap();
            let mut at = self.hand.load(Ordering::Relaxed);
            // Twice round: the first time a page read lately is passed
            // over, and is no longer one.
            for _ in 0..pages * 2 {
                if going.len() >= LET_GO || pages == 0 {
                    break;
                }
                let page = (at % pages) as PageId;
                at += 1;
                if !here.have.get(page) || changed.0.contains(&page) || changed.1.contains(&page) {
                    continue;
                }
                if here.lately.get(page) {
                    here.lately.clear(page);
                    continue;
                }
                // No longer here, for whoever asks from now on: nobody
                // reads the file while this holds the gate.
                here.have.clear(page);
                self.stale.lock().unwrap().insert(page as usize / PER_BLOCK);
                going.push(page);
            }
            self.hand.store(at, Ordering::Relaxed);
        }
        if going.is_empty() {
            return Ok(0);
        }
        let gone = going.len() as u64;
        if !first {
            self.mine.fetch_sub(gone, Ordering::Relaxed);
            self.budget.used.fetch_sub(gone, Ordering::Relaxed);
        }
        self.let_go.fetch_add(gone, Ordering::Relaxed);
        // The pages marked as here are on disk before the bits say so;
        // the bits of those that go are on disk, cleared, before their
        // holes are made.
        self.local.sync()?;
        if first {
            // The first bits there are, on disk before anything says to
            // go by them, whoever writes that (`note`): without them
            // every page would be taken for one to be had from the
            // archive, which may not have the last checkpoint's yet.
            self.stale.lock().unwrap().extend(0..pages.div_ceil(PER_BLOCK as u64) as usize);
            self.write_bits()?;
            self.side.sync()?;
            // Counted by its bits from here on, and no longer by how
            // far the file was written.
            let before = self.mine.swap(pages - gone, Ordering::Relaxed);
            self.budget.used.fetch_add(pages - gone, Ordering::Relaxed);
            self.budget.used.fetch_sub(before, Ordering::Relaxed);
            self.sparse.store(true, Ordering::Relaxed);
        } else {
            self.write_bits()?;
        }
        self.side.write_at(&self.told(), 0)?;
        self.side.sync()?;
        going.sort_unstable();
        let mut run = (going[0], 1u64);
        for page in going.iter().skip(1).chain([&PageId::MAX]) {
            if u64::from(*page) == u64::from(run.0) + run.1 {
                run.1 += 1;
                continue;
            }
            self.local.punch(u64::from(run.0) * PAGE_SIZE as u64, run.1 * PAGE_SIZE as u64)?;
            run = (*page, 1);
        }
        Ok(going.len())
    }
}

impl Drop for Cached {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.mine.load(Ordering::Relaxed), Ordering::Relaxed);
    }
}

fn pages_of(offset: u64, len: usize) -> std::ops::RangeInclusive<u64> {
    offset / PAGE_SIZE as u64..=(offset + len.max(1) as u64 - 1) / PAGE_SIZE as u64
}

impl File for Cached {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        {
            // Under the gate, though every page is here: pages may be
            // let go from any moment on, and whoever lets them go
            // waits for a read that began while none had been.
            let _shared = self.gate.read().unwrap();
            if !self.sparse.load(Ordering::Relaxed) {
                return self.local.read_at(buf, offset);
            }
        }
        let mut brought = false;
        loop {
            let missing: Vec<PageId> = {
                let shared = self.gate.read().unwrap();
                let here = self.here.read().unwrap();
                let missing: Vec<PageId> = pages_of(offset, buf.len()).map(|page| page as PageId).filter(|page| !here.have.get(*page)).collect();
                if missing.is_empty() {
                    for page in pages_of(offset, buf.len()) {
                        if here.lately.words.len() as u64 * 64 > page {
                            here.lately.set(page as PageId);
                        }
                    }
                    let read = self.local.read_at(buf, offset);
                    drop(here);
                    drop(shared);
                    // Room is made once the page is read, and not
                    // before: of the pages that may go, the one just
                    // brought is not the first.
                    if brought {
                        self.make_room()?;
                    }
                    return read;
                }
                missing
            };
            // Only a page of the file: what lies past its end is not
            // brought, and reads as the end.
            let pages = self.local.len()?.div_ceil(PAGE_SIZE as u64);
            if missing.iter().all(|page| u64::from(*page) >= pages) {
                return self.local.read_at(buf, offset);
            }
            for page in missing.into_iter().filter(|page| u64::from(*page) < pages) {
                self.bring(page)?;
            }
            brought = true;
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let pages = pages_of(offset, buf.len());
        // A page written in part is written over what it held.
        let ends = [(!offset.is_multiple_of(PAGE_SIZE as u64)).then_some(*pages.start()), (!(offset + buf.len() as u64).is_multiple_of(PAGE_SIZE as u64)).then_some(*pages.end())];
        loop {
            // What is done before the gate is taken, by what takes it
            // itself: the pages written in part are brought, and the
            // bits are given room.
            if self.sparse.load(Ordering::Relaxed) {
                for page in ends.into_iter().flatten() {
                    if !self.here.read().unwrap().have.get(page as PageId) && page < self.local.len()?.div_ceil(PAGE_SIZE as u64) {
                        self.bring(page as PageId)?;
                    }
                }
                self.room_for(pages.end() + 1);
            }
            #[cfg(test)]
            self.meanwhile();
            // The gate until the bytes are in the file: pages are let
            // go before this write or after it, and not between what
            // it found and what it does.
            let _shared = self.gate.read().unwrap();
            if !self.sparse.load(Ordering::Relaxed) {
                self.changed.lock().unwrap().0.extend(pages.clone().map(|page| page as PageId));
                self.local.write_at(buf, offset)?;
                // Every page is here: the file's own length counts them.
                let end = pages.end() + 1;
                let before = self.mine.fetch_max(end, Ordering::Relaxed);
                if end > before {
                    self.budget.used.fetch_add(end - before, Ordering::Relaxed);
                }
                break;
            }
            // And the right to fill, until the pages are marked: a
            // reader that brings one of them from the archive waits,
            // finds it here, and reads what was written.
            let _filling = self.filling.lock().unwrap();
            let here = self.here.read().unwrap();
            // Pages were let go since, for the first time or again:
            // what that asks of a write is done, and this is tried
            // once more.
            let length = self.local.len()?.div_ceil(PAGE_SIZE as u64);
            let ready = here.have.words.len() as u64 * 64 > *pages.end() && ends.into_iter().flatten().all(|page| here.have.get(page as PageId) || page >= length);
            if !ready {
                continue;
            }
            self.changed.lock().unwrap().0.extend(pages.clone().map(|page| page as PageId));
            // Written, and then marked as here: a page marked first
            // would be read from the file before it is in it, and
            // would stay marked if the write failed.
            self.local.write_at(buf, offset)?;
            let mut new = 0;
            for page in pages.clone() {
                if here.have.set(page as PageId) {
                    new += 1;
                    self.stale.lock().unwrap().insert(page as usize / PER_BLOCK);
                }
            }
            self.mine.fetch_add(new, Ordering::Relaxed);
            self.budget.used.fetch_add(new, Ordering::Relaxed);
            break;
        }
        // Again, once it is written: a layer copied while it was being
        // written may hold half of it, and the next holds it whole.
        self.changed.lock().unwrap().0.extend(pages.map(|page| page as PageId));
        self.make_room()
    }

    fn sync(&self) -> io::Result<()> {
        self.local.sync()?;
        if self.sparse.load(Ordering::Relaxed) && !self.stale.lock().unwrap().is_empty() {
            self.write_bits()?;
            self.side.sync()?;
        }
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        self.local.len()
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        self.local.set_len(len)
    }

    fn write_back(&self, offset: u64, len: u64) -> io::Result<()> {
        self.local.write_back(offset, len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::MemVfs;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// The data file, which a test can hold still in the middle of a
    /// read or a write, or have fail a write.
    #[derive(Default)]
    struct Held {
        file: Option<Arc<dyn File>>,
        /// The next read, or the next write, tells of itself and waits.
        hold: Mutex<Option<(bool, mpsc::Sender<()>, mpsc::Receiver<()>)>>,
        fail_write: AtomicBool,
    }

    impl Held {
        fn wait(&self, write: bool) {
            let held = {
                let mut hold = self.hold.lock().unwrap();
                if hold.as_ref().is_some_and(|(of_write, ..)| *of_write == write) { hold.take() } else { None }
            };
            if let Some((_, here, go)) = held {
                here.send(()).unwrap();
                go.recv().unwrap();
            }
        }

        /// Holds the next read (or write) still: the first says when it
        /// has begun, the second lets it go on.
        fn hold(&self, write: bool) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
            let ((here, begun), (go, gone)) = (mpsc::channel(), mpsc::channel());
            *self.hold.lock().unwrap() = Some((write, here, gone));
            (begun, go)
        }
    }

    impl File for Held {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.wait(false);
            self.file.as_ref().unwrap().read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
            self.wait(true);
            if self.fail_write.swap(false, Ordering::Relaxed) {
                return Err(other("the disk does not take the write"));
            }
            self.file.as_ref().unwrap().write_at(buf, offset)
        }
        fn sync(&self) -> io::Result<()> {
            self.file.as_ref().unwrap().sync()
        }
        fn len(&self) -> io::Result<u64> {
            self.file.as_ref().unwrap().len()
        }
        fn set_len(&self, len: u64) -> io::Result<()> {
            self.file.as_ref().unwrap().set_len(len)
        }
        fn punch(&self, offset: u64, len: u64) -> io::Result<()> {
            self.file.as_ref().unwrap().punch(offset, len)
        }
    }

    /// What a page holds in the archive, and what a test writes to it.
    fn archived(page: u64) -> Vec<u8> {
        vec![(page as u8).wrapping_add(1); PAGE_SIZE]
    }

    fn written(page: u64) -> Vec<u8> {
        vec![(page as u8).wrapping_add(101); PAGE_SIZE]
    }

    /// A data file of `pages` pages that the archive holds as they
    /// are, every one of them here.
    fn cached(pages: u64) -> (Arc<Cached>, Arc<Held>) {
        let vfs = MemVfs::new();
        let (dir, at) = (Path::new("/data"), |page: u64| page * PAGE_SIZE as u64);
        let (file, base) = (vfs.open(&dir.join("t.db"), true).unwrap(), vfs.open(&dir.join("base"), true).unwrap());
        for page in 0..pages {
            file.write_at(&archived(page), at(page)).unwrap();
            base.write_at(&archived(page), at(page)).unwrap();
        }
        let held = Arc::new(Held { file: Some(file), ..Held::default() });
        let cached = Cached::open(&vfs, dir, "t", held.clone(), Arc::new(Budget::new(0))).unwrap();
        cached.read_from(Box::new(move || Ok(Some(Pages::of_base(base.clone(), pages as u32)))));
        (cached, held)
    }

    fn page_of(cached: &Cached, page: u64) -> Vec<u8> {
        let mut buf = vec![0u8; PAGE_SIZE];
        assert_eq!(cached.read_at(&mut buf, page * PAGE_SIZE as u64).unwrap(), PAGE_SIZE);
        buf
    }

    /// Waits for a thread that should be held up by another: until it
    /// ends, which says it was not, or for a while.
    fn ended(thread: &std::thread::JoinHandle<impl Send>) -> bool {
        let began = Instant::now();
        while !thread.is_finished() && began.elapsed() < Duration::from_millis(300) {
            std::thread::sleep(Duration::from_millis(2));
        }
        thread.is_finished()
    }

    // R-X10: with more here than may be, and nothing that may go, the
    // file is still one with every page here, whatever is noted of it
    // then. And when the first pages go, wherever the power does, what
    // is on disk says of the page that stays that it is here.
    #[test]
    fn a_file_is_gone_by_its_bits_once_a_page_goes_and_its_bits_are_on_disk() {
        let mut lacking = 0;
        for at in 0..12 {
            for seed in 0..60 {
                let vfs = MemVfs::new();
                let dir = Path::new("/data");
                let (file, base) = (vfs.open(&dir.join("t.db"), true).unwrap(), vfs.open(&dir.join("base"), true).unwrap());
                let open = |vfs: &MemVfs| Cached::open(vfs, dir, "t", vfs.open(&dir.join("t.db"), false).unwrap(), Arc::new(Budget::new(PAGE_SIZE as u64))).unwrap();
                for page in 0..4 {
                    base.write_at(&archived(page), page * PAGE_SIZE as u64).unwrap();
                }
                file.sync().unwrap();
                let cached = open(&vfs);
                cached.read_from(Box::new(move || Ok(Some(Pages::of_base(base.clone(), 4)))));
                vfs.sync_dir(dir).unwrap();
                // Every page waits for the archive.
                for page in 0..4 {
                    cached.write_at(&archived(page), page * PAGE_SIZE as u64).unwrap();
                }
                assert_eq!(cached.let_some_go().unwrap(), 0);
                cached.sync().unwrap();
                cached.set_layered(5).unwrap();
                // On disk: this file is no database's, to be read through
                // where nothing is said of it.
                cached.side.sync().unwrap();
                assert!(!cached.is_sparse() && !open(&vfs).is_sparse());
                assert_eq!(cached.counts().0, 4);
                // It has all of them, and one is written again.
                cached.changed.lock().unwrap().0 = BTreeSet::from([3]);
                vfs.crash_after(at, at * 100 + seed);
                let gone = cached.let_some_go();
                let Some(image) = vfs.take_crash_image() else {
                    assert_eq!((gone.unwrap(), cached.counts().0), (3, 1));
                    assert!(lacking > 0, "no cut left the file with pages missing");
                    return;
                };
                let again = open(&image);
                if again.is_sparse() {
                    lacking += 1;
                    assert_eq!(again.layered(), Some(5), "cut at operation {at}, seed {seed}");
                    assert!(again.here.read().unwrap().have.get(3), "cut at operation {at}, seed {seed}: the page that stays is said to be missing");
                }
            }
        }
        panic!("letting pages go is fewer operations than that");
    }

    #[test]
    fn a_page_is_not_let_go_under_a_read_that_began_when_every_page_was_here() {
        let (cached, held) = cached(4);
        let (begun, go) = held.hold(false);
        let reader = {
            let cached = cached.clone();
            std::thread::spawn(move || page_of(&cached, 2))
        };
        begun.recv().unwrap();
        // In the middle of the read, pages are let go: all of them may
        // go, none having been written since the archive took them.
        let letting = {
            let cached = cached.clone();
            std::thread::spawn(move || cached.let_some_go().unwrap())
        };
        assert!(!ended(&letting), "pages were let go while one of them was being read");
        go.send(()).unwrap();
        assert_eq!(reader.join().unwrap(), archived(2));
        assert_eq!(letting.join().unwrap(), 4);
        // And what went is read again from the archive.
        assert_eq!(page_of(&cached, 2), archived(2));
    }

    #[test]
    fn a_write_past_the_end_finds_room_though_pages_were_first_let_go_as_it_began() {
        let (cached, _) = cached(4);
        // The write found every page here, and then they are let go:
        // the bits are as long as the file was.
        *cached.meanwhile.lock().unwrap() = Some(Box::new(|cached| assert_eq!(cached.let_some_go().unwrap(), 4)));
        cached.write_at(&written(200), 200 * PAGE_SIZE as u64).unwrap();
        assert!(cached.is_sparse());
        assert_eq!(page_of(&cached, 200), written(200));
        assert_eq!(page_of(&cached, 3), archived(3));
    }

    #[test]
    fn a_page_written_in_part_is_written_over_what_it_held_though_it_was_let_go_as_the_write_began() {
        for sparse_before in [false, true] {
            let (cached, _) = cached(4);
            if sparse_before {
                assert_eq!(cached.let_some_go().unwrap(), 4);
                // Here again, as a write in part first has it.
                assert_eq!(page_of(&cached, 1), archived(1));
            }
            *cached.meanwhile.lock().unwrap() = Some(Box::new(|cached| {
                // Passed over once for having been read lately, if it was.
                while cached.here.read().unwrap().have.get(1) || !cached.is_sparse() {
                    cached.let_some_go().unwrap();
                }
            }));
            let half = PAGE_SIZE / 2;
            cached.write_at(&written(1)[..half], PAGE_SIZE as u64).unwrap();
            let now = page_of(&cached, 1);
            assert_eq!((&now[..half], &now[half..]), (&written(1)[..half], &archived(1)[half..]), "sparse before: {sparse_before}");
        }
    }

    #[test]
    fn a_page_is_read_as_it_was_or_as_it_is_written_and_never_as_the_hole_under_it() {
        let (cached, held) = cached(4);
        assert_eq!(cached.let_some_go().unwrap(), 4);
        let (begun, go) = held.hold(true);
        let writer = {
            let cached = cached.clone();
            std::thread::spawn(move || cached.write_at(&written(2), 2 * PAGE_SIZE as u64).unwrap())
        };
        begun.recv().unwrap();
        // The write is on its way to the file, which has a hole there.
        let reader = {
            let cached = cached.clone();
            std::thread::spawn(move || page_of(&cached, 2))
        };
        assert!(!ended(&reader), "a page was read from the file before its write was in it");
        go.send(()).unwrap();
        writer.join().unwrap();
        assert_eq!(reader.join().unwrap(), written(2));
    }

    #[test]
    fn a_page_whose_write_failed_is_not_taken_for_one_that_is_here() {
        let (cached, held) = cached(4);
        assert_eq!(cached.let_some_go().unwrap(), 4);
        held.fail_write.store(true, Ordering::Relaxed);
        cached.write_at(&written(2), 2 * PAGE_SIZE as u64).unwrap_err();
        // Not in the file, so not here: it is the archive's still.
        assert_eq!(page_of(&cached, 2), archived(2));
    }

    #[test]
    fn a_block_of_bits_that_was_never_written_says_that_none_of_its_pages_is_here() {
        /// A data file of a length, and nothing else.
        struct Long(u64);
        impl File for Long {
            fn read_at(&self, buf: &mut [u8], _: u64) -> io::Result<usize> {
                buf.fill(0);
                Ok(buf.len())
            }
            fn write_at(&self, _: &[u8], _: u64) -> io::Result<()> {
                Ok(())
            }
            fn sync(&self) -> io::Result<()> {
                Ok(())
            }
            fn len(&self) -> io::Result<u64> {
                Ok(self.0)
            }
            fn set_len(&self, _: u64) -> io::Result<()> {
                Ok(())
            }
        }
        // A file of three blocks of bits, of which pages were let go,
        // and then only pages of the first block and of the third were
        // written: the second block is a hole in what is kept beside.
        let vfs = MemVfs::new();
        let dir = Path::new("/data");
        let pages = PER_BLOCK as u64 * 2 + 10;
        let open = || Cached::open(&vfs, dir, "t", Arc::new(Long(pages * PAGE_SIZE as u64)), Arc::new(Budget::new(0))).unwrap();
        let (first, last) = (7, PER_BLOCK as u64 * 2 + 3);
        {
            let cached = open();
            cached.forget_all(pages).unwrap();
            cached.layered.store(5, Ordering::Relaxed);
            for page in [first, last] {
                cached.write_at(&written(page), page * PAGE_SIZE as u64).unwrap();
            }
            cached.sync().unwrap();
            cached.note().unwrap();
            let side = vfs.open(&side_path(dir, "t"), false).unwrap();
            let mut block = vec![1u8; BLOCK];
            assert_eq!(side.len().unwrap(), 4 * BLOCK as u64);
            read_exact_at(&*side, &mut block, 2 * BLOCK as u64).unwrap();
            assert!(block.iter().all(|byte| *byte == 0), "the second block of bits was written");
        }
        let cached = open();
        assert_eq!(cached.layered(), Some(5), "the bits were taken for damaged");
        let here = cached.here.read().unwrap();
        assert!(here.have.get(first as PageId) && here.have.get(last as PageId));
        assert_eq!(here.have.count(), 2);
    }
}
