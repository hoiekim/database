//! The page store: one data file, the pages of it held in memory, and the
//! rules for when a page may be written and when its number may be reused.
//!
//! Pages are never changed in place once committed. A transaction writes
//! new pages (see `Writer`) and frees the ones they replace. A page is
//! then in one of these places:
//!
//! - **private** to a transaction that has not committed;
//! - **dirty**: committed, in memory, not yet in the data file;
//! - **flushing**: being written by a checkpoint;
//! - **clean**: in the data file, and perhaps in the shared cache.
//!
//! The data file is only ever valid as of its last **checkpoint**: the
//! header page names the catalog and the free list of one version. What
//! was committed since is in the log (`wal.rs`) and replayed on open. A
//! checkpoint writes every dirty page, then the catalog and the free list
//! of the version it captured, syncs, and only then switches the header:
//! one copy of it, synced, and then the other, so that between
//! checkpoints both copies are the same one (`write_headers`).
//! Writing a page early is always safe, because a new page takes a number
//! that the last checkpoint does not use.
//!
//! A freed page's number can be handed out again once nothing can still
//! read it: no reader pinned at an older version, and no checkpoint, on
//! disk or under way, that still names it.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::btree::{Pages, PagesMut};
use crate::cache::PageCache;
use crate::error::{Error, Result};
use crate::page::*;
use crate::vfs::{read_exact_at, File};

const KIND_META: u8 = 5;
const MAGIC: &[u8; 8] = b"dbstore1";
/// Payload bytes in one page of a chain.
pub const CHAIN_PAYLOAD: usize = PAGE_SIZE - HEADER;

/// The data file's header: what the last checkpoint left.
#[derive(Clone, Debug, PartialEq)]
pub struct Meta {
    /// Counts checkpoints. Of the two header copies the higher one wins.
    pub counter: u64,
    /// The committed version the file holds.
    pub version: u64,
    pub catalog: PageId,
    pub catalog_len: u64,
    pub freelist: PageId,
    pub freelist_len: u64,
    /// One past the highest page the checkpoint knows of.
    pub next_page: PageId,
    /// The first log file that holds commits after `version`.
    pub wal_gen: u64,
    /// Ties the log files to this data file.
    pub uuid: [u8; 16],
}

impl Meta {
    fn encode(&self) -> Vec<u8> {
        let mut page = new_buf(KIND_META);
        page[8..16].copy_from_slice(MAGIC);
        put_u64(&mut page, 16, self.counter);
        put_u64(&mut page, 24, self.version);
        put_u32(&mut page, 32, self.catalog);
        put_u64(&mut page, 36, self.catalog_len);
        put_u32(&mut page, 44, self.freelist);
        put_u64(&mut page, 48, self.freelist_len);
        put_u32(&mut page, 56, self.next_page);
        put_u64(&mut page, 60, self.wal_gen);
        page[68..84].copy_from_slice(&self.uuid);
        put_u32(&mut page, 84, PAGE_SIZE as u32);
        sealed(&page)
    }

    fn decode(page: &[u8]) -> Option<Meta> {
        if !verify(page) || kind(page) != KIND_META || &page[8..16] != MAGIC || get_u32(page, 84) != PAGE_SIZE as u32 {
            return None;
        }
        Some(Meta {
            counter: get_u64(page, 16),
            version: get_u64(page, 24),
            catalog: get_u32(page, 32),
            catalog_len: get_u64(page, 36),
            freelist: get_u32(page, 44),
            freelist_len: get_u64(page, 48),
            next_page: get_u32(page, 56),
            wal_gen: get_u64(page, 60),
            uuid: page[68..84].try_into().unwrap(),
        })
    }
}

#[derive(Default)]
struct Mem {
    dirty: PageMap<Page>,
    /// The pages of `dirty` in the order they came to it, the first come
    /// first, each with when it came (`came`). An entry whose page has
    /// left since, or came again, is not one any more.
    dirtied: VecDeque<(PageId, u64)>,
    /// When each page of `dirty` came to it, counted in pages.
    came: PageMap<u64>,
    arrivals: u64,
    flushing: PageMap<Page>,
    /// Dirty pages being written to the file to leave memory (see
    /// `flush_dirty_if_many`). Their numbers are not given out again
    /// until that is done: the write would land on the page's next user.
    writing: PageSet,
}

/// Which page numbers may be in `Mem`, for a reader to ask without its
/// lock: a bit for each number, many numbers to a bit. A reader takes
/// the lock only for a number whose bit is set, which few of the pages
/// it reads have: nearly all are in the cache or the file.
struct MaybeInMem {
    bits: Vec<AtomicU64>,
    /// Numbers marked since the bits were last set afresh.
    marked: AtomicUsize,
}

/// 65,536 bits: a few hundred pages wait in memory at a time.
const MAYBE_WORDS: usize = 1024;

/// How much of a checkpoint is written before it is sent to the disk.
const WRITE_BACK: usize = 1 << 20;

impl MaybeInMem {
    fn new() -> MaybeInMem {
        MaybeInMem { bits: (0..MAYBE_WORDS).map(|_| AtomicU64::new(0)).collect(), marked: AtomicUsize::new(0) }
    }

    fn place(id: PageId) -> (usize, u64) {
        let h = u64::from(id).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 48;
        ((h >> 6) as usize % MAYBE_WORDS, 1 << (h & 63))
    }

    fn may_hold(&self, id: PageId) -> bool {
        let (word, bit) = Self::place(id);
        self.bits[word].load(Ordering::Acquire) & bit != 0
    }

    /// Marks a page about to be put in `Mem`. Called with its lock held
    /// for writing.
    fn mark(&self, id: PageId) {
        let (word, bit) = Self::place(id);
        self.bits[word].fetch_or(bit, Ordering::Release);
        self.marked.fetch_add(1, Ordering::Relaxed);
    }

    /// Sets the bits afresh from what `mem` holds now, dropping the
    /// marks of pages that have left it. Called with its lock held for
    /// writing. Each word goes from one value that covers every page in
    /// `mem` to another that does, so a reader that looks meanwhile is
    /// never told that a page there is not.
    fn renew(&self, mem: &Mem) {
        let mut fresh = vec![0u64; MAYBE_WORDS];
        for id in mem.dirty.keys().chain(mem.flushing.keys()) {
            let (word, bit) = Self::place(*id);
            fresh[word] |= bit;
        }
        for (word, bits) in fresh.into_iter().enumerate() {
            self.bits[word].store(bits, Ordering::Release);
        }
        self.marked.store(0, Ordering::Relaxed);
    }
}

struct Alloc {
    free: Vec<PageId>,
    next_page: PageId,
    /// Pages handed out since the last checkpoint was captured. No
    /// checkpoint names them, so once freed they wait only for readers.
    young: PageSet,
    /// Freed pages that no checkpoint names, by the version that freed
    /// them: reusable once no reader is older than that version.
    wait_readers: BTreeMap<u64, Vec<PageId>>,
    /// Freed pages that a checkpoint may name: reusable once, in
    /// addition, a checkpoint of that version or later is on disk.
    wait_checkpoint: BTreeMap<u64, Vec<PageId>>,
    /// The version of the checkpoint on disk.
    durable: u64,
    /// The pages holding that checkpoint's catalog and free list.
    chain_pages: Vec<PageId>,
    /// Pages held by forks: transactions that write beside the one
    /// writer and have not committed (see `Writer::fork`). No version
    /// uses them, so a checkpoint counts them free: after a crash they
    /// are, the fork having died with the process.
    lent: PageSet,
    /// Freed pages nothing can read any more, held back from `free`
    /// until the dirty pages being written out (`Mem::writing`) are.
    after_writing: Vec<PageId>,
    meta: Meta,
}

struct Pins {
    /// The newest version readers may pin.
    published: u64,
    counts: BTreeMap<u64, usize>,
}

/// A reader's hold on a version: see `Store::pin`. Given back with
/// `Store::unpin`, once.
#[derive(Debug)]
pub struct Pin {
    version: u64,
    /// The slot that says so, or `NO_SLOT` for a hold kept in the map.
    slot: u32,
}

impl Pin {
    /// The version held. Whoever holds it may read that version and any
    /// newer one: a page is freed by a version, for every version from
    /// that one on, and is given out again only once the oldest version
    /// held has reached it.
    pub fn version(&self) -> u64 {
        self.version
    }
}

/// Where a reader says which version it holds, without a lock: zero, or
/// one more than the version. Each has a cache line of its own, so that
/// a thread that reads over and over writes to memory no other thread
/// reads, but for whoever looks for the oldest hold (`Store::oldest`).
#[repr(align(64))]
struct PinSlot(AtomicU64);

/// How many readers hold their version in a slot. One more takes the
/// lock and is counted in the map, as every reader once was.
const PIN_SLOTS: usize = 64;
/// How many slots a reader tries, from its thread's own on, before that.
const PIN_TRIES: usize = 4;
const NO_SLOT: u32 = u32::MAX;

/// The slot a thread tries first: threads take turns at the slots, eight
/// apart, so that a thread with several readers open finds the next few
/// free.
fn near_slot() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static NEAR: usize = NEXT.fetch_add(8, Ordering::Relaxed) % PIN_SLOTS;
    }
    NEAR.try_with(|near| *near).unwrap_or(0)
}

/// Counts the times a page number was given out again, by any store of
/// the process. A thread that keeps pages at hand between queries
/// (`near.rs`) lets go of them all when this has moved: a number given
/// out again will name another page.
static REUSED: AtomicU64 = AtomicU64::new(0);

/// How many times a page number has been given out again: see `REUSED`.
pub(crate) fn reuses() -> u64 {
    REUSED.load(Ordering::Acquire)
}

fn next_uid() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// How much a store keeps in memory outside the shared cache.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Committed pages not yet written, before the committer writes them.
    pub max_dirty: usize,
    /// Pages of one open transaction, before it writes some out.
    pub max_private: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { max_dirty: 1024, max_private: 2048 }
    }
}

pub struct Store {
    /// The columns kept apart of its tables' rows, if any may be: told
    /// of every page number that is free again or given out.
    #[cfg(feature = "cluster")]
    columns: std::sync::OnceLock<Arc<crate::columns::Columns>>,
    id: u32,
    file: Arc<dyn File>,
    cache: Arc<PageCache>,
    mem: RwLock<Mem>,
    alloc: Mutex<Alloc>,
    /// The readers that hold a version in the map, and the version new
    /// readers hold: changed only with this lock held.
    pins: Mutex<Pins>,
    /// `Pins::published` again, for a reader to look at without the lock.
    published_now: AtomicU64,
    /// The readers that hold a version without the lock.
    slots: Box<[PinSlot]>,
    /// Unlike any other store's of this process, at any time: what a
    /// thread knows the pages it keeps at hand by.
    uid: u64,
    /// Held while dirty pages are written out to leave memory: one such
    /// writing at a time, as `Mem::writing` is the set of one.
    writing_out: Mutex<()>,
    /// Serializes a checkpoint's file extension against concurrent page
    /// writes so `set_len` never truncates a page written past the
    /// checkpoint's end.
    extend: RwLock<()>,
    limits: Limits,
    /// Set when a write to the file failed: nothing more is written.
    failed: AtomicBool,
    /// Per table and column, one past the highest number an
    /// `auto_increment` counter has given any transaction. A writer and
    /// the forks beside it each count on their own copy of the counter:
    /// this keeps them from giving out the same number twice.
    serials: Mutex<HashMap<(u32, usize), i64>>,
    /// How many pages `mem` holds. A reader looks there, behind its lock,
    /// only when this says there is something to find: after a
    /// checkpoint, until the next commit, there is not.
    in_mem: AtomicUsize,
    /// And, when there is, which pages it may be.
    maybe: MaybeInMem,
    /// The version the oldest reader must have reached before any freed
    /// page that waits can be given back: `u64::MAX` when none can.
    release_at: AtomicU64,
    pub disk_reads: AtomicU64,
    pub disk_writes: AtomicU64,
}

