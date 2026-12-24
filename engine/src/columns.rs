//! PROTOTYPE: columns kept apart from the leaves they were read from.
//!
//! A leaf is never changed in place: its number names the same bytes
//! until it is given out again (`Store::take_page`). So what is worked
//! out of a leaf stands for it, in every version that holds it, until
//! then, and is found by the leaf's number.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::os::unix::fs::FileExt;
use std::sync::{Arc, OnceLock, RwLock};

use database_protocol::codec;
use database_protocol::value::Type;

use crate::btree::{self, Pages};
use crate::catalog::Table;
use crate::error::Result;
use crate::cache::PageCache;
use crate::page::{Page, PageId, HEADER, PAGE_SIZE};

/// What a scan uses: 0 rows, 1 columns, 2 rows with offsets.
pub static MODE: AtomicUsize = AtomicUsize::new(0);
/// Rows read from columns by the process.
pub static ROWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Leaves to a segment.
pub static LEAVES: AtomicUsize = AtomicUsize::new(256);

pub enum Data {
    F64(Vec<f64>),
    /// Hundredths, which divided give the same bits.
    Cents(Vec<i32>),
    DictF(Vec<u8>, Box<[f64; 256]>),
    I8(i64, Vec<u8>),
    I16(i64, Vec<u16>),
    I32(i64, Vec<u32>),
    I64(Vec<i64>),
    /// Stored bytes of sixteen at most, as a number, and how many.
    DictB(Vec<u8>, Vec<(u128, u32)>),
    /// Any other text: for sizes only.
    Text(Vec<u8>, Vec<u32>),
}

pub struct Col {
    pub nulls: Option<Vec<bool>>,
    pub data: Data,
}

impl Col {
    pub fn bytes(&self) -> Vec<u8> {
        fn le<T: Copy, const N: usize>(v: &[T], f: impl Fn(T) -> [u8; N]) -> Vec<u8> {
            v.iter().flat_map(|x| f(*x)).collect()
        }
        let mut out = match &self.data {
            Data::F64(v) => le(v, f64::to_le_bytes),
            Data::Cents(v) => le(v, i32::to_le_bytes),
            Data::DictF(v, _) => [v.clone(), vec![0; 2048]].concat(),
            Data::I8(_, v) => v.clone(),
            Data::I16(_, v) => le(v, u16::to_le_bytes),
            Data::I32(_, v) => le(v, u32::to_le_bytes),
            Data::I64(v) => le(v, i64::to_le_bytes),
            Data::DictB(v, d) => [v.clone(), vec![0; d.len() * 20]].concat(),
            Data::Text(v, l) => [v.clone(), l.iter().map(|l| *l as u8).collect()].concat(),
        };
        if let Some(nulls) = &self.nulls {
            out.extend(nulls.chunks(8).map(|c| c.iter().fold(0u8, |a, b| a << 1 | u8::from(*b))));
        }
        out
    }
}

pub struct Segment<C = Placed> {
    pub leaves: Vec<PageId>,
    /// Where each leaf's rows begin, and where the last's end.
    pub starts: Vec<u32>,
    pub cols: Vec<Option<C>>,
}

/// How a column's values are written in its blocks.
pub enum Form {
    F64,
    Cents,
    DictF(Box<[f64; 256]>),
    I8(i64),
    I16(i64),
    I32(i64),
    I64,
    DictB(Vec<(u128, u32)>),
    /// Kept for its nulls alone.
    None,
}

impl Form {
    pub fn width(&self) -> usize {
        match self {
            Form::F64 | Form::I64 => 8,
            Form::Cents | Form::I32(_) => 4,
            Form::I16(_) => 2,
            _ => 1,
        }
    }
}

/// A column whose values lie in blocks of the file, one after another.
pub struct Placed {
    pub nulls: Option<Vec<bool>>,
    pub form: Form,
    pub first: u32,
}

/// The bytes of values in a block.
pub const ROOM: usize = PAGE_SIZE - HEADER;

#[derive(Default)]
struct Inner {
    /// By leaf: one more than its segment's place, or none.
    of: Vec<AtomicU32>,
    segments: Vec<Arc<Segment>>,
    offsets: Vec<Option<Box<[u16]>>>,
}

pub struct Kept {
    inner: RwLock<Inner>,
    cache: Arc<PageCache>,
    id: u32,
    file: OnceLock<std::fs::File>,
    blocks: AtomicU32,
    sizes: RwLock<Vec<(usize, usize)>>,
    /// Block reads the cache did not have.
    pub read: AtomicUsize,
    asked: AtomicUsize,
}

