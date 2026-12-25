//! Columns kept apart from the rows of a table, for the scan that adds
//! up a few of them (`fast.rs`; `docs/SCALING.md`, section 6).
//!
//! A row is stored whole, and a scan that reads seven of its sixteen
//! columns walks past the other nine and waits for the memory of all
//! of them. So of a table that is scanned, the columns the scans read
//! are kept a second time, each by itself: a **segment** holds them for
//! the rows of up to 256 leaves.
//!
//! **The rows stay the truth.** A segment is made of them and never
//! read where it might say something else:
//!
//! A leaf is never changed in place (`store.rs`). Its number names the
//! same bytes, in every version that reaches it, until the number is
//! given out again, which happens once no reader and no checkpoint can
//! reach the leaf. So what was made of a leaf is found by the leaf's
//! number, and stands until `forget` is told the number is free or
//! given out. A row that is changed is in a leaf of a new number, which
//! no segment holds: it is read as a row, beside the columns of the
//! rest, until a segment is made of its leaf too.
//!
//! **What is made, and when.** Nothing, for a table no scan reads. A
//! scan notes the leaves it read as rows; those that two scans have
//! found, unchanged between them, are made columns of, by a thread that
//! runs only while there is something to make, behind the threads that
//! answer requests (`Database::make_columns`). Of the columns, those two
//! scans have asked for.
//!
//! **Where they are.** On this server, in a file read through the page
//! cache in blocks of a page's size. The file has no name: it is
//! removed as soon as it is opened, and gone when the database closes.
//! And, where the archive holds the database's pages (`layer.rs`), in
//! the archive:
//!
//! ```text
//! columns-<16 digits>                   the segments made at one time
//! columns-map-<checkpoint>-<n>          which of them hold, as of a checkpoint
//! ```
//!
//! A **map** names the files whose segments stand as of a checkpoint,
//! and the leaves of them that do not. It is true of the checkpoint for
//! whoever reads that checkpoint's pages, whatever the server that wrote
//! it did afterwards: a number that a checkpoint's pages use is given
//! out again only once a later checkpoint is whole, and a map is written
//! before that. A reader of a later checkpoint, for which there is no
//! map, leaves out the leaves that a layer after the map's holds
//! (`layer::Pages::written_since_columns`). So a database that another
//! server takes up, or one that sleeps, is scanned by its columns, read
//! from the archive as they are asked for; and so is one whose server
//! was started again.
//!
//! **What cannot be read is read as rows.** A disk or an archive that
//! refuses a column, or gives back other bytes than were written, costs
//! the scan the leaves' rows, and the segment is let go of.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

use database_protocol::codec;
use database_protocol::value::Type;

use crate::archive::Archive;
use crate::btree::{self, Pages as _};
use crate::cache::PageCache;
use crate::cached::Budget;
use crate::catalog::Table;
use crate::error::{Error, Result};
use crate::layer::{at_once, Job, Pages};
use crate::page::{self, get_varint, Page, PageId, HEADER, PAGE_SIZE};
use crate::vfs::{read_exact_at, File, Vfs};

/// Rows read from columns, by every scan since the process began: for a
/// test, to know that it was columns it tested.
pub static ROWS: AtomicU64 = AtomicU64::new(0);

/// How many leaves a segment holds at the most.
const LEAVES: usize = 256;
/// A table of fewer leaves is read sooner than columns of it are found.
pub(crate) const WORTH: usize = 64;
/// How many segments are made at a time: while one version of the
/// database is held, and into one file of the archive.
const AT_A_TIME: usize = 64;
/// A column of more values than this is not kept by their numbers.
const DISTINCT: usize = 256;
/// Nor is one with a text of more bytes than this.
const LONGEST: usize = 64;
/// The bytes of a block that hold values.
pub(crate) const ROOM: usize = PAGE_SIZE - HEADER;
const KIND_COLUMNS: u8 = 4;

const FILE_MAGIC: &[u8; 8] = b"dbcolum1";
const MAP_MAGIC: &[u8; 8] = b"dbcolmp1";
/// What the names of both begin with in a history's directory, and a
/// map's name.
pub(crate) const FILES: &str = "columns-";
const MAP: &str = "columns-map-";

/// Of a leaf that no segment holds, how many scans have found it is
/// counted as far as this: columns are then made of it.
const SEEN: u32 = 2;

fn map_file(generation: u64, n: u64) -> String {
    format!("{MAP}{generation:010}-{n:010}")
}

/// A map, by its file's name: the checkpoint it is of, and which it is
/// of those written for that one.
pub(crate) fn parse_map(file: &str) -> Option<(u64, u64)> {
    let (generation, n) = file.strip_prefix(MAP)?.split_once('-')?;
    Some((generation.parse().ok()?, n.parse().ok()?))
}

/// How a column's values lie in its blocks.
#[derive(Debug, PartialEq)]
pub(crate) enum Form {
    /// Eight bytes each.
    F64,
    /// Hundredths, four bytes each: divided by a hundred they are the
    /// column's floats to the last bit.
    Cents,
    /// A byte each: which of these.
    DictF(Vec<f64>),
    /// So much more than the least, in one byte, two or four.
    Int(usize, i64),
    I64,
    /// A byte each: which of these, as a row stores them.
    Dict(Vec<Box<[u8]>>),
    /// Not kept, but for which are missing: they have no form here.
    Flags,
    /// Some row was written before the column was: its rows say what
    /// they hold there, and nothing here does.
    Absent,
}

impl Form {
    /// How many bytes a value takes.
    pub(crate) fn width(&self) -> usize {
        match self {
            Form::F64 | Form::I64 => 8,
            Form::Cents => 4,
            Form::Int(width, _) => *width,
            Form::DictF(_) | Form::Dict(_) => 1,
            Form::Flags | Form::Absent => 0,
        }
    }

    fn put(&self, out: &mut Vec<u8>) {
        match self {
            Form::F64 => out.push(0),
            Form::Cents => out.push(1),
            Form::DictF(values) => {
                out.push(2);
                out.extend_from_slice(&(values.len() as u16).to_le_bytes());
                out.extend(values.iter().flat_map(|value| value.to_le_bytes()));
            }
            Form::Int(width, least) => {
                out.extend_from_slice(&[3, *width as u8]);
                out.extend_from_slice(&least.to_le_bytes());
            }
            Form::I64 => out.push(4),
            Form::Dict(values) => {
                out.push(5);
                out.extend_from_slice(&(values.len() as u16).to_le_bytes());
                for value in values {
                    out.push(value.len() as u8);
                    out.extend_from_slice(value);
                }
            }
            Form::Flags => out.push(6),
            Form::Absent => out.push(7),
        }
    }

    fn get(r: &mut Bytes) -> Option<Form> {
        Some(match r.u8()? {
            0 => Form::F64,
            1 => Form::Cents,
            2 => Form::DictF((0..r.u16()?).map(|_| Some(f64::from_bits(r.u64()?))).collect::<Option<_>>()?),
            3 => {
                let width = usize::from(r.u8()?);
                if !matches!(width, 1 | 2 | 4) {
                    return None;
                }
                Form::Int(width, r.u64()? as i64)
            }
            4 => Form::I64,
            5 => Form::Dict((0..r.u16()?).map(|_| r.u8().and_then(|len| Some(r.take(usize::from(len))?.into()))).collect::<Option<_>>()?),
            6 => Form::Flags,
            7 => Form::Absent,
            _ => return None,
        })
    }
}

/// Bytes read one after another, as far as they go.
struct Bytes<'a>(&'a [u8]);