/// What a checkpoint needs, taken at one commit boundary.
pub struct Capture {
    version: u64,
    chain: Vec<(PageId, Vec<u8>)>,
    meta: Meta,
    old_chain: Vec<PageId>,
}

fn chain_pages_needed(len: usize) -> usize {
    len.div_ceil(CHAIN_PAYLOAD)
}

/// Reads bytes of a data file at an offset: the file itself, or a copy of
/// one being read through.
pub type ReadAt<'a> = &'a dyn Fn(&mut [u8], u64) -> std::io::Result<()>;

/// The two copies of a data file's header, each as far as it was read: a
/// copy the file is too short to hold, or whose bytes do not check, is
/// `None`. A copy that cannot be read may be the newer one, so a read
/// that fails is returned as the error it is.
fn read_headers(read: ReadAt) -> Result<[Option<Meta>; 2]> {
    Ok(read_copies(read)?.0)
}

/// `read_headers`, and which copy holds bytes that do not check, if one
/// does: something was written there and is not a header now. A copy
/// that is not there at all, or is the blank page some builds left
/// second in a file that has had no checkpoint, is neither.
fn read_copies(read: ReadAt) -> Result<([Option<Meta>; 2], Option<usize>)> {
    let mut copies = [None, None];
    let mut unchecked = None;
    for (slot, copy) in copies.iter_mut().enumerate() {
        let mut page = vec![0u8; PAGE_SIZE];
        match read(&mut page, (slot * PAGE_SIZE) as u64) {
            Ok(()) => {
                *copy = Meta::decode(&page);
                if copy.is_none() && page.iter().any(|byte| *byte != 0) {
                    unchecked = Some(slot);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok((copies, unchecked))
}

/// Of the header's copies, the one to start from: the newer, or the one
/// that checks.
fn newest(copies: &[Option<Meta>; 2]) -> Result<&Meta> {
    let [first, second] = copies;
    match (first, second) {
        (Some(first), Some(second)) if second.counter > first.counter => Ok(second),
        (Some(meta), _) | (None, Some(meta)) => Ok(meta),
        (None, None) => Err(Error::corrupt("neither copy of the data file's header is valid")),
    }
}

/// Reads one of a checkpoint's two chains, the catalog or the free list:
/// its bytes, and the pages that hold them.
fn read_chain(read: ReadAt, head: PageId, len: u64, next_page: PageId) -> Result<(Vec<u8>, Vec<PageId>)> {
    let mut data = Vec::with_capacity(len.min(1 << 24) as usize);
    let mut pages = Vec::new();
    let mut id = head;
    while id != NO_PAGE {
        let mut page = vec![0u8; PAGE_SIZE];
        // A header that names a page the file does not have is damage,
        // like a page that fails its checksum, and not a failing disk.
        read(&mut page, u64::from(id) * PAGE_SIZE as u64).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => Error::corrupt(format!("page {id} of the checkpoint lies beyond the end of the data file")),
            _ => Error::Io(e),
        })?;
        if !verify(&page) || kind(&page) != KIND_CHAIN {
            return Err(Error::corrupt(format!("page {id} of the checkpoint is damaged")));
        }
        let used = get_u32(&page, 12) as usize;
        if used > CHAIN_PAYLOAD || pages.len() > next_page as usize {
            return Err(Error::corrupt(format!("page {id} of the checkpoint is malformed")));
        }
        data.extend_from_slice(&page[HEADER..HEADER + used]);
        pages.push(id);
        id = get_u32(&page, 8);
    }
    if data.len() as u64 != len {
        return Err(Error::corrupt("the checkpoint's catalog or free list has the wrong length"));
    }
    Ok((data, pages))
}

/// The pages a data file's checkpoint names, read off the file as it lies
/// or off a copy of it: for whoever copies the file, or reads a copy,
/// without opening it as a database (a base, see `archive.rs`).
///
/// A copy of a data file is as good as the pages it was made from. The
/// file's own readers find a damaged page when they come to it; a copy
/// is made of all of it at once, damaged pages too, and is then the
/// thing a damaged database is restored from. So the pages are checked
/// as they are copied, and again as a copy is read.
///
/// Only the pages the checkpoint names must check. The others are
/// nobody's: a transaction may be writing one while the file is copied,
/// and one freed long ago holds whatever was last written to it.
pub struct Named {
    /// The checkpoint's header.
    pub meta: Meta,
    /// A bit for each page of the file, set for a page the checkpoint
    /// does not name.
    free: Vec<u64>,
}

impl Named {
    /// Reads the checkpoint of a data file whose first `len` bytes are
    /// that checkpoint's: the newer of its header's copies that checks,
    /// and its free list.
    pub fn read(read: ReadAt, len: u64) -> Result<Named> {
        let copies = read_headers(read)?;
        let meta = newest(&copies)?.clone();
        if u64::from(meta.next_page) * PAGE_SIZE as u64 != len {
            return Err(Error::corrupt(format!("its header is of a checkpoint of {} pages, and it holds {len} bytes", meta.next_page)));
        }
        let (free_bytes, _) = read_chain(read, meta.freelist, meta.freelist_len, meta.next_page)?;
        let mut free = vec![0u64; (meta.next_page as usize).div_ceil(64)];
        for id in free_bytes.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())) {
            if id < FIRST_DATA_PAGE || id >= meta.next_page {
                return Err(Error::corrupt(format!("the checkpoint's free list names page {id}, of {} in the file", meta.next_page)));
            }
            free[id as usize / 64] |= 1 << (id % 64);
        }
        Ok(Named { meta, free })
    }

    /// Whether a data file that nothing has open holds every page its
    /// checkpoint names, each as it was written: it is read through. A
    /// page that was let go of (`cached.rs`) is a hole, and no page.
    #[cfg(feature = "cluster")]
    pub fn all_in(file: &dyn File) -> Result<bool> {
        let whole = || -> Result<()> {
            let read: ReadAt = &|buf, at| read_exact_at(file, buf, at);
            let len = u64::from(Store::peek(file)?.next_page) * PAGE_SIZE as u64;
            let named = Named::read(read, len)?;
            let mut buf = vec![0u8; 128 * PAGE_SIZE];
            let mut at = 0;
            while at < len {
                let n = (len - at).min(buf.len() as u64) as usize;
                read(&mut buf[..n], at)?;
                named.check(at, &buf[..n])?;
                at += n as u64;
            }
            Ok(())
        };
        match whole() {
            Ok(()) => Ok(true),
            Err(Error::Io(e)) if e.kind() != std::io::ErrorKind::UnexpectedEof => Err(Error::Io(e)),
            Err(_) => Ok(false),
        }
    }

    /// Checks the pages in `bytes`, which are whole pages that lie at
    /// `offset` of the file: each that the checkpoint names must be the
    /// page that was written.
    pub fn check(&self, offset: u64, bytes: &[u8]) -> Result<()> {
        debug_assert!(offset.is_multiple_of(PAGE_SIZE as u64) && bytes.len().is_multiple_of(PAGE_SIZE));
        let first = (offset / PAGE_SIZE as u64) as usize;
        for (i, page) in bytes.chunks_exact(PAGE_SIZE).enumerate() {
            let id = first + i;
            // The header's copies were read above, and one may not check.
            let named = id >= FIRST_DATA_PAGE as usize && self.free.get(id / 64).is_some_and(|bits| bits & (1 << (id % 64)) == 0);
            if named && !verify(page) {
                return Err(Error::corrupt(format!("page {id} fails its checksum")));
            }
        }
        Ok(())
    }
}

/// Writes a checkpoint's header to both of its copies, each synced before
/// the next is touched: first the copy whose turn it is, which leaves the
/// checkpoint before it in the other until this one is on disk, and then
/// the other.
///
/// At rest the two copies are therefore the same checkpoint. A copy that
/// is found not to check is then one of two things, and in both the
/// other copy is the one to start from: a checkpoint that a stop cut
/// short while its first copy was written, which leaves the checkpoint
/// before it, whole and with its log; or a copy damaged since it was
/// written, which leaves the same checkpoint. Were the checkpoint before
/// it left in the other copy for good, a start could not tell the second
/// from the first, and would take a checkpoint whose log is long gone:
/// the database as it stood then, with every commit since silently
/// missing.
fn write_headers(file: &dyn File, meta: &Meta) -> std::io::Result<()> {
    let page = meta.encode();
    let turn = meta.counter % 2;
    for slot in [turn, 1 - turn] {
        file.write_at(&page, slot * PAGE_SIZE as u64)?;
        file.sync()?;
    }
    Ok(())
}

/// Lays `data` out over the given pages, each naming the next.
fn build_chain(data: &[u8], ids: &[PageId]) -> Vec<(PageId, Vec<u8>)> {
    let mut out = Vec::with_capacity(ids.len());
    for (i, chunk) in data.chunks(CHAIN_PAYLOAD).enumerate() {
        let mut page = new_buf(KIND_CHAIN);
        put_u32(&mut page, 8, ids.get(i + 1).copied().unwrap_or(NO_PAGE));
        put_u32(&mut page, 12, chunk.len() as u32);
        page[HEADER..HEADER + chunk.len()].copy_from_slice(chunk);
        out.push((ids[i], page));
    }
    out
}

impl Store {
    /// Starts an empty data file.
    pub fn create(file: Arc<dyn File>, cache: Arc<PageCache>, id: u32, uuid: [u8; 16], limits: Limits) -> Result<Store> {
        let meta = Meta { counter: 0, version: 0, catalog: NO_PAGE, catalog_len: 0, freelist: NO_PAGE, freelist_len: 0, next_page: FIRST_DATA_PAGE, wal_gen: 1, uuid };
        file.set_len(0)?;
        // Both copies of the header, as a checkpoint leaves them.
        file.write_at(&meta.encode(), 0)?;
        file.write_at(&meta.encode(), PAGE_SIZE as u64)?;
        file.sync()?;
        Ok(Store::assemble(file, cache, id, meta, Vec::new(), Vec::new(), limits))
    }

