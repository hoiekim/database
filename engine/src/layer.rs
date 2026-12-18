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
//!     layer-0000000013-0000000013     the pages the checkpoint before log file 13 wrote
//!     layer-0000000014-0000000029     those of sixteen checkpoints, as one
//!     from-0000000007-shop.11aa…90    it carries on that history, from its log file 7
//! ```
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

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::archive::Archive;
use crate::error::{Error, Result};
use crate::page::{PageId, PAGE_SIZE};
use crate::store::ReadAt;
use crate::vfs::{read_exact_at, File};

const MAGIC: &[u8; 8] = b"dblayer1";
/// The magic, the first and the last checkpoint, the time of the last,
/// the data file's length in pages as of it, and how many pages follow.
const HEAD: usize = 8 + 8 + 8 + 8 + 4 + 4;
/// How many layers of a kind in a row are written again as one.
const MERGED: usize = 16;
/// How many pages are read or written at a time.
const AT_A_TIME: usize = 128;

pub(crate) fn layer_file(from: u64, to: u64) -> String {
    format!("layer-{from:010}-{to:010}")
}

pub(crate) fn parse_layer(file: &str) -> Option<(u64, u64)> {
    let (from, to) = file.strip_prefix("layer-")?.split_once('-')?;
    Some((from.parse().ok()?, to.parse().ok().filter(|to| *to >= from.parse().unwrap_or(u64::MAX))?))
}

fn from_file(generation: u64, history: &str) -> String {
    format!("from-{generation:010}-{history}")
}

pub(crate) fn parse_from(file: &str) -> Option<(u64, String)> {
    let (generation, history) = file.strip_prefix("from-")?.split_once('-')?;
    crate::archive::parse_history(history)?;
    Some((generation.parse().ok()?, history.to_string()))
}

/// Of layers that may hold one another's checkpoints, those to read:
/// each that no other holds all of.
fn widest(mut layers: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    layers.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut kept: Vec<(u64, u64)> = Vec::new();
    for layer in layers {
        if kept.last().is_none_or(|last| layer.1 > last.1) {
            kept.push(layer);
        }
    }
    kept
}

/// One layer, opened: its index, and where its pages are.
pub struct Layer {
    pub from: u64,
    pub to: u64,
    /// A time no commit it holds was made after.
    pub time: i64,
    /// The data file's length in pages as of its last checkpoint.
    pub pages: u32,
    /// The numbers of the pages it holds, ascending.
    index: Vec<PageId>,
    file: Arc<dyn File>,
}

impl Layer {
    fn first_page(&self) -> u64 {
        (HEAD + self.index.len() * 4 + 4) as u64
    }

    /// Reads a page of it, if it holds the page.
    fn read(&self, page: PageId, buf: &mut [u8]) -> Result<bool> {
        let Ok(at) = self.index.binary_search(&page) else { return Ok(false) };
        read_exact_at(&*self.file, buf, self.first_page() + (at * PAGE_SIZE) as u64)?;
        Ok(true)
    }
}

impl Archive {
    /// Writes a layer of `history`: the pages numbered in `pages`,
    /// ascending, as `read` gives them, for the checkpoint that log file
    /// `generation` begins after.
    pub fn put_layer(&self, history: &str, generation: u64, time: i64, len: u32, pages: &[PageId], read: ReadAt) -> Result<()> {
        self.write_layer(history, generation, generation, time, len, pages, &mut |page, buf| Ok(read(buf, u64::from(page) * PAGE_SIZE as u64)?))
    }