impl<'a> Bytes<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(taken)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

/// A file of the archive that holds segments.
struct Object {
    archive: Arc<Archive>,
    history: String,
    name: String,
    /// Its bytes, and at the end of them those of its index.
    len: u64,
    index: u32,
    crc: u32,
    /// How many leaves its segments hold between them.
    leaves: u32,
    opened: Mutex<Option<Arc<dyn File>>>,
}

impl Object {
    fn file(&self) -> Result<Arc<dyn File>> {
        let mut opened = self.opened.lock().unwrap();
        if let Some(file) = &*opened {
            return Ok(file.clone());
        }
        let file = self.archive.open(&self.history, &self.name)?;
        *opened = Some(file.clone());
        Ok(file)
    }

    fn damaged(&self) -> Error {
        Error::corrupt(format!("{} of {} in the archive is damaged", self.name, self.history))
    }
}

/// Where a column of a segment lies in the archive: packed, if that is
/// fewer bytes than it has.
#[derive(Clone)]
struct Stored {
    object: Arc<Object>,
    offset: u64,
    len: u32,
    crc: u32,
}

impl Stored {
    /// Its bytes as the archive keeps them.
    fn read(&self) -> Result<Vec<u8>> {
        let mut kept = vec![0u8; self.len as usize];
        read_exact_at(&*self.object.file()?, &mut kept, self.offset)?;
        if crc32fast::hash(&kept) != self.crc {
            return Err(self.object.damaged());
        }
        Ok(kept)
    }
}

/// A column's blocks, where a scan can read them.
pub(crate) enum Here {
    /// In the file, from this block on.
    File { space: Arc<Space>, first: u32, blocks: u32 },
    /// In memory, for whoever asked for them.
    Memory(Vec<Page>),
}

impl Here {
    pub(crate) fn block(&self, n: usize) -> Result<Page> {
        match self {
            Here::File { space, first, .. } => space.block(first + n as u32),
            Here::Memory(blocks) => Ok(blocks[n].clone()),
        }
    }
}

impl Drop for Here {
    fn drop(&mut self) {
        if let Here::File { space, first, blocks } = self {
            space.give_back(*first, *blocks);
        }
    }
}

/// A column of a segment.
pub(crate) struct Column {
    /// What its values are stored under in a row: `codec::TAG_TRUE` for
    /// a boolean of either value.
    pub(crate) tag: u8,
    pub(crate) form: Form,
    /// Whether any is missing. Which are is then a bit for each row,
    /// in blocks after those of the values.
    pub(crate) nulls: bool,
    here: RwLock<Option<Arc<Here>>>,
    stored: Mutex<Option<Stored>>,
    /// Whether it was read since the hand that lets columns go last
    /// passed it.
    lately: AtomicBool,
}

impl Column {
    /// How many bytes it is, of so many rows.
    fn bytes(&self, rows: usize) -> usize {
        rows * self.form.width() + if self.nulls { rows.div_ceil(8) } else { 0 }
    }

    /// How many blocks its values take, before those of `nulls`.
    pub(crate) fn blocks(&self, rows: usize) -> usize {
        (rows * self.form.width()).div_ceil(ROOM)
    }
}

/// The columns of the rows of some leaves of a table, which lie side by
/// side in it.
pub(crate) struct Segment {
    pub(crate) leaves: Vec<PageId>,
    /// Where each leaf's rows begin, and where the last's end.
    pub(crate) starts: Vec<u32>,
    /// By the table's column: none for one no scan had asked for.
    pub(crate) cols: Vec<Option<Column>>,
    /// How many of the leaves are still what this was made of.
    live: AtomicU32,
    /// The archive's file that holds it, and which of that file's leaves
    /// its first is.
    object: Mutex<Option<(Arc<Object>, u32)>>,
}

impl Segment {
    fn rows(&self) -> usize {
        *self.starts.last().expect("where the last leaf ends") as usize
    }
}

#[derive(Default)]
struct Inner {
    /// Of each leaf, by its number: how often a scan found it, up to
    /// `SEEN`; or more, and then the place of the segment that holds it.
    of: Vec<AtomicU32>,
    segments: Vec<Option<Arc<Segment>>>,
}

impl Inner {
    fn holder(&self, id: PageId) -> Option<usize> {
        (self.of.get(id as usize)?.load(Relaxed) as usize).checked_sub(SEEN as usize + 1)
    }

    fn room_for(&mut self, id: PageId) {
        if self.of.len() <= id as usize {
            self.of.resize_with(id as usize + 1, AtomicU32::default);
        }
    }

    /// Puts a segment in place of what is held of its leaves, but for
    /// those `but` says.
    fn hold(&mut self, segment: Arc<Segment>, but: impl Fn(PageId) -> bool) {
        let at = self.segments.iter().position(Option::is_none).unwrap_or_else(|| {
            self.segments.push(None);
            self.segments.len() - 1
        });
        let mut live = 0;
        for id in segment.leaves.iter().copied().filter(|id| !but(*id)) {
            self.room_for(id);
            if let Some(before) = self.holder(id).and_then(|before| self.segments[before].as_ref()) {
                before.live.fetch_sub(1, Relaxed);
            }
            self.of[id as usize].store(at as u32 + SEEN + 1, Relaxed);
            live += 1;
        }
        segment.live.store(live, Relaxed);
        self.segments[at] = Some(segment);
    }

    /// Lets go of a segment: its leaves are read as rows, and are due to
    /// be made columns of again.
    fn let_go(&mut self, at: usize) {
        let Some(segment) = self.segments[at].take() else { return };
        for id in &segment.leaves {
            if self.holder(*id) == Some(at) {
                self.of[*id as usize].store(SEEN, Relaxed);
            }
        }
    }
}

/// The file that holds the columns that are on this server, and which
/// of its blocks are free.
pub(crate) struct Space {
    vfs: Arc<dyn Vfs>,
    path: PathBuf,
    file: OnceLock<Arc<dyn File>>,
    making: Mutex<()>,
    /// Runs of free blocks, by their first; and where the file ends.
    free: Mutex<(BTreeMap<u32, u32>, u32)>,
    used: AtomicU64,
    cache: Arc<PageCache>,
    /// What the page cache knows its blocks by.
    id: u32,
    budget: Option<Arc<Budget>>,
    /// Whether the database is closing, and all of it goes.
    closing: AtomicBool,
}

impl Space {
    fn file(&self) -> Result<Arc<dyn File>> {
        if let Some(file) = self.file.get() {
            return Ok(file.clone());
        }
        let _one = self.making.lock().unwrap();
        if let Some(file) = self.file.get() {
            return Ok(file.clone());
        }
        let file = self.vfs.open(&self.path, true)?;
        // Without a name from here on: whatever becomes of the server,
        // nothing is left to be found by the next.
        self.vfs.remove(&self.path)?;
        file.set_len(0)?;
        Ok(self.file.get_or_init(|| file).clone())
    }

    fn block(&self, n: u32) -> Result<Page> {
        if let Some(page) = self.cache.get(self.id, n) {
            return Ok(page);
        }
        let mut block = vec![0u8; PAGE_SIZE];
        read_exact_at(&*self.file()?, &mut block, u64::from(n) * PAGE_SIZE as u64)?;
        if !page::verify(&block) {
            return Err(Error::corrupt(format!("block {n} of the columns kept beside {} is damaged", self.path.display())));
        }
        let block: Page = block.into();
        self.cache.insert(self.id, n, block.clone());
        Ok(block)
    }