    /// Opens a data file as of its last checkpoint. Returns the store, its
    /// header, the catalog the checkpoint stored, and which copy of the
    /// header did not check, if one did not.
    ///
    /// Of the two header copies the newer valid one is taken, and a copy
    /// is passed over only for what was read of it: bytes that do not
    /// check, or a file too short to hold it. A copy that cannot be read
    /// may be the newer one. The older would then be a checkpoint whose
    /// log is gone, and the file would be cut back to its length below:
    /// so a read that fails is returned as the error it is.
    ///
    /// A copy that was read and does not check is passed over, and that
    /// is safe in a file whose last checkpoint was written to both
    /// (`write_headers`): the other is then that checkpoint, or the one
    /// before with its log. It is not known to be safe in a file last
    /// checkpointed by a build that wrote the copies in turn. There the
    /// other copy may be the checkpoint before a copy that was whole and
    /// has been damaged since, its log long removed; nothing in the
    /// file says which build wrote it, and what cannot be told apart is
    /// not refused here but said, by whoever opens the database, with
    /// the copy this returns. From this open on the file is of the
    /// first kind.
    pub fn open(file: Arc<dyn File>, cache: Arc<PageCache>, id: u32, limits: Limits) -> Result<(Store, Meta, Vec<u8>, Option<usize>)> {
        let read: ReadAt = &|buf, at| read_exact_at(&*file, buf, at);
        let (copies, unchecked) = read_copies(read)?;
        let meta = newest(&copies)?.clone();
        let (catalog, mut chain_pages) = read_chain(read, meta.catalog, meta.catalog_len, meta.next_page)?;
        let (free_bytes, free_chain) = read_chain(read, meta.freelist, meta.freelist_len, meta.next_page)?;
        chain_pages.extend(free_chain);
        let free: Vec<PageId> = free_bytes.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect();
        // The header may have come from the system's cache without ever
        // having reached the disk: a checkpoint whose last sync failed
        // leaves it so, for whoever opens the file next. Whoever does
        // will remove the log this checkpoint replaced, and that log is
        // then the only durable copy of what the header stands for. So
        // the header is written again and synced before it is believed.
        // If it was on disk, this writes what is there, and no tear of
        // that changes anything; if it was not, this is the checkpoint's
        // own last step, made at last or torn like any other.
        //
        // Both copies are written, in the order a checkpoint writes
        // them. The other copy may hold the checkpoint before this (the
        // stop came between the two writes), may not check, or was
        // written by a build that kept the checkpoint before in it.
        // Whichever is written first, the copy this was read from is
        // whole on disk or is whole again before the second is touched.
        // From here on both are this checkpoint.
        write_headers(&*file, &meta)?;
        // Whatever lies beyond the checkpoint's last page was written by
        // transactions the log will replay; drop it.
        let end = u64::from(meta.next_page) * PAGE_SIZE as u64;
        if file.len()? > end {
            file.set_len(end)?;
        }
        Ok((Store::assemble(file, cache, id, meta.clone(), free, chain_pages, limits), meta, catalog, unchecked))
    }

    /// What the last checkpoint of a data file that nothing has open
    /// left in its header.
    #[cfg(feature = "cluster")]
    pub fn peek(file: &dyn File) -> Result<Meta> {
        let copies = read_headers(&|buf, at| read_exact_at(file, buf, at))?;
        Ok(newest(&copies)?.clone())
    }

    /// Says of the checkpoint of a data file that nothing has open that
    /// log file `wal_gen` is the first after it, and returns the header
    /// it then has. The caller knows that no log file from the one it
    /// named until then up to that one holds a commit.
    #[cfg(feature = "cluster")]
    pub fn renumber(file: &dyn File, wal_gen: u64) -> Result<Meta> {
        let meta = Self::peek(file)?;
        let meta = Meta { counter: meta.counter + 1, wal_gen, ..meta };
        write_headers(file, &meta)?;
        Ok(meta)
    }

    /// `renumber`, of the file this store has open. The caller holds the
    /// next checkpoint off.
    #[cfg(feature = "cluster")]
    pub fn renumber_checkpoint(&self, wal_gen: u64) -> Result<()> {
        self.check_failed()?;
        let meta = self.meta();
        let meta = Meta { counter: meta.counter + 1, wal_gen, ..meta };
        write_headers(&*self.file, &meta).inspect_err(|_| self.failed.store(true, Ordering::Relaxed))?;
        self.alloc.lock().unwrap().meta = meta;
        Ok(())
    }

    /// Gives a data file that nothing has open another uuid: a new
    /// history, which no log file of the old one is taken for (see
    /// `archive.rs`). The checkpoint is otherwise as it was, written as
    /// the next one is, to one copy of the header and then the other: a
    /// crash leaves the file with one uuid or the other.
    pub fn rebrand(file: &dyn File, uuid: [u8; 16]) -> Result<()> {
        let copies = read_headers(&|buf, at| read_exact_at(file, buf, at))?;
        let meta = newest(&copies)?;
        let meta = Meta { counter: meta.counter + 1, uuid, ..meta.clone() };
        write_headers(file, &meta)?;
        Ok(())
    }

    fn assemble(file: Arc<dyn File>, cache: Arc<PageCache>, id: u32, meta: Meta, free: Vec<PageId>, chain_pages: Vec<PageId>, limits: Limits) -> Store {
        Store {
            #[cfg(feature = "cluster")]
            columns: std::sync::OnceLock::new(),
            id,
            file,
            cache,
            mem: RwLock::new(Mem::default()),
            alloc: Mutex::new(Alloc {
                free,
                next_page: meta.next_page,
                young: PageSet::default(),
                wait_readers: BTreeMap::new(),
                wait_checkpoint: BTreeMap::new(),
                durable: meta.version,
                chain_pages,
                lent: PageSet::default(),
                after_writing: Vec::new(),
                meta: meta.clone(),
            }),
            pins: Mutex::new(Pins { published: meta.version, counts: BTreeMap::new() }),
            published_now: AtomicU64::new(meta.version),
            slots: (0..PIN_SLOTS).map(|_| PinSlot(AtomicU64::new(0))).collect(),
            uid: next_uid(),
            writing_out: Mutex::new(()),
            extend: RwLock::new(()),
            limits,
            failed: AtomicBool::new(false),
            serials: Mutex::new(HashMap::new()),
            in_mem: AtomicUsize::new(0),
            maybe: MaybeInMem::new(),
            release_at: AtomicU64::new(u64::MAX),
            disk_reads: AtomicU64::new(0),
            disk_writes: AtomicU64::new(0),
        }
    }

    pub fn meta(&self) -> Meta {
        self.alloc.lock().unwrap().meta.clone()
    }

    /// What tells this store from every other the process has had.
    pub(crate) fn uid(&self) -> u64 {
        self.uid
    }

    /// Reads the data file's bytes as they lie, for a copy of it.
    pub fn read_file(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        read_exact_at(&*self.file, buf, offset)
    }

    /// The pages the checkpoint on disk names, read off the file: for a
    /// copy of the file as of that checkpoint. The caller holds the next
    /// checkpoint off, so that nothing it reads here, or then copies of
    /// those pages, is written meanwhile.
    ///
    /// What the file says must be what was written to it: a header that
    /// checks and is of another checkpoint is a file some other hand has
    /// been at, or a disk that gave back an older page.
    pub fn named(&self) -> Result<Named> {
        let meta = self.meta();
        let named = Named::read(&|buf, at| self.read_file(buf, at), u64::from(meta.next_page) * PAGE_SIZE as u64)?;
        if named.meta != meta {
            return Err(Error::corrupt(format!("its header on disk is of checkpoint {}, and checkpoint {} was written to it", named.meta.counter, meta.counter)));
        }
        Ok(named)
    }

    fn check_failed(&self) -> Result<()> {
        if self.failed.load(Ordering::Relaxed) {
            return Err(Error::Io(std::io::Error::other("an earlier write to the data file failed")));
        }
        Ok(())
    }

    /// Notes how many pages `mem` holds, for readers: called with its
    /// lock held for writing, after every change to it. `left` says
    /// that pages have gone from it, which is the time to forget their
    /// marks; so is having marked many since that was last done, as
    /// pages also leave one by one when they are freed.
    fn count_mem(&self, mem: &Mem, left: bool) {
        if left || self.maybe.marked.load(Ordering::Relaxed) > MAYBE_WORDS * 8 {
            self.maybe.renew(mem);
        }
        self.in_mem.store(mem.dirty.len() + mem.flushing.len(), Ordering::Release);
    }

    fn write_page(&self, id: PageId, page: &[u8]) -> Result<()> {
        self.check_failed()?;
        self.disk_writes.fetch_add(1, Ordering::Relaxed);
        let _extend = self.extend.read().unwrap();
        self.file.write_at(&sealed(page), u64::from(id) * PAGE_SIZE as u64).inspect_err(|_| self.failed.store(true, Ordering::Relaxed))?;
        Ok(())
    }

    fn sync(&self) -> Result<()> {
        self.check_failed()?;
        self.file.sync().inspect_err(|_| self.failed.store(true, Ordering::Relaxed))?;
        Ok(())
    }

    /// Sends what was written to `range` of the file to the disk
    /// (`File::write_back`). A failure is a write's that failed, and the
    /// sync after it may not say so: the file is failed as by one.
    fn write_back(&self, range: std::ops::Range<u64>) -> Result<()> {
        self.check_failed()?;
        self.file.write_back(range.start, range.end - range.start).inspect_err(|_| self.failed.store(true, Ordering::Relaxed))?;
        Ok(())
    }

