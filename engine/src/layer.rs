//! Layers: the pages each checkpoint wrote, kept in the archive beside
//! the log, so that a database's pages can be read from there one at a
//! time (`docs/SCALING.md`, section 3).
//!
//! A base is every page of the data file as of one checkpoint. A
//! **layer** is the pages written since the layer or the base before
//! it: an index of their numbers, and the pages. A base and the layers
//! after it, in order, are every page as of each of those checkpoints,
//! and a page is read from the newest layer that holds it, or else from
//! the base.
//!
//! ```text
//! <archive>/shop.5f0c…e1/
//!     base-0000000012
//!     layer-0000000013-0000000013-0000000210    the 210 pages the checkpoint before log file 13 wrote
//!     layer-0000000014-0000000029-0000001904    those of sixteen checkpoints, as one
//!     from-0000000007-shop.11aa…90              it carries on that history, from its log file 7
//! ```
//!
//! A layer's name says which checkpoints it holds and how many pages,
//! so that the names alone say how many pages a history's layers hold
//! between them.
//!
//! **A layer's pages are packed**, each by itself (`pack.rs`), so that
//! one is read without the others; a page that packing saves nothing
//! of is kept as it is. A page is two thirds full on average and what
//! fills it repeats, so a layer takes a little over half the bytes of
//! its pages.
//!
//! ```text
//! 8 bytes    "dblayer1"
//! 8, 8       the first and the last checkpoint it holds
//! 8          a time no commit in it was made after
//! 4          the data file's length in pages as of the last
//! 4          how many pages follow
//! ...        the pages
//! 4 each     their numbers, ascending
//! 2 each     how many bytes each takes here: 8,192 for one kept as it is
//! 4          a checksum of everything but the pages, each of which has its own
//! ```
//!
//! The numbers follow the pages because how many bytes a page takes is
//! known only once it is packed, and a layer is written from its first
//! byte to its last. Whoever opens one reads its head and its end.
//!
//! **A history may begin with another's pages.** A database taken up
//! from the archive on another server is a new history, as one restored
//! is (`archive.rs`), but copies nothing: a file `from-<generation>-
//! <history>` names the history it carries on and the log file of it
//! that this one begins at. Its pages are then its own layers', and
//! under them that history's as of that log file, which may itself
//! begin with another's. Once it has a base of its own it needs the
//! other no more.
//!
//! **Layers are put together as they pile up.** A layer of one
//! checkpoint is small, and there is one for each: sixteen of a kind in
//! a row are written again as one, which holds each page once, and are
//! then removed. A reader that finds both takes the one that holds
//! more. So a history holds a few dozen layers however long it runs,
//! and whoever takes it up reads that many indexes and no page.
//!
//! **And all of them into one, once they hold the database half over
//! again.** A layer of sixteen checkpoints holds a page once for the
//! sixteen, but a page that every checkpoint writes is in every such
//! layer, and a database that is written all over comes to be in the
//! archive several times. So once a history's layers hold more than
//! one and a half times the pages its data file has, they are written
//! again as one, each page as the layer that had it newest kept it.
//! The archive's pages then take at most that, whatever is written.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use crate::archive::{Archive, Listing};
use crate::error::{Error, Result};
use crate::page::{PageId, PAGE_SIZE};
use crate::store::ReadAt;
use crate::vfs::{read_exact_at, File};

const MAGIC: &[u8; 8] = b"dblayer1";
/// The magic, the first and the last checkpoint, the time of the last,
/// the data file's length in pages as of it, and how many pages follow.
const HEAD: usize = 8 + 8 + 8 + 8 + 4 + 4;
/// A page is kept packed if that takes this much at most: a sixteenth
/// less than the page.
const WORTH_PACKING: usize = PAGE_SIZE - PAGE_SIZE / 16;
/// Where a layer's every so many pages begin is kept in memory, and
/// the lengths between are added up for the page asked for.
const STRIDE: usize = 64;
/// Layers that hold fewer pages than this between them are not put
/// together for holding pages twice: it is 16 MiB of pages.
const TOGETHER_FROM: u64 = 2048;
/// How many layers of a kind in a row are written again as one.
const MERGED: usize = 16;
/// How many pages are read or written at a time.
const AT_A_TIME: usize = 128;

/// How many of `at_once`'s jobs run at a time, at most.
const AT_ONCE: usize = 64;

/// Something `at_once` runs, and what it gives.
pub(crate) type Job<'a, T> = Box<dyn FnOnce() -> T + Send + 'a>;

/// Runs `jobs` and returns what each gave, in their order: at once,
/// each on a thread of its own but the first of every `AT_ONCE`, where
/// `slow` says each waits long on what it asks (an object store across
/// a network, `Vfs::slow`), and else one after another, since a thread
/// costs more than a request that is answered at once.
pub(crate) fn at_once<'a, T: Send + 'a>(slow: bool, jobs: Vec<Job<'a, T>>) -> Vec<T> {
    if !slow {
        return jobs.into_iter().map(|job| job()).collect();
    }
    let mut gave: Vec<Option<T>> = (0..jobs.len()).map(|_| None).collect();
    let runs: Vec<Box<dyn FnOnce() + Send + '_>> = jobs.into_iter().zip(gave.iter_mut()).map(|(job, slot)| -> Box<dyn FnOnce() + Send + '_> { Box::new(move || *slot = Some(job())) }).collect();
    run_at_once(runs);
    gave.into_iter().map(|gave| gave.expect("every job ran")).collect()
}

/// `at_once`'s threads, of one kind whatever the jobs give: the threads
/// of a scope are built once for each kind of job they run.
fn run_at_once(jobs: Vec<Box<dyn FnOnce() + Send + '_>>) {
    let mut jobs = jobs.into_iter().peekable();
    while jobs.peek().is_some() {
        let mut some: Vec<_> = jobs.by_ref().take(AT_ONCE).collect();
        if some.len() == 1 {
            (some.pop().unwrap())();
            continue;
        }
        let first = some.remove(0);
        std::thread::scope(|scope| {
            let others: Vec<_> = some.into_iter().map(|job| scope.spawn(job)).collect();
            first();
            for other in others {
                if let Err(panic) = other.join() {
                    std::panic::resume_unwind(panic);
                }
            }
        });
    }
}

/// A layer as its file's name tells it: the first and the last
/// checkpoint it holds, and how many pages.
pub type Named = (u64, u64, u64);

pub(crate) fn layer_file((from, to, pages): Named) -> String {
    format!("layer-{from:010}-{to:010}-{pages:010}")
}