    /// Writes blocks where there is room for them.
    fn put(self: &Arc<Self>, blocks: &[Page]) -> Result<Here> {
        let n = blocks.len() as u32;
        let file = self.file()?;
        let first = {
            let mut free = self.free.lock().unwrap();
            let found = free.0.iter().find(|(_, len)| **len >= n).map(|(first, len)| (*first, *len));
            match found {
                Some((first, len)) => {
                    free.0.remove(&first);
                    if len > n {
                        free.0.insert(first + n, len - n);
                    }
                    first
                }
                None => {
                    let first = free.1;
                    free.1 = first.checked_add(n).ok_or_else(|| Error::corrupt("too many columns for one file"))?;
                    first
                }
            }
        };
        self.used.fetch_add(u64::from(n), Relaxed);
        if let Some(budget) = &self.budget {
            budget.take(u64::from(n));
        }
        // Given back as this is dropped, if it cannot be written.
        let here = Here::File { space: self.clone(), first, blocks: n };
        file.write_at(&blocks.iter().flat_map(|block| page::sealed(block)).collect::<Vec<u8>>(), u64::from(first) * PAGE_SIZE as u64)?;
        Ok(here)
    }

    /// Nobody reads these blocks any more.
    fn give_back(&self, mut first: u32, mut blocks: u32) {
        self.used.fetch_sub(u64::from(blocks), Relaxed);
        if let Some(budget) = &self.budget {
            budget.give(u64::from(blocks));
        }
        if self.closing.load(Relaxed) {
            return;
        }
        for block in first..first + blocks {
            self.cache.remove(self.id, block);
        }
        if let Some(file) = self.file.get() {
            // The disk's room. Refused, it is only not given back yet.
            let _ = file.punch(u64::from(first) * PAGE_SIZE as u64, u64::from(blocks) * PAGE_SIZE as u64);
        }
        let mut free = self.free.lock().unwrap();
        if let Some((before, len)) = free.0.range(..first).next_back().map(|(before, len)| (*before, *len)).filter(|(before, len)| before + len == first) {
            free.0.remove(&before);
            (first, blocks) = (before, blocks + len);
        }
        if let Some(len) = free.0.remove(&(first + blocks)) {
            blocks += len;
        }
        if first + blocks == free.1 {
            free.1 = first;
        } else {
            free.0.insert(first, blocks);
        }
    }

    /// How many blocks may be kept here: a quarter of what the server
    /// may keep of its databases' pages, or as many as there are.
    fn over(&self) -> bool {
        self.budget.as_ref().and_then(|budget| budget.quarter()).is_some_and(|most| self.used.load(Relaxed) > most)
    }
}

/// The history the columns are kept in, and what of them it holds.
struct Home {
    archive: Arc<Archive>,
    history: String,
}

#[derive(Default)]
struct Written {
    /// The newest checkpoint whose pages the archive holds, by the log
    /// file after it.
    label: u64,
    /// The number of the last map.
    map: u64,
    /// Whether the last map names anything.
    names: bool,
    /// The files of columns the history holds.
    files: BTreeSet<String>,
}

/// How a segment serves a scan.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Serves {
    Yes,
    /// Not until columns it lacks are made.
    Lacks,
    No,
}

/// Where the archive's pages are had from, when they are needed.
type Source = Box<dyn Fn() -> Result<Option<Arc<Pages>>> + Send + Sync>;

pub struct Columns {
    /// None where the database is only read, in the archive.
    space: Option<Arc<Space>>,
    /// The archive it reads columns from; and where in it those it makes
    /// are written.
    from: Option<Arc<Archive>>,
    home: Option<Home>,
    inner: RwLock<Inner>,
    /// Until what the archive holds has been read (`read`): the numbers
    /// given out since the database was opened, a bit for each.
    given: Mutex<Vec<u64>>,
    /// Of each table, the columns scans have asked for, and how often.
    wanted: Mutex<HashMap<u32, BTreeMap<usize, u32>>>,
    /// Where what the archive holds is read, until it has been.
    unread: Mutex<Option<Source>>,
    read: AtomicBool,
    written: Mutex<Written>,
    /// Asks for `Database::make_columns`.
    maker: OnceLock<Box<dyn Fn() + Send + Sync>>,
    hand: AtomicU64,
}

fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl std::fmt::Debug for Columns {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Columns").finish_non_exhaustive()
    }
}

/// What is kept of a database's columns, counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
    /// Rows of leaves that are read from columns.
    pub rows: u64,
    /// Bytes of them in this server's file.
    pub here: u64,
    /// Bytes of them in the archive.
    pub archived: u64,
}

/// The tag a row stores a value of this type under, for the types a
/// scan reads the values of. A boolean has a tag for each of its two.
pub(crate) fn tag_of(ty: &Type) -> Option<u8> {
    Some(match ty {
        Type::Bool => codec::TAG_TRUE,
        Type::Int => codec::TAG_INT,
        Type::Float => codec::TAG_FLOAT,
        Type::Text => codec::TAG_TEXT,
        Type::Uuid => codec::TAG_UUID,
        Type::Timestamp => codec::TAG_TIMESTAMP,
        Type::Date => codec::TAG_DATE,
        _ => return None,
    })
}

fn bit(bits: &[u64], id: PageId) -> bool {
    bits.get(id as usize / 64).is_some_and(|word| word & (1 << (id % 64)) != 0)
}

/// A segment as a file of the archive or a map names it, and the leaves
/// of it that do not stand.
type Found = Vec<(Segment, BTreeSet<PageId>)>;

impl Columns {
    /// Of a database this server has: its columns' file is made at
    /// `path` when there is something to put in it, and `store` is what
    /// the page cache knows the database's pages by. `home` is where the
    /// archive holds its pages, if it does, and `unread` gives those
    /// pages, where they are known to be the data file's.
    pub(crate) fn new(vfs: Arc<dyn Vfs>, path: PathBuf, cache: Arc<PageCache>, store: u32, budget: Option<Arc<Budget>>, home: Option<(Arc<Archive>, String)>, unread: Option<Source>) -> Columns {
        // The engine numbers its stores from one up: the other half of
        // the numbers is theirs again.
        let space = Space { vfs, path, file: OnceLock::new(), making: Mutex::new(()), free: Mutex::default(), used: AtomicU64::new(0), cache, id: store | 1 << 31, budget, closing: AtomicBool::new(false) };
        Columns::with(Some(Arc::new(space)), home.map(|(archive, history)| Home { archive, history }), unread)
    }

    /// Of a database read where it lies in the archive (`asleep.rs`).
    pub(crate) fn asleep(pages: Arc<Pages>, archive: Arc<Archive>) -> Columns {
        let mut columns = Columns::with(None, None, Some(Box::new(move || Ok(Some(pages.clone())))));
        columns.from = Some(archive);
        columns
    }

    fn with(space: Option<Arc<Space>>, home: Option<Home>, unread: Option<Source>) -> Columns {
        Columns {
            space,
            from: home.as_ref().map(|home| home.archive.clone()),
            home,
            inner: RwLock::default(),
            given: Mutex::default(),
            wanted: Mutex::default(),
            read: AtomicBool::new(unread.is_none()),
            unread: Mutex::new(unread),
            written: Mutex::default(),
            maker: OnceLock::new(),
            hand: AtomicU64::new(0),
        }
    }

    pub(crate) fn ask_with(&self, ask: Box<dyn Fn() + Send + Sync>) {
        let _ = self.maker.set(ask);
    }

