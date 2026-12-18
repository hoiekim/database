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
//! 4096 bytes   what the archive holds of this file: the newest
//!              checkpoint whose pages are all there, and whether any
//!              page is missing here
//! 4096 bytes   a bit for each of the first 32,736 pages: it is here
//! ...          and so on, each with a checksum of its own
//! ```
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
use crate::vfs::{read_exact_at, File, Vfs};

const MAGIC: &[u8; 8] = b"dbpages1";
/// The bytes of one block of the file kept beside the data file.
const BLOCK: usize = 4096;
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
}

fn other(what: impl std::fmt::Display) -> io::Error {
    io::Error::other(what.to_string())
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
        let len = side.len()?;
        if len > 0 {
            let mut block = vec![0u8; BLOCK];
            let whole = len >= BLOCK as u64 && read_exact_at(&*side, &mut block, 0).is_ok() && &block[..8] == MAGIC && crc32fast::hash(&block[..BLOCK - 4]).to_le_bytes() == block[BLOCK - 4..];
            if whole {
                layered = u64::from_le_bytes(block[8..16].try_into().unwrap());
                sparse = block[16] != 0;
                let named = usize::from(u16::from_le_bytes(block[17..19].try_into().unwrap()));
                history = block.get(19..19 + named).and_then(|name| String::from_utf8(name.to_vec()).ok()).filter(|name| !name.is_empty());
            } else {
                // Not what was written: nothing is known of the pages
                // here, and none is taken for one.
                sparse = true;
            }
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
                    if at + BLOCK as u64 > len || read_exact_at(&*side, &mut block, at).is_err() || crc32fast::hash(&block[..BLOCK - 4]).to_le_bytes() != block[BLOCK - 4..] {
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
        }))
    }

    /// Says where pages that are not here are read from.
    pub fn read_from(&self, source: Source) {
        *self.source.lock().unwrap() = Some(source);
        *self.pages.write().unwrap() = None;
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

    fn head(&self) -> Vec<u8> {
        let mut block = vec![0u8; BLOCK];
        block[..8].copy_from_slice(MAGIC);
        block[8..16].copy_from_slice(&self.layered.load(Ordering::Relaxed).to_le_bytes());
        block[16] = u8::from(self.sparse.load(Ordering::Relaxed));
        let history = self.history.lock().unwrap().clone().unwrap_or_default();
        block[17..19].copy_from_slice(&(history.len() as u16).to_le_bytes());
        block[19..19 + history.len()].copy_from_slice(history.as_bytes());
        let crc = crc32fast::hash(&block[..BLOCK - 4]);
        block[BLOCK - 4..].copy_from_slice(&crc.to_le_bytes());
        block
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

    /// Writes what the file's first block says: synced where pages of
    /// the file may be missing, since what is said is then how they
    /// are found again. With every page here it is written and no
    /// more: lost in a power cut, it is said again when the file is
    /// next opened, and the archive is given a base it may have had.
    fn note(&self) -> io::Result<()> {
        self.side.write_at(&self.head(), 0)?;
        if self.sparse.load(Ordering::Relaxed) {
            self.side.sync()?;
        }
        Ok(())
    }

    /// The pages written since the archive last took any, ascending:
    /// what the next layer holds. They are kept here until `archived`.
    pub fn changed(&self) -> Vec<PageId> {
        let mut changed = self.changed.lock().unwrap();
        let taken = std::mem::take(&mut changed.0);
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
            // What is read from the archive is read anew, with it.
            *self.pages.write().unwrap() = None;
            // And what it now holds may go from here, if there is too
            // much. What cannot go now goes when a page is next read
            // from the archive, or written.
            let _ = self.make_room();
        }
    }

    /// Forgets every page that is here: the file is filled again from
    /// the archive, as its pages are asked for.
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
        self.side.set_len(0)?;
        self.side.write_at(&self.head(), 0)?;
        self.side.sync()?;
        self.local.set_len(0)?;
        self.local.set_len(pages * PAGE_SIZE as u64)?;
        self.local.sync()
    }

    fn archive_pages(&self) -> io::Result<Arc<Pages>> {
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
        let Ok(_) = self.archive_pages() else { return Ok(0) };
        let _alone = self.gate.write().unwrap();
        let pages = self.local.len()?.div_ceil(PAGE_SIZE as u64);
        if !self.sparse.load(Ordering::Relaxed) {
            // From here on the bits say which pages are here: all.
            let mut here = self.here.write().unwrap();
            here.have.room_for(pages);
            here.lately.room_for(pages);
            for page in 0..pages {
                here.have.set(page as PageId);
            }
            self.stale.lock().unwrap().extend(0..pages.div_ceil(PER_BLOCK as u64) as usize);
            // Counted by its bits from here on, and no longer by how
            // far the file was written.
            let before = self.mine.swap(pages, Ordering::Relaxed);
            self.budget.used.fetch_add(pages, Ordering::Relaxed);
            self.budget.used.fetch_sub(before, Ordering::Relaxed);
            self.sparse.store(true, Ordering::Relaxed);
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
        self.mine.fetch_sub(gone, Ordering::Relaxed);
        self.budget.used.fetch_sub(gone, Ordering::Relaxed);
        self.let_go.fetch_add(gone, Ordering::Relaxed);
        // The pages marked as here are on disk before the bits say so;
        // the bits of those that go are on disk, cleared, before their
        // holes are made.
        self.local.sync()?;
        self.sparse.store(true, Ordering::Relaxed);
        self.write_bits()?;
        self.side.write_at(&self.head(), 0)?;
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
        if !self.sparse.load(Ordering::Relaxed) {
            return self.local.read_at(buf, offset);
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
        let sparse = self.sparse.load(Ordering::Relaxed);
        if sparse {
            // A page written in part is written over what it held.
            let ends = [(!offset.is_multiple_of(PAGE_SIZE as u64)).then_some(*pages.start()), (!(offset + buf.len() as u64).is_multiple_of(PAGE_SIZE as u64)).then_some(*pages.end())];
            for page in ends.into_iter().flatten() {
                if !self.here.read().unwrap().have.get(page as PageId) && page < self.local.len()?.div_ceil(PAGE_SIZE as u64) {
                    self.bring(page as PageId)?;
                }
            }
            self.room_for(pages.end() + 1);
        }
        {
            let _shared = self.gate.read().unwrap();
            let _filling = self.filling.lock().unwrap();
            let mut changed = self.changed.lock().unwrap();
            changed.0.extend(pages.clone().map(|page| page as PageId));
            drop(changed);
            if self.sparse.load(Ordering::Relaxed) {
                let here = self.here.read().unwrap();
                let mut new = 0;
                for page in pages.clone() {
                    if here.have.set(page as PageId) {
                        new += 1;
                        self.stale.lock().unwrap().insert(page as usize / PER_BLOCK);
                    }
                }
                self.mine.fetch_add(new, Ordering::Relaxed);
                self.budget.used.fetch_add(new, Ordering::Relaxed);
            } else {
                // Every page is here: the file's own length counts them.
                let end = pages.end() + 1;
                let before = self.mine.fetch_max(end, Ordering::Relaxed);
                if end > before {
                    self.budget.used.fetch_add(end - before, Ordering::Relaxed);
                }
            }
        }
        self.local.write_at(buf, offset)?;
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