pub(crate) fn parse_layer(file: &str) -> Option<Named> {
    let mut parts = file.strip_prefix("layer-")?.split('-').map(|part| part.parse::<u64>().ok());
    let (from, to, pages) = (parts.next()??, parts.next()??, parts.next()??);
    (parts.next().is_none() && to >= from).then_some((from, to, pages))
}

/// What a history's directory holds of each history that carries it on:
/// a file of no bytes, named for the other.
pub(crate) const CARRIED: &str = "carried-";

fn from_file(generation: u64, history: &str) -> String {
    format!("from-{generation:010}-{history}")
}

pub(crate) fn parse_from(file: &str) -> Option<(u64, String)> {
    let (generation, history) = file.strip_prefix("from-")?.split_once('-')?;
    crate::archive::parse_history(history)?;
    Some((generation.parse().ok()?, history.to_string()))
}

/// Of layers that may hold one another's checkpoints, those to read:
/// each that no other holds all of. Of two that hold the same
/// checkpoints, the one with more pages: a checkpoint's layer written
/// a second time holds what the first did not, or nothing.
fn widest(mut layers: Vec<Named>) -> Vec<Named> {
    layers.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)).then(b.2.cmp(&a.2)));
    let mut kept: Vec<Named> = Vec::new();
    for layer in layers {
        if kept.last().is_none_or(|last| layer.1 > last.1) {
            kept.push(layer);
        }
    }
    kept
}

/// Where every `STRIDE`th page of a layer begins, of pages that take
/// `lens` bytes each.
fn starts_of(lens: &[u16]) -> Vec<u64> {
    let mut starts = Vec::with_capacity(lens.len().div_ceil(STRIDE));
    let mut next = HEAD as u64;
    for some in lens.chunks(STRIDE) {
        starts.push(next);
        next += some.iter().map(|len| u64::from(*len)).sum::<u64>();
    }
    starts
}

/// A file of the archive, opened when it is first read: a layer just
/// written, which may never be.
struct Later {
    vfs: Arc<dyn crate::vfs::Vfs>,
    path: std::path::PathBuf,
    opened: std::sync::Mutex<Option<Arc<dyn File>>>,
}

impl Later {
    fn file(&self) -> std::io::Result<Arc<dyn File>> {
        let mut opened = self.opened.lock().unwrap();
        if let Some(file) = &*opened {
            return Ok(file.clone());
        }
        let file = self.vfs.open(&self.path, false)?;
        *opened = Some(file.clone());
        Ok(file)
    }
}

impl File for Later {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.file()?.read_at(buf, offset)
    }
    fn write_at(&self, _buf: &[u8], _offset: u64) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "a layer is not written into"))
    }
    fn sync(&self) -> std::io::Result<()> {
        Ok(())
    }
    fn len(&self) -> std::io::Result<u64> {
        self.file()?.len()
    }
    fn set_len(&self, _len: u64) -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "a layer is not cut or grown"))
    }
}

/// One layer, opened: its index, and where its pages are.
#[derive(Clone)]
pub struct Layer {
    pub from: u64,
    pub to: u64,
    /// A time no commit it holds was made after.
    pub time: i64,
    /// The data file's length in pages as of its last checkpoint.
    pub pages: u32,
    /// The numbers of the pages it holds, ascending.
    index: Vec<PageId>,
    /// How many bytes each page takes in the file: a page's worth for
    /// one kept as it is.
    lens: Vec<u16>,
    /// Where every `STRIDE`th page begins.
    starts: Vec<u64>,
    file: Arc<dyn File>,
}

impl Layer {
    /// Where a page it holds lies in its file, and how many bytes of it.
    fn place(&self, at: usize) -> (u64, usize) {
        let from = at / STRIDE * STRIDE;
        let before: u64 = self.lens[from..at].iter().map(|len| u64::from(*len)).sum();
        (self.starts[at / STRIDE] + before, usize::from(self.lens[at]))
    }

    /// Reads a page of it, if it holds the page.
    fn read(&self, page: PageId, buf: &mut [u8]) -> Result<bool> {
        let Ok(at) = self.index.binary_search(&page) else { return Ok(false) };
        let (offset, len) = self.place(at);
        if len == PAGE_SIZE {
            read_exact_at(&*self.file, buf, offset)?;
            return Ok(true);
        }
        let mut packed = vec![0u8; len];
        read_exact_at(&*self.file, &mut packed, offset)?;
        // Not what was packed: the page's own checksum would not say
        // so of bytes that were never a page.
        let whole = crate::pack::unpack(&packed, PAGE_SIZE).ok_or_else(|| Error::corrupt(format!("page {page} in a layer of the archive is damaged: it does not unpack to a page")))?;
        buf.copy_from_slice(&whole);
        Ok(true)
    }

    /// Appends the `at`th page it holds to `out` as it keeps it, packed
    /// or not, and returns how many bytes that was.
    fn stored(&self, at: usize, out: &mut Vec<u8>) -> Result<usize> {
        let (offset, len) = self.place(at);
        let from = out.len();
        out.resize(from + len, 0);
        read_exact_at(&*self.file, &mut out[from..], offset)?;
        Ok(len)
    }
}

impl Archive {
    /// Writes a layer of `history`: the pages numbered in `pages`,
    /// ascending, as `read` gives them, for the checkpoint that log file
    /// `generation` begins after.
    pub fn put_layer(&self, history: &str, generation: u64, time: i64, len: u32, pages: &[PageId], read: ReadAt) -> Result<()> {
        self.put_layer_opened(history, generation, time, len, pages, read).map(drop)
    }

    /// `put_layer`, and the layer as it was written, as `layer` would
    /// open it: its file is opened when a page is first read from it,
    /// and its index is not read back.
    pub fn put_layer_opened(&self, history: &str, generation: u64, time: i64, len: u32, pages: &[PageId], read: ReadAt) -> Result<Layer> {
        let mut whole = vec![0u8; PAGE_SIZE];
        self.write_layer(history, generation, generation, time, len, pages, &mut |page, out| {
            read(&mut whole, u64::from(page) * PAGE_SIZE as u64)?;
            match crate::pack::pack(&whole, WORTH_PACKING) {
                Some(packed) => {
                    out.extend_from_slice(&packed);
                    Ok(packed.len())
                }
                None => {
                    out.extend_from_slice(&whole);
                    Ok(PAGE_SIZE)
                }
            }
        })
    }