    /// Told that a page's number is free, or is about to name another
    /// page: nothing that was made of the leaf it named stands for it.
    pub(crate) fn forget(&self, id: PageId) {
        let inner = self.inner.read().unwrap();
        if !self.read.load(Relaxed) {
            let mut given = held(&self.given);
            let word = id as usize / 64;
            if given.len() <= word {
                given.resize(word + 1, 0);
            }
            given[word] |= 1 << (id % 64);
        }
        if let Some(of) = inner.of.get(id as usize) {
            let was = of.swap(0, Relaxed) as usize;
            if let Some(segment) = was.checked_sub(SEEN as usize + 1).and_then(|at| inner.segments[at].as_ref()) {
                segment.live.fetch_sub(1, Relaxed);
            }
        }
    }

    /// Reads what the archive holds of the database's columns, the
    /// first time a scan could use them: their files' indexes, and no
    /// column. An archive that does not answer is asked again by the
    /// next scan, and nothing is made meanwhile.
    pub(crate) fn ready(&self) -> bool {
        if self.read.load(Relaxed) {
            return true;
        }
        let mut unread = held(&self.unread);
        let Some(source) = &*unread else { return self.read.load(Relaxed) };
        let found = match self.found(source) {
            Ok(found) => found,
            Err(Error::Corrupt(why)) => {
                eprintln!("database: {why}: the columns it would name are made again");
                Vec::new()
            }
            Err(_) => return false,
        };
        *unread = None;
        let mut inner = self.inner.write().unwrap();
        let given = std::mem::take(&mut *held(&self.given));
        for (segment, but) in found {
            inner.hold(Arc::new(segment), |id| but.contains(&id) || bit(&given, id));
        }
        self.read.store(true, Relaxed);
        true
    }