impl Kept {
    pub fn new(cache: Arc<PageCache>, id: u32) -> Kept {
        Kept { inner: RwLock::default(), cache, id: id | 1 << 31, file: OnceLock::new(), blocks: AtomicU32::new(0), sizes: RwLock::default(), read: AtomicUsize::new(0), asked: AtomicUsize::new(0) }
    }

    fn file(&self) -> &std::fs::File {
        self.file.get_or_init(|| {
            let dir = std::env::var("COLUMNS_DIR").unwrap_or_else(|_| "/tmp".into());
            let path = format!("{dir}/columns-{}-{:p}", std::process::id(), self);
            let file = std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&path).unwrap();
            std::fs::remove_file(path).unwrap();
            file
        })
    }

    /// Block `n` of the file, by way of the page cache.
    pub fn block(&self, n: u32) -> Page {
        if let Some(page) = self.cache.get(self.id, n) {
            return page;
        }
        self.read.fetch_add(1, Relaxed);
        let mut buf = vec![0u8; PAGE_SIZE];
        self.file().read_exact_at(&mut buf, u64::from(n) * PAGE_SIZE as u64).unwrap();
        assert!(crate::page::verify(&buf));
        let page: Page = Arc::from(buf);
        self.cache.insert(self.id, n, page.clone());
        page
    }

    /// What the file holds, in bytes.
    pub fn stored(&self) -> u64 {
        u64::from(self.blocks.load(Relaxed)) * PAGE_SIZE as u64
    }

    /// Has the system forget the file's bytes, for a measurement.
    pub fn cold(&self) {
        extern "C" {
            fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
        }
        use std::os::fd::AsRawFd;
        self.file().sync_all().unwrap();
        unsafe { posix_fadvise(self.file().as_raw_fd(), 0, 0, 4) };
    }

    fn place(&self, raw: Segment<Col>) -> Segment {
        let mut sizes = self.sizes.write().unwrap();
        sizes.resize(raw.cols.len(), (0, 0));
        let cols = raw
            .cols
            .into_iter()
            .zip(sizes.iter_mut())
            .map(|(col, size)| {
                let col = col?;
                if std::env::var("SIZES").is_ok() {
                    let bytes = col.bytes();
                    size.0 += bytes.len();
                    size.1 += bytes.chunks(65536).map(|b| crate::pack::pack(b, b.len()).map_or(b.len(), |p| p.len())).sum::<usize>();
                }
                let text = matches!(col.data, Data::Text(..));
                let bytes = if text { Vec::new() } else { Col { nulls: None, data: clone_plain(&col.data) }.bytes() };
                let first = self.blocks.fetch_add(bytes.len().div_ceil(ROOM) as u32, Relaxed);
                let mut out = Vec::with_capacity(bytes.len() + PAGE_SIZE);
                for some in bytes.chunks(ROOM) {
                    let mut page = vec![0u8; PAGE_SIZE];
                    page[HEADER..HEADER + some.len()].copy_from_slice(some);
                    out.extend(crate::page::sealed(&page));
                }
                self.file().write_all_at(&out, u64::from(first) * PAGE_SIZE as u64).unwrap();
                let form = match col.data {
                    Data::F64(_) => Form::F64,
                    Data::Cents(_) => Form::Cents,
                    Data::DictF(_, d) => Form::DictF(d),
                    Data::I8(min, _) => Form::I8(min),
                    Data::I16(min, _) => Form::I16(min),
                    Data::I32(min, _) => Form::I32(min),
                    Data::I64(_) => Form::I64,
                    Data::DictB(_, d) => Form::DictB(d),
                    Data::Text(..) => Form::None,
                };
                Some(Placed { nulls: col.nulls, form, first })
            })
            .collect();
        Segment { leaves: raw.leaves, starts: raw.starts, cols }
    }

    /// The number is about to name another page.
    pub fn forget(&self, id: PageId) {
        if let Some(of) = self.inner.read().unwrap().of.get(id as usize) {
            of.store(0, Relaxed);
        }
    }

    pub fn first(&self) -> bool {
        self.asked.fetch_add(1, Relaxed) == 0
    }

    /// The segment that holds a leaf, and which of its leaves it is:
    /// `last` is where the leaf before it was found.
    pub fn find(&self, id: PageId, last: Option<(&Arc<Segment>, usize)>) -> Option<(Arc<Segment>, usize)> {
        let inner = self.inner.read().unwrap();
        let of = inner.of.get(id as usize)?.load(Relaxed);
        let segment = inner.segments.get((of as usize).checked_sub(1)?)?;
        if let Some((seg, at)) = last {
            if Arc::ptr_eq(seg, segment) && segment.leaves.get(at + 1) == Some(&id) {
                return Some((segment.clone(), at + 1));
            }
        }
        Some((segment.clone(), segment.leaves.iter().position(|leaf| *leaf == id)?))
    }

    pub fn has(&self, id: PageId) -> bool {
        self.inner.read().unwrap().of.get(id as usize).is_some_and(|of| of.load(Relaxed) != 0)
    }

    pub fn offsets(&self, id: PageId, out: &mut Vec<u16>) -> bool {
        out.clear();
        match self.inner.read().unwrap().offsets.get(id as usize) {
            Some(Some(o)) => {
                out.extend_from_slice(o);
                true
            }
            _ => false,
        }
    }

    /// Makes the columns of a table's leaves. The caller holds the version.
    pub fn build<P: Pages + ?Sized>(&self, pages: &P, table: &Table) -> Result<()> {
        let leaves = btree::leaves(pages, table.root, None, None)?;
        for some in leaves.chunks(LEAVES.load(Relaxed)) {
            let segment = Arc::new(self.place(segment(pages, table, &mut some.iter().map(|(id, _)| *id))?));
            let mut inner = self.inner.write().unwrap();
            inner.segments.push(segment.clone());
            let n = inner.segments.len() as u32;
            for id in &segment.leaves {
                if inner.of.len() <= *id as usize {
                    inner.of.resize_with(*id as usize + 1, AtomicU32::default);
                }
                inner.of[*id as usize].store(n, Relaxed);
            }
        }
        Ok(())
    }

    /// Where the fifth column of each row begins in its page.
    pub fn build_offsets<P: Pages + ?Sized>(&self, pages: &P, table: &Table) -> Result<()> {
        let mut spans = Vec::new();
        for (id, _) in btree::leaves(pages, table.root, None, None)? {
            let page = pages.page_once(id)?;
            btree::entries(&page, None, None, &mut spans);
            let at = spans
                .iter()
                .map(|(start, _)| {
                    let mut at = *start as usize + 1;
                    for _ in 0..4 {
                        at = crate::row::skip(&page, at).unwrap();
                    }
                    at as u16
                })
                .collect();
            let mut inner = self.inner.write().unwrap();
            if inner.offsets.len() <= id as usize {
                inner.offsets.resize_with(id as usize + 1, || None);
            }
            inner.offsets[id as usize] = Some(at);
        }
        Ok(())
    }

    /// For each column: its bytes as they lie, and packed by `pack.rs`
    /// in blocks of 64 KiB.
    pub fn sizes(&self) -> Vec<(usize, usize)> {
        self.sizes.read().unwrap().clone()
    }
}