    /// Writes a layer whose pages `stored` appends as a layer keeps
    /// them, each packed or as it is, saying how many bytes it took.
    #[allow(clippy::too_many_arguments)]
    fn write_layer(&self, history: &str, from: u64, to: u64, time: i64, len: u32, pages: &[PageId], stored: &mut dyn FnMut(PageId, &mut Vec<u8>) -> Result<usize>) -> Result<Layer> {
        let mut head = Vec::with_capacity(HEAD);
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&from.to_le_bytes());
        head.extend_from_slice(&to.to_le_bytes());
        head.extend_from_slice(&time.to_le_bytes());
        head.extend_from_slice(&len.to_le_bytes());
        head.extend_from_slice(&(pages.len() as u32).to_le_bytes());
        let name = layer_file((from, to, pages.len() as u64));
        let mut lens = Vec::with_capacity(pages.len());
        self.put(history, &name, &mut |out| {
            lens.clear();
            out.write_at(&head, 0)?;
            let mut at = head.len() as u64;
            let mut some = Vec::with_capacity(AT_A_TIME * PAGE_SIZE);
            // What follows the pages: their numbers, then how many
            // bytes each took.
            let mut end: Vec<u8> = pages.iter().flat_map(|page| page.to_le_bytes()).collect();
            for group in pages.chunks(AT_A_TIME) {
                some.clear();
                for page in group {
                    let taken = stored(*page, &mut some)?;
                    end.extend_from_slice(&(taken as u16).to_le_bytes());
                    lens.push(taken as u16);
                }
                out.write_at(&some, at)?;
                out.write_back(at, some.len() as u64)?;
                at += some.len() as u64;
            }
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(&head);
            hasher.update(&end);
            end.extend_from_slice(&hasher.finalize().to_le_bytes());
            out.write_at(&end, at)?;
            Ok(())
        })?;
        let starts = starts_of(&lens);
        let file = Arc::new(Later { vfs: self.vfs_arc(), path: self.history_dir(history).join(name), opened: std::sync::Mutex::new(None) });
        Ok(Layer { from, to, time, pages: len, index: pages.to_vec(), lens, starts, file })
    }

    /// Opens a layer: reads its index, and no page.
    pub fn layer(&self, history: &str, named: Named) -> Result<Layer> {
        let (from, to, pages) = named;
        let name = layer_file(named);
        // Its head and its index, at its end: fetched at once where that
        // is worth doing. The name says how long the index is, and how
        // long the layer can be: a page takes a page's bytes at most.
        let index = pages.saturating_mul(6).saturating_add(4);
        let most = (HEAD as u64).saturating_add(pages.saturating_mul(PAGE_SIZE as u64)).saturating_add(index);
        let file = self.open_with_tail(history, &name, index, most)?;
        let bad = || Error::corrupt(format!("{name} of {history} in the archive is damaged: its index does not read as one"));
        let mut head = vec![0u8; HEAD];
        read_exact_at(&*file, &mut head, 0).map_err(|_| bad())?;
        let number = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().unwrap());
        let count = u32::from_le_bytes(head[36..40].try_into().unwrap()) as usize;
        if &head[..8] != MAGIC || (number(8), number(16), count as u64) != (from, to, pages) {
            return Err(bad());
        }
        // After the pages: their numbers, how many bytes each takes,
        // and the checksum.
        let end = count * 6 + 4;
        let at = file.len()?.checked_sub(end as u64).filter(|at| *at >= HEAD as u64).ok_or_else(bad)?;
        let mut end = vec![0u8; end];
        read_exact_at(&*file, &mut end, at).map_err(|_| bad())?;
        let (told, crc) = end.split_at(end.len() - 4);
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&head);
        hasher.update(told);
        if hasher.finalize().to_le_bytes() != crc {
            return Err(bad());
        }
        let (numbers, lens) = told.split_at(count * 4);
        let index: Vec<PageId> = numbers.chunks_exact(4).map(|n| u32::from_le_bytes(n.try_into().unwrap())).collect();
        if !index.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(bad());
        }
        let lens: Vec<u16> = lens.chunks_exact(2).map(|n| u16::from_le_bytes(n.try_into().unwrap())).collect();
        let starts = starts_of(&lens);
        let next = HEAD as u64 + lens.iter().map(|len| u64::from(*len)).sum::<u64>();
        // Together, all that lies between the head and the numbers.
        // (One that is not its page's is found when the page is read:
        // what is there does not unpack to a page.)
        if next != at {
            return Err(bad());
        }
        Ok(Layer { from, to, time: number(24) as i64, pages: u32::from_le_bytes(head[32..36].try_into().unwrap()), index, lens, starts, file })
    }

    /// What the file that says `history` carries on `from` (its log
    /// file and history) names beyond it, as `put_from_with` wrote it:
    /// the histories under that one, each with the log file it is read
    /// as of. Nothing where the file names nothing, as an earlier build
    /// wrote it, or cannot be read: what it would name is then found by
    /// listing each history in turn.
    pub(crate) fn carried_through(&self, history: &str, from: (u64, String)) -> Vec<(u64, String)> {
        let read = || -> Result<Vec<u8>> {
            let file = self.open(history, &from_file(from.0, &from.1))?;
            let mut said = vec![0u8; usize::try_from(file.len()?).unwrap_or(0).min(64 << 10)];
            read_exact_at(&*file, &mut said, 0)?;
            Ok(said)
        };
        let Ok(said) = read() else { return Vec::new() };
        String::from_utf8_lossy(&said)
            .lines()
            .map_while(|line| {
                let (generation, history) = line.split_once(' ')?;
                crate::archive::parse_history(history)?;
                Some((generation.parse().ok()?, history.to_string()))
            })
            .collect()
    }

    /// Notes that `history` carries on `parent` from its log file
    /// `generation`: its pages are that history's as of then, under
    /// whatever layers it comes to have of its own.
    ///
    /// And notes in `parent` that `history` carries it on, so that it is
    /// not ended while it does (`end_parents`): a shard that is split is
    /// carried on by its two halves.
    pub fn put_from(&self, history: &str, generation: u64, parent: &str) -> Result<()> {
        self.put(parent, &format!("{CARRIED}{history}"), &mut |_| Ok(()))?;
        self.put(history, &from_file(generation, parent), &mut |_| Ok(()))
    }

    /// `put_from`, with `layer` written at the same time: the new
    /// history's first layer. The three files are written at once, and
    /// in an object store take about as long as one. Whoever takes a
    /// database up does so: nothing reads the new history before it is
    /// given the database, and it is given it only once all three are
    /// written. Returns what writing the layer came to, and else the
    /// first error of the other two.
    ///
    /// The file that names `parent` holds `through`: `parent` and the
    /// histories under it, each with the log file it is read as of, one
    /// to a line, so that whoever opens the new history lists them all
    /// at once (`Pages::open_listed`).
    pub fn put_from_with<T: Send>(&self, history: &str, generation: u64, parent: &str, through: &[(u64, String)], layer: Job<'_, Result<T>>) -> Result<Result<T>> {
        let carried = format!("{CARRIED}{history}");
        let from = from_file(generation, parent);
        let said: String = through.iter().map(|(generation, history)| format!("{generation} {history}\n")).collect();
        let jobs: Vec<Job<Result<Option<Result<T>>>>> = vec![
            Box::new(|| Ok(Some(layer()))),
            Box::new(|| self.put(parent, &carried, &mut |_| Ok(())).map(|()| None)),
            Box::new(|| self.put(history, &from, &mut |file| Ok(file.write_at(said.as_bytes(), 0)?)).map(|()| None)),
        ];
        let mut done = at_once(self.slow(), jobs).into_iter();
        let layer = done.next().expect("three were written")?.expect("the layer's");
        for other in done {
            other?;
        }
        Ok(layer)
    }

    /// Marks as ended the histories `history` carries on, which it
    /// needs no more once it has a base of its own: they then go when
    /// they are as old as the archive keeps. What cannot be marked now
    /// stays, and is marked with the next base.
    ///
    /// One that another history still carries on is not ended: the last
    /// to need it no more ends it (`put_from`).
    pub fn end_parents(&self, history: &str, time: i64) {
        let mut history = history.to_string();
        for _ in 0..64 {
            let Ok(listing) = self.list(&history) else { return };
            let Some((_, parent)) = listing.from else { return };
            let carried = format!("{CARRIED}{history}");
            let dir = self.history_dir(&parent);
            if self.vfs().exists(&dir.join(&carried)) && (self.vfs().remove(&dir.join(&carried)).is_err() || self.vfs().sync_dir(&dir).is_err()) {
                return;
            }
            match self.list(&parent) {
                Ok(listing) if listing.carried.is_empty() => {}
                _ => return,
            }
            if !matches!(self.ended(&parent), Ok(Some(_))) && self.end(&parent, time).is_err() {
                return;
            }
            history = parent;
        }
    }

    /// The layers of `history` that are read and may be put together:
    /// those after its newest base, each that no other holds all of,
    /// oldest first; and every layer it has.
    fn layers_to_merge(&self, history: &str) -> Result<(Vec<Named>, Vec<Named>)> {
        let listing = self.list(history)?;
        let since = listing.bases.last().copied().unwrap_or(0);
        // The first layer of a history that carries another on is
        // left as it is until the history has a base: with the
        // other's pages under it, it is the pages the history
        // began with, which a restore to any moment of it starts
        // from. Put together with the layers after it, it would be
        // the pages as of the last of them.
        let began = listing.layers.first().map(|first| (first.0, first.1)).filter(|_| listing.bases.is_empty() && listing.from.is_some());
        let layers = widest(listing.layers.iter().copied().filter(|layer| layer.1 > since && Some((layer.0, layer.1)) != began).collect());
        Ok((layers, listing.layers))
    }

    /// Writes `run`, layers of `history` that follow one another,
    /// newest first, again as one: each page they hold once, as the
    /// newest of them that has it has it. Then removes them, unless
    /// `may_remove` says no: a history that another may have carried
    /// on since keeps them (`Database::tidy_archive_if`). Returns
    /// whether they went.
    fn together(&self, history: &str, run: &[Named], may_remove: &dyn Fn() -> bool) -> Result<bool> {
        let opened: Vec<Layer> = run.iter().map(|named| self.layer(history, *named)).collect::<Result<_>>()?;
        // Which of them has each page newest, and where in it.
        let mut holders: BTreeMap<PageId, (u32, u32)> = BTreeMap::new();
        for (n, layer) in opened.iter().enumerate() {
            for (at, page) in layer.index.iter().enumerate() {
                holders.entry(*page).or_insert((n as u32, at as u32));
            }
        }
        let pages: Vec<PageId> = holders.keys().copied().collect();
        let (from, to) = (run.last().expect("layers to put together").0, run[0].1);
        // Each page as the layer that has it keeps it: nothing is
        // unpacked to be packed again.
        self.write_layer(history, from, to, opened[0].time, opened[0].pages, &pages, &mut |page, out| {
            let (n, at) = holders[&page];
            opened[n as usize].stored(at as usize, out)
        })?;
        if !may_remove() {
            return Ok(false);
        }
        let dir = self.history_dir(history);
        for named in run {
            self.vfs().remove(&dir.join(layer_file(*named)))?;
        }
        self.vfs().sync_dir(&dir)?;
        Ok(true)
    }

    /// Puts layers of `history` together as they pile up, for the
    /// checkpoint a layer was just written for; `pages` is how long
    /// the data file is as of it.
    ///
    /// The newest layers that are of a kind and sixteen in a row are
    /// written again as one, and removed; and so on with the layers
    /// that makes. What is left to read is a few dozen.
    ///
    /// And all of them are, once they hold more than one and a half
    /// times the data file's pages between them, a page counted once
    /// for each layer that has it: what they then hold is each page
    /// once. Their names say how many each holds, so nothing is read
    /// to know, and nothing is kept from one checkpoint to the next.
    ///
    /// `may_remove` is asked once a merged layer is written, and
    /// before the ones it holds are removed (`together`). Returns how
    /// many layers were written.
    pub fn merge_layers(&self, history: &str, pages: u32, may_remove: &dyn Fn() -> bool) -> Result<usize> {
        // How many layers of one checkpoint a layer is made of, as its
        // kind: 1, 16, 256.
        let kind = |layer: &Named, all: &[Named]| {
            let singles = all.iter().filter(|other| other.0 == other.1 && other.0 >= layer.0 && other.1 <= layer.1).count();
            let mut kind = 0;
            let mut held = (layer.1 - layer.0 + 1).max(singles as u64);
            while held >= MERGED as u64 {
                held /= MERGED as u64;
                kind += 1;
            }
            kind
        };
        let mut written = 0;
        loop {
            let (layers, all) = self.layers_to_merge(history)?;
            let Some(newest) = layers.last() else { return Ok(written) };
            let held: u64 = layers.iter().map(|layer| layer.2).sum();
            let all_of_them = layers.len() > 1 && held >= TOGETHER_FROM && held > u64::from(pages) * 3 / 2;
            let of = kind(newest, &all);
            // Newest first: a page is taken from the newest that has it.
            let run: Vec<Named> = layers.iter().rev().take_while(|layer| all_of_them || kind(layer, &all) == of).copied().collect();
            if run.len() < MERGED && !all_of_them {
                return Ok(written);
            }
            let removed = self.together(history, &run, may_remove)?;
            written += 1;
            if !removed {
                return Ok(written);
            }
        }
    }
}