    fn found(&self, source: &Source) -> Result<Found> {
        if let Some(home) = &self.home {
            let listing = home.archive.list_pages(&home.history)?;
            let mut written = held(&self.written);
            written.map = listing.columns.iter().filter_map(|file| Some(parse_map(file)?.1)).max().unwrap_or(0);
            let carries = listing.bases.is_empty() && listing.from.is_some();
            let none = !carries && !listing.columns.iter().any(|file| parse_map(file).is_some());
            written.files = listing.columns.into_iter().collect();
            if none {
                return Ok(Vec::new());
            }
        }
        let (Some(pages), Some(archive)) = (source()?, &self.from) else { return Ok(Vec::new()) };
        {
            let mut written = held(&self.written);
            written.label = written.label.max(pages.generation);
        }
        let Some((history, generation, n)) = pages.columns() else { return Ok(Vec::new()) };
        let name = map_file(generation, n);
        let damaged = || Error::corrupt(format!("{name} of {history} in the archive is damaged"));
        // One that is gone, though it was listed, names nothing: the
        // archive did answer.
        let read = || -> Result<Vec<u8>> {
            let file = archive.open(history, &name)?;
            let mut map = vec![0u8; usize::try_from(file.len()?).map_err(|_| damaged())?];
            read_exact_at(&*file, &mut map, 0)?;
            Ok(map)
        };
        let map = match read() {
            Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::corrupt(format!("{name} of {history} is not in the archive any more"))),
            map => map?,
        };
        let named = map_of(&map, archive).ok_or_else(damaged)?;
        // The files' indexes, at once where that is worth doing. One
        // that cannot be had costs its own columns alone.
        let jobs: Vec<Job<Result<Vec<Segment>>>> = named.iter().map(|(object, _)| -> Job<Result<Vec<Segment>>> { Box::new(move || segments_of(object)) }).collect();
        let mut found = Vec::new();
        for (segments, (object, dead)) in at_once(archive.slow(), jobs).into_iter().zip(&named) {
            let segments = match segments {
                Ok(segments) => segments,
                Err(Error::Io(e)) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                Err(e) => {
                    eprintln!("database: {} of {} cannot be read, and its columns are made again: {e}", object.name, object.history);
                    continue;
                }
            };
            let mut at = 0;
            for segment in segments {
                let but = segment.leaves.iter().enumerate().filter(|(n, id)| dead.contains(&(at + *n as u32)) || pages.written_since_columns(**id)).map(|(_, id)| *id).collect();
                at += segment.leaves.len() as u32;
                found.push((segment, but));
            }
        }
        Ok(found)
    }

    // -------------------------------------------------------- the scan's

    /// The segment that holds a leaf, and which of its leaves it is.
    /// `last` is what was answered for the leaf before it.
    pub(crate) fn find(&self, id: PageId, last: Option<(&Arc<Segment>, usize)>) -> Option<(Arc<Segment>, usize)> {
        let inner = self.inner.read().unwrap();
        let segment = inner.segments[inner.holder(id)?].as_ref()?;
        let next = last.filter(|(before, at)| Arc::ptr_eq(before, segment) && segment.leaves.get(*at + 1) == Some(&id)).map(|(_, at)| at + 1);
        Some((segment.clone(), next.or_else(|| segment.leaves.iter().position(|leaf| *leaf == id))?))
    }

    pub(crate) fn holds(&self, id: PageId) -> bool {
        self.inner.read().unwrap().holder(id).is_some()
    }

    /// Notes that a scan has read a leaf as rows. Whether it is due to
    /// be made columns of: a scan before had found it too.
    pub(crate) fn note(&self, id: PageId) -> bool {
        if self.space.is_none() {
            return false;
        }
        let inner = self.inner.read().unwrap();
        let Some(of) = inner.of.get(id as usize) else {
            drop(inner);
            let mut inner = self.inner.write().unwrap();
            inner.room_for(id);
            let seen = inner.of[id as usize].get_mut();
            *seen = (*seen).max(1);
            return false;
        };
        match of.load(Relaxed) {
            // The scan holds a version that reaches the leaf, so its
            // number is not given out, and `forget` not told, meanwhile.
            seen if seen < SEEN => of.compare_exchange(seen, seen + 1, Relaxed, Relaxed).is_ok() && seen + 1 == SEEN,
            seen => seen == SEEN,
        }
    }

    /// A scan of a table of `leaves` leaves has read these columns of
    /// it, and found so many leaves due to be made columns of.
    pub(crate) fn scanned(&self, table: u32, columns: &[usize], leaves: usize, due: usize) {
        if self.space.is_none() || leaves < WORTH {
            return;
        }
        let mut again = false;
        {
            let mut wanted = held(&self.wanted);
            let wanted = wanted.entry(table).or_default();
            for column in columns {
                let times = wanted.entry(*column).or_default();
                *times = times.saturating_add(1);
                again |= *times >= SEEN;
            }
        }
        if again && due * 64 >= leaves && self.read.load(Relaxed) {
            if let Some(ask) = self.maker.get() {
                ask();
            }
        }
    }

    /// Has these columns of a segment where they can be read: brought
    /// from the archive at once, where that is worth doing.
    pub(crate) fn bring(&self, segment: &Segment, columns: &[usize]) -> Result<Vec<Arc<Here>>> {
        let slow = self.from.as_ref().is_some_and(|archive| archive.slow());
        let jobs: Vec<Job<Result<Arc<Here>>>> = columns.iter().map(|i| -> Job<Result<Arc<Here>>> { Box::new(|| self.here(segment.cols[*i].as_ref().expect("a column it serves"), segment.rows())) }).collect();
        // A thread is worth starting for what is not here already.
        let away = columns.iter().any(|i| segment.cols[*i].as_ref().is_some_and(|column| column.here.read().unwrap().is_none()));
        at_once(slow && away, jobs).into_iter().collect()
    }

    fn here(&self, column: &Column, rows: usize) -> Result<Arc<Here>> {
        if let Some(here) = &*column.here.read().unwrap() {
            if !column.lately.load(Relaxed) {
                column.lately.store(true, Relaxed);
            }
            return Ok(here.clone());
        }
        let bytes = column.bytes(rows);
        if bytes == 0 {
            return Ok(Arc::new(Here::Memory(Vec::new())));
        }
        let mut slot = column.here.write().unwrap();
        if let Some(here) = &*slot {
            return Ok(here.clone());
        }
        let stored = held(&column.stored).clone().ok_or_else(|| Error::corrupt("a column is neither on this server nor in the archive"))?;
        let mut plain = stored.read()?;
        if plain.len() != bytes {
            plain = crate::pack::unpack(&plain, bytes).ok_or_else(|| stored.object.damaged())?;
        }
        let blocks = blocks_of(&plain, rows * column.form.width());
        let Some(space) = &self.space else { return Ok(Arc::new(Here::Memory(blocks))) };
        let here = match space.put(&blocks) {
            Ok(here) => Arc::new(here),
            // No room on the disk, say: read as it came, and not kept.
            Err(_) => return Ok(Arc::new(Here::Memory(blocks))),
        };
        *slot = Some(here.clone());
        column.lately.store(true, Relaxed);
        drop(slot);
        self.make_room();
        Ok(here)
    }

    /// Lets go of a segment that cannot be read.
    pub(crate) fn failed(&self, segment: &Arc<Segment>, why: &Error) {
        let mut inner = self.inner.write().unwrap();
        if let Some(at) = inner.segments.iter().position(|held| held.as_ref().is_some_and(|held| Arc::ptr_eq(held, segment))) {
            eprintln!("database: columns kept of {} leaves cannot be read, and are made again of their rows: {why}", segment.leaves.len());
            inner.let_go(at);
        }
    }

    /// Lets go of columns on this server that the archive holds, those
    /// not read lately first, while there are more than may be.
    fn make_room(&self) {
        let Some(space) = self.space.as_ref().filter(|space| space.over()) else { return };
        let inner = self.inner.read().unwrap();
        let columns: Vec<&Column> = inner.segments.iter().flatten().flat_map(|segment| segment.cols.iter().flatten()).collect();
        for _ in 0..columns.len() * 2 {
            if !space.over() {
                return;
            }
            let column = columns[self.hand.fetch_add(1, Relaxed) as usize % columns.len()];
            if held(&column.stored).is_none() || column.lately.swap(false, Relaxed) {
                continue;
            }
            if let Ok(mut here) = column.here.try_write() {
                *here = None;
            }
        }
    }

    pub fn kept(&self) -> Kept {
        let inner = self.inner.read().unwrap();
        let mut kept = Kept { here: self.space.as_ref().map_or(0, |space| space.used.load(Relaxed) * PAGE_SIZE as u64), ..Kept::default() };
        for (at, segment) in inner.segments.iter().enumerate().filter_map(|(at, segment)| Some((at, segment.as_ref()?))) {
            kept.rows += segment.leaves.iter().zip(segment.starts.windows(2)).filter(|(id, _)| inner.holder(**id) == Some(at)).map(|(_, rows)| u64::from(rows[1] - rows[0])).sum::<u64>();
            kept.archived += segment.cols.iter().flatten().filter_map(|column| Some(u64::from(held(&column.stored).as_ref()?.len))).sum::<u64>();
        }
        kept
    }

    // ------------------------------------------------------- making them

    /// The tables scans have asked for columns of.
    pub(crate) fn wanting(&self) -> Vec<u32> {
        held(&self.wanted).iter().filter(|(_, columns)| columns.values().any(|times| *times >= SEEN)).map(|(table, _)| *table).collect()
    }

    pub(crate) fn forget_table(&self, table: u32) {
        held(&self.wanted).remove(&table);
    }

    /// Lets go of segments most of whose leaves are gone: what they hold
    /// is more than half of it nobody's.
    fn sweep(&self) {
        let mut inner = self.inner.write().unwrap();
        for at in 0..inner.segments.len() {
            if inner.segments[at].as_ref().is_some_and(|segment| (segment.live.load(Relaxed) as usize) * 2 < segment.leaves.len()) {
                inner.let_go(at);
            }
        }
    }

    /// Makes columns of the leaves of a table that are due, as many as
    /// are made at a time. Whether any were, and there may be more. The
    /// caller holds a version of the database while this runs, which is
    /// the one `pages` and `table` are of.
    pub(crate) fn make(&self, pages: &crate::store::Store, table: &Table, stop: &dyn Fn() -> bool) -> Result<bool> {
        let Some(space) = self.space.as_ref().filter(|_| self.ready()) else { return Ok(false) };
        self.sweep();
        let wanted: BTreeSet<usize> = held(&self.wanted).get(&table.id).into_iter().flatten().filter(|(column, times)| **times >= SEEN && **column < table.cols.len()).map(|(column, _)| *column).collect();
        let leaves: Vec<PageId> = btree::leaves(pages, table.root, None, None)?.ids.into_iter().map(|(id, _)| id).collect();
        if wanted.is_empty() || leaves.len() < WORTH {
            return Ok(false);
        }
        let mut made = 0;
        for (some, columns) in self.due(&leaves, &wanted) {
            if made == AT_A_TIME || stop() {
                break;
            }
            let raw = gather(pages, table, &some, &columns)?;
            let rows = raw.starts.last().copied().unwrap_or(0) as usize;
            let mut cols: Vec<Option<Column>> = Vec::new();
            cols.resize_with(table.cols.len(), || None);
            for (i, (tag, form, values, nulls)) in raw.columns {
                let plain = [values, nulls.clone().unwrap_or_default()].concat();
                let here = match plain.len() {
                    0 => None,
                    _ => Some(Arc::new(space.put(&blocks_of(&plain, rows * form.width()))?)),
                };
                cols[i] = Some(Column { tag, form, nulls: nulls.is_some(), here: RwLock::new(here), stored: Mutex::new(None), lately: AtomicBool::new(true) });
            }
            let segment = Arc::new(Segment { leaves: some, starts: raw.starts, cols, live: AtomicU32::new(0), object: Mutex::new(None) });
            self.inner.write().unwrap().hold(segment, |_| false);
            made += 1;
        }
        // What was remade stands for nothing any more.
        self.sweep();
        Ok(made > 0)
    }

    /// The runs of leaves to make a segment of, each with the columns:
    /// of leaves side by side, those a segment holds and those after it
    /// up to the next, cut where they are more than one holds. A run is
    /// made columns of again when an eighth of it is due: so a leaf is
    /// read for that some eight times at the most for each time as many
    /// leaves were written.
    fn due(&self, leaves: &[PageId], wanted: &BTreeSet<usize>) -> Vec<(Vec<PageId>, BTreeSet<usize>)> {
        let inner = self.inner.read().unwrap();
        let mut runs: Vec<Vec<(PageId, Option<usize>)>> = Vec::new();
        let mut of = None;
        for id in leaves {
            let holder = inner.holder(*id);
            if runs.is_empty() || holder.is_some() && holder != of {
                runs.push(Vec::new());
                of = holder;
            }
            runs.last_mut().expect("begun").push((*id, holder));
        }
        let mut due = Vec::new();
        for run in runs.iter().flat_map(|run| run.chunks(LEAVES)) {
            let (mut some, mut columns, mut lacking) = (Vec::new(), wanted.clone(), 0);
            for (id, holder) in run {
                let segment = holder.and_then(|at| inner.segments[at].as_ref());
                let settled = segment.is_some() || inner.of.get(*id as usize).is_some_and(|of| of.load(Relaxed) == SEEN);
                if settled {
                    some.push(*id);
                }
                let has = |i: &usize| segment.is_some_and(|segment| matches!(segment.cols.get(*i), Some(Some(_))));
                lacking += usize::from(settled && !wanted.iter().all(has));
                columns.extend(segment.iter().flat_map(|segment| segment.cols.iter().enumerate().filter(|(_, column)| column.is_some()).map(|(i, _)| i)));
            }
            if lacking > 0 && lacking * 8 >= run.len() {
                due.push((some, columns));
            }
        }
        due
    }

    // ------------------------------------------------------- the archive

    /// Told that the archive holds the pages of the checkpoint that log
    /// file `generation` follows: a base, if `base`, and else a layer.
    /// The caller holds checkpoints off. What cannot be written is not,
    /// and is again at the next checkpoint: the columns are then made
    /// anew by whoever has the database next.
    pub(crate) fn checkpointed(&self, generation: u64, base: bool, may_remove: &dyn Fn() -> bool) {
        // With a base the history is about to need the ones it carries
        // on no more, and what it reads of theirs is to be its own.
        if base {
            self.ready();
        }
        let put = self.put_files(base, &|| false);
        if base && put.is_err() {
            self.leave_others();
        }
        let _ = self.put_map(generation, may_remove);
    }

    /// Lets go of the segments that lie in another history.
    fn leave_others(&self) {
        let Some(home) = &self.home else { return };
        let mut inner = self.inner.write().unwrap();
        for at in 0..inner.segments.len() {
            if inner.segments[at].as_ref().is_some_and(|segment| held(&segment.object).as_ref().is_some_and(|(object, _)| object.history != home.history)) {
                inner.let_go(at);
            }
        }
    }

    /// Writes the segments that are in no file of the archive into one,
    /// or some; and those of files that hold more of what is gone than
    /// of what is left. With `own`, those of another history too.
    /// Whether there were any: a map is then to name them (`put_map`).
    pub(crate) fn put_files(&self, own: bool, stop: &dyn Fn() -> bool) -> Result<bool> {
        let Some(home) = &self.home else { return Ok(false) };
        if !self.read.load(Relaxed) {
            return Ok(false);
        }
        let mut written = held(&self.written);
        self.sweep();
        let segments: Vec<Arc<Segment>> = self.inner.read().unwrap().segments.iter().flatten().cloned().collect();
        // How many leaves of each file still stand.
        let mut live: HashMap<*const Object, u32> = HashMap::new();
        for segment in &segments {
            if let Some((object, _)) = &*held(&segment.object) {
                *live.entry(Arc::as_ptr(object)).or_default() += segment.live.load(Relaxed);
            }
        }
        let to_write: Vec<Arc<Segment>> = segments
            .into_iter()
            .filter(|segment| match &*held(&segment.object) {
                None => true,
                Some((object, _)) => (own && object.history != home.history) || live[&Arc::as_ptr(object)] * 2 < object.leaves,
            })
            .collect();
        for some in to_write.chunks(AT_A_TIME) {
            if stop() {
                break;
            }
            let name = self.put_file(home, some)?;
            written.files.insert(name);
        }
        Ok(!to_write.is_empty())
    }

    fn put_file(&self, home: &Home, segments: &[Arc<Segment>]) -> Result<String> {
        let id = u64::from_le_bytes(crate::db::random_uuid()[..8].try_into().expect("eight bytes"));
        let name = format!("{FILES}{id:016x}");
        let mut index = Vec::new();
        // Of each column of each segment: where it lies.
        let mut places: Vec<Vec<Option<(u64, u32, u32)>>> = Vec::new();
        let mut len = 0;
        home.archive.put(&home.history, &name, &mut |out| {
            (index, places) = (Vec::new(), Vec::new());
            out.write_at(FILE_MAGIC, 0)?;
            let mut at = FILE_MAGIC.len() as u64;
            for segment in segments {
                let mut bytes = Vec::new();
                index.extend_from_slice(&(segment.leaves.len() as u32).to_le_bytes());
                index.extend(segment.leaves.iter().flat_map(|id| id.to_le_bytes()));
                index.extend(segment.starts.windows(2).flat_map(|rows| ((rows[1] - rows[0]) as u16).to_le_bytes()));
                index.extend_from_slice(&(segment.cols.len() as u16).to_le_bytes());
                let mut of = Vec::with_capacity(segment.cols.len());
                for column in &segment.cols {
                    let Some(column) = column else {
                        index.push(0);
                        of.push(None);
                        continue;
                    };
                    let kept = self.packed(column, segment.rows())?;
                    let place = (at + bytes.len() as u64, kept.len() as u32, crc32fast::hash(&kept));
                    bytes.extend_from_slice(&kept);
                    index.extend_from_slice(&[1, column.tag, u8::from(column.nulls)]);
                    column.form.put(&mut index);
                    index.extend_from_slice(&place.0.to_le_bytes());
                    index.extend_from_slice(&place.1.to_le_bytes());
                    index.extend_from_slice(&place.2.to_le_bytes());
                    of.push(Some(place));
                }
                out.write_at(&bytes, at)?;
                out.write_back(at, bytes.len() as u64)?;
                at += bytes.len() as u64;
                places.push(of);
            }
            out.write_at(&index, at)?;
            len = at + index.len() as u64;
            Ok(())
        })?;
        let leaves = segments.iter().map(|segment| segment.leaves.len() as u32).sum();
        let object = Arc::new(Object { archive: home.archive.clone(), history: home.history.clone(), name: name.clone(), len, index: index.len() as u32, crc: crc32fast::hash(&index), leaves, opened: Mutex::new(None) });
        let mut at = 0;
        for (segment, places) in segments.iter().zip(places) {
            for (column, place) in segment.cols.iter().zip(places) {
                if let (Some(column), Some((offset, len, crc))) = (column, place) {
                    *held(&column.stored) = Some(Stored { object: object.clone(), offset, len, crc });
                }
            }
            *held(&segment.object) = Some((object.clone(), at));
            at += segment.leaves.len() as u32;
        }
        Ok(name)
    }

    /// A column's bytes as a file of the archive keeps them: as another
    /// has them, or of its blocks here.
    fn packed(&self, column: &Column, rows: usize) -> Result<Vec<u8>> {
        let bytes = column.bytes(rows);
        if bytes == 0 {
            return Ok(Vec::new());
        }
        let stored = held(&column.stored).clone();
        if let Some(stored) = stored {
            return stored.read();
        }
        let here = self.here(column, rows)?;
        let mut plain = Vec::with_capacity(bytes);
        let values = rows * column.form.width();
        for (upto, first) in [(values, 0), (bytes, column.blocks(rows))] {
            let from = plain.len();
            for (n, at) in (from..upto).step_by(ROOM).enumerate() {
                plain.extend_from_slice(&here.block(first + n)?[HEADER..HEADER + ROOM.min(upto - at)]);
            }
        }
        Ok(crate::pack::pack(&plain, bytes - bytes / 16 - 1).unwrap_or(plain))
    }

    /// Writes which segments stand as of the archive's newest pages, and
    /// removes the files of columns that then nobody needs. The caller
    /// holds checkpoints off, and the data file's last is the one the
    /// archive's newest pages are of. `generation`: 0 for the one it was
    /// last told of.
    pub(crate) fn put_map(&self, generation: u64, may_remove: &dyn Fn() -> bool) -> Result<()> {
        let Some(home) = &self.home else { return Ok(()) };
        let mut written = held(&self.written);
        written.label = written.label.max(generation);
        if !self.read.load(Relaxed) {
            return Ok(());
        }
        // The files that hold what stands, each with the leaves of it
        // that do not.
        let mut named: BTreeMap<String, (Arc<Object>, BTreeSet<u32>)> = BTreeMap::new();
        {
            let inner = self.inner.read().unwrap();
            for (at, segment) in inner.segments.iter().enumerate().filter_map(|(at, segment)| Some((at, segment.as_ref()?))) {
                let object = held(&segment.object);
                let Some((object, first)) = &*object else { continue };
                let (_, dead) = named.entry(format!("{}/{}", object.history, object.name)).or_insert_with(|| (object.clone(), (0..object.leaves).collect()));
                for (n, _) in segment.leaves.iter().enumerate().filter(|(_, id)| inner.holder(**id) == Some(at)) {
                    dead.remove(&(first + n as u32));
                }
            }
        }
        // Nothing to name, and nothing that was.
        if named.is_empty() && !written.names && written.files.is_empty() {
            return Ok(());
        }
        let mut map = MAP_MAGIC.to_vec();
        map.extend_from_slice(&(named.len() as u32).to_le_bytes());
        for (object, dead) in named.values() {
            for text in [&object.history, &object.name] {
                map.extend_from_slice(&(text.len() as u16).to_le_bytes());
                map.extend_from_slice(text.as_bytes());
            }
            map.extend_from_slice(&object.len.to_le_bytes());
            map.extend_from_slice(&object.index.to_le_bytes());
            map.extend_from_slice(&object.crc.to_le_bytes());
            map.extend_from_slice(&object.leaves.to_le_bytes());
            map.extend_from_slice(&(dead.len() as u32).to_le_bytes());
            map.extend(dead.iter().flat_map(|n| n.to_le_bytes()));
        }
        map.extend_from_slice(&crc32fast::hash(&map).to_le_bytes());
        written.map += 1;
        let name = map_file(written.label, written.map);
        home.archive.put(&home.history, &name, &mut |out| Ok(out.write_at(&map, 0)?))?;
        written.names = !named.is_empty();
        written.files.insert(name.clone());
        let mut needed: BTreeSet<String> = named.into_values().filter(|(object, _)| object.history == home.history).map(|(object, _)| object.name.clone()).collect();
        needed.insert(name);
        let gone: Vec<String> = written.files.difference(&needed).cloned().collect();
        if gone.is_empty() || !may_remove() {
            return Ok(());
        }
        let dir = home.archive.history_dir(&home.history);
        for file in &gone {
            match home.archive.vfs().remove(&dir.join(file)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => written.files.remove(file),
            };
        }
        Ok(home.archive.vfs().sync_dir(&dir)?)
    }
}