/// A column's codes without its dictionary, which stays in memory.
fn clone_plain(data: &Data) -> Data {
    match data {
        Data::F64(v) => Data::F64(v.clone()),
        Data::Cents(v) => Data::Cents(v.clone()),
        Data::DictF(v, _) | Data::I8(_, v) | Data::DictB(v, _) => Data::I8(0, v.clone()),
        Data::I16(_, v) => Data::I16(0, v.clone()),
        Data::I32(_, v) => Data::I32(0, v.clone()),
        Data::I64(v) => Data::I64(v.clone()),
        Data::Text(..) => Data::I8(0, Vec::new()),
    }
}

enum Raw {
    F(Vec<f64>),
    I(Vec<i64>),
    B(Vec<u8>, Vec<u32>),
    Not,
}

/// Reads the leaves' rows and makes a segment of them.
pub fn segment<P: Pages + ?Sized>(pages: &P, table: &Table, ids: &mut dyn Iterator<Item = PageId>) -> Result<Segment<Col>> {
    use codec::*;
    let n = table.cols.len();
    let mut raw: Vec<(Raw, Vec<bool>, bool)> = table
        .cols
        .iter()
        .map(|c| {
            let kind = match c.def.ty {
                _ if c.dropped => Raw::Not,
                Type::Float => Raw::F(Vec::new()),
                Type::Int | Type::Date | Type::Timestamp => Raw::I(Vec::new()),
                Type::Text | Type::Uuid => Raw::B(Vec::new(), Vec::new()),
                _ => Raw::Not,
            };
            (kind, Vec::new(), false)
        })
        .collect();
    let (mut leaves, mut starts, mut spans) = (Vec::new(), vec![0u32], Vec::new());
    'leaf: for id in ids {
        let page = pages.page_once(id)?;
        btree::entries(&page, None, None, &mut spans);
        // A row of fewer columns than the table leaves its leaf out.
        for (start, _) in &spans {
            if crate::page::get_varint(&page, &mut (*start as usize)) != Some(n as u64) {
                continue 'leaf;
            }
        }
        for (start, _) in &spans {
            let mut at = *start as usize;
            crate::page::get_varint(&page, &mut at);
            for (kind, nulls, any) in &mut raw {
                let tag = page[at];
                let null = tag == TAG_NULL;
                *any |= null;
                nulls.push(null);
                match (&mut *kind, tag) {
                    (Raw::F(v), TAG_FLOAT) => {
                        v.push(f64::from_le_bytes(page[at + 1..at + 9].try_into().unwrap()));
                        at += 9;
                        continue;
                    }
                    (Raw::F(v), TAG_NULL) => v.push(0.0),
                    (Raw::I(v), TAG_INT | TAG_DATE | TAG_TIMESTAMP) => {
                        let mut to = at + 1;
                        let x = crate::page::get_varint(&page, &mut to).unwrap();
                        v.push(((x >> 1) as i64) ^ -((x & 1) as i64));
                        at = to;
                        continue;
                    }
                    (Raw::I(v), TAG_NULL) => v.push(0),
                    (Raw::B(v, lens), TAG_TEXT | TAG_UUID | TAG_NULL) => {
                        let to = crate::row::skip(&page, at).unwrap();
                        v.extend_from_slice(&page[at..to]);
                        lens.push((to - at) as u32);
                        at = to;
                        continue;
                    }
                    (Raw::Not, _) => {}
                    _ => *kind = Raw::Not,
                }
                at = crate::row::skip(&page, at).unwrap();
            }
        }
        leaves.push(id);
        starts.push(starts.last().unwrap() + spans.len() as u32);
    }
    let cols = raw
        .into_iter()
        .map(|(kind, nulls, any)| {
            let data = match kind {
                Raw::F(v) => floats(v),
                Raw::I(v) => {
                    let (min, max) = v.iter().fold((i64::MAX, i64::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
                    match max.checked_sub(min) {
                        Some(0..=0xff) => Data::I8(min, v.iter().map(|x| (x - min) as u8).collect()),
                        Some(0..=0xffff) => Data::I16(min, v.iter().map(|x| (x - min) as u16).collect()),
                        Some(0..=0xffff_ffff) => Data::I32(min, v.iter().map(|x| (x - min) as u32).collect()),
                        _ => Data::I64(v),
                    }
                }
                Raw::B(v, lens) => texts(v, lens),
                Raw::Not => return None,
            };
            Some(Col { nulls: any.then_some(nulls), data })
        })
        .collect();
    Ok(Segment { leaves, starts, cols })
}

fn floats(v: Vec<f64>) -> Data {
    let mut dict: HashMap<u64, u8, crate::page::PageHash> = HashMap::default();
    let mut values = Box::new([0.0f64; 256]);
    let mut codes = Vec::with_capacity(v.len());
    for x in &v {
        let n = dict.len();
        let code = match dict.entry(x.to_bits() ^ x.to_bits() >> 32) {
            std::collections::hash_map::Entry::Occupied(e) if values[*e.get() as usize].to_bits() == x.to_bits() => *e.get(),
            std::collections::hash_map::Entry::Vacant(e) if n < 256 => {
                values[n] = *x;
                *e.insert(n as u8)
            }
            _ => break,
        };
        codes.push(code);
    }
    if codes.len() == v.len() {
        return Data::DictF(codes, values);
    }
    let cents: Vec<i32> = v
        .iter()
        .map_while(|x| {
            let c = (x * 100.0).round();
            (c.abs() < i32::MAX as f64 && (f64::from(c as i32) / 100.0).to_bits() == x.to_bits()).then_some(c as i32)
        })
        .collect();
    if cents.len() == v.len() {
        return Data::Cents(cents);
    }
    Data::F64(v)
}

fn texts(v: Vec<u8>, lens: Vec<u32>) -> Data {
    let mut dict: HashMap<&[u8], u8> = HashMap::new();
    let mut keys = Vec::new();
    let mut codes = Vec::with_capacity(lens.len());
    let mut at = 0;
    for len in &lens {
        let bytes = &v[at..at + *len as usize];
        at += *len as usize;
        let n = dict.len();
        let code = match dict.get(bytes) {
            Some(code) => *code,
            None if n < 256 && bytes.len() <= 24 => {
                let mut word = [0u8; 16];
                let short = bytes.len().min(16);
                word[..short].copy_from_slice(&bytes[..short]);
                keys.push((u128::from_le_bytes(word), bytes.len() as u32));
                dict.insert(bytes, n as u8);
                n as u8
            }
            None => break,
        };
        codes.push(code);
    }
    if codes.len() == lens.len() {
        return Data::DictB(codes, keys);
    }
    Data::Text(v, lens)
}