/// The pages of a history as of one of its checkpoints, wherever they
/// are: its layers, its base, and under them those of the histories it
/// carries on.
#[derive(Clone)]
pub struct Pages {
    /// The layers to read, the newest first.
    layers: Vec<Layer>,
    /// The base under them, and how many pages it holds.
    base: Option<(Arc<dyn File>, u32)>,
    /// The log file that continues from these pages.
    pub generation: u64,
    /// A time no commit in them was made after.
    pub time: i64,
    /// The data file's length in pages.
    pub pages: u32,
    /// The histories whose files these are, this one first.
    pub histories: Vec<String>,
    /// The log file each is read as of: `u64::MAX` for the newest.
    pub(crate) uptos: Vec<u64>,
    /// The log files the archive holds of the first of them, as far as
    /// what it was opened with listed them: all of them by `open`, none
    /// by a take-up, which looks for the ones it needs by name.
    pub logs: Vec<u64>,
    /// The newest map of the columns kept of these pages (`columns.rs`):
    /// the history it is in, the checkpoint it is of and its number; and
    /// how many of `layers` are of later checkpoints than that.
    columns: Option<(String, u64, u64)>,
    since_columns: usize,
}

impl Pages {
    /// The pages of `history` as of its newest checkpoint that is not
    /// after log file `upto`, or of all if none is given. `None` if the
    /// archive holds neither a base nor a layer of it by then.
    pub fn open(archive: &Archive, history: &str, upto: Option<u64>) -> Result<Option<Pages>> {
        // Listed whole: whoever reads these pages where they lie asks
        // whether the log holds commits after them (`asleep.rs`).
        let listing = archive.list(history)?;
        Pages::open_listed(archive, history, upto, listing)
    }