impl Drop for Columns {
    fn drop(&mut self) {
        // All of it at once, and not block by block: the file goes with
        // its last reader.
        if let Some(space) = &self.space {
            space.closing.store(true, Relaxed);
            space.cache.remove_store(space.id);
        }
    }
}

/// The blocks that hold a column's bytes: its values, up to `values`,
/// and from a block of their own on which are missing.
fn blocks_of(plain: &[u8], values: usize) -> Vec<Page> {
    let (values, nulls) = plain.split_at(values);
    let block = |bytes: &[u8]| {
        let mut block = page::new_buf(KIND_COLUMNS);
        block[HEADER..HEADER + bytes.len()].copy_from_slice(bytes);
        Page::from(block)
    };
    values.chunks(ROOM).chain(nulls.chunks(ROOM)).map(block).collect()
}

/// The files a map names, and of each the leaves that do not stand.
fn map_of(map: &[u8], archive: &Arc<Archive>) -> Option<Vec<(Arc<Object>, BTreeSet<u32>)>> {
    let (told, crc) = map.split_at_checked(map.len().checked_sub(4)?)?;
    if crc32fast::hash(told).to_le_bytes() != crc {
        return None;
    }
    let mut r = Bytes(told);
    if r.take(8)? != MAP_MAGIC {
        return None;
    }
    let text = |r: &mut Bytes| {
        let len = r.u16()?;
        String::from_utf8(r.take(usize::from(len))?.to_vec()).ok()
    };
    (0..r.u32()?)
        .map(|_| {
            let (history, name) = (text(&mut r)?, text(&mut r)?);
            // Names this server puts into paths.
            crate::archive::parse_history(&history)?;
            name.strip_prefix(FILES).filter(|id| id.bytes().all(|byte| byte.is_ascii_hexdigit()))?;
            let object = Object { archive: archive.clone(), history, name, len: r.u64()?, index: r.u32()?, crc: r.u32()?, leaves: r.u32()?, opened: Mutex::new(None) };
            let dead = (0..r.u32()?).map(|_| r.u32()).collect::<Option<_>>()?;
            Some((Arc::new(object), dead))
        })
        .collect()
}