    #[allow(clippy::too_many_arguments)]
    fn write_layer(&self, history: &str, from: u64, to: u64, time: i64, len: u32, pages: &[PageId], read: &mut dyn FnMut(PageId, &mut [u8]) -> Result<()>) -> Result<()> {
        let mut head = Vec::with_capacity(HEAD + pages.len() * 4 + 4);
        head.extend_from_slice(MAGIC);
        head.extend_from_slice(&from.to_le_bytes());
        head.extend_from_slice(&to.to_le_bytes());
        head.extend_from_slice(&time.to_le_bytes());
        head.extend_from_slice(&len.to_le_bytes());
        head.extend_from_slice(&(pages.len() as u32).to_le_bytes());
        for page in pages {
            head.extend_from_slice(&page.to_le_bytes());
        }
        let crc = crc32fast::hash(&head);
        head.extend_from_slice(&crc.to_le_bytes());
        self.put(history, &layer_file(from, to), &mut |out| {
            out.write_at(&head, 0)?;
            let mut at = head.len() as u64;
            let mut buf = vec![0u8; AT_A_TIME * PAGE_SIZE];
            for some in pages.chunks(AT_A_TIME) {
                for (n, page) in some.iter().enumerate() {
                    read(*page, &mut buf[n * PAGE_SIZE..(n + 1) * PAGE_SIZE])?;
                }
                let bytes = some.len() * PAGE_SIZE;
                out.write_at(&buf[..bytes], at)?;
                out.write_back(at, bytes as u64)?;
                at += bytes as u64;
            }
            Ok(())
        })
    }

    /// Opens a layer: reads its index, and no page.
    pub fn layer(&self, history: &str, from: u64, to: u64) -> Result<Layer> {
        let name = layer_file(from, to);
        let file = self.open(history, &name)?;
        let bad = || Error::corrupt(format!("{name} of {history} in the archive is damaged: its index does not read as one"));
        let mut head = vec![0u8; HEAD];
        read_exact_at(&*file, &mut head, 0).map_err(|_| bad())?;
        let number = |at: usize| u64::from_le_bytes(head[at..at + 8].try_into().unwrap());
        let count = u32::from_le_bytes(head[36..40].try_into().unwrap()) as usize;
        if &head[..8] != MAGIC || (number(8), number(16)) != (from, to) || file.len()? != (HEAD + count * 4 + 4 + count * PAGE_SIZE) as u64 {
            return Err(bad());
        }
        let mut rest = vec![0u8; count * 4 + 4];
        read_exact_at(&*file, &mut rest, HEAD as u64).map_err(|_| bad())?;
        let (numbers, crc) = rest.split_at(count * 4);
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&head);
        hasher.update(numbers);
        if hasher.finalize().to_le_bytes() != crc {
            return Err(bad());
        }
        let index: Vec<PageId> = numbers.chunks_exact(4).map(|n| u32::from_le_bytes(n.try_into().unwrap())).collect();
        if !index.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(bad());
        }
        Ok(Layer { from, to, time: number(24) as i64, pages: u32::from_le_bytes(head[32..36].try_into().unwrap()), index, file })
    }

    /// Notes that `history` carries on `parent` from its log file
    /// `generation`: its pages are that history's as of then, under
    /// whatever layers it comes to have of its own.
    pub fn put_from(&self, history: &str, generation: u64, parent: &str) -> Result<()> {
        self.put(history, &from_file(generation, parent), &mut |_| Ok(()))
    }

    /// Marks as ended the histories `history` carries on, which it
    /// needs no more once it has a base of its own: they then go when
    /// they are as old as the archive keeps. What cannot be marked now
    /// stays, and is marked with the next base.
    pub fn end_parents(&self, history: &str, time: i64) {
        let mut history = history.to_string();
        for _ in 0..64 {
            let Ok(listing) = self.list(&history) else { return };
            let Some((_, parent)) = listing.from else { return };
            if !matches!(self.ended(&parent), Ok(Some(_))) && self.end(&parent, time).is_err() {
                return;
            }
            history = parent;
        }
    }

    /// Writes again as one the newest layers of `history` that are of a
    /// kind and sixteen in a row, and removes them; and so on with the
    /// layers that makes. What is left to read is a few dozen.
    ///
    /// `may_remove` is asked once a merged layer is written, and
    /// before the ones it holds are removed: a history that another
    /// may have carried on since keeps them (`Database::tidy_archive_if`).
    pub fn merge_layers(&self, history: &str, may_remove: &dyn Fn() -> bool) -> Result<usize> {
        // How many layers of one checkpoint a layer is made of, as its
        // kind: 1, 16, 256.
        let kind = |layer: &(u64, u64), all: &[(u64, u64)]| {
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
            let listing = self.list(history)?;
            let since = listing.bases.last().copied().unwrap_or(0);
            // The first layer of a history that carries another on is
            // left as it is until the history has a base: with the
            // other's pages under it, it is the pages the history
            // began with, which a restore to any moment of it starts
            // from. Put together with the layers after it, it would be
            // the pages as of the last of them.
            let began = listing.layers.first().copied().filter(|_| listing.bases.is_empty() && listing.from.is_some());
            let layers: Vec<(u64, u64)> = widest(listing.layers.iter().copied().filter(|layer| layer.1 > since && Some(*layer) != began).collect());
            let Some(newest) = layers.last() else { return Ok(written) };
            let of = kind(newest, &listing.layers);
            let run: Vec<(u64, u64)> = layers.iter().rev().take_while(|layer| kind(layer, &listing.layers) == of).copied().collect();
            if run.len() < MERGED {
                return Ok(written);
            }
            // Newest first: a page is taken from the newest that has it.
            let opened: Vec<Layer> = run.iter().map(|(from, to)| self.layer(history, *from, *to)).collect::<Result<_>>()?;
            let mut holders: BTreeMap<PageId, usize> = BTreeMap::new();
            for (n, layer) in opened.iter().enumerate() {
                for page in &layer.index {
                    holders.entry(*page).or_insert(n);
                }
            }
            let pages: Vec<PageId> = holders.keys().copied().collect();
            let (from, to) = (run.last().expect("sixteen").0, run[0].1);
            self.write_layer(history, from, to, opened[0].time, opened[0].pages, &pages, &mut |page, buf| {
                opened[holders[&page]].read(page, buf)?;
                Ok(())
            })?;
            if !may_remove() {
                return Ok(written + 1);
            }
            let dir = self.history_dir(history);
            for (from, to) in &run {
                self.vfs().remove(&dir.join(layer_file(*from, *to)))?;
            }
            self.vfs().sync_dir(&dir)?;
            written += 1;
        }
    }
}