    /// `open`, with what the archive lists of `history` already read:
    /// in full (`Archive::list`), or as far as its log files
    /// (`Archive::list_pages`), which then leaves `logs` empty.
    ///
    /// In an object store each listing and each file opened is a
    /// request, and requests made at once take about as long as one. So
    /// the histories it carries on are listed at once where that can be
    /// known: the file that names the one it carries on also names, in
    /// what it holds, the ones that carries on (`put_from_with`). Then
    /// every layer and the base of all of them are opened at once. A
    /// history of any number of layers, carried on through any number
    /// of others, costs four requests' time at most; one whose file
    /// names nothing more, written by an earlier build, one more for
    /// each history it carries on.
    pub fn open_listed(archive: &Archive, history: &str, upto: Option<u64>, listing: Listing) -> Result<Option<Pages>> {
        let logs = listing.logs.clone();
        let slow = archive.slow();
        // What each history lists, from this one to the first with a
        // base: listed as they are found, or before, at what a history
        // said it carries on.
        let mut chain: Vec<(String, u64, Listing, Option<u64>)> = Vec::new();
        let mut ahead: HashMap<String, Listing> = HashMap::new();
        let (mut history, mut upto, mut listing) = (history.to_string(), upto.unwrap_or(u64::MAX), listing);
        loop {
            let base = listing.bases.iter().rev().find(|generation| **generation <= upto).copied();
            let parent = match (base, &listing.from) {
                (None, Some((generation, parent))) if *generation <= upto => Some((*generation, parent.clone())),
                _ => None,
            };
            let from = listing.from.clone();
            chain.push((history.clone(), upto, listing, base));
            let Some((generation, parent)) = parent else { break };
            let next = match ahead.remove(&parent) {
                Some(next) => next,
                // Where the store answers at once, the histories are
                // listed in turn: what this one says lies beyond its
                // parent is one request more, which saves only time.
                None if !slow => archive.list_pages(&parent)?,
                None => {
                    // The next history listed, and at the same time what
                    // this one says lies beyond it.
                    type Found = (Option<Listing>, Vec<(u64, String)>);
                    let jobs: Vec<Job<Result<Found>>> = vec![
                        Box::new(|| Ok((Some(archive.list_pages(&parent)?), Vec::new()))),
                        Box::new(|| Ok((None, from.map(|from| archive.carried_through(&history, from)).unwrap_or_default()))),
                    ];
                    let mut done = at_once(slow, jobs).into_iter();
                    let next = done.next().expect("two")?.0.expect("a listing");
                    let beyond = done.next().expect("two")?.1;
                    let beyond: Vec<String> = beyond.into_iter().map(|(_, history)| history).filter(|beyond| *beyond != parent && !chain.iter().any(|(listed, ..)| listed == beyond)).collect();
                    let jobs: Vec<Job<(String, Result<Listing>)>> = beyond
                        .into_iter()
                        .map(|beyond| -> Job<(String, Result<Listing>)> {
                            Box::new(move || {
                                let listed = archive.list_pages(&beyond);
                                (beyond, listed)
                            })
                        })
                        .collect();
                    // One that cannot be listed now is listed again when
                    // it is come to, and fails there if it still cannot.
                    ahead.extend(at_once(slow, jobs).into_iter().filter_map(|(beyond, listed)| Some((beyond, listed.ok()?))));
                    next
                }
            };
            (history, upto, listing) = (parent, generation, next);
        }
        // Then every layer and the base, all at once.
        enum Opened {
            Layer(Result<Layer>),
            Base(Result<(crate::archive::Base, Arc<dyn File>)>),
        }
        let mut jobs: Vec<Job<Opened>> = Vec::new();
        let (mut columns, mut since_columns) = (None, 0);
        for (history, upto, listing, base) in &chain {
            let after = base.unwrap_or(0);
            // A map from before the base says nothing of what the base
            // holds in place of what the map was of.
            let nearer = columns.is_some();
            if !nearer {
                columns = listing.columns.iter().filter_map(|file| crate::columns::parse_map(file)).filter(|(generation, _)| generation <= upto && *generation >= after).max().map(|(generation, n)| (history.clone(), generation, n));
            }
            for named in widest(listing.layers.iter().copied().filter(|(_, to, _)| to <= upto && *to > after).collect()).into_iter().rev() {
                since_columns += usize::from(!nearer && columns.as_ref().is_none_or(|(_, map, _)| named.1 > *map));
                jobs.push(Box::new(move || Opened::Layer(archive.layer(history, named))));
            }
            if let Some(generation) = *base {
                jobs.push(Box::new(move || Opened::Base(archive.base_opened(history, generation))));
            }
        }
        let mut pages = Pages { layers: Vec::new(), base: None, generation: 0, time: 0, pages: 0, histories: Vec::new(), uptos: Vec::new(), logs, columns, since_columns };
        for opened in at_once(slow, jobs) {
            match opened {
                Opened::Layer(layer) => pages.layers.push(layer?),
                Opened::Base(opened) => {
                    let (base, file) = opened?;
                    if pages.layers.is_empty() {
                        (pages.generation, pages.time, pages.pages) = (base.generation, base.time, (base.len / PAGE_SIZE as u64) as u32);
                    }
                    pages.base = Some((file, (base.len / PAGE_SIZE as u64) as u32));
                }
            }
        }
        let last = chain.last().expect("one history at least");
        // The last has no base only where it carries on nothing.
        if last.3.is_none() {
            if pages.layers.is_empty() {
                return Ok(None);
            }
            return Err(Error::corrupt(format!("{} in the archive has layers and no base they follow, nor a history it carries on", last.0)));
        }
        (pages.histories, pages.uptos) = chain.into_iter().map(|(history, upto, ..)| (history, upto)).unzip();
        if let Some(newest) = pages.layers.first() {
            (pages.generation, pages.time, pages.pages) = (newest.to, newest.time, newest.pages);
        }
        Ok(Some(pages))
    }