/// The segments of a file, from its index.
fn segments_of(object: &Arc<Object>) -> Result<Vec<Segment>> {
    let file = object.archive.open_with_tail(&object.history, &object.name, u64::from(object.index), object.len)?;
    let mut index = vec![0u8; object.index as usize];
    let at = object.len.checked_sub(u64::from(object.index)).ok_or_else(|| object.damaged())?;
    read_exact_at(&*file, &mut index, at).map_err(|_| object.damaged())?;
    if crc32fast::hash(&index) != object.crc {
        return Err(object.damaged());
    }
    *object.opened.lock().unwrap() = Some(file);
    let mut r = Bytes(&index);
    let mut segments = Vec::new();
    let mut first = 0;
    while !r.0.is_empty() {
        let segment = segment_of(&mut r, object, first).ok_or_else(|| object.damaged())?;
        first += segment.leaves.len() as u32;
        segments.push(segment);
    }
    if first != object.leaves {
        return Err(object.damaged());
    }
    Ok(segments)
}

fn segment_of(r: &mut Bytes, object: &Arc<Object>, first: u32) -> Option<Segment> {
    let n = r.u32()? as usize;
    if n > LEAVES {
        return None;
    }
    let leaves: Vec<PageId> = (0..n).map(|_| r.u32()).collect::<Option<_>>()?;
    let mut starts = vec![0u32];
    for _ in 0..n {
        starts.push(starts.last()? + u32::from(r.u16()?));
    }
    let cols = (0..r.u16()?)
        .map(|_| {
            if r.u8()? == 0 {
                return Some(None);
            }
            let (tag, nulls) = (r.u8()?, r.u8()? != 0);
            let form = Form::get(r)?;
            let stored = Stored { offset: r.u64()?, len: r.u32()?, crc: r.u32()?, object: object.clone() };
            Some(Some(Column { tag, form, nulls, here: RwLock::new(None), stored: Mutex::new(Some(stored)), lately: AtomicBool::new(false) }))
        })
        .collect::<Option<_>>()?;
    Some(Segment { leaves, starts, cols, live: AtomicU32::new(0), object: Mutex::new(Some((object.clone(), first))) })
}

// --------------------------------------------------------- of the rows

/// What is read of a column, row after row.
enum Values {
    Floats(Vec<f64>),
    /// Integers, dates, timestamps, and booleans as 0 and 1.
    Ints(Vec<i64>),
    /// As the rows store them, end to end, and where each ends.
    Texts(Vec<u8>, Vec<usize>),
    None,
}

struct Gathered {
    values: Values,
    nulls: Vec<bool>,
    absent: bool,
}