/// The pages of a history as of one of its checkpoints, wherever they
/// are: its layers, its base, and under them those of the histories it
/// carries on.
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
}

impl Pages {
    /// The pages of `history` as of its newest checkpoint that is not
    /// after log file `upto`, or of all if none is given. `None` if the
    /// archive holds neither a base nor a layer of it by then.
    pub fn open(archive: &Archive, history: &str, upto: Option<u64>) -> Result<Option<Pages>> {
        let mut pages = Pages { layers: Vec::new(), base: None, generation: 0, time: 0, pages: 0, histories: Vec::new() };
        let (mut history, mut upto) = (history.to_string(), upto.unwrap_or(u64::MAX));
        loop {
            let listing = archive.list(&history)?;
            pages.histories.push(history.clone());
            let base = listing.bases.iter().rev().find(|generation| **generation <= upto).copied();
            let after = base.unwrap_or(0);
            let layers = widest(listing.layers.iter().copied().filter(|(_, to)| *to <= upto && *to > after).collect());
            for (from, to) in layers.into_iter().rev() {
                pages.layers.push(archive.layer(&history, from, to)?);
            }
            if let Some(generation) = base {
                let base = archive.base(&history, generation)?;
                if pages.layers.is_empty() {
                    (pages.generation, pages.time, pages.pages) = (base.generation, base.time, (base.len / PAGE_SIZE as u64) as u32);
                }
                pages.base = Some((archive.open(&history, &crate::archive::base_file(generation))?, (base.len / PAGE_SIZE as u64) as u32));
                break;
            }
            match listing.from {
                Some((generation, parent)) if generation <= upto => (history, upto) = (parent, generation),
                _ if pages.layers.is_empty() => return Ok(None),
                _ => return Err(Error::corrupt(format!("{history} in the archive has layers and no base they follow, nor a history it carries on"))),
            }
        }
        if let Some(newest) = pages.layers.first() {
            (pages.generation, pages.time, pages.pages) = (newest.to, newest.time, newest.pages);
        }
        Ok(Some(pages))
    }

    /// The pages of a base alone, for a test of what reads them.
    #[cfg(test)]
    pub(crate) fn of_base(base: Arc<dyn File>, pages: u32) -> Pages {
        Pages { layers: Vec::new(), base: Some((base, pages)), generation: 1, time: 0, pages, histories: Vec::new() }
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

    /// Puts a layer this history has just written on top of the rest.
    pub fn add(&mut self, layer: Layer) {
        (self.generation, self.time, self.pages) = (layer.to, layer.time, layer.pages);
        self.layers.insert(0, layer);
    }
}