    /// Reads a page from the file, checking it is what was written.
    fn read_disk(&self, id: PageId) -> Result<Page> {
        let mut buf = vec![0u8; PAGE_SIZE];
        self.disk_reads.fetch_add(1, Ordering::Relaxed);
        read_exact_at(&*self.file, &mut buf, u64::from(id) * PAGE_SIZE as u64).map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => Error::corrupt(format!("page {id} lies beyond the end of the data file")),
            _ => Error::Io(e),
        })?;
        if !verify(&buf) {
            return Err(Error::corrupt(format!("page {id} fails its checksum")));
        }
        Ok(Arc::from(buf))
    }

    /// A committed page, from memory or from the file.
    pub fn read(&self, id: PageId) -> Result<Page> {
        // A page a reader can reach was put in `mem`, and counted, before
        // the version that holds it was shown to anyone; and it is in
        // the cache or the file before it leaves and is counted out.
        if self.in_mem.load(Ordering::Acquire) > 0 && self.maybe.may_hold(id) {
            let mem = self.mem.read().unwrap();
            if let Some(page) = mem.dirty.get(&id).or_else(|| mem.flushing.get(&id)) {
                return Ok(page.clone());
            }
        }
        if let Some(page) = self.cache.get(self.id, id) {
            return Ok(page);
        }
        let page = self.read_disk(id)?;
        self.cache.insert(self.id, id, page.clone());
        Ok(page)
    }

    /// Keeps columns of this store's leaves from here on: said before
    /// any page of it is written.
    #[cfg(feature = "cluster")]
    pub(crate) fn keep_columns(&self, columns: Arc<crate::columns::Columns>) {
        let _ = self.columns.set(columns);
    }

    #[cfg(feature = "cluster")]
    pub(crate) fn kept_columns(&self) -> Option<&Arc<crate::columns::Columns>> {
        self.columns.get()
    }

    #[cfg(feature = "cluster")]
    fn forget_columns(&self, id: PageId) {
        if let Some(columns) = self.columns.get() {
            columns.forget(id);
        }
    }

    fn take_page(&self, lent: bool) -> PageId {
        let mut alloc = self.alloc.lock().unwrap();
        let id = match alloc.free.pop() {
            Some(id) => {
                // Before anyone can be shown the page it will name.
                REUSED.fetch_add(1, Ordering::AcqRel);
                id
            }
            None => {
                let id = alloc.next_page;
                alloc.next_page += 1;
                id
            }
        };
        #[cfg(feature = "cluster")]
        self.forget_columns(id);
        alloc.young.insert(id);
        if lent {
            alloc.lent.insert(id);
        }
        id
    }

    /// The next number of a table's counter, which stands at `floor` in
    /// the transaction that asks: `floor`, or more if a transaction that
    /// has not committed, or has since been undone, was given that
    /// already. `claim` keeps the number from everyone who asks later,
    /// whether or not the asker commits: a writer and the forks beside it
    /// each count on their own copy of the counter, and this is all that
    /// keeps them from giving out the same number.
    fn next_serial(&self, table: u32, column: usize, floor: i64, claim: bool) -> i64 {
        let mut serials = self.serials.lock().unwrap();
        let number = serials.get(&(table, column)).map_or(floor, |given| floor.max(*given));
        if claim {
            serials.insert((table, column), number.saturating_add(1));
        }
        number
    }

    // ------------------------------------------------------------ readers

    /// Holds the published version for a reader: pages it can reach are
    /// kept until `unpin`.
    ///
    /// Taken without a lock, by the rule a hazard pointer is: the reader
    /// writes the version it saw into a slot of its own and looks again.
    /// If the version is still the published one, whoever looks for the
    /// oldest hold from now on finds the slot; and whoever looked before
    /// it was written read the published version before that (`oldest`),
    /// which was then no newer than this one. If the version has moved
    /// on, the hold may have been missed: it is made again on the new
    /// one. Every one of these reads and writes is ordered with the
    /// others (`SeqCst`): the argument is about which came first.
    pub fn pin(&self) -> Pin {
        let first = near_slot();
        for attempt in 0..PIN_TRIES {
            let at = (first + attempt) % PIN_SLOTS;
            let slot = &self.slots[at].0;
            let mut version = self.published_now.load(Ordering::SeqCst);
            if slot.compare_exchange(0, version + 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
                // Another reader's, of this thread or of one that shares
                // the slot.
                continue;
            }
            loop {
                let now = self.published_now.load(Ordering::SeqCst);
                if now == version {
                    return Pin { version, slot: at as u32 };
                }
                version = now;
                slot.store(version + 1, Ordering::SeqCst);
            }
        }
        let mut pins = self.pins.lock().unwrap();
        let version = pins.published;
        *pins.counts.entry(version).or_insert(0) += 1;
        Pin { version, slot: NO_SLOT }
    }

    pub fn unpin(&self, pin: Pin) {
        if pin.slot == NO_SLOT {
            let mut pins = self.pins.lock().unwrap();
            if let Some(count) = pins.counts.get_mut(&pin.version) {
                *count -= 1;
                if *count == 0 {
                    pins.counts.remove(&pin.version);
                }
            }
        } else {
            self.slots[pin.slot as usize].0.store(0, Ordering::SeqCst);
        }
        // Every reader comes through here. Only one that was older than
        // some page that waits can have been what the page waited for:
        // the others take no lock and look at no other reader's slot.
        // (A page that begins to wait just after this look is given back
        // by the commit that freed it, when that is published: it finds
        // this reader gone.)
        let at = self.release_at.load(Ordering::SeqCst);
        if pin.version < at && at != u64::MAX && self.oldest_needed() >= at {
            self.release();
        }
    }

    /// Makes `version` the one new readers see.
    pub fn publish(&self, version: u64) {
        {
            let mut pins = self.pins.lock().unwrap();
            pins.published = pins.published.max(version);
            self.published_now.store(pins.published, Ordering::SeqCst);
        }
        let at = self.release_at.load(Ordering::SeqCst);
        if at != u64::MAX && self.oldest_needed() >= at {
            self.release();
        }
    }

    pub fn published(&self) -> u64 {
        self.pins.lock().unwrap().published
    }

    /// The oldest version any reader, present or about to start, can see.
    fn oldest_needed(&self) -> u64 {
        let pins = self.pins.lock().unwrap();
        // The published version first, and the slots after: a reader
        // whose slot is written too late to be seen here looks at the
        // published version after writing it, and so holds this one or
        // a newer. The lock keeps the published version where it is
        // meanwhile.
        let mut oldest = pins.counts.keys().next().copied().unwrap_or(pins.published).min(pins.published);
        for slot in self.slots.iter() {
            let held = slot.0.load(Ordering::SeqCst);
            if held != 0 {
                oldest = oldest.min(held - 1);
            }
        }
        oldest
    }

    /// Returns to the free list every freed page nothing can read any
    /// more.
    fn release(&self) {
        let mut alloc = self.alloc.lock().unwrap();
        if alloc.wait_readers.is_empty() && alloc.wait_checkpoint.is_empty() {
            self.note_waiting(&alloc);
            return;
        }
        let oldest = self.oldest_needed();
        let durable = alloc.durable;
        let mut released = Vec::new();
        while let Some(entry) = alloc.wait_readers.first_entry() {
            if *entry.key() > oldest {
                break;
            }
            released.extend(entry.remove());
        }
        while let Some(entry) = alloc.wait_checkpoint.first_entry() {
            if *entry.key() > oldest.min(durable) {
                break;
            }
            released.extend(entry.remove());
        }
        self.note_waiting(&alloc);
        if released.is_empty() {
            return;
        }
        let mut mem = self.mem.write().unwrap();
        for id in &released {
            mem.dirty.remove(id);
            mem.came.remove(id);
        }
        self.count_mem(&mem, false);
        for id in &released {
            #[cfg(feature = "cluster")]
            self.forget_columns(*id);
            self.cache.remove(self.id, *id);
        }
        // A page still being written out waits until it has been: given
        // out now, its next user's write could come first.
        if mem.writing.is_empty() {
            drop(mem);
            alloc.free.extend(released);
            return;
        }
        let (held, released): (Vec<PageId>, Vec<PageId>) = released.into_iter().partition(|id| mem.writing.contains(id));
        drop(mem);
        alloc.after_writing.extend(held);
        alloc.free.extend(released);
    }

    /// Notes the oldest reader's version from which some waiting page
    /// can be given back: called with the allocator's lock held, after
    /// every change to what waits or to the checkpoint on disk.
    fn note_waiting(&self, alloc: &Alloc) {
        let readers = alloc.wait_readers.keys().next().copied().unwrap_or(u64::MAX);
        let checkpoint = alloc.wait_checkpoint.keys().next().copied().filter(|freed_at| *freed_at <= alloc.durable).unwrap_or(u64::MAX);
        self.release_at.store(readers.min(checkpoint), Ordering::SeqCst);
    }

    // ------------------------------------------------------------ writers

    /// Writes dirty pages to the file when there are too many, so they
    /// can leave memory. They become durable with the next checkpoint.
    /// A committer calls this once the next writer can go on without it
    /// (`Database::write_out`): the thousand pages it writes at a time
    /// took 3 ms on average, as long as the rest of a large commit, and
    /// the next writer waited for them.
    ///
    /// A dirty page may be freed meanwhile, by a commit made before and
    /// a reader that lets go now. Its number is not given out again until
    /// the write is over (see `release`): else a writer beside this one
    /// (a fork, or the next writer), which may write its pages to the
    /// file before it commits, could be given it and write it first, and
    /// this write would then replace that writer's page with one that is
    /// no longer anybody's.
    pub fn flush_dirty_if_many(&self) -> Result<()> {
        if !self.too_many_dirty() {
            return Ok(());
        }
        let _one = self.writing_out.lock().unwrap();
        // Or they were written out by whoever had this before.
        if !self.too_many_dirty() {
            return Ok(());
        }
        // The pages that have waited longest, until half as many are
        // left. A page that is changed again is copied, and the copy
        // takes its place at the back: the leaves of a table with random
        // keys are copied by statement after statement, and written out
        // with all the rest they were most of what a bulk load of
        // documents wrote to the file. They now wait, and the checkpoint
        // writes each once.
        let pages: Vec<(PageId, Page)> = {
            let mut mem = self.mem.write().unwrap();
            let keep = self.limits.max_dirty / 2;
            let mut pages = Vec::new();
            while mem.dirty.len() - pages.len() > keep {
                let Some((id, at)) = mem.dirtied.pop_front() else { break };
                if mem.came.get(&id) == Some(&at) {
                    pages.extend(mem.dirty.get(&id).map(|page| (id, page.clone())));
                }
            }
            mem.writing.extend(pages.iter().map(|(id, _)| *id));
            pages
        };
        let written = pages.iter().try_for_each(|(id, page)| self.write_page(*id, page));
        let mut alloc = self.alloc.lock().unwrap();
        let mut mem = self.mem.write().unwrap();
        if written.is_ok() {
            for (id, page) in pages {
                // Skip a page freed meanwhile, or taken by a checkpoint.
                if mem.dirty.get(&id).is_some_and(|current| Arc::ptr_eq(current, &page)) {
                    self.cache.insert(self.id, id, page);
                    mem.dirty.remove(&id);
                    mem.came.remove(&id);
                }
            }
        }
        mem.writing.clear();
        let held = std::mem::take(&mut alloc.after_writing);
        alloc.free.extend(held);
        self.count_mem(&mem, true);
        written
    }

    // --------------------------------------------------------- checkpoint

    /// Fixes what a checkpoint of `version` will write. Must be called
    /// with no transaction committing, and with every commit up to
    /// `version` already applied to the store.
    pub fn capture(&self, version: u64, catalog: &[u8], wal_gen: u64) -> Result<Capture> {
        self.check_failed()?;
        let mut alloc = self.alloc.lock().unwrap();
        {
            let mut mem = self.mem.write().unwrap();
            debug_assert!(mem.flushing.is_empty(), "one checkpoint at a time");
            mem.flushing = std::mem::take(&mut mem.dirty);
            mem.dirtied.clear();
            mem.came.clear();
        }
        // From here on, a page handed out before this moment may be named
        // by this checkpoint.
        alloc.young.clear();
        // Freed pages that wait only for readers and are in the set being
        // written must also wait until the checkpoint is done, so their
        // numbers cannot be reused under the writer. The rest are on disk
        // already and nothing will write them again.
        let waiting = std::mem::take(&mut alloc.wait_readers);
        {
            let mem = self.mem.read().unwrap();
            for (freed_at, pages) in waiting {
                let (writing, written): (Vec<PageId>, Vec<PageId>) = pages.into_iter().partition(|id| mem.flushing.contains_key(id));
                if !writing.is_empty() {
                    alloc.wait_checkpoint.entry(freed_at).or_default().extend(writing);
                }
                if !written.is_empty() {
                    alloc.wait_readers.entry(freed_at).or_default().extend(written);
                }
            }
        }
        self.note_waiting(&alloc);

        let take = |alloc: &mut Alloc| match alloc.free.pop() {
            Some(id) => {
                REUSED.fetch_add(1, Ordering::AcqRel);
                id
            }
            None => {
                let id = alloc.next_page;
                alloc.next_page += 1;
                id
            }
        };
        let catalog_ids: Vec<PageId> = (0..chain_pages_needed(catalog.len())).map(|_| take(&mut alloc)).collect();
        // The free list as of this version: what is free now, what waits
        // (all of it was freed at or before this version), and the pages
        // of the checkpoint this one replaces.
        let old_chain = alloc.chain_pages.clone();
        // Reuse free pages for the free list's own chain so repeated
        // checkpoints do not grow the file. Each page popped from
        // `alloc.free` leaves the list being written; if taking one
        // more would drop the required chain length below the pages
        // already taken, take that last page from `next_page` instead.
        let other_free = alloc.wait_readers.values().map(Vec::len).sum::<usize>()
            + alloc.wait_checkpoint.values().map(Vec::len).sum::<usize>()
            + alloc.lent.len()
            + alloc.after_writing.len()
            + old_chain.len();
        let mut free_ids = Vec::new();
        while free_ids.len() < chain_pages_needed((alloc.free.len() + other_free) * 4) {
            let can_reuse = !alloc.free.is_empty() && free_ids.len() + 1 <= chain_pages_needed((alloc.free.len() - 1 + other_free) * 4);
            let id = if can_reuse {
                REUSED.fetch_add(1, Ordering::AcqRel);
                alloc.free.pop().unwrap()
            } else {
                let id = alloc.next_page;
                alloc.next_page += 1;
                id
            };
            free_ids.push(id);
        }
        let mut free: Vec<PageId> = alloc.free.clone();
        free.extend(alloc.wait_readers.values().flatten());
        free.extend(alloc.wait_checkpoint.values().flatten());
        free.extend(&alloc.lent);
        free.extend(&alloc.after_writing);
        free.extend(&old_chain);
        debug_assert_eq!(free_ids.len(), chain_pages_needed(free.len() * 4));
        let free_bytes: Vec<u8> = free.iter().flat_map(|id| id.to_le_bytes()).collect();

        let mut chain = build_chain(catalog, &catalog_ids);
        chain.extend(build_chain(&free_bytes, &free_ids));
        let meta = Meta {
            counter: alloc.meta.counter + 1,
            version,
            catalog: catalog_ids.first().copied().unwrap_or(NO_PAGE),
            catalog_len: catalog.len() as u64,
            freelist: free_ids.first().copied().unwrap_or(NO_PAGE),
            freelist_len: free_bytes.len() as u64,
            next_page: alloc.next_page,
            wal_gen,
            uuid: alloc.meta.uuid,
        };
        Ok(Capture { version, chain, meta, old_chain })
    }

    /// Writes a captured checkpoint and makes it the file's state. May
    /// run while later transactions commit.
    pub fn write_checkpoint(&self, capture: Capture) -> Result<()> {
        let mut pages: Vec<(PageId, Page)> = {
            let mem = self.mem.read().unwrap();
            mem.flushing.iter().map(|(id, page)| (*id, page.clone())).collect()
        };
        pages.sort_unstable_by_key(|(id, _)| *id);
        // Sent to the disk a stretch at a time as they are written, and
        // with them the pages written out since the last checkpoint that
        // lie in the same stretch (`flush_dirty_if_many`): synced whole,
        // a checkpoint was one write of all of them, which the syncs of
        // the log waited behind, up to 94 ms each on a disk of 100 MB a
        // second.
        let page = |id: PageId| u64::from(id) * PAGE_SIZE as u64;
        let (mut sent, mut since) = (0, 0);
        for (id, bytes) in &pages {
            self.write_page(*id, bytes)?;
            since += PAGE_SIZE;
            if since >= WRITE_BACK {
                self.write_back(sent..page(*id + 1))?;
                (sent, since) = (page(*id + 1), 0);
            }
        }
        for (id, page) in &capture.chain {
            self.write_page(*id, page)?;
        }
        // A tail page allocated and freed before ever reaching the file
        // leaves the file shorter than `meta.next_page` when the free list
        // chain reuses earlier pages; extend it under `extend` so a base
        // copy can read up to `meta.next_page` without racing a concurrent
        // page write past `end`.
        let end = page(capture.meta.next_page);
        if self.file.len().inspect_err(|_| self.failed.store(true, Ordering::Relaxed))? < end {
            let _extend = self.extend.write().unwrap();
            if self.file.len().inspect_err(|_| self.failed.store(true, Ordering::Relaxed))? < end {
                self.file.set_len(end).inspect_err(|_| self.failed.store(true, Ordering::Relaxed))?;
            }
        }
        self.write_back(sent..end)?;
        self.sync()?;
        // The header, to both of its copies. The first to be written is
        // the one whose turn it is, so a torn write of it leaves the
        // checkpoint before this one in the other, with the log that
        // leads on from it still there; once it is on disk the other is
        // written too, and nothing of the checkpoint before is let go
        // of until then: its pages below, its log by whoever called.
        self.check_failed()?;
        write_headers(&*self.file, &capture.meta).inspect_err(|_| self.failed.store(true, Ordering::Relaxed))?;

        // The written pages move to the cache before the checkpoint counts
        // as durable: until then none of their numbers can be released
        // and reused, so none can be put back in the cache stale.
        for (id, page) in pages {
            self.cache.insert(self.id, id, page);
        }
        {
            let mut mem = self.mem.write().unwrap();
            mem.flushing.clear();
            self.count_mem(&mem, true);
        }
        {
            let mut alloc = self.alloc.lock().unwrap();
            alloc.durable = capture.version;
            alloc.free.extend(capture.old_chain);
            alloc.chain_pages = capture.chain.iter().map(|(id, _)| *id).collect();
            alloc.meta = capture.meta;
        }
        self.release();
        Ok(())
    }

    // -------------------------------------------------------- inspection

    /// Whether more pages wait in memory than may, so that
    /// `flush_dirty_if_many` writes some out.
    pub fn too_many_dirty(&self) -> bool {
        self.mem.read().unwrap().dirty.len() > self.limits.max_dirty
    }

    /// Pages committed and not yet in the data file.
    pub fn dirty_pages(&self) -> usize {
        let mem = self.mem.read().unwrap();
        mem.dirty.len() + mem.flushing.len()
    }

    /// Every page number that is not in use by the newest version, and
    /// the count of pages in the file, for the consistency check. Call
    /// with no writer active.
    pub fn free_pages(&self) -> (Vec<PageId>, PageId, Vec<PageId>) {
        let alloc = self.alloc.lock().unwrap();
        let mut free = alloc.free.clone();
        free.extend(alloc.wait_readers.values().flatten());
        free.extend(alloc.wait_checkpoint.values().flatten());
        free.extend(&alloc.lent);
        free.extend(&alloc.after_writing);
        (free, alloc.next_page, alloc.chain_pages.clone())
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn file_pages(&self) -> PageId {
        self.alloc.lock().unwrap().next_page
    }

    pub fn free_count(&self) -> usize {
        self.alloc.lock().unwrap().free.len()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.cache.remove_store(self.id);
    }
}