/// A column made: its tag, its form, the bytes of its values, and which
/// are missing if any are.
type Made = (u8, Form, Vec<u8>, Option<Vec<u8>>);

struct Raw {
    starts: Vec<u32>,
    columns: Vec<(usize, Made)>,
}

/// Reads columns of the rows of some leaves.
fn gather(pages: &crate::store::Store, table: &Table, leaves: &[PageId], wanted: &BTreeSet<usize>) -> Result<Raw> {
    use codec::*;
    let last = wanted.last().copied().unwrap_or(0);
    let mut columns: Vec<Option<Gathered>> = (0..=last)
        .map(|i| {
            let values = match table.cols[i].def.ty {
                _ if table.cols[i].dropped => Values::None,
                Type::Float => Values::Floats(Vec::new()),
                Type::Int | Type::Date | Type::Timestamp | Type::Bool => Values::Ints(Vec::new()),
                Type::Text | Type::Uuid => Values::Texts(Vec::new(), Vec::new()),
                _ => Values::None,
            };
            wanted.contains(&i).then_some(Gathered { values, nulls: Vec::new(), absent: false })
        })
        .collect();
    let (mut starts, mut spans) = (vec![0u32], Vec::new());
    let damaged = || Error::corrupt(format!("a row of table {:?} does not read as one", table.name));
    for id in leaves {
        let page = pages.page_once(*id)?;
        btree::entries(&page, None, None, &mut spans)?;
        for (start, end) in &spans {
            let mut at = *start as usize;
            let row = &page[..*end as usize];
            let has = get_varint(row, &mut at).ok_or_else(damaged)?;
            for (i, column) in columns.iter_mut().enumerate() {
                if i as u64 >= has {
                    if let Some(column) = column {
                        column.absent = true;
                    }
                    continue;
                }
                let next = crate::row::skip(row, at).ok_or_else(damaged)?;
                if let Some(column) = column {
                    let tag = row[at];
                    let null = tag == TAG_NULL;
                    column.nulls.push(null);
                    let kept = match &mut column.values {
                        Values::Floats(values) if tag == TAG_FLOAT => {
                            values.push(f64::from_le_bytes(row[at + 1..next].try_into().expect("eight bytes")));
                            true
                        }
                        Values::Floats(values) if null => {
                            values.push(0.0);
                            true
                        }
                        Values::Ints(values) => match tag {
                            TAG_TRUE | TAG_FALSE if table.cols[i].def.ty == Type::Bool => {
                                values.push(i64::from(tag == TAG_TRUE));
                                true
                            }
                            _ if null => {
                                values.push(values.last().copied().unwrap_or(0));
                                true
                            }
                            _ if Some(tag) == tag_of(&table.cols[i].def.ty) => {
                                let mut from = at + 1;
                                let v = get_varint(row, &mut from).ok_or_else(damaged)?;
                                values.push(((v >> 1) as i64) ^ -((v & 1) as i64));
                                true
                            }
                            _ => false,
                        },
                        Values::Texts(bytes, ends) if null || Some(tag) == tag_of(&table.cols[i].def.ty) => {
                            bytes.extend_from_slice(&row[at..next]);
                            ends.push(bytes.len());
                            true
                        }
                        _ => false,
                    };
                    if !kept {
                        // A value kept outside its row, or of a type no
                        // scan reads.
                        column.values = Values::None;
                    }
                }
                at = next;
            }
        }
        starts.push(starts.last().expect("one at least") + spans.len() as u32);
    }
    let columns = columns
        .into_iter()
        .enumerate()
        .filter_map(|(i, column)| {
            let Gathered { values, nulls, absent } = column?;
            let tag = tag_of(&table.cols[i].def.ty).unwrap_or(TAG_NULL);
            if absent {
                return Some((i, (tag, Form::Absent, Vec::new(), None)));
            }
            let (form, bytes) = match values {
                Values::Floats(values) => floats(&values),
                Values::Ints(values) => ints(&values),
                Values::Texts(bytes, ends) => texts(&bytes, &ends),
                Values::None => (Form::Flags, Vec::new()),
            };
            let nulls = nulls.contains(&true).then(|| nulls.chunks(8).map(|some| some.iter().enumerate().fold(0, |byte, (n, null)| byte | u8::from(*null) << n)).collect());
            Some((i, (tag, form, bytes, nulls)))
        })
        .collect();
    Ok(Raw { starts, columns })
}

fn floats(values: &[f64]) -> (Form, Vec<u8>) {
    // The numbers of the values met, by their bits: a table of twice as
    // many places as there may be, and one for none.
    const PLACES: usize = DISTINCT * 4;
    let mut places = [u16::MAX; PLACES];
    let mut distinct: Vec<f64> = Vec::new();
    let mut codes = Vec::with_capacity(values.len());
    'values: for value in values {
        let mut place = (value.to_bits().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 54) as usize;
        loop {
            match places[place] {
                u16::MAX if distinct.len() == DISTINCT => break 'values,
                u16::MAX => {
                    places[place] = distinct.len() as u16;
                    codes.push(distinct.len() as u8);
                    distinct.push(*value);
                    break;
                }
                code if distinct[usize::from(code)].to_bits() == value.to_bits() => {
                    codes.push(code as u8);
                    break;
                }
                _ => place = (place + 1) % PLACES,
            }
        }
    }
    if codes.len() == values.len() {
        return (Form::DictF(distinct), codes);
    }
    let cents: Vec<u8> = values
        .iter()
        .map_while(|value| {
            let cents = (value * 100.0).round();
            (cents.abs() < f64::from(i32::MAX) && (f64::from(cents as i32) / 100.0).to_bits() == value.to_bits()).then_some(cents as i32)
        })
        .flat_map(i32::to_le_bytes)
        .collect();
    if cents.len() == values.len() * 4 {
        return (Form::Cents, cents);
    }
    (Form::F64, values.iter().flat_map(|value| value.to_le_bytes()).collect())
}

fn ints(values: &[i64]) -> (Form, Vec<u8>) {
    let (least, most) = values.iter().fold((i64::MAX, i64::MIN), |(least, most), value| (least.min(*value), most.max(*value)));
    let over = |width: usize| (Form::Int(width, least), values.iter().flat_map(|value| (value.wrapping_sub(least) as u32).to_le_bytes().into_iter().take(width)).collect());
    match most.checked_sub(least) {
        Some(..=0xff) => over(1),
        Some(..=0xffff) => over(2),
        Some(..=0xffff_ffff) => over(4),
        _ => (Form::I64, values.iter().flat_map(|value| value.to_le_bytes()).collect()),
    }
}

fn texts(bytes: &[u8], ends: &[usize]) -> (Form, Vec<u8>) {
    let mut known: HashMap<&[u8], u8> = HashMap::new();
    let mut distinct: Vec<Box<[u8]>> = Vec::new();
    let mut codes: Vec<u8> = Vec::with_capacity(ends.len());
    let (mut from, mut before) = (0, &bytes[..0]);
    for end in ends {
        let text = &bytes[from..*end];
        from = *end;
        // The same as the row before has it, more often than not.
        let code = match (codes.last(), known.get(text)) {
            (Some(code), _) if text == before => *code,
            (_, Some(code)) => *code,
            _ if distinct.len() == DISTINCT || text.len() > LONGEST => return (Form::Flags, Vec::new()),
            _ => {
                known.insert(text, distinct.len() as u8);
                distinct.push(text.into());
                distinct.len() as u8 - 1
            }
        };
        before = text;
        codes.push(code);
    }
    (Form::Dict(distinct), codes)
}