    /// What to write in the file that says a history carries on the
    /// first of these pages' histories, as of their checkpoint: the
    /// histories under it in turn, each with the log file it is read
    /// as of (`Archive::carried_through`).
    pub(crate) fn carried(&self) -> Vec<(u64, String)> {
        let mut through = vec![(self.generation, self.histories[0].clone())];
        through.extend(self.uptos.iter().zip(&self.histories).skip(1).map(|(upto, history)| (*upto, history.clone())));
        through
    }

    /// The pages of a base alone, for a test of what reads them.
    #[cfg(test)]
    pub(crate) fn of_base(base: Arc<dyn File>, pages: u32) -> Pages {
        Pages { layers: Vec::new(), base: Some((base, pages)), generation: 1, time: 0, pages, histories: Vec::new(), uptos: Vec::new(), logs: Vec::new(), columns: None, since_columns: 0 }
    }

    /// Reads a page. False, with `buf` left as it was, for a page that
    /// none of the files holds: one past the end, or never written.
    pub fn read(&self, page: PageId, buf: &mut [u8]) -> Result<bool> {
        if page >= self.pages {
            return Ok(false);
        }
        for layer in &self.layers {
            if layer.read(page, buf)? {
                return Ok(true);
            }
        }
        match &self.base {
            Some((base, held)) if page < *held => {
                read_exact_at(&**base, buf, u64::from(page) * PAGE_SIZE as u64)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// How many index entries were read to open it: what taking these
    /// pages up cost, beside the files' names.
    pub fn indexed(&self) -> usize {
        self.layers.iter().map(|layer| layer.index.len()).sum()
    }

    /// The newest map of the columns kept of these pages.
    pub(crate) fn columns(&self) -> Option<(&str, u64, u64)> {
        self.columns.as_ref().map(|(history, generation, n)| (history.as_str(), *generation, *n))
    }

    /// Whether a page may have been written after the checkpoint that
    /// map is of: a layer that holds a later one has it.
    pub(crate) fn written_since_columns(&self, page: PageId) -> bool {
        self.layers[..self.since_columns].iter().any(|layer| layer.index.binary_search(&page).is_ok())
    }

    /// Puts a layer this history has just written on top of the rest.
    pub fn add(&mut self, layer: Layer) {
        self.since_columns += 1;
        (self.generation, self.time, self.pages) = (layer.to, layer.time, layer.pages);
        self.layers.insert(0, layer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{MemVfs, Rng, Vfs};
    use std::collections::BTreeMap;
    use std::path::Path;

    const HISTORY: &str = "test.0123456789abcdef0123456789abcdef";

    fn archive(vfs: &MemVfs) -> Archive {
        Archive::new(Arc::new(vfs.clone()), Path::new("/archive"))
    }

    /// A page of one of four kinds: with nothing in it; with nothing
    /// that repeats, which packing saves nothing of; two thirds full of
    /// rows that are alike, as a table's page is; and one of which
    /// packing saves a little, and less than is worth keeping it packed.
    fn page(rng: &mut Rng, kind: u64) -> Vec<u8> {
        let mut page = vec![0u8; PAGE_SIZE];
        match kind % 4 {
            0 => {}
            1 => page.iter_mut().for_each(|byte| *byte = rng.next() as u8),
            2 => {
                for (n, row) in page[..PAGE_SIZE * 2 / 3].chunks_mut(40).enumerate() {
                    let text = format!("row {n:05} of a table, its owner {:03}, ", rng.below(7));
                    let len = row.len().min(text.len());
                    row[..len].copy_from_slice(&text.as_bytes()[..len]);
                }
            }
            _ => {
                page.iter_mut().for_each(|byte| *byte = rng.next() as u8);
                page[..PAGE_SIZE / 32].fill(7);
            }
        }
        page
    }

    fn put(archive: &Archive, generation: u64, pages: &BTreeMap<PageId, Vec<u8>>) {
        let numbers: Vec<PageId> = pages.keys().copied().collect();
        archive.put_layer(HISTORY, generation, 1_000 + generation as i64, 5_000, &numbers, &|buf, at| {
            buf.copy_from_slice(&pages[&((at / PAGE_SIZE as u64) as PageId)]);
            Ok(())
        })
        .unwrap();
    }

    fn read(layer: &Layer, page: PageId) -> Option<Vec<u8>> {
        let mut buf = vec![0xAAu8; PAGE_SIZE];
        layer.read(page, &mut buf).unwrap().then_some(buf)
    }

    fn file(vfs: &MemVfs, name: &str) -> Arc<dyn File> {
        vfs.open(&Path::new("/archive").join(HISTORY).join(name), false).unwrap()
    }

    // R-O23: a layer keeps each page packed by itself where that is
    // worth it, and gives each back as it was.
    #[test]
    fn a_layer_s_pages_are_packed_each_by_itself_and_read_as_they_were() {
        let vfs = MemVfs::new();
        let archive = archive(&vfs);
        let mut rng = Rng::new(5);
        // More than a few strides of them, at numbers with gaps between.
        let pages: BTreeMap<PageId, Vec<u8>> = (0..300u32).map(|n| (n * 3 + 5, page(&mut rng, u64::from(n)))).collect();
        put(&archive, 2, &pages);
        let layer = archive.layer(HISTORY, (2, 2, 300)).unwrap();
        assert_eq!((layer.from, layer.to, layer.time, layer.pages), (2, 2, 1_002, 5_000));
        for (number, page) in &pages {
            assert_eq!(read(&layer, *number).as_ref(), Some(page), "page {number}");
        }
        assert_eq!(read(&layer, 4), None);
        assert_eq!(read(&layer, 6), None);
        assert_eq!(read(&layer, 5_000), None);
        // As it is where packing saves less than a sixteenth of it, and
        // packed where it saves more.
        for (at, len) in layer.lens.iter().enumerate() {
            match at % 4 {
                0 => assert!(*len < 100, "a page of nothing takes {len} bytes"),
                2 => assert!(usize::from(*len) < PAGE_SIZE / 2, "a page of rows takes {len} bytes"),
                _ => assert_eq!(usize::from(*len), PAGE_SIZE),
            }
        }
        // The file is its head, the pages as they are kept, their
        // numbers and lengths, and a checksum.
        let kept: u64 = layer.lens.iter().map(|len| u64::from(*len)).sum();
        let size = file(&vfs, &layer_file((2, 2, 300))).len().unwrap();
        assert_eq!(size, HEAD as u64 + kept + 300 * 6 + 4);
        assert!(size < 300 * PAGE_SIZE as u64 * 6 / 10, "{size} bytes for 300 pages");
        // One of no pages is its head and its checksum.
        put(&archive, 3, &BTreeMap::new());
        assert_eq!(read(&archive.layer(HISTORY, (3, 3, 0)).unwrap(), 5), None);
        assert_eq!(file(&vfs, &layer_file((3, 3, 0))).len().unwrap(), HEAD as u64 + 4);
        // Their names say which checkpoints they hold and how many
        // pages, and a name that says anything else is no layer's.
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 2, 300), (3, 3, 0)]);
        assert_eq!(layer_file((2, 2, 300)), "layer-0000000002-0000000002-0000000300");
        assert_eq!(parse_layer("layer-0000000002-0000000017-0000000300"), Some((2, 17, 300)));
        for name in ["layer-0000000002-0000000002", "layer-0000000003-0000000002-0000000300", "layer-0000000002-0000000002-0000000300-1", "layer-0000000002-0000000002-0000000300--writing", "layer-2-x-3", "base-0000000002"] {
            assert_eq!(parse_layer(name), None, "{name}");
        }
    }

    // R-O23: a layer that is not what was written is not read as one,
    // and a page of it that does not unpack is said to be damaged.
    #[test]
    fn a_damaged_layer_is_not_taken_for_a_whole_one() {
        let mut rng = Rng::new(7);
        let pages: BTreeMap<PageId, Vec<u8>> = (0..150u32).map(|n| (n + 1, page(&mut rng, u64::from(n)))).collect();
        let written = |change: &dyn Fn(&mut Vec<u8>)| {
            let vfs = MemVfs::new();
            let archive = archive(&vfs);
            put(&archive, 2, &pages);
            let file = file(&vfs, &layer_file((2, 2, 150)));
            let mut bytes = vec![0u8; file.len().unwrap() as usize];
            read_exact_at(&*file, &mut bytes, 0).unwrap();
            change(&mut bytes);
            file.set_len(0).unwrap();
            file.write_at(&bytes, 0).unwrap();
            archive.layer(HISTORY, (2, 2, 150))
        };
        // Its end with a checksum that is true of it again.
        let sealed = |bytes: &mut Vec<u8>| {
            let end = bytes.len() - u32::from_le_bytes(bytes[36..40].try_into().unwrap()) as usize * 6 - 4;
            let mut hasher = crc32fast::Hasher::new();
            hasher.update(&bytes[..HEAD]);
            hasher.update(&bytes[end..bytes.len() - 4]);
            let crc = hasher.finalize().to_le_bytes();
            let at = bytes.len() - 4;
            bytes[at..].copy_from_slice(&crc);
        };
        let lens_at = |bytes: &Vec<u8>| bytes.len() - 150 * 2 - 4;
        assert!(written(&|_| {}).is_ok());
        assert!(written(&|bytes| sealed(bytes)).is_ok(), "the test's own checksum is the layer's");
        // A byte of its numbers, of its lengths or of its head changed.
        for back in [5usize, 150 * 2 + 4 + 9, 150 * 6 + 3] {
            assert!(written(&|bytes| { let at = bytes.len() - back; bytes[at] ^= 1; }).is_err(), "{back} bytes from its end");
        }
        assert!(written(&|bytes| bytes[30] ^= 1).is_err());
        // Cut short, or with something after it.
        assert!(written(&|bytes| { bytes.pop(); }).is_err());
        assert!(written(&|bytes| bytes.push(0)).is_err());
        assert!(written(&|bytes| bytes.truncate(HEAD + 2)).is_err());
        // Lengths that a checksum is true of, and that are not what
        // lies between the head and the numbers.
        let with_len = |n: usize, len: u16| move |bytes: &mut Vec<u8>| {
            let at = lens_at(bytes) + n * 2;
            bytes[at..at + 2].copy_from_slice(&len.to_le_bytes());
            sealed(bytes);
        };
        let first = written(&|_| {}).unwrap().lens[0];
        assert!(written(&with_len(0, first + 1)).is_err());
        assert!(written(&with_len(149, 0)).is_err());
        // Numbers that do not ascend.
        assert!(written(&|bytes| {
            let at = bytes.len() - 150 * 6 - 4;
            bytes[at..at + 4].copy_from_slice(&9u32.to_le_bytes());
            sealed(bytes);
        })
        .is_err());
        // One that holds another number of pages than its name says: a
        // whole layer of no pages, under the name of one of 150.
        assert!(written(&|bytes| {
            bytes.truncate(HEAD);
            bytes[36..40].copy_from_slice(&0u32.to_le_bytes());
            bytes.extend_from_slice(&[0; 4]);
            sealed(bytes);
        })
        .is_err());
        // A packed page that is not one: the first is of nothing, and
        // a few dozen bytes.
        let layer = written(&|bytes| bytes[HEAD..HEAD + usize::from(first)].fill(0xFF)).unwrap();
        let mut buf = vec![0u8; PAGE_SIZE];
        let said = layer.read(1, &mut buf).unwrap_err().to_string();
        assert!(said.contains("page 1") && said.contains("does not unpack"), "{said}");
        assert_eq!(read(&layer, 3).as_ref(), Some(&pages[&3]));
    }

    // R-O23: layers put together are one that holds each of their
    // pages once, as the newest of them has it and as that one kept
    // it, and the others go unless they may not. All of a history's
    // are put together once they hold more than one and a half times
    // the pages its data file has, and 16 MiB of pages.
    #[test]
    fn layers_put_together_hold_each_page_once_as_the_newest_has_it() {
        let vfs = MemVfs::new();
        let archive = archive(&vfs);
        let mut rng = Rng::new(11);
        // Three checkpoints: the second and third write some of the
        // pages again, and some of their own.
        let mut newest: BTreeMap<PageId, Vec<u8>> = BTreeMap::new();
        let mut named = Vec::new();
        for generation in 2..=4u64 {
            let pages: BTreeMap<PageId, Vec<u8>> = (0..1_800u32).filter(|n| generation == 2 || u64::from(*n) % generation != 0).map(|n| (n * 2 + (generation as u32 - 2) * 300, page(&mut rng, u64::from(n) + generation))).collect();
            put(&archive, generation, &pages);
            named.push((generation, generation, pages.len() as u64));
            newest.extend(pages);
        }
        let (held, one) = (named.iter().map(|layer| layer.2).sum::<u64>(), (2, 4, newest.len() as u64));
        assert!(newest.len() as u64 >= TOGETHER_FROM, "{held} pages in the three, {} in one", newest.len());
        let each: Vec<Layer> = named.iter().map(|layer| archive.layer(HISTORY, *layer).unwrap()).collect();
        // Not while the data file has two thirds as many pages as they
        // hold, or more.
        let most = (1u32..).take_while(|pages| held > u64::from(*pages) * 3 / 2).last().unwrap();
        assert_eq!(archive.merge_layers(HISTORY, most + 1, &|| true).unwrap(), 0);
        assert_eq!(archive.list(HISTORY).unwrap().layers, named);
        // Where the others may not go, they stay, and the one that
        // holds all of them is read in their place: there is nothing
        // more to put together.
        assert_eq!(archive.merge_layers(HISTORY, most, &|| false).unwrap(), 1);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [named[0], one, named[1], named[2]]);
        assert_eq!(archive.merge_layers(HISTORY, most, &|| false).unwrap(), 0);
        vfs.remove(&Path::new("/archive").join(HISTORY).join(layer_file(one))).unwrap();
        assert_eq!(archive.merge_layers(HISTORY, most, &|| true).unwrap(), 1);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [one]);
        let one = archive.layer(HISTORY, one).unwrap();
        assert_eq!((one.time, one.pages), (1_004, 5_000));
        assert_eq!(one.index, newest.keys().copied().collect::<Vec<_>>());
        for (at, (number, page)) in newest.iter().enumerate() {
            assert_eq!(read(&one, *number).as_ref(), Some(page), "page {number}");
            // As the newest that had it kept it.
            let from = each.iter().rev().find_map(|layer| layer.index.binary_search(number).ok().map(|at| layer.lens[at])).unwrap();
            assert_eq!(one.lens[at], from, "page {number}");
        }
        // One layer is all there is to put together, however many
        // pages it holds beside the data file's.
        assert_eq!(archive.merge_layers(HISTORY, 1, &|| true).unwrap(), 0);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 4, newest.len() as u64)]);
        assert_eq!(read(&archive.layer(HISTORY, (2, 4, newest.len() as u64)).unwrap(), 0).as_ref(), Some(&newest[&0]));
    }

    // R-O23: layers that hold less than 16 MiB of pages between them
    // are left as they are, however small the data file.
    #[test]
    fn few_pages_held_twice_are_not_put_together() {
        let vfs = MemVfs::new();
        let archive = archive(&vfs);
        let mut rng = Rng::new(13);
        for (generation, pages) in [(2u64, TOGETHER_FROM / 2), (3, TOGETHER_FROM / 2 - 1)] {
            put(&archive, generation, &(0..pages as u32).map(|n| (n, page(&mut rng, 0))).collect());
        }
        assert_eq!(archive.merge_layers(HISTORY, 1, &|| true).unwrap(), 0);
        assert_eq!(archive.list(HISTORY).unwrap().layers.len(), 2);
        put(&archive, 4, &[(0, page(&mut rng, 0))].into_iter().collect());
        assert_eq!(archive.merge_layers(HISTORY, 1, &|| true).unwrap(), 1);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 4, TOGETHER_FROM / 2)]);
    }

    // R-O23: layers that hold too much between them are put together
    // whatever their kinds: one of sixteen checkpoints with the ones
    // after it.
    #[test]
    fn layers_of_any_kind_are_put_together_once_they_hold_too_much() {
        let vfs = MemVfs::new();
        let archive = archive(&vfs);
        let mut rng = Rng::new(19);
        for generation in 2..2 + MERGED as u64 {
            put(&archive, generation, &[(generation as PageId, page(&mut rng, 2))].into_iter().collect());
        }
        assert_eq!(archive.merge_layers(HISTORY, 5_000, &|| true).unwrap(), 1);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 17, 16)]);
        let pages: BTreeMap<PageId, Vec<u8>> = (100..100 + TOGETHER_FROM as u32 / 2).map(|n| (n, page(&mut rng, 0))).collect();
        put(&archive, 18, &pages);
        put(&archive, 19, &pages);
        assert_eq!(archive.merge_layers(HISTORY, 5_000, &|| true).unwrap(), 0);
        assert_eq!(archive.merge_layers(HISTORY, TOGETHER_FROM as u32 / 2 + 16, &|| true).unwrap(), 1);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 19, TOGETHER_FROM / 2 + 16)]);
    }

    // R-O23: of two layers of one checkpoint, the one that holds more
    // is read; and where they are the first of a history that carries
    // another on, neither is put together with what follows.
    #[test]
    fn a_checkpoint_s_layer_written_twice_is_read_as_the_one_that_holds_more() {
        let vfs = MemVfs::new();
        let archive = archive(&vfs);
        let mut rng = Rng::new(17);
        let pages: BTreeMap<PageId, Vec<u8>> = (0..3u32).map(|n| (n, page(&mut rng, 2))).collect();
        put(&archive, 2, &pages);
        put(&archive, 2, &BTreeMap::new());
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 2, 0), (2, 2, 3)]);
        assert_eq!(widest(vec![(2, 2, 0), (2, 2, 3), (3, 3, 1)]), [(2, 2, 3), (3, 3, 1)]);
        assert_eq!(widest(vec![(2, 2, 3), (2, 2, 0), (2, 3, 1)]), [(2, 3, 1)]);
        // A history that carries another on, with enough after its
        // first checkpoint to be put together.
        archive.put_from(HISTORY, 2, "other.0123456789abcdef0123456789abcdef").unwrap();
        for generation in 3..3 + MERGED as u64 {
            put(&archive, generation, &pages);
        }
        assert_eq!(archive.merge_layers(HISTORY, 5_000, &|| true).unwrap(), 1);
        assert_eq!(archive.list(HISTORY).unwrap().layers, [(2, 2, 0), (2, 2, 3), (3, 2 + MERGED as u64, 3)]);
    }
}