impl Pages for Store {
    fn page(&self, id: PageId) -> Result<Page> {
        self.read(id)
    }

    #[cfg(feature = "cluster")]
    fn columns(&self) -> Option<&crate::columns::Columns> {
        self.columns.get().map(|columns| &**columns)
    }
}

/// A transaction's view of the pages: everything committed, plus the pages
/// it has written itself, which nobody else can see until `commit`.
pub struct Writer {
    store: Arc<Store>,
    private: PageMap<Page>,
    /// Private pages written to the file to save memory.
    spilled: PageSet,
    /// Private pages a savepoint may have to bring back: they are no
    /// longer changed in place.
    frozen: PageSet,
    /// Numbers this transaction took and gave back, to take again.
    recycled: Vec<PageId>,
    /// Committed pages this transaction's trees no longer use.
    freed: Vec<PageId>,
    /// Frozen pages they no longer use.
    frozen_freed: Vec<PageId>,
    /// Every number handed out, in order, for `rollback_to`.
    alloc_log: Vec<PageId>,
    /// Whether this writes beside the database's one writer: see `fork`.
    fork: bool,
    /// Whether work its trees leave due, and that can be done beside the
    /// writers, is left to whoever does it there: see `fts::Merging`.
    leaves_beside: bool,
    /// Whether it has left such work.
    left_due: bool,
}

/// A point in a transaction's page writes to return to.
#[derive(Clone, Copy, Debug)]
pub struct Mark {
    alloc_log: usize,
    freed: usize,
    frozen_freed: usize,
}

impl Writer {
    pub fn new(store: Arc<Store>) -> Writer {
        Writer {
            store,
            private: PageMap::default(),
            spilled: PageSet::default(),
            frozen: PageSet::default(),
            recycled: Vec::new(),
            freed: Vec::new(),
            frozen_freed: Vec::new(),
            alloc_log: Vec::new(),
            fork: false,
            leaves_beside: false,
            left_due: false,
        }
    }

    /// Says whether work that can be done beside the writers is left to
    /// whoever does it there. A writer leaves none unless told to.
    pub fn leave_beside(&mut self, on: bool) {
        self.leaves_beside = on;
    }

    pub fn leaves_beside(&self) -> bool {
        self.leaves_beside
    }

    /// Notes that the transaction has left such work due.
    pub fn note_due(&mut self) {
        self.left_due = true;
    }

    pub fn left_due(&self) -> bool {
        self.left_due
    }

    /// Writes every page the transaction holds in memory to the file,
    /// where it will lie once the transaction commits: so that its
    /// commit has nothing left to carry, and is over in a moment. As
    /// with `spill_if_many`, nothing durable is touched.
    pub fn spill_all(&mut self) -> Result<()> {
        for (id, page) in std::mem::take(&mut self.private) {
            self.store.write_page(id, &page)?;
            self.spilled.insert(id);
        }
        Ok(())
    }

    /// A writer that may work while another does: on a version it does
    /// not have to itself, which the caller keeps pinned as a reader
    /// would. Its pages are its own until `commit`, and that may be
    /// called only if no other writer has committed since the version it
    /// began on, and with every other writer held off. Otherwise there
    /// is only `rollback`.
    pub fn fork(store: Arc<Store>) -> Writer {
        let mut writer = Writer::new(store);
        writer.fork = true;
        writer
    }

    /// Whether this writes beside the database's one writer, and has not
    /// become it: see `fork`.
    #[cfg(feature = "cluster")]
    pub fn is_fork(&self) -> bool {
        self.fork
    }

    /// Makes a fork the database's writer. The caller holds every other
    /// writer off, and none has committed since the fork began.
    pub fn attach(&mut self) {
        if !self.fork {
            return;
        }
        self.fork = false;
        // Its pages are a writer's now: the next checkpoint finds no
        // transaction open, and so none of them lent.
        let mut alloc = self.store.alloc.lock().unwrap();
        for id in self
            .private
            .keys()
            .chain(&self.spilled)
            .chain(&self.recycled)
        {
            alloc.lent.remove(id);
        }
    }

    /// Pages held in memory for the transaction.
    pub fn private_pages(&self) -> usize {
        self.private.len()
    }

    /// The next number of a table's `auto_increment` counter, which
    /// stands at `floor` in this transaction. `own` says the transaction
    /// made the table itself and has not committed: nobody else can see
    /// the table, so the number need not be kept from anyone, and is
    /// not, since an undone table's number is given to the next table.
    pub fn next_serial(&self, table: u32, column: usize, floor: i64, own: bool) -> i64 {
        self.store.next_serial(table, column, floor, !own)
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    fn owns(&self, id: PageId) -> bool {
        self.private.contains_key(&id) || self.spilled.contains(&id)
    }

    /// Whether the transaction has written anything.
    pub fn is_clean(&self) -> bool {
        self.alloc_log.is_empty() && self.freed.is_empty()
    }

    /// Remembers the present state. Pages written so far are kept as they
    /// are from here on, so `rollback_to` can return to them.
    pub fn savepoint(&mut self) -> Mark {
        self.frozen.extend(self.private.keys());
        self.frozen.extend(&self.spilled);
        Mark { alloc_log: self.alloc_log.len(), freed: self.freed.len(), frozen_freed: self.frozen_freed.len() }
    }

    /// Undoes every page write since the mark.
    pub fn rollback_to(&mut self, mark: Mark) {
        for id in self.alloc_log.split_off(mark.alloc_log) {
            let had = self.private.remove(&id).is_some() | self.spilled.remove(&id);
            self.frozen.remove(&id);
            if had {
                self.store.cache.remove(self.store.id, id);
                self.recycled.push(id);
            }
        }
        self.freed.truncate(mark.freed);
        self.frozen_freed.truncate(mark.frozen_freed);
    }

    /// Writes some private pages to the file when there are too many.
    /// Their numbers are free in the last checkpoint, so nothing durable
    /// is touched.
    fn spill_if_many(&mut self) -> Result<()> {
        if self.private.len() <= self.store.limits.max_private {
            return Ok(());
        }
        // Leaves and chain pages first: branches are read again at once.
        let mut victims: Vec<PageId> = self.private.iter().filter(|(_, page)| kind(page) != KIND_BRANCH).map(|(id, _)| *id).collect();
        victims.truncate(self.private.len() / 2);
        for id in victims {
            // Written first and let go of after: a page whose write
            // failed is still the transaction's, to give back when it
            // is undone.
            self.store.write_page(id, &self.private[&id])?;
            self.private.remove(&id);
            self.spilled.insert(id);
        }
        Ok(())
    }

    /// Makes the transaction's pages part of the committed state as
    /// `version`. The caller publishes the version when it is durable,
    /// and has the pages written out if too many are left in memory
    /// (`Store::flush_dirty_if_many`).
    pub fn commit(mut self, version: u64) -> Result<()> {
        for id in std::mem::take(&mut self.frozen_freed) {
            if self.private.remove(&id).is_some() | self.spilled.remove(&id) {
                self.store.cache.remove(self.store.id, id);
                self.recycled.push(id);
            }
        }
        {
            let mut alloc = self.store.alloc.lock().unwrap();
            let mut mem = self.store.mem.write().unwrap();
            if self.fork {
                // Every page it took is now in one of these three.
                for id in self
                    .private
                    .keys()
                    .chain(&self.spilled)
                    .chain(&self.recycled)
                {
                    alloc.lent.remove(id);
                }
            }
            for id in self.freed.drain(..) {
                // A page handed out since the last checkpoint is named by
                // none; any other may be.
                if alloc.young.contains(&id) {
                    alloc.wait_readers.entry(version).or_default().push(id);
                } else {
                    alloc.wait_checkpoint.entry(version).or_default().push(id);
                }
            }
            for (id, page) in self.private.drain() {
                self.store.maybe.mark(id);
                mem.dirty.insert(id, page);
                mem.arrivals += 1;
                let at = mem.arrivals;
                mem.came.insert(id, at);
                mem.dirtied.push_back((id, at));
            }
            // Entries that are not any more are let go of once they are
            // most of the queue.
            if mem.dirtied.len() > 2 * mem.dirty.len() + 1024 {
                let Mem { dirtied, came, .. } = &mut *mem;
                dirtied.retain(|(id, at)| came.get(id) == Some(at));
            }
            self.store.count_mem(&mem, false);
            alloc.free.append(&mut self.recycled);
            self.store.note_waiting(&alloc);
        }
        self.spilled.clear();
        Ok(())
    }

    /// Forgets everything the transaction wrote.
    pub fn rollback(mut self) {
        self.abandon();
    }

    fn abandon(&mut self) {
        let mut ids: Vec<PageId> = self.private.drain().map(|(id, _)| id).collect();
        for id in self.spilled.drain() {
            self.store.cache.remove(self.store.id, id);
            ids.push(id);
        }
        ids.append(&mut self.recycled);
        self.freed.clear();
        self.frozen_freed.clear();
        self.alloc_log.clear();
        if !ids.is_empty() {
            let mut alloc = self.store.alloc.lock().unwrap();
            if self.fork {
                for id in &ids {
                    alloc.lent.remove(id);
                }
            }
            alloc.free.extend(ids);
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.abandon();
    }
}

impl Pages for Writer {
    fn page(&self, id: PageId) -> Result<Page> {
        if let Some(page) = self.private.get(&id) {
            return Ok(page.clone());
        }
        if self.spilled.contains(&id) {
            return self.store.read_disk(id);
        }
        self.store.read(id)
    }
}

impl PagesMut for Writer {
    fn alloc(&mut self, buf: Vec<u8>) -> Result<PageId> {
        self.alloc_page(Arc::from(buf))
    }

    fn alloc_page(&mut self, page: Page) -> Result<PageId> {
        let id = match self.recycled.pop() {
            Some(id) => id,
            None => self.store.take_page(self.fork),
        };
        self.alloc_log.push(id);
        self.private.insert(id, page);
        self.spill_if_many()?;
        Ok(id)
    }

    fn is_private(&self, id: PageId) -> bool {
        self.owns(id) && !self.frozen.contains(&id)
    }

    fn replace(&mut self, id: PageId, buf: Vec<u8>) {
        debug_assert!(self.is_private(id));
        self.spilled.remove(&id);
        self.private.insert(id, Arc::from(buf));
    }

    fn edit(&mut self, id: PageId, change: &mut dyn FnMut(&mut [u8])) -> bool {
        if self.frozen.contains(&id) {
            return false;
        }
        match self.private.get_mut(&id).and_then(Arc::get_mut) {
            Some(buf) => {
                change(buf);
                true
            }
            None => false,
        }
    }

    fn free(&mut self, id: PageId) {
        if self.frozen.contains(&id) {
            self.frozen_freed.push(id);
        } else if self.private.remove(&id).is_some() | self.spilled.remove(&id) {
            self.recycled.push(id);
        } else {
            self.freed.push(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{MemVfs, Vfs};

    /// What to do, once, just before the page at an offset is written.
    type Before = Option<(u64, Box<dyn FnOnce() + Send>)>;

    /// A data file that, once, does something of the test's just before
    /// the page at `at` is written.
    struct Racing {
        file: Arc<dyn File>,
        at: Mutex<Before>,
    }

    impl File for Racing {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.file.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            let mut at = self.at.lock().unwrap();
            if at.as_ref().is_some_and(|(when, _)| *when == offset) {
                let (_, then) = at.take().unwrap();
                drop(at);
                then();
            }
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

    fn page_of(byte: u8) -> Vec<u8> {
        let mut buf = vec![0u8; PAGE_SIZE];
        buf[HEADER..].fill(byte);
        buf
    }

    #[test]
    fn a_checkpoint_cut_at_any_step_leaves_it_or_the_one_before_and_never_an_older() {
        use crate::vfs::{sectors, Fate};
        let vfs = MemVfs::new();
        let path = std::path::Path::new("/d/test.db");
        let cache = || Arc::new(PageCache::new(1 << 20));
        let store = Arc::new(Store::create(vfs.open(path, true).unwrap(), cache(), 1, [7; 16], Limits::default()).unwrap());
        vfs.sync_dir(std::path::Path::new("/d")).unwrap();
        // A commit of one page, and a checkpoint of it.
        let checkpoint = |version: u64| {
            let mut writer = Writer::new(store.clone());
            writer.alloc(page_of(version as u8)).unwrap();
            writer.commit(version).unwrap();
            store.publish(version);
            let capture = store.capture(version, &[version as u8; 100], 1).unwrap();
            store.write_checkpoint(capture).unwrap();
            store.meta()
        };
        let first = checkpoint(1);
        let second = checkpoint(2);
        // At rest, both copies of the header are the newest checkpoint.
        let file = vfs.open(path, false).unwrap();
        let copies = read_headers(&|buf, at| read_exact_at(&*file, buf, at)).unwrap();
        assert_eq!(copies, [Some(second.clone()), Some(second.clone())]);
        // The file as a build from before that leaves it: the newest
        // checkpoint in one copy, and the one before it in the other,
        // whose log is long gone.
        file.write_at(&first.encode(), (first.counter % 2) * PAGE_SIZE as u64).unwrap();
        file.sync().unwrap();

        let disk = vfs.snapshot();
        vfs.start_journal();
        let third = checkpoint(3);
        let journal = vfs.take_journal();
        let headers = journal.iter().filter(|entry| entry.written().is_some_and(|(offset, _)| offset < 2 * PAGE_SIZE as u64)).count();
        assert_eq!(headers, 2, "a checkpoint writes both copies of the header");
        let mut found = [0usize; 2];
        for n in 0..=journal.len() {
            let last = n.checked_sub(1).map(|i| &journal[i]);
            let mut images = vec![("nothing lost".to_string(), disk.crash_image_with(&mut |_| Fate::Kept)), ("everything unsynced lost".to_string(), disk.crash_image_with(&mut |_| Fate::Lost))];
            if let Some((entry, (offset, len))) = last.and_then(|entry| Some((entry, entry.written()?))) {
                let touched = sectors(offset, len);
                let fates = (1..touched).map(Fate::Torn).chain((0..touched.min(64)).flat_map(|i| [Fate::Sectors(1 << i), Fate::Sectors(!(1 << i))]));
                for fate in fates {
                    images.push((format!("the last write {fate:?}"), disk.crash_image_with(&mut |unsynced| if unsynced.op == entry.op.index { fate } else { Fate::Kept })));
                }
                // A header's fields lie in its first sector, so a write
                // torn at its sectors is the old header or the new one,
                // whole. The copies are two for the write that leaves
                // neither: a sector the power failed in the middle of.
                if offset < 2 * PAGE_SIZE as u64 {
                    let image = disk.crash_image_with(&mut |_| Fate::Kept);
                    image.corrupt(path, offset + 40);
                    images.push(("the last write left as a page that does not check".to_string(), image));
                }
            }
            for (how, image) in images {
                let scene = format!("cut before operation {n} of {}, {how}", journal.len());
                let (_, meta, catalog, _) = Store::open(image.open(path, false).unwrap(), cache(), 2, Limits::default()).unwrap_or_else(|e| panic!("{scene}: {e}"));
                assert!(meta == second || meta == third, "{scene}: the file opens at version {}", meta.version);
                assert_eq!(catalog, vec![meta.version as u8; 100], "{scene}");
                found[(meta == third) as usize] += 1;
            }
            if let Some(entry) = journal.get(n) {
                disk.apply(entry);
            }
        }
        assert!(found[0] > 0 && found[1] > 0, "cuts on both sides of the checkpoint: {found:?}");
    }

    #[test]
    fn a_header_copy_that_does_not_check_is_written_again_from_the_other() {
        let vfs = MemVfs::new();
        let path = std::path::Path::new("/d/test.db");
        let cache = || Arc::new(PageCache::new(1 << 20));
        let store = Arc::new(Store::create(vfs.open(path, true).unwrap(), cache(), 1, [7; 16], Limits::default()).unwrap());
        vfs.sync_dir(std::path::Path::new("/d")).unwrap();
        let headers = |vfs: &MemVfs| {
            let file = vfs.open(path, false).unwrap();
            read_headers(&|buf, at| read_exact_at(&*file, buf, at)).unwrap()
        };
        // A new file has its header twice, like any other.
        let made = store.meta();
        assert_eq!(headers(&vfs), [Some(made.clone()), Some(made)]);
        let mut writer = Writer::new(store.clone());
        writer.alloc(page_of(1)).unwrap();
        writer.commit(1).unwrap();
        store.publish(1);
        store.write_checkpoint(store.capture(1, b"catalog", 1).unwrap()).unwrap();
        let meta = store.meta();
        drop(store);
        for copy in 0..2usize {
            let disk = vfs.snapshot();
            disk.corrupt(path, (copy * PAGE_SIZE + 40) as u64);
            assert_eq!(headers(&disk)[copy], None);
            let (_, opened, catalog, unchecked) = Store::open(disk.open(path, false).unwrap(), cache(), 2, Limits::default()).unwrap();
            assert_eq!((opened, catalog.as_slice(), unchecked), (meta.clone(), &b"catalog"[..], Some(copy)));
            assert_eq!(headers(&disk), [Some(meta.clone()), Some(meta.clone())], "copy {copy} is whole again");
            // And is on disk, not only in the system's memory.
            assert_eq!(headers(&disk.crash_image_with(&mut |_| crate::vfs::Fate::Lost)), [Some(meta.clone()), Some(meta.clone())]);
        }
        // A file that has had no checkpoint, as a build from before
        // both copies were written made it: its header once, and a blank
        // page after it. The blank page is not damage, and is filled in.
        let disk = MemVfs::new();
        let old = Arc::new(Store::create(disk.open(path, true).unwrap(), cache(), 1, [7; 16], Limits::default()).unwrap());
        let made = old.meta();
        drop(old);
        disk.open(path, false).unwrap().write_at(&vec![0u8; PAGE_SIZE], PAGE_SIZE as u64).unwrap();
        assert_eq!(headers(&disk), [Some(made.clone()), None]);
        let (_, opened, _, unchecked) = Store::open(disk.open(path, false).unwrap(), cache(), 2, Limits::default()).unwrap();
        assert_eq!((opened, unchecked), (made.clone(), None));
        assert_eq!(headers(&disk), [Some(made.clone()), Some(made.clone())]);
        // The same page with something in it that is not a header is.
        disk.corrupt(path, PAGE_SIZE as u64 + 40);
        let (_, _, _, unchecked) = Store::open(disk.open(path, false).unwrap(), cache(), 2, Limits::default()).unwrap();
        assert_eq!(unchecked, Some(1));
        // Both damaged: there is nothing to start from, and the file is
        // left as it is.
        let disk = vfs.snapshot();
        disk.corrupt(path, 40);
        disk.corrupt(path, PAGE_SIZE as u64 + 40);
        assert!(matches!(Store::open(disk.open(path, false).unwrap(), cache(), 2, Limits::default()), Err(Error::Corrupt(_))));
        assert_eq!(headers(&disk), [None, None]);
    }

    #[test]
    fn a_page_freed_while_dirty_pages_are_written_out_is_not_overwritten_by_them() {
        // A committed page waits in memory, is freed by a later commit
        // while a reader still holds it, and is then written out with the
        // other dirty pages. The moment the writing has copied it and not
        // yet written it, the reader lets go and a fork takes a page and
        // writes it to the file: whatever number it was given, the file
        // must then hold what the fork wrote.
        let vfs = MemVfs::new();
        let racing = Arc::new(Racing { file: vfs.open(std::path::Path::new("test.db"), true).unwrap(), at: Mutex::new(None) });
        let limits = Limits { max_dirty: 1, max_private: 64 };
        let store = Arc::new(Store::create(racing.clone(), Arc::new(PageCache::new(1 << 20)), 1, [7; 16], limits).unwrap());

        let mut writer = Writer::new(store.clone());
        let old = writer.alloc(page_of(0xAA)).unwrap();
        writer.commit(1).unwrap();
        store.publish(1);
        let reader = store.pin();

        let fork: Arc<Mutex<Option<(Writer, PageId)>>> = Arc::new(Mutex::new(None));
        {
            let (store, fork) = (store.clone(), fork.clone());
            *racing.at.lock().unwrap() = Some((u64::from(old) * PAGE_SIZE as u64, Box::new(move || {
                store.unpin(reader);
                let mut writer = Writer::fork(store.clone());
                let id = writer.alloc(page_of(0xBB)).unwrap();
                writer.spill_all().unwrap();
                *fork.lock().unwrap() = Some((writer, id));
            })));
        }
        // `old` is freed, and waits for the reader.
        let mut writer = Writer::new(store.clone());
        writer.free(old);
        writer.commit(2).unwrap();
        store.publish(2);
        // The next commit leaves two pages dirty, one more than may wait,
        // and they are written out.
        let mut writer = Writer::new(store.clone());
        writer.alloc(page_of(0xCC)).unwrap();
        writer.commit(3).unwrap();
        store.publish(3);
        store.flush_dirty_if_many().unwrap();

        let (writer, id) = fork.lock().unwrap().take().expect("the dirty pages were written out");
        let page = writer.page(id).unwrap();
        assert!(page[HEADER..].iter().all(|b| *b == 0xBB), "page {id} holds what the fork wrote (the freed page was {old})");
        // The freed page was only held back while it was being written:
        // it is among the free ones since.
        let (held, free) = {
            let alloc = store.alloc.lock().unwrap();
            (alloc.after_writing.clone(), alloc.free.clone())
        };
        assert!(held.is_empty(), "{held:?} are still held back");
        assert!(free.contains(&old), "page {old} is free to be given out again: {free:?}");
    }

    #[test]
    fn a_checkpoint_sends_its_pages_to_the_disk_a_stretch_at_a_time_before_its_sync() {
        use crate::vfs::noted::{unsent, Note, Noted, Notes};
        let notes = Notes::default();
        let file = Arc::new(Noted::new(MemVfs::new().open(std::path::Path::new("test.db"), true).unwrap(), notes.clone()));
        let limits = Limits { max_dirty: 64, max_private: 4096 };
        let store = Arc::new(Store::create(file, Arc::new(PageCache::new(1 << 20)), 1, [7; 16], limits).unwrap());
        notes.lock().unwrap().clear();
        // Pages written out before the checkpoint, which it does not
        // write again, and three megabytes' worth that it does.
        let commit = |version: u64, pages: usize| {
            let mut writer = Writer::new(store.clone());
            for n in 0..pages {
                writer.alloc(page_of(n as u8)).unwrap();
            }
            writer.commit(version).unwrap();
            store.publish(version);
        };
        commit(1, 100);
        store.flush_dirty_if_many().unwrap();
        commit(2, 400);
        let begun = notes.lock().unwrap().len();
        store.write_checkpoint(store.capture(2, b"catalog", 1).unwrap()).unwrap();

        let notes = notes.lock().unwrap().clone();
        let sync = notes.iter().position(|note| *note == Note::Sync).expect("the checkpoint syncs its pages");
        assert_eq!(unsent(&notes).at_syncs[0], 0, "a page written since the last checkpoint was left to the sync");
        // The stretches follow each other from the start of the file to
        // its end, each sent once a megabyte of it has been written.
        let (mut end, mut written, mut stretches) = (0, 0, 0);
        for note in &notes[begun..sync] {
            match *note {
                Note::Write { len, .. } => {
                    written += len;
                    assert!(written <= WRITE_BACK as u64, "{written} bytes written and not sent, after {stretches} stretches");
                }
                Note::WriteBack { offset, len } => {
                    assert_eq!(offset, end, "stretch {stretches} starts where the one before it ended");
                    (end, written, stretches) = (offset + len, 0, stretches + 1);
                }
                Note::Sync => unreachable!(),
            }
        }
        assert_eq!(end, u64::from(store.meta().next_page) * PAGE_SIZE as u64, "the stretches end where the file does");
        assert!(stretches >= 3, "{stretches} stretches");
    }

    #[test]
    fn a_checkpoint_whose_pages_could_not_be_sent_fails_the_file_as_a_failed_write_does() {
        use crate::vfs::noted::{Noted, Notes};
        let file = Arc::new(Noted::new(MemVfs::new().open(std::path::Path::new("test.db"), true).unwrap(), Notes::default()));
        let store = Arc::new(Store::create(file.clone(), Arc::new(PageCache::new(1 << 20)), 1, [7; 16], Limits::default()).unwrap());
        let mut writer = Writer::new(store.clone());
        writer.alloc(page_of(1)).unwrap();
        writer.commit(1).unwrap();
        store.publish(1);
        file.fail_write_back.store(true, Ordering::Relaxed);
        assert!(store.write_checkpoint(store.capture(1, b"catalog", 1).unwrap()).is_err());
        // The sync after it may succeed and not say so: the file takes
        // no more writes.
        file.fail_write_back.store(false, Ordering::Relaxed);
        let mut writer = Writer::new(store.clone());
        writer.alloc(page_of(2)).unwrap();
        let refused = writer.spill_all().unwrap_err();
        assert!(refused.to_string().contains("an earlier write to the data file failed"), "{refused}");
    }

    #[test]
    fn pages_are_written_out_the_longest_waiting_first_and_a_number_given_again_waits_anew() {
        let vfs = MemVfs::new();
        let limits = Limits { max_dirty: 4, max_private: 64 };
        let store = Arc::new(Store::create(vfs.open(std::path::Path::new("test.db"), true).unwrap(), Arc::new(PageCache::new(1 << 20)), 1, [7; 16], limits).unwrap());
        // A commit of a page, or of freeing one.
        let commit = |version: u64, free: Option<PageId>| {
            let mut writer = Writer::new(store.clone());
            let id = match free {
                Some(id) => {
                    writer.free(id);
                    id
                }
                None => writer.alloc(page_of(version as u8)).unwrap(),
            };
            writer.commit(version).unwrap();
            store.publish(version);
            id
        };
        let first = commit(1, None);
        let p = commit(2, None);
        let reader = store.pin();
        commit(3, Some(first));
        let q = commit(4, None);
        let r = commit(5, None);
        // The reader lets go of the first page, and its number is given
        // to one that has only now come.
        store.unpin(reader);
        let again = commit(6, None);
        assert_eq!(again, first, "the freed page's number is given out again");
        let s = commit(7, None);
        // Five wait, one more than may: those that waited longest are
        // written out, until two are left.
        store.flush_dirty_if_many().unwrap();
        let left: std::collections::BTreeSet<PageId> = store.mem.read().unwrap().dirty.keys().copied().collect();
        assert_eq!(left, [again, s].into(), "{p}, {q} and {r} waited longer");
    }

    #[test]
    fn the_order_pages_came_in_is_not_kept_for_pages_that_have_gone() {
        // Statement after statement copies the same page, and frees the
        // copy before: one page waits at a time.
        let vfs = MemVfs::new();
        let store = Arc::new(Store::create(vfs.open(std::path::Path::new("test.db"), true).unwrap(), Arc::new(PageCache::new(1 << 20)), 1, [7; 16], Limits::default()).unwrap());
        let mut last = None;
        for version in 1..=5000 {
            let mut writer = Writer::new(store.clone());
            if let Some(id) = last {
                writer.free(id);
            }
            last = Some(writer.alloc(page_of(version as u8)).unwrap());
            writer.commit(version).unwrap();
            store.publish(version);
        }
        let mem = store.mem.read().unwrap();
        assert_eq!(mem.dirty.len(), 1);
        assert!(mem.dirtied.len() <= 2 * mem.dirty.len() + 1025, "{} in the order, for {} pages", mem.dirtied.len(), mem.dirty.len());
    }

    #[test]
    fn repeated_checkpoints_do_not_grow_the_file() {
        let vfs = MemVfs::new();
        let file = vfs.open(std::path::Path::new("test.db"), true).unwrap();
        let store = Arc::new(Store::create(file.clone(), Arc::new(PageCache::new(1 << 20)), 1, [7; 16], Limits::default()).unwrap());
        // Seed enough free pages to span multiple freelist chain pages
        // (> CHAIN_PAYLOAD / 4 = 2044) so multi-page chains are exercised.
        let seed_pages = CHAIN_PAYLOAD / 4 + 100;
        let mut seeded = Vec::with_capacity(seed_pages);
        let mut writer = Writer::new(store.clone());
        for _ in 0..seed_pages {
            seeded.push(writer.alloc(page_of(1)).unwrap());
        }
        writer.commit(1).unwrap();
        store.publish(1);
        store.write_checkpoint(store.capture(1, b"catalog", 1).unwrap()).unwrap();

        let mut writer = Writer::new(store.clone());
        for id in seeded {
            writer.free(id);
        }
        let mut live = writer.alloc(page_of(2)).unwrap();
        writer.commit(2).unwrap();
        store.publish(2);
        store.write_checkpoint(store.capture(2, b"catalog", 2).unwrap()).unwrap();

        // Warm up two checkpoints so the steady-state chain pages settle.
        let mut version = 2u64;
        for _ in 0..2 {
            version += 1;
            let mut writer = Writer::new(store.clone());
            writer.free(live);
            live = writer.alloc(page_of(version as u8)).unwrap();
            writer.commit(version).unwrap();
            store.publish(version);
            store.write_checkpoint(store.capture(version, b"catalog", version).unwrap()).unwrap();
        }
        let steady_pages = store.file_pages();

        // Hundreds of further update+checkpoint cycles must not grow the file.
        for _ in 0..300 {
            version += 1;
            let mut writer = Writer::new(store.clone());
            writer.free(live);
            live = writer.alloc(page_of(version as u8)).unwrap();
            writer.commit(version).unwrap();
            store.publish(version);
            store.write_checkpoint(store.capture(version, b"catalog", version).unwrap()).unwrap();
        }
        assert_eq!(store.file_pages(), steady_pages, "file grew from {steady_pages} to {} pages", store.file_pages());

        // Reopen from disk and verify every page is accounted for exactly once.
        let (reopened, meta, catalog, _) = Store::open(file, Arc::new(PageCache::new(1 << 20)), 2, Limits::default()).unwrap();
        assert_eq!(catalog, b"catalog");
        assert_eq!(meta.next_page, steady_pages);
        let (free, next_page, chain) = reopened.free_pages();
        assert_eq!(next_page, steady_pages);
        let mut seen = std::collections::HashSet::new();
        assert!(seen.insert(live));
        for id in free.into_iter().chain(chain) {
            assert!(id >= FIRST_DATA_PAGE && id < next_page, "out-of-range page {id}");
            assert!(seen.insert(id), "duplicate page {id}");
        }
        assert_eq!(seen.len(), (next_page - FIRST_DATA_PAGE) as usize);
    }

    #[test]
    fn freelist_chain_boundary_does_not_leave_an_unused_page() {
        // Test the two exact boundaries where popping one more page from
        // `alloc.free` drops `chain_pages_needed` by 1:
        //   - 1 free page (drops 1 -> 0)
        //   - CHAIN_PAYLOAD / 4 + 2 free pages (drops 2 -> 1 after 2 pops)
        for free_target in [1usize, CHAIN_PAYLOAD / 4 + 2] {
            let vfs = MemVfs::new();
            let file = vfs.open(std::path::Path::new("boundary.db"), true).unwrap();
            let store = Arc::new(Store::create(file.clone(), Arc::new(PageCache::new(1 << 20)), 1, [9; 16], Limits::default()).unwrap());
            // Put `free_target` pages into `alloc.free` with no other free sets.
            {
                let mut alloc = store.alloc.lock().unwrap();
                for _ in 0..free_target {
                    let id = alloc.next_page;
                    alloc.next_page += 1;
                    alloc.free.push(id);
                }
            }
            store.write_checkpoint(store.capture(1, b"", 1).unwrap()).unwrap();
            let after_first = store.file_pages();
            // Subsequent checkpoints must reuse and stay flat.
            for v in 2..=10u64 {
                store.write_checkpoint(store.capture(v, b"", v).unwrap()).unwrap();
            }
            assert_eq!(store.file_pages(), after_first, "grew for free_target={free_target}");
            // Must reopen cleanly and account for every page.
            let (reopened, meta, _, _) = Store::open(file, Arc::new(PageCache::new(1 << 20)), 2, Limits::default()).unwrap();
            let (free, next_page, chain) = reopened.free_pages();
            assert_eq!(meta.next_page, after_first);
            let mut seen = std::collections::HashSet::new();
            for id in free.into_iter().chain(chain) {
                assert!(id >= FIRST_DATA_PAGE && id < next_page);
                assert!(seen.insert(id), "duplicate page {id} for free_target={free_target}");
            }
            assert_eq!(seen.len(), (next_page - FIRST_DATA_PAGE) as usize);
        }
    }

    #[test]
    fn a_checkpoint_extends_file_when_tail_page_was_freed_before_writing() {
        let vfs = MemVfs::new();
        let file = vfs.open(std::path::Path::new("tail.db"), true).unwrap();
        let store = Arc::new(Store::create(file.clone(), Arc::new(PageCache::new(1 << 20)), 1, [11; 16], Limits::default()).unwrap());
        // Seed three unwritten pages with the lowest on top of `alloc.free`
        // so `capture` reuses page 2 for the freelist chain while tail page 4
        // has never been written to the file.
        {
            let mut alloc = store.alloc.lock().unwrap();
            alloc.next_page = FIRST_DATA_PAGE + 3;
            alloc.free.extend([FIRST_DATA_PAGE + 2, FIRST_DATA_PAGE + 1, FIRST_DATA_PAGE]);
        }
        let capture = store.capture(1, b"", 1).unwrap();
        assert_eq!(capture.meta.next_page, FIRST_DATA_PAGE + 3);
        store.write_checkpoint(capture).unwrap();
        let expected_len = u64::from(FIRST_DATA_PAGE + 3) * PAGE_SIZE as u64;
        assert_eq!(file.len().unwrap(), expected_len);
        let mut buf = vec![0u8; expected_len as usize];
        store.read_file(&mut buf, 0).unwrap();
        store.named().unwrap();
    }

    #[test]
    fn a_checkpoint_extension_does_not_truncate_a_concurrent_page_write() {
        struct RaceFile {
            inner: Arc<dyn File>,
            hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        }
        impl File for RaceFile {
            fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
                self.inner.read_at(buf, offset)
            }
            fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
                self.inner.write_at(buf, offset)
            }
            fn sync(&self) -> std::io::Result<()> {
                self.inner.sync()
            }
            fn len(&self) -> std::io::Result<u64> {
                let len = self.inner.len()?;
                if let Some(hook) = self.hook.lock().unwrap().take() {
                    hook();
                }
                Ok(len)
            }
            fn set_len(&self, len: u64) -> std::io::Result<()> {
                self.inner.set_len(len)
            }
        }

        let vfs = MemVfs::new();
        let inner = vfs.open(std::path::Path::new("race.db"), true).unwrap();
        let race_file = Arc::new(RaceFile { inner: inner.clone(), hook: Mutex::new(None) });
        let store = Arc::new(Store::create(race_file.clone(), Arc::new(PageCache::new(1 << 20)), 1, [13; 16], Limits::default()).unwrap());
        {
            let mut alloc = store.alloc.lock().unwrap();
            alloc.next_page = FIRST_DATA_PAGE + 3;
            alloc.free.extend([FIRST_DATA_PAGE + 2, FIRST_DATA_PAGE + 1, FIRST_DATA_PAGE]);
        }
        let capture = store.capture(1, b"", 1).unwrap();
        let end = u64::from(capture.meta.next_page) * PAGE_SIZE as u64;
        // Clear `alloc.free` so the concurrent writer allocates past `capture.meta.next_page`.
        {
            store.alloc.lock().unwrap().free.clear();
        }
        let spilled_id = Arc::new(Mutex::new(None));
        let spilled_out = spilled_id.clone();
        let store_for_hook = store.clone();
        // Inject a concurrent spill right after `write_checkpoint`'s outer
        // `self.file.len()` returns `< end`, before it re-checks under `extend`.
        *race_file.hook.lock().unwrap() = Some(Box::new(move || {
            let mut writer = Writer::new(store_for_hook);
            let id = writer.alloc(page_of(0xAB)).unwrap();
            writer.spill_all().unwrap();
            *spilled_out.lock().unwrap() = Some((writer, id));
        }));

        store.write_checkpoint(capture).unwrap();
        let (writer, id) = spilled_id.lock().unwrap().take().expect("concurrent spill ran");
        assert!(u64::from(id + 1) * PAGE_SIZE as u64 > end);
        assert_eq!(inner.len().unwrap(), u64::from(id + 1) * PAGE_SIZE as u64);
        let read_back = writer.page(id).unwrap();
        assert!(read_back[HEADER..].iter().all(|b| *b == 0xAB));
    }
}
