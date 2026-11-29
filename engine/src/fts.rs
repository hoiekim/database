//! Full-text indexes.
//!
//! An inverted index: for each word, the rows that hold it. Rows are named
//! in it by small numbers given in order of indexing, so that a word's
//! rows are a rising list that packs into two or three bytes each.
//!
//! Adding a row to the list of every word in it would be hundreds of
//! writes all over a tree, and the lists of common words would be
//! rewritten for ever. So the index is built the way a log-structured
//! store is, out of parts that are written once, front to back:
//!
//! - A new or changed row is **pending**: its words are stored beside the
//!   index, in one place, and a search reads the pending rows as they are.
//! - When enough are pending they become a **segment**: a small inverted
//!   index of their own, in a tree of its own, written in key order.
//! - When four segments of about one size have gathered they are merged
//!   into one, which takes a single pass over each.
//!
//! A search looks a word up in each segment, of which there are a few per
//! size, and so a number that grows with the logarithm of the index.
//!
//! A row that is deleted or changed is only forgotten: its number no
//! longer leads to a row, and the lists that hold it are cleaned when
//! their segment is next merged, or at once when half a segment is dead.
//!
//! Merging is the larger part of what the index costs to keep, and it
//! reads nothing but segments, which never change once written. So it
//! need not be done by whoever adds the row that made it due, holding up
//! every other writer meanwhile. A writer may leave it (`Merging::Beside`)
//! to someone who merges beside the writers (`merge_beside`), from the
//! index as some commit left it, into a tree nothing refers to; and who
//! then takes the writer's place for the moment it takes to put that
//! tree where the merged segments were (`install`), if they are still
//! as they were read.
//!
//! The index's own tree holds, by the first byte of the key:
//!
//! ```text
//! 00                           the state: the next number, and the
//!                              trees of the pending rows and of each
//!                              segment
//! 01, primary key              the row's number
//! 02, number (8 bytes)         the row's primary key
//! ```
//!
//! the tree of pending rows holds each one's leading keys and words, in
//! as many parts as they need:
//!
//! ```text
//! primary key, part (2 bytes)
//! ```
//!
//! and a segment's tree holds runs of a word's rows:
//!
//! ```text
//! leading keys, word, first number     for each row: its number as the
//!                                      difference from the one before,
//!                                      then its score
//! ```
//!
//! A score is how much a row matches a word: the word's count in each
//! field times the field's weight, summed, in sixteenths.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use std::borrow::Cow;

use database_protocol::error::{DbError, ErrorCode};
use database_protocol::expr::Expr;
use database_protocol::query::{Insert, InsertSource};
use database_protocol::schema::{IndexKind, TextConfig};
use database_protocol::value::Value;

use crate::btree::{self, Cursor, Pages, PagesMut, Scan};
use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::eval::{eval, holds, Ctx, Frame, Scope};
use crate::exec::{encode_prefix, index_parts};
use crate::keys;
use crate::page::{get_varint, put_varint, PageId, NO_PAGE};
use crate::row::Row;
use crate::text;

const STATE: u8 = 0x00;
const NUMBER_OF: u8 = 0x01;
const KEY_OF: u8 = 0x02;

/// Pending rows become a segment once their words take this much room. A
/// search reads all of them, so this bounds what they add to a search.
static PENDING_BYTES: AtomicU64 = AtomicU64::new(256 * 1024);

/// Changes how much room pending rows may take before they become a
/// segment. Tests lower it to make segments of a handful of rows.
pub fn set_pending_bytes(bytes: u64) {
    PENDING_BYTES.store(bytes, Ordering::Relaxed);
}

/// Searches that met segments due to be merged, in any index: each paid
/// for every segment it read. Whoever merges beside the writers takes a
/// rise as a sign that its merges are wanted now.
static SEARCHES_BEHIND: AtomicU64 = AtomicU64::new(0);

/// How many searches have met segments due to be merged, ever.
pub fn searches_behind() -> u64 {
    SEARCHES_BEHIND.load(Ordering::Relaxed)
}

/// Segments are merged when this many of about one size have gathered.
/// More would make writing cheaper in principle, as each entry is
/// rewritten once per step of size, and searching dearer, as there are
/// more segments to look in. Eight was tried: the bulk load in `bench/`
/// was no faster for it, and searches were a little slower.
const FANOUT: usize = 4;
/// Sizes are told apart in steps of four times, from this many entries.
const LEVEL_BASE: u64 = 8192;
/// However sizes fall, there are never more segments than this.
const MAX_SEGMENTS: usize = 40;
/// A run of a word's rows is cut when it reaches this many bytes.
const RUN_BYTES: usize = 1024;
/// Words longer than this are not indexed: they are not words.
pub const MAX_TERM: usize = 64;
/// The longest leading keys an indexed row may have.
const MAX_LEAD: usize = 1024;
/// Scores are kept in sixteenths.
const SCORE_UNIT: f64 = 16.0;

fn malformed() -> Error {
    Error::corrupt("a full-text index is malformed")
}

fn tagged(tag: u8, rest: &[u8]) -> Vec<u8> {
    let mut key = Vec::with_capacity(rest.len() + 1);
    key.push(tag);
    key.extend_from_slice(rest);
    key
}

fn varint(buf: &[u8], pos: &mut usize) -> Result<u64> {
    get_varint(buf, pos).ok_or_else(malformed)
}

// ----------------------------------------------------------------- state

/// One segment: a tree of runs, for the rows numbered `low..=high`.
#[derive(Clone, Debug, PartialEq)]
struct Segment {
    root: PageId,
    low: u64,
    high: u64,
    /// Entries in its runs, dead rows' included.
    entries: u64,
    /// Rows it was written with.
    rows: u64,
    /// How many of those have since been deleted or changed.
    dead: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct State {
    next: u64,
    /// The tree of pending rows.
    pending: PageId,
    pending_rows: u64,
    pending_bytes: u64,
    /// Oldest first, so their number ranges rise.
    segments: Vec<Segment>,
}

fn load<P: Pages + ?Sized>(p: &P, root: PageId) -> Result<State> {
    let Some(value) = btree::get(p, root, &[STATE])? else {
        return Ok(State { next: 1, pending: NO_PAGE, pending_rows: 0, pending_bytes: 0, segments: Vec::new() });
    };
    let mut pos = 0;
    let next = varint(&value, &mut pos)?;
    let pending = PageId::try_from(varint(&value, &mut pos)?).map_err(|_| malformed())?;
    let pending_rows = varint(&value, &mut pos)?;
    let pending_bytes = varint(&value, &mut pos)?;
    let count = varint(&value, &mut pos)?;
    let mut segments = Vec::new();
    for _ in 0..count {
        let root = PageId::try_from(varint(&value, &mut pos)?).map_err(|_| malformed())?;
        let low = varint(&value, &mut pos)?;
        let high = low + varint(&value, &mut pos)?;
        let entries = varint(&value, &mut pos)?;
        let rows = varint(&value, &mut pos)?;
        let dead = varint(&value, &mut pos)?;
        segments.push(Segment { root, low, high, entries, rows, dead });
    }
    Ok(State { next, pending, pending_rows, pending_bytes, segments })
}

fn store<P: PagesMut>(p: &mut P, root: PageId, state: &State) -> Result<PageId> {
    let mut value = Vec::new();
    put_varint(&mut value, state.next);
    put_varint(&mut value, u64::from(state.pending));
    put_varint(&mut value, state.pending_rows);
    put_varint(&mut value, state.pending_bytes);
    put_varint(&mut value, state.segments.len() as u64);
    for s in &state.segments {
        put_varint(&mut value, u64::from(s.root));
        put_varint(&mut value, s.low);
        put_varint(&mut value, s.high - s.low);
        put_varint(&mut value, s.entries);
        put_varint(&mut value, s.rows);
        put_varint(&mut value, s.dead);
    }
    Ok(btree::put(p, root, &[STATE], &value)?.0)
}

// ----------------------------------------------------------------- words

/// What a row gives the index: the bytes of its leading keys, and each of
/// its words with a score, in order of the words. It is held as the
/// index stores it for a pending row, in one piece: nothing is made, or
/// thrown away, per word.
#[derive(Clone, Debug, PartialEq)]
pub struct Words {
    /// The length of the leading keys and the keys; the count of words;
    /// then each word: its length in a byte, its bytes, its score.
    stored: Vec<u8>,
}

impl Words {
    /// From leading keys and words, the words in rising order and each
    /// once, none longer than `MAX_TERM`.
    pub fn new<'a>(lead: &[u8], terms: impl IntoIterator<Item = (&'a [u8], u32)>) -> Words {
        let mut body = Vec::new();
        let mut count = 0;
        for (term, score) in terms {
            put_term(&mut body, term, score);
            count += 1;
        }
        Words::assemble(lead, count, &body)
    }

    fn assemble(lead: &[u8], count: u64, body: &[u8]) -> Words {
        let mut stored = Vec::with_capacity(lead.len() + body.len() + 8);
        put_varint(&mut stored, lead.len() as u64);
        stored.extend_from_slice(lead);
        put_varint(&mut stored, count);
        stored.extend_from_slice(body);
        Words { stored }
    }

    /// Words as a pending row stores them, checked to be that.
    fn from_stored(stored: &[u8]) -> Result<Words> {
        let (_, pos) = stored_lead(stored)?;
        stored_terms(stored, pos, &mut |_, _| {})?;
        Ok(Words { stored: stored.to_vec() })
    }

    pub fn lead(&self) -> &[u8] {
        stored_lead(&self.stored).map_or(&[], |(lead, _)| lead)
    }

    /// Each word and its score, in order of the words.
    pub fn terms(&self) -> impl Iterator<Item = (&[u8], u32)> {
        let (mut pos, mut left) = (self.stored.len(), 0);
        if let Ok((_, at)) = stored_lead(&self.stored) {
            pos = at;
            left = get_varint(&self.stored, &mut pos).unwrap_or(0);
        }
        let mut reading = Reading { pos, left, term: (0, 0), score: 0 };
        std::iter::from_fn(move || match reading.advance(&self.stored) {
            Ok(true) => Some((&self.stored[reading.term.0..reading.term.1], reading.score)),
            _ => None,
        })
    }
}

fn put_term(out: &mut Vec<u8>, term: &[u8], score: u32) {
    out.push(term.len() as u8);
    out.extend_from_slice(term);
    put_varint(out, u64::from(score));
}

/// The texts of an insert's rows, cut into words before the insert's turn
/// to write came: see `cut_ahead`.
pub struct Ahead {
    /// For each row: where among the row's values a text lies, how it was
    /// cut, and what it was cut into.
    rows: Vec<Vec<(usize, TextConfig, text::Cut)>>,
}

/// One row's share of an `Ahead`, with the values it was cut from.
#[derive(Clone, Copy)]
pub struct RowAhead<'a> {
    cuts: &'a [(usize, TextConfig, text::Cut)],
    values: &'a [Expr],
}

impl Ahead {
    /// What was cut of row `n` of `ins`, the insert this was made from.
    pub fn row<'a>(&'a self, ins: &'a Insert, n: usize) -> Option<RowAhead<'a>> {
        let InsertSource::Values(rows) = &ins.source else { return None };
        Some(RowAhead { cuts: self.rows.get(n)?, values: rows.get(n)? })
    }

    /// The memory it holds.
    pub fn bytes(&self) -> usize {
        self.rows.iter().flatten().map(|(_, _, cut)| cut.bytes() + 32).sum()
    }
}

impl RowAhead<'_> {
    /// The cut of `text`, if this very text was cut ahead in this way.
    /// It is found by comparing the text itself with what was cut: a
    /// row whose text is not what the insert said (a default took its
    /// place, an upsert rewrote it) finds nothing, and is cut when it is
    /// written.
    fn cut_of(&self, text: &str, config: TextConfig) -> Option<&text::Cut> {
        self.cuts.iter().find(|(place, how, _)| *how == config && matches!(self.values.get(*place), Some(Expr::Value(Value::Text(cut))) if cut == text)).map(|(_, _, cut)| cut)
    }
}

/// Cuts the texts an insert brings into words, for the full-text indexes
/// of its table as `catalog` has it. This is most of what such an insert
/// costs, and needs nothing but the texts: so whoever sends the insert
/// can do it before taking the turn to write, beside whoever has it.
///
/// Only a text given as it is, for a column an index reads as it is, is
/// cut. Whether the words are used is decided when the row is written,
/// by `RowAhead::cut_of`: a table or an index changed meanwhile only
/// means that words were cut for nothing. `None` if there is nothing to
/// cut.
pub fn cut_ahead(catalog: &Catalog, ins: &Insert) -> Option<Ahead> {
    let InsertSource::Values(rows) = &ins.source else { return None };
    let table = catalog.tables.get(ins.table.as_str())?;
    let mut wanted: Vec<(usize, TextConfig)> = Vec::new();
    for index in &table.indexes {
        let IndexKind::FullText { config, fields } = &index.def.kind else { continue };
        for field in fields {
            let Expr::Column(None, name) = &field.expr else { continue };
            let Some(place) = ins.columns.iter().position(|column| column == name) else { continue };
            if !wanted.contains(&(place, *config)) {
                wanted.push((place, *config));
            }
        }
    }
    if wanted.is_empty() {
        return None;
    }
    let cut_row = |row: &Vec<Expr>| {
        wanted
            .iter()
            .filter_map(|(place, config)| match row.get(*place) {
                Some(Expr::Value(Value::Text(text))) => Some((*place, *config, text::cut(text, *config, MAX_TERM))),
                _ => None,
            })
            .collect()
    };
    Some(Ahead { rows: rows.iter().map(cut_row).collect() })
}

/// A row's words, or `None` if the index leaves the row out: its filter
/// does, or the row has no words.
pub fn words_of(ctx: &Ctx, table: &Table, index: usize, row: &Row) -> Result<Option<Words>> {
    words_of_cut(ctx, table, index, row, None)
}

/// `words_of`, for a row whose texts may have been cut ahead.
pub fn words_of_cut(ctx: &Ctx, table: &Table, index: usize, row: &Row, ahead: Option<RowAhead>) -> Result<Option<Words>> {
    let def = &table.indexes[index].def;
    let IndexKind::FullText { config, fields } = &def.kind else { return Err(malformed()) };
    let frame = [Frame { alias: &table.name, table, row: Some(row) }];
    let scope = Scope { frames: &frame, ..Scope::default() };
    if let Some(filter) = &def.filter {
        if !holds(ctx, &scope, filter)? {
            return Ok(None);
        }
    }
    // Each field's terms, in order, and what one occurrence weighs.
    let mut cuts: Vec<(Cow<text::Cut>, f64)> = Vec::with_capacity(fields.len());
    for field in fields {
        match eval(ctx, &scope, &field.expr)? {
            Value::Null => {}
            Value::Text(text) => {
                let cut = match ahead.as_ref().and_then(|ahead| ahead.cut_of(&text, *config)) {
                    Some(cut) => Cow::Borrowed(cut),
                    None => Cow::Owned(text::cut(&text, *config, MAX_TERM)),
                };
                if !cut.is_empty() {
                    cuts.push((cut, field.weight));
                }
            }
            other => return Err(Error::Db(DbError::type_mismatch(format!("index {:?} expects text, got {}", def.name, other.type_name())))),
        }
    }
    if cuts.is_empty() {
        return Ok(None);
    }
    let lead = def.keys.iter().map(|key| eval(ctx, &scope, &key.expr)).collect::<Result<Vec<_>>>()?;
    let lead = encode_prefix(lead, &index_parts(table, index))?;
    if lead.len() > MAX_LEAD {
        return Err(Error::db(ErrorCode::KeyTooLong, format!("the leading keys of index {:?} take {} bytes, and at most {MAX_LEAD} fit", def.name, lead.len())));
    }
    // The fields' terms are each in order: so are the row's, taken from
    // them least first, a term that several fields have weighing what it
    // weighs in each, added up in the order of the fields.
    let mut body = Vec::with_capacity(cuts.iter().map(|(cut, _)| cut.bytes()).sum::<usize>() + 16);
    let mut count = 0;
    let mut heads: Vec<_> = cuts.iter().map(|(cut, weight)| (cut.iter().peekable(), *weight)).collect();
    loop {
        let mut least: Option<&[u8]> = None;
        for (terms, _) in &mut heads {
            if let Some((term, _)) = terms.peek() {
                if least.is_none_or(|least| *term < least) {
                    least = Some(term);
                }
            }
        }
        let Some(term) = least else { break };
        let mut weight = 0.0;
        for (terms, each) in &mut heads {
            if let Some((_, n)) = terms.next_if(|(other, _)| *other == term) {
                weight += *each * f64::from(n);
            }
        }
        put_term(&mut body, term, (weight * SCORE_UNIT).round().clamp(1.0, 65535.0) as u32);
        count += 1;
    }
    Ok(Some(Words::assemble(&lead, count, &body)))
}

/// The leading keys of stored words, and where the terms start.
fn stored_lead(buf: &[u8]) -> Result<(&[u8], usize)> {
    let mut pos = 0;
    let len = varint(buf, &mut pos)? as usize;
    let lead = buf.get(pos..pos + len).ok_or_else(malformed)?;
    Ok((lead, pos + len))
}

/// Calls `f` with each stored term and its score.
fn stored_terms(buf: &[u8], mut pos: usize, f: &mut dyn FnMut(&[u8], u32)) -> Result<()> {
    let count = varint(buf, &mut pos)?;
    for _ in 0..count {
        let len = usize::from(*buf.get(pos).ok_or_else(malformed)?);
        let term = buf.get(pos + 1..pos + 1 + len).ok_or_else(malformed)?;
        pos += 1 + len;
        let score = varint(buf, &mut pos)? as u32;
        f(term, score);
    }
    Ok(())
}

fn word_key(lead: &[u8], term: &[u8]) -> Vec<u8> {
    let mut key = lead.to_vec();
    keys::encode_text(&mut key, term);
    key
}

// ------------------------------------------------------------------ runs

fn decode_run(first: u64, value: &[u8], out: &mut Vec<(u64, u32)>) -> Result<()> {
    let mut pos = 0;
    let mut at = first;
    while pos < value.len() {
        at += varint(value, &mut pos)?;
        let score = varint(value, &mut pos)? as u32;
        out.push((at, score));
    }
    Ok(())
}

/// The word a run's key starts with, and the number it ends with.
fn split_run_key(key: &[u8]) -> Result<(&[u8], u64)> {
    let at = key.len().checked_sub(8).ok_or_else(malformed)?;
    Ok((&key[..at], u64::from_be_bytes(key[at..].try_into().unwrap())))
}

/// Writes words' rows as runs: one word's rows, in rising order, then
/// the next word's. One writer serves a whole segment, so that nothing
/// is allocated per word.
struct RunWriter {
    /// The word, with room after it for a run's first number.
    key: Vec<u8>,
    limit: usize,
    first: u64,
    last: u64,
    buf: Vec<u8>,
}

impl RunWriter {
    fn new() -> Self {
        RunWriter { key: Vec::new(), limit: 0, first: 0, last: 0, buf: Vec::with_capacity(RUN_BYTES + 64) }
    }

    /// Turns to another word. The one before must have been finished.
    fn word(&mut self, word: &[u8]) {
        self.key.clear();
        self.key.extend_from_slice(word);
        self.limit = RUN_BYTES.min(btree::max_value(word.len() + 8).saturating_sub(16));
    }

    fn push<P: PagesMut>(&mut self, p: &mut P, tree: &mut btree::Builder, number: u64, score: u32) -> Result<()> {
        if self.buf.is_empty() {
            self.first = number;
            self.last = number;
        }
        put_varint(&mut self.buf, number - self.last);
        put_varint(&mut self.buf, u64::from(score));
        self.last = number;
        if self.buf.len() >= self.limit {
            self.finish(p, tree)?;
        }
        Ok(())
    }

    /// Adds a whole run as another segment stored it, every row of it,
    /// without taking it apart: its bytes are copied, and only the first
    /// row's number, which a run tells from its key, is told anew from
    /// the row before. Returns how many rows the run held.
    fn append<P: PagesMut>(&mut self, p: &mut P, tree: &mut btree::Builder, first: u64, value: &[u8]) -> Result<u64> {
        // Its last row, to tell the next run's first from, and its count.
        let (mut pos, mut last, mut rows) = (0, first, 0u64);
        while pos < value.len() {
            last += varint(value, &mut pos)?;
            varint(value, &mut pos)?;
            rows += 1;
        }
        if !self.buf.is_empty() && self.buf.len() + value.len() > self.limit {
            self.finish(p, tree)?;
        }
        if self.buf.is_empty() {
            self.first = first;
            self.buf.extend_from_slice(value);
        } else {
            let mut pos = 0;
            if varint(value, &mut pos)? != 0 || first <= self.last {
                return Err(malformed());
            }
            put_varint(&mut self.buf, first - self.last);
            self.buf.extend_from_slice(&value[pos..]);
        }
        self.last = last;
        Ok(rows)
    }

    fn finish<P: PagesMut>(&mut self, p: &mut P, tree: &mut btree::Builder) -> Result<()> {
        if !self.buf.is_empty() {
            let word = self.key.len();
            self.key.extend_from_slice(&self.first.to_be_bytes());
            let pushed = tree.push(p, &self.key, &self.buf);
            self.key.truncate(word);
            self.buf.clear();
            pushed?;
        }
        Ok(())
    }
}

// --------------------------------------------------------------- pending

fn pending_key(pk: &[u8], part: u16) -> Vec<u8> {
    let mut key = Vec::with_capacity(pk.len() + 2);
    key.extend_from_slice(pk);
    key.extend_from_slice(&part.to_be_bytes());
    key
}

/// The keys of a pending row's parts in the tree of pending rows, and
/// the bytes they hold in all.
fn pending_parts<P: Pages + ?Sized>(p: &P, root: PageId, pk: &[u8]) -> Result<(Vec<Vec<u8>>, u64)> {
    let start = pending_key(pk, 0);
    let mut cursor = Cursor::new(p, root);
    cursor.seek(&start)?;
    let (mut keys, mut bytes) = (Vec::new(), 0);
    while let (Some(key), Some(value)) = (cursor.key(), cursor.value()) {
        if key.len() != start.len() || key[..key.len() - 2] != start[..start.len() - 2] {
            break;
        }
        bytes += (key.len() + value.len()) as u64;
        keys.push(key.to_vec());
        cursor.next()?;
    }
    Ok((keys, bytes))
}

/// Calls `f` with each pending row's primary key and stored words, given
/// the tree of pending rows.
fn for_each_pending<P: Pages + ?Sized>(p: &P, root: PageId, f: &mut dyn FnMut(&[u8], &[u8]) -> Result<()>) -> Result<()> {
    let mut cursor = Cursor::new(p, root);
    cursor.first()?;
    let mut pk: Vec<u8> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    let mut open = false;
    while let (Some(key), Some(value)) = (cursor.key(), cursor.value()) {
        let at = key.len().checked_sub(2).ok_or_else(malformed)?;
        if open && key[..at] != pk[..] {
            f(&pk, &buf)?;
            open = false;
        }
        if !open {
            pk.clear();
            pk.extend_from_slice(&key[..at]);
            buf.clear();
            open = true;
        }
        buf.extend_from_slice(value);
        cursor.next()?;
    }
    if open {
        f(&pk, &buf)?;
    }
    Ok(())
}

// --------------------------------------------------------------- changes

/// Who merges the segments that come due as rows are added and removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Merging {
    /// Whoever makes them due, before it goes on.
    AtOnce,
    /// Someone else, beside the writers: see `merge_beside`. Whoever
    /// makes them due only says so, and merges itself only what must not
    /// wait: a segment that is mostly dead, and the cheapest of what is
    /// due once there are more segments than a search should look in.
    Beside,
}

/// Adds a row that is not in the index.
pub fn add<P: PagesMut>(p: &mut P, root: PageId, pk: &[u8], words: &Words) -> Result<PageId> {
    Ok(add_merging(p, root, pk, words, Merging::AtOnce)?.0)
}

/// `add`, saying who merges. Returns the root, and whether segments are
/// left that are due to be merged.
pub fn add_merging<P: PagesMut>(p: &mut P, mut root: PageId, pk: &[u8], words: &Words, merging: Merging) -> Result<(PageId, bool)> {
    if pk.len() + 2 > btree::MAX_KEY {
        return Err(Error::db(ErrorCode::KeyTooLong, format!("a primary key of {} bytes is too long for a full-text index", pk.len())));
    }
    let mut state = load(p, root)?;
    let room = btree::max_value(pk.len() + 2);
    for (part, bytes) in words.stored.chunks(room).enumerate() {
        let part = u16::try_from(part).map_err(|_| Error::db(ErrorCode::OutOfRange, "a row has too many words for a full-text index"))?;
        let key = pending_key(pk, part);
        state.pending_bytes += (key.len() + bytes.len()) as u64;
        state.pending = btree::put(p, state.pending, &key, bytes)?.0;
    }
    state.pending_rows += 1;
    let mut left = false;
    if state.pending_bytes >= PENDING_BYTES.load(Ordering::Relaxed) {
        root = flush(p, root, &mut state)?;
        left = maintain(p, root, &mut state, merging)?;
    }
    Ok((store(p, root, &state)?, left))
}

/// Takes a row out of the index, if it is in it.
pub fn remove<P: PagesMut>(p: &mut P, root: PageId, pk: &[u8]) -> Result<PageId> {
    Ok(remove_merging(p, root, pk, Merging::AtOnce)?.0)
}

/// `remove`, saying who merges: see `add_merging`.
pub fn remove_merging<P: PagesMut>(p: &mut P, mut root: PageId, pk: &[u8], merging: Merging) -> Result<(PageId, bool)> {
    if root == NO_PAGE {
        return Ok((root, false));
    }
    let mut state = load(p, root)?;
    let (parts, bytes) = pending_parts(p, state.pending, pk)?;
    if !parts.is_empty() {
        for key in &parts {
            state.pending = btree::delete(p, state.pending, key)?.0;
        }
        state.pending_rows = state.pending_rows.saturating_sub(1);
        state.pending_bytes = state.pending_bytes.saturating_sub(bytes);
        return Ok((store(p, root, &state)?, false));
    }
    let Some(number) = btree::get(p, root, &tagged(NUMBER_OF, pk))? else { return Ok((root, false)) };
    let number = varint(&number, &mut 0)?;
    root = btree::delete(p, root, &tagged(NUMBER_OF, pk))?.0;
    root = btree::delete(p, root, &tagged(KEY_OF, &number.to_be_bytes()))?.0;
    // Its entries stay in their segment until that is next rewritten.
    let mut left = false;
    if let Some(segment) = state.segments.iter_mut().find(|s| s.low <= number && number <= s.high) {
        segment.dead += 1;
        if segment.dead * 2 > segment.rows {
            left = maintain(p, root, &mut state, merging)?;
        }
    }
    Ok((store(p, root, &state)?, left))
}

/// Frees the index's trees.
pub fn destroy<P: PagesMut>(p: &mut P, root: PageId) -> Result<()> {
    if root == NO_PAGE {
        return Ok(());
    }
    let state = load(p, root)?;
    for segment in state.segments {
        btree::destroy(p, segment.root, &mut |_, _| Ok(()))?;
    }
    btree::destroy(p, state.pending, &mut |_, _| Ok(()))?;
    btree::destroy(p, root, &mut |_, _| Ok(()))
}

/// Where a pending row's stored words are being read: the word it is
/// at, and what follows.
struct Reading {
    pos: usize,
    left: u64,
    term: (usize, usize),
    score: u32,
}

impl Reading {
    /// Moves to the row's next word. False when it has no more.
    fn advance(&mut self, stored: &[u8]) -> Result<bool> {
        if self.left == 0 {
            return Ok(false);
        }
        let len = usize::from(*stored.get(self.pos).ok_or_else(malformed)?);
        self.term = (self.pos + 1, self.pos + 1 + len);
        if self.term.1 > stored.len() {
            return Err(malformed());
        }
        self.pos = self.term.1;
        self.score = varint(stored, &mut self.pos)? as u32;
        self.left -= 1;
        Ok(true)
    }
}

/// Makes a segment of the pending rows.
///
/// Each row's words are stored in order, so the segment, which lists
/// every word's rows in the order of the words, is written by merging
/// the rows: for each leading key, the least word any of its rows is at,
/// then those rows, then on. Nothing is copied out per word.
fn flush<P: PagesMut>(p: &mut P, mut root: PageId, state: &mut State) -> Result<PageId> {
    let mut pks: Vec<Vec<u8>> = Vec::new();
    let mut stored: Vec<Vec<u8>> = Vec::new();
    for_each_pending(p, state.pending, &mut |pk, words| {
        pks.push(pk.to_vec());
        stored.push(words.to_vec());
        Ok(())
    })?;
    let low = state.next;
    btree::destroy(p, state.pending, &mut |_, _| Ok(()))?;
    state.pending = NO_PAGE;
    for (n, pk) in pks.iter().enumerate() {
        let number = low + n as u64;
        let mut value = Vec::new();
        put_varint(&mut value, number);
        root = btree::put(p, root, &tagged(NUMBER_OF, pk), &value)?.0;
        root = btree::put(p, root, &tagged(KEY_OF, &number.to_be_bytes()), pk)?.0;
    }
    // Where each row's leading keys lie, and its reading, set before its
    // first word.
    let mut leads: Vec<(usize, usize)> = Vec::with_capacity(stored.len());
    let mut readings: Vec<Reading> = Vec::with_capacity(stored.len());
    for words in &stored {
        let (lead, mut pos) = stored_lead(words)?;
        leads.push((pos - lead.len(), pos));
        let left = varint(words, &mut pos)?;
        readings.push(Reading { pos, left, term: (0, 0), score: 0 });
    }
    let lead_of = |row: usize| &stored[row][leads[row].0..leads[row].1];
    // The rows by leading keys, and in their own order under each.
    let mut order: Vec<usize> = (0..stored.len()).collect();
    order.sort_by(|a, b| lead_of(*a).cmp(lead_of(*b)).then(a.cmp(b)));

    let mut tree = btree::Builder::new();
    let mut writer = RunWriter::new();
    let mut entries = 0u64;
    let mut word: Vec<u8> = Vec::new();
    // The rows of one leading key that have words left, least word
    // first, and of the rows at one word the lowest first: so each
    // word's rows come out in rising order.
    let mut heap: std::collections::BinaryHeap<std::cmp::Reverse<(&[u8], usize)>> = std::collections::BinaryHeap::new();
    let mut group = 0;
    while group < order.len() {
        let lead = lead_of(order[group]);
        let end = group + order[group..].iter().take_while(|row| lead_of(**row) == lead).count();
        for &row in &order[group..end] {
            if readings[row].advance(&stored[row])? {
                let (from, to) = readings[row].term;
                heap.push(std::cmp::Reverse((&stored[row][from..to], row)));
            }
        }
        let mut current: Option<&[u8]> = None;
        while let Some(std::cmp::Reverse((term, row))) = heap.pop() {
            if current != Some(term) {
                writer.finish(p, &mut tree)?;
                word.clear();
                word.extend_from_slice(lead);
                keys::encode_text(&mut word, term);
                writer.word(&word);
                current = Some(term);
            }
            writer.push(p, &mut tree, low + row as u64, readings[row].score)?;
            entries += 1;
            if readings[row].advance(&stored[row])? {
                let (from, to) = readings[row].term;
                heap.push(std::cmp::Reverse((&stored[row][from..to], row)));
            }
        }
        writer.finish(p, &mut tree)?;
        group = end;
    }
    let tree = tree.finish(p)?;
    if !pks.is_empty() {
        state.next = low + pks.len() as u64;
        state.segments.push(Segment { root: tree, low, high: state.next - 1, entries, rows: pks.len() as u64, dead: 0 });
    }
    state.pending_rows = 0;
    state.pending_bytes = 0;
    Ok(root)
}

/// Which step of size a segment is on: each is four times the last.
fn level(segment: &Segment) -> u32 {
    (segment.entries / LEVEL_BASE).max(1).ilog2() / 2
}

/// The cheapest run of segments that is due to be merged, as places in
/// `segments`: neighbours in age, `FANOUT` of them or more, none on a
/// later step of size than the newest of them. It is the run `maintain`
/// would have merged when its newest segment was written, had nothing
/// been left for later; and of several, the one with the fewest entries,
/// so that many small segments never wait behind a few large ones.
fn due(segments: &[Segment]) -> Option<(usize, usize)> {
    let mut best: Option<(u64, usize, usize)> = None;
    for end in 0..segments.len() {
        let at = level(&segments[end]);
        let alike = segments[..=end].iter().rev().take_while(|s| level(s) <= at).count();
        if alike >= FANOUT {
            let entries = segments[end + 1 - alike..=end].iter().map(|s| s.entries).sum();
            if best.is_none_or(|(least, _, _)| entries < least) {
                best = Some((entries, end + 1 - alike, end + 1));
            }
        }
    }
    best.map(|(_, from, to)| (from, to))
}

/// Rewrites segments that are mostly dead, and merges the newest ones
/// while enough of them are of a size, or leaves that to whoever merges
/// beside the writers. Returns whether segments are left that are due.
fn maintain<P: PagesMut>(p: &mut P, root: PageId, state: &mut State, merging: Merging) -> Result<bool> {
    loop {
        if let Some(i) = state.segments.iter().position(|s| s.dead * 2 > s.rows) {
            merge(p, root, state, i, i + 1)?;
            continue;
        }
        let count = state.segments.len();
        let Some(newest) = state.segments.last() else { break };
        if merging == Merging::Beside {
            // Left to be merged beside the writers, unless that has
            // fallen so far behind that searches would pay for it.
            if count <= MAX_SEGMENTS {
                break;
            }
            let (from, to) = due(&state.segments).unwrap_or((0, count));
            merge(p, root, state, from, to)?;
            continue;
        }
        let at = level(newest);
        let alike = state.segments.iter().rev().take_while(|s| level(s) <= at).count();
        if alike >= FANOUT {
            merge(p, root, state, count - alike, count)?;
        } else if count > MAX_SEGMENTS {
            merge(p, root, state, 0, count)?;
        } else {
            break;
        }
    }
    Ok(merging == Merging::Beside && due(&state.segments).is_some())
}

/// Merges the segments `from..to`, which are neighbours in age, into one
/// without their dead rows.
fn merge<P: PagesMut>(p: &mut P, root: PageId, state: &mut State, from: usize, to: usize) -> Result<()> {
    let merged = merged_of(p, root, &state.segments[from..to], &|| false)?.ok_or_else(malformed)?;
    // A segment's tree was built in one pass and is as deep everywhere:
    // its pages are found, to be freed, without reading its leaves again.
    let mut pages = Vec::new();
    for segment in &state.segments[from..to] {
        btree::page_ids(p, segment.root, &mut pages)?;
    }
    for id in pages {
        p.free(id);
    }
    state.segments.splice(from..to, merged);
    Ok(())
}

/// Writes one segment that holds what `segments` hold, which are
/// neighbours in age, without their dead rows: `None` inside if no row
/// of theirs is left. The index is read as `root` has it; the segments
/// themselves are left as they are. Gives up, with `None`, once
/// `give_up` says so: what it wrote is then the caller's to drop.
fn merged_of<P: PagesMut>(p: &mut P, root: PageId, segments: &[Segment], give_up: &dyn Fn() -> bool) -> Result<Option<Option<Segment>>> {
    let (low, high) = (segments[0].low, segments[segments.len() - 1].high);
    // With no row of theirs dead, as when rows are only ever added, the
    // runs are joined as they are. Otherwise each row is looked at:
    // which numbers in their range still lead to a row.
    let whole = segments.iter().all(|s| s.dead == 0);
    let mut live: Vec<u64> = Vec::new();
    let mut rows: u64 = segments.iter().map(|s| s.rows).sum();
    if !whole {
        live = vec![0u64; ((high - low) / 64 + 1) as usize];
        rows = 0;
        let mut cursor = Cursor::new(p, root);
        cursor.seek(&tagged(KEY_OF, &low.to_be_bytes()))?;
        while let Some(key) = cursor.key() {
            if key[0] != KEY_OF || key.len() != 9 {
                break;
            }
            let number = u64::from_be_bytes(key[1..].try_into().unwrap());
            if number > high {
                break;
            }
            live[((number - low) / 64) as usize] |= 1 << ((number - low) % 64);
            rows += 1;
            cursor.next()?;
        }
    }
    let mut scans: Vec<Scan> = segments.iter().map(|s| Scan::new(s.root)).collect();
    for scan in &mut scans {
        scan.first(p)?;
    }
    let mut tree = btree::Builder::new();
    let mut writer = RunWriter::new();
    let mut entries = 0u64;
    let mut word: Vec<u8> = Vec::new();
    let mut run: Vec<(u64, u32)> = Vec::new();
    let mut words = 0u32;
    loop {
        words += 1;
        if words.is_multiple_of(256) && give_up() {
            return Ok(None);
        }
        // The least word any segment has left.
        let mut any = false;
        for scan in &scans {
            if let Some(key) = scan.key() {
                let (w, _) = split_run_key(key)?;
                if !any || w < word.as_slice() {
                    word.clear();
                    word.extend_from_slice(w);
                    any = true;
                }
            }
        }
        if !any {
            break;
        }
        // Its rows from each segment in turn: older segments hold lower
        // numbers, so the whole list rises.
        writer.word(&word);
        for scan in &mut scans {
            loop {
                match (scan.key(), scan.value()) {
                    (Some(key), Some(value)) if key.len() == word.len() + 8 && key.starts_with(&word) => {
                        let first = split_run_key(key)?.1;
                        if whole {
                            entries += writer.append(p, &mut tree, first, value)?;
                        } else {
                            run.clear();
                            decode_run(first, value, &mut run)?;
                            for (number, score) in &run {
                                let n = number.checked_sub(low).filter(|_| *number <= high).ok_or_else(malformed)?;
                                if live[(n / 64) as usize] & (1 << (n % 64)) != 0 {
                                    writer.push(p, &mut tree, *number, *score)?;
                                    entries += 1;
                                }
                            }
                        }
                    }
                    _ => break,
                }
                scan.next(p)?;
            }
        }
        writer.finish(p, &mut tree)?;
    }
    drop(scans);
    let tree = tree.finish(p)?;
    Ok(Some((rows > 0).then_some(Segment { root: tree, low, high, entries, rows, dead: 0 })))
}

// ------------------------------------------------- merging beside writers

/// Segments merged beside the writers, to be put in their place.
pub struct Merged {
    /// The segments, as the index had them when they were read.
    of: Vec<Segment>,
    /// What they become: nothing, if no row of theirs was left.
    into: Option<Segment>,
    /// Every page of their trees, to free when they are replaced.
    pages: Vec<PageId>,
}

impl Merged {
    /// How many segments were merged, and the entries they held.
    pub fn size(&self) -> (usize, u64) {
        (self.of.len(), self.of.iter().map(|s| s.entries).sum())
    }
}

/// Merges the cheapest run of segments that is due in the index as
/// `root` has it, writing the merged tree through `p`: pages nothing
/// refers to until `install` puts them in place. The index itself is
/// only read. `None` if nothing is due, or if `give_up` said to stop:
/// what `p` was made to write is then of no use.
pub fn merge_beside<P: PagesMut>(p: &mut P, root: PageId, give_up: &dyn Fn() -> bool) -> Result<Option<Merged>> {
    if root == NO_PAGE {
        return Ok(None);
    }
    let state = load(p, root)?;
    let Some((from, to)) = due(&state.segments) else { return Ok(None) };
    let of = state.segments[from..to].to_vec();
    let Some(into) = merged_of(p, root, &of, give_up)? else { return Ok(None) };
    let mut pages = Vec::new();
    for segment in &of {
        btree::page_ids(p, segment.root, &mut pages)?;
    }
    Ok(Some(Merged { of, into, pages }))
}

/// Puts a merge made beside the writers in the place of the segments it
/// read, in the index as `root` has it now, and returns the index's new
/// root. `None`, with nothing changed, if those segments are no longer
/// as they were read: the merge is then to be dropped.
///
/// What is compared is each segment's tree, its range of numbers and
/// its count of dead rows. A segment's tree is never changed, only
/// replaced, and its pages are not given out again while the merge
/// holds the version it read: so the same tree is the same entries. And
/// a row of a segment cannot die without the segment's count of dead
/// rows rising. Equal on all three, the segments hold exactly the rows
/// the merge kept and the rows it left out, whatever else was added to
/// the index, or merged in it, meanwhile.
pub fn install<P: PagesMut>(p: &mut P, root: PageId, merged: &Merged) -> Result<Option<PageId>> {
    if root == NO_PAGE {
        return Ok(None);
    }
    let mut state = load(p, root)?;
    let Some(at) = state.segments.windows(merged.of.len()).position(|now| now == merged.of) else { return Ok(None) };
    for id in &merged.pages {
        p.free(*id);
    }
    state.segments.splice(at..at + merged.of.len(), merged.into.clone());
    store(p, root, &state).map(Some)
}

// ---------------------------------------------------------------- search

/// The rows whose indexed text holds every word of `query`, each with
/// its rank, in primary key order.
pub fn search(ctx: &Ctx, table: &Table, index: usize, lead: &[u8], query: &str, match_prefix: bool) -> Result<Vec<(Vec<u8>, f64)>> {
    let IndexKind::FullText { config, .. } = &table.indexes[index].def.kind else { return Err(malformed()) };
    let wanted = text::query_terms(query, *config);
    let root = table.index_roots[index];
    if wanted.is_empty() || root == NO_PAGE {
        return Ok(Vec::new());
    }
    let state = load(ctx.pages, root)?;
    if due(&state.segments).is_some() {
        SEARCHES_BEHIND.fetch_add(1, Ordering::Relaxed);
    }
    // Indexed rows: each word's lists, narrowed word by word.
    let mut matched: Option<HashMap<u64, u32>> = None;
    let mut run: Vec<(u64, u32)> = Vec::new();
    for term in &wanted {
        let mut start = lead.to_vec();
        if match_prefix {
            keys::encode_text_prefix(&mut start, term);
        } else {
            keys::encode(&mut start, &Value::Text(term.clone()), false);
        }
        let mut found: HashMap<u64, u32> = HashMap::new();
        let mut steps = 0u32;
        for segment in &state.segments {
            let mut cursor = Cursor::new(ctx.pages, segment.root);
            cursor.seek(&start)?;
            while let (Some(key), Some(value)) = (cursor.key(), cursor.value()) {
                if !key.starts_with(&start) {
                    break;
                }
                run.clear();
                decode_run(split_run_key(key)?.1, value, &mut run)?;
                for (number, score) in &run {
                    if matched.as_ref().is_none_or(|m| m.contains_key(number)) {
                        *found.entry(*number).or_insert(0) += score;
                    }
                }
                steps += 1;
                if steps % 64 == 0 {
                    ctx.check_deadline()?;
                }
                cursor.next()?;
            }
        }
        if let Some(previous) = &matched {
            for (number, score) in &mut found {
                *score += previous[number];
            }
        }
        matched = Some(found);
    }
    let mut numbers: Vec<(u64, u32)> = matched.unwrap_or_default().into_iter().collect();
    numbers.sort_unstable();
    let mut out: Vec<(Vec<u8>, f64)> = Vec::with_capacity(numbers.len());
    for (n, (number, score)) in numbers.into_iter().enumerate() {
        if n % 256 == 255 {
            ctx.check_deadline()?;
        }
        // A number that leads nowhere is a row since deleted or changed.
        if let Some(pk) = btree::get(ctx.pages, root, &tagged(KEY_OF, &number.to_be_bytes()))? {
            out.push((pk, f64::from(score) / SCORE_UNIT));
        }
    }
    // Pending rows: their stored words, read as they are.
    if state.pending_rows > 0 {
        let mut scores = vec![0u32; wanted.len()];
        for_each_pending(ctx.pages, state.pending, &mut |pk, stored| {
            let (stored_lead, pos) = stored_lead(stored)?;
            if stored_lead != lead {
                return Ok(());
            }
            scores.iter_mut().for_each(|s| *s = 0);
            stored_terms(stored, pos, &mut |term, score| {
                for (wanted, sum) in wanted.iter().zip(&mut scores) {
                    let hit = if match_prefix { term.starts_with(wanted.as_bytes()) } else { term == wanted.as_bytes() };
                    if hit {
                        *sum += score;
                    }
                }
            })?;
            if scores.iter().all(|s| *s > 0) {
                out.push((pk.to_vec(), f64::from(scores.iter().sum::<u32>()) / SCORE_UNIT));
            }
            Ok(())
        })?;
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

// ----------------------------------------------------------------- check

/// A row's score for a word in a segment, if the segment lists it.
fn listed<P: Pages + ?Sized>(p: &P, segment: &Segment, word: &[u8], number: u64) -> Result<Option<u32>> {
    let mut key = word.to_vec();
    key.extend_from_slice(&number.to_be_bytes());
    let mut cursor = Cursor::new(p, segment.root);
    cursor.seek_back(&key, true)?;
    let mut run = Vec::new();
    match (cursor.key(), cursor.value()) {
        (Some(k), Some(value)) if k.len() == key.len() && k.starts_with(word) => decode_run(split_run_key(k)?.1, value, &mut run)?,
        _ => return Ok(None),
    }
    Ok(run.iter().find(|(n, _)| *n == number).map(|(_, score)| *score))
}

/// Checks the index against its table, and calls `on_page` with every
/// page of its trees.
pub fn verify(ctx: &Ctx, table: &Table, index: usize, on_page: &mut dyn FnMut(PageId) -> Result<()>) -> Result<()> {
    let root = table.index_roots[index];
    let name = &table.indexes[index].def.name;
    let wrong = |what: &str| Error::corrupt(format!("full-text index {name:?}: {what}"));
    let state = load(ctx.pages, root)?;
    // Its own tree: numbers and keys lead to each other.
    let (mut pending, mut numbered, mut keyed) = (0u64, 0u64, 0u64);
    btree::walk(ctx.pages, root, on_page, &mut |key, value| {
        match key[0] {
            STATE => {}
            NUMBER_OF => {
                numbered += 1;
                let number = varint(value, &mut 0)?;
                if number >= state.next || btree::get(ctx.pages, root, &tagged(KEY_OF, &number.to_be_bytes()))?.as_deref() != Some(&key[1..]) {
                    return Err(wrong("a row's number does not lead back to it"));
                }
            }
            KEY_OF => keyed += 1,
            _ => return Err(wrong("its tree holds an entry of no known kind")),
        }
        Ok(())
    })?;
    btree::walk(ctx.pages, state.pending, on_page, &mut |key, _| {
        if key.ends_with(&[0, 0]) {
            pending += 1;
        }
        Ok(())
    })?;
    if pending != state.pending_rows || numbered != keyed {
        return Err(wrong("its counts do not add up"));
    }
    // Its segments: rising lists, each inside its segment's numbers.
    let mut above = 0u64;
    for segment in &state.segments {
        if segment.low <= above || segment.high < segment.low || segment.high >= state.next {
            return Err(wrong("its segments' numbers are out of order"));
        }
        above = segment.high;
        let mut entries = 0u64;
        let mut last: Option<(Vec<u8>, u64)> = None;
        let mut run = Vec::new();
        btree::walk(ctx.pages, segment.root, on_page, &mut |key, value| {
            let (word, first) = split_run_key(key)?;
            run.clear();
            decode_run(first, value, &mut run)?;
            for (n, (number, _)) in run.iter().enumerate() {
                let rising = match &last {
                    Some((w, before)) if w.as_slice() == word => *number > *before,
                    _ => true,
                };
                if !rising || (n == 0 && *number != first) || *number < segment.low || *number > segment.high {
                    return Err(wrong("a word's rows are out of order or outside their segment"));
                }
                last = Some((word.to_vec(), *number));
            }
            entries += run.len() as u64;
            Ok(())
        })?;
        if entries != segment.entries {
            return Err(wrong("a segment miscounts its entries"));
        }
    }
    // Every row with words is in it once, with exactly those words.
    let mut held = 0u64;
    let mut rows = Cursor::new(ctx.pages, table.root);
    rows.first()?;
    while let (Some(pk), Some(value)) = (rows.key(), rows.value()) {
        let words = words_of(ctx, table, index, &Row::parse(value.to_vec())?)?;
        let (parts, _) = pending_parts(ctx.pages, state.pending, pk)?;
        let number = btree::get(ctx.pages, root, &tagged(NUMBER_OF, pk))?;
        match (words, parts.is_empty(), number) {
            (None, true, None) => {}
            (Some(words), false, None) => {
                held += 1;
                let mut stored = Vec::new();
                for key in &parts {
                    stored.extend(btree::get(ctx.pages, state.pending, key)?.ok_or_else(malformed)?);
                }
                if Words::from_stored(&stored)? != words {
                    return Err(wrong("a pending row's words are not its row's"));
                }
            }
            (Some(words), true, Some(number)) => {
                held += 1;
                let number = varint(&number, &mut 0)?;
                let segment = state.segments.iter().find(|s| s.low <= number && number <= s.high).ok_or_else(|| wrong("a row's number is in no segment"))?;
                for (term, score) in words.terms() {
                    if listed(ctx.pages, segment, &word_key(words.lead(), term), number)? != Some(score) {
                        return Err(wrong("a word of a row is not listed for it"));
                    }
                }
            }
            _ => return Err(wrong("it disagrees with a row of its table")),
        }
        rows.next()?;
    }
    if held != pending + numbered {
        return Err(wrong("it holds rows that are not in the table"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::btree::tests::MemPages;
    use crate::vfs::Rng;
    use std::collections::BTreeMap;

    fn words(lead: u8, terms: &[(&str, u32)]) -> Words {
        let mut terms: Vec<(&str, u32)> = terms.to_vec();
        terms.sort();
        Words::new(&[lead], terms.iter().map(|(term, score)| (term.as_bytes(), *score)))
    }

    /// The rows listed for a word, read the way a search reads them.
    fn rows_with(p: &MemPages, root: PageId, lead: u8, term: &str) -> Vec<(Vec<u8>, u32)> {
        let state = load(p, root).unwrap();
        let start = word_key(&[lead], term.as_bytes());
        let mut out = Vec::new();
        for segment in &state.segments {
            let mut cursor = Cursor::new(p, segment.root);
            cursor.seek(&start).unwrap();
            while let (Some(key), Some(value)) = (cursor.key(), cursor.value()) {
                if !key.starts_with(&start) {
                    break;
                }
                let mut run = Vec::new();
                decode_run(split_run_key(key).unwrap().1, value, &mut run).unwrap();
                for (number, score) in run {
                    if let Some(pk) = btree::get(p, root, &tagged(KEY_OF, &number.to_be_bytes())).unwrap() {
                        out.push((pk, score));
                    }
                }
                cursor.next().unwrap();
            }
        }
        for_each_pending(p, state.pending, &mut |pk, stored| {
            let w = Words::from_stored(stored)?;
            if w.lead() == [lead] {
                if let Some((_, score)) = w.terms().find(|(t, _)| *t == term.as_bytes()) {
                    out.push((pk.to_vec(), score));
                }
            }
            Ok(())
        })
        .unwrap();
        out.sort();
        out
    }

    #[test]
    fn rows_are_found_while_pending_and_after_they_are_merged() {
        let mut p = MemPages::new();
        let mut root = NO_PAGE;
        root = add(&mut p, root, b"a", &words(1, &[("red", 16), ("fox", 32)])).unwrap();
        root = add(&mut p, root, b"b", &words(1, &[("red", 48)])).unwrap();
        root = add(&mut p, root, b"c", &words(2, &[("red", 16)])).unwrap();
        assert_eq!(rows_with(&p, root, 1, "red"), [(b"a".to_vec(), 16), (b"b".to_vec(), 48)]);
        let mut state = load(&p, root).unwrap();
        assert_eq!((state.pending_rows, state.segments.len()), (3, 0));
        root = flush(&mut p, root, &mut state).unwrap();
        root = store(&mut p, root, &state).unwrap();
        assert_eq!((state.pending_rows, state.pending_bytes, state.segments.len(), state.next), (0, 0, 1, 4));
        assert_eq!(rows_with(&p, root, 1, "red"), [(b"a".to_vec(), 16), (b"b".to_vec(), 48)]);
        assert_eq!(rows_with(&p, root, 2, "red"), [(b"c".to_vec(), 16)]);
        assert_eq!(rows_with(&p, root, 1, "fox"), [(b"a".to_vec(), 32)]);
        // A removed row is no longer found, pending or merged.
        root = remove(&mut p, root, b"a").unwrap();
        root = add(&mut p, root, b"d", &words(1, &[("red", 16)])).unwrap();
        root = remove(&mut p, root, b"d").unwrap();
        assert_eq!(rows_with(&p, root, 1, "red"), [(b"b".to_vec(), 48)]);
        assert!(rows_with(&p, root, 1, "fox").is_empty());
        destroy(&mut p, root).unwrap();
        assert!(p.pages.is_empty(), "{} pages leaked", p.pages.len());
    }

    /// A size of segments, for as long as this is held: the size at
    /// which pending rows become a segment is one for the whole process,
    /// and the tests whose counts of segments rest on it must not undo
    /// each other's.
    pub(crate) struct SmallSegments(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    fn small_segments() -> SmallSegments {
        segments_of(600)
    }

    /// Segments of the size the index makes outside tests, for as long as
    /// this is held: for a test whose counts of segments rest on it.
    fn default_segments() -> SmallSegments {
        segments_of(256 * 1024)
    }

    pub(crate) fn segments_of(bytes: u64) -> SmallSegments {
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let held = ONE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        set_pending_bytes(bytes);
        SmallSegments(held)
    }

    impl Drop for SmallSegments {
        fn drop(&mut self) {
            set_pending_bytes(256 * 1024);
        }
    }

    /// Adds rows of a few words each until `segments` segments have been
    /// written and none merged, as a writer does that leaves merging to
    /// someone else. Returns the root.
    fn pile(p: &mut MemPages, mut root: PageId, model: &mut BTreeMap<Vec<u8>, Words>, from: u32, segments: usize) -> PageId {
        let vocabulary: Vec<String> = (0..40).map(|i| format!("w{i}")).collect();
        let mut n = from;
        while load(p, root).unwrap().segments.len() < segments {
            let pk = format!("row{n:06}").into_bytes();
            let mut terms: Vec<(&str, u32)> = (0..8).map(|i| (vocabulary[((n * 7 + i * 3) % 40) as usize].as_str(), 1 + n % 5)).collect();
            terms.sort();
            terms.dedup_by(|a, b| a.0 == b.0);
            let w = words((n % 2) as u8, &terms);
            let (next, _) = add_merging(p, root, &pk, &w, Merging::Beside).unwrap();
            root = next;
            model.insert(pk, w);
            n += 1;
        }
        root
    }

    fn check_against(p: &MemPages, root: PageId, model: &BTreeMap<Vec<u8>, Words>) {
        for lead in 0..2u8 {
            for term in ["w0", "w7", "w13", "w39"] {
                let mut expected: Vec<(Vec<u8>, u32)> = model
                    .iter()
                    .filter(|(_, w)| w.lead() == [lead])
                    .filter_map(|(pk, w)| w.terms().find(|(t, _)| *t == term.as_bytes()).map(|(_, s)| (pk.clone(), s)))
                    .collect();
                expected.sort();
                assert_eq!(rows_with(p, root, lead, term), expected, "{lead} {term}");
            }
        }
    }

    #[test]
    fn segments_left_to_be_merged_beside_are_merged_and_put_in_place() {
        let _small = small_segments();
        let mut p = MemPages::new();
        let mut model = BTreeMap::new();
        // A writer that leaves merging to someone else lets segments
        // gather, and says that some are due.
        let mut root = pile(&mut p, NO_PAGE, &mut model, 0, FANOUT - 1);
        assert!(merge_beside(&mut p, root, &|| false).unwrap().is_none(), "nothing is due yet");
        root = pile(&mut p, root, &mut model, 1000, FANOUT + 2);
        p.commit();
        let before = load(&p, root).unwrap();
        assert!(due(&before.segments).is_some());

        // The merge reads the index as it is and changes nothing of it.
        let merged = merge_beside(&mut p, root, &|| false).unwrap().expect("segments are due");
        assert!(merged.size().0 >= FANOUT);
        assert_eq!(load(&p, root).unwrap(), before);
        check_against(&p, root, &model);

        // Meanwhile rows are added, and segments written after the ones
        // that were merged: the merge still fits.
        root = pile(&mut p, root, &mut model, 2000, before.segments.len() + 2);
        root = install(&mut p, root, &merged).unwrap().expect("the merged segments are as they were");
        let after = load(&p, root).unwrap();
        assert_eq!(after.segments.len(), before.segments.len() + 2 - merged.size().0 + 1);
        assert!(after.segments.windows(2).all(|pair| pair[0].high < pair[1].low), "numbers still rise from segment to segment");
        check_against(&p, root, &model);
        // It cannot be put in place twice.
        assert!(install(&mut p, root, &merged).unwrap().is_none());

        // Everything is merged in the end, and every page accounted for.
        p.commit();
        while let Some(merged) = merge_beside(&mut p, root, &|| false).unwrap() {
            root = install(&mut p, root, &merged).unwrap().unwrap();
            p.commit();
        }
        assert!(due(&load(&p, root).unwrap().segments).is_none());
        check_against(&p, root, &model);
        destroy(&mut p, root).unwrap();
        assert!(p.pages.is_empty(), "{} pages leaked", p.pages.len());
    }

    #[test]
    fn a_merge_whose_rows_died_meanwhile_is_dropped() {
        let _small = small_segments();
        let mut p = MemPages::new();
        let mut model = BTreeMap::new();
        let mut root = pile(&mut p, NO_PAGE, &mut model, 0, FANOUT + 1);
        p.commit();
        // A row of a segment dies before the merge is made: the merge
        // leaves it out.
        let first = model.keys().next().unwrap().clone();
        root = remove_merging(&mut p, root, &first, Merging::Beside).unwrap().0;
        model.remove(&first);
        let merged = merge_beside(&mut p, root, &|| false).unwrap().expect("segments are due");
        let built: Vec<PageId> = merged.into.iter().map(|s| s.root).collect();
        // Another dies after: what was merged still lists it, and is of
        // no use.
        let second = model.keys().next().unwrap().clone();
        root = remove_merging(&mut p, root, &second, Merging::Beside).unwrap().0;
        model.remove(&second);
        assert!(install(&mut p, root, &merged).unwrap().is_none());
        check_against(&p, root, &model);
        // Made again, it fits, and neither row is found.
        for tree in built {
            btree::destroy(&mut p, tree, &mut |_, _| Ok(())).unwrap();
        }
        let merged = merge_beside(&mut p, root, &|| false).unwrap().expect("segments are still due");
        root = install(&mut p, root, &merged).unwrap().expect("nothing died meanwhile");
        check_against(&p, root, &model);
        let state = load(&p, root).unwrap();
        assert!(state.segments.iter().all(|s| s.dead == 0 || s.high >= merged.of[merged.of.len() - 1].high));
        // A merge given up on leaves the index as it was.
        root = pile(&mut p, root, &mut model, 5000, state.segments.len() + FANOUT);
        assert!(merge_beside(&mut p, root, &|| true).unwrap().is_none() || load(&p, root).unwrap().segments.len() >= FANOUT);
        check_against(&p, root, &model);
    }

    #[test]
    fn a_writer_that_leaves_merging_still_keeps_segments_few() {
        let _small = small_segments();
        let mut p = MemPages::new();
        let mut model = BTreeMap::new();
        let mut root = NO_PAGE;
        let mut most = 0;
        // Nobody merges beside this writer: it merges the cheapest run
        // itself once there are more segments than a search should meet.
        for round in 0..40u32 {
            let now = load(&p, root).map(|s| s.segments.len()).unwrap_or(0);
            root = pile(&mut p, root, &mut model, round * 1000, now + 1);
            p.commit();
            most = most.max(load(&p, root).unwrap().segments.len());
        }
        for round in 40..400u32 {
            let pk = format!("more{round:06}").into_bytes();
            let w = words(0, &[("w0", 1), ("w1", 2), ("w2", 3), ("w3", 4), ("w4", 5), ("w5", 6), ("w6", 7), ("w7", 8)]);
            root = add_merging(&mut p, root, &pk, &w, Merging::Beside).unwrap().0;
            model.insert(pk, w);
            p.commit();
            most = most.max(load(&p, root).unwrap().segments.len());
        }
        assert!(most > FANOUT * 2, "segments gathered ({most} at most)");
        assert!(most <= MAX_SEGMENTS + 1, "but not without end ({most} at most)");
        check_against(&p, root, &model);
        destroy(&mut p, root).unwrap();
        assert!(p.pages.is_empty(), "{} pages leaked", p.pages.len());
    }

    #[test]
    fn many_rows_keep_few_segments_and_lose_their_dead() {
        let _size = default_segments();
        let mut rng = Rng::new(7);
        let mut p = MemPages::new();
        let mut root = NO_PAGE;
        let vocabulary: Vec<String> = (0..300).map(|i| format!("w{i}")).collect();
        let mut model: BTreeMap<Vec<u8>, Words> = BTreeMap::new();
        let mut most_segments = 0;
        for step in 0..6000u32 {
            let pk = format!("row{:04}", rng.below(1500)).into_bytes();
            if model.remove(&pk).is_some() {
                root = remove(&mut p, root, &pk).unwrap();
            }
            if rng.below(4) > 0 {
                let mut terms: Vec<(String, u32)> = Vec::new();
                for _ in 0..60 {
                    let term = &vocabulary[rng.below(vocabulary.len() as u64) as usize];
                    if !terms.iter().any(|(t, _)| t == term) {
                        terms.push((term.clone(), 1 + rng.below(40) as u32));
                    }
                }
                terms.sort();
                let w = Words::new(&[(step % 2) as u8], terms.iter().map(|(term, score)| (term.as_bytes(), *score)));
                root = add(&mut p, root, &pk, &w).unwrap();
                model.insert(pk, w);
            }
            p.commit();
            most_segments = most_segments.max(load(&p, root).unwrap().segments.len());
        }
        let state = load(&p, root).unwrap();
        assert!(state.segments.len() >= 2 && most_segments <= 12, "{} segments now, {most_segments} at most", state.segments.len());
        // No segment is mostly dead, and together they hold little more
        // than the rows that are left.
        assert!(state.segments.iter().all(|s| s.dead * 2 <= s.rows));
        let live: u64 = model.values().map(|w| w.terms().count() as u64).sum();
        let held: u64 = state.segments.iter().map(|s| s.entries).sum();
        assert!(held <= live * 2, "{held} entries held for {live} live");
        for lead in 0..2u8 {
            for term in ["w0", "w7", "w299"] {
                let mut expected: Vec<(Vec<u8>, u32)> = model
                    .iter()
                    .filter(|(_, w)| w.lead() == [lead])
                    .filter_map(|(pk, w)| w.terms().find(|(t, _)| *t == term.as_bytes()).map(|(_, s)| (pk.clone(), s)))
                    .collect();
                expected.sort();
                assert_eq!(rows_with(&p, root, lead, term), expected, "{lead} {term}");
            }
        }
        // Everything is given back.
        let pks: Vec<Vec<u8>> = model.keys().cloned().collect();
        for pk in pks {
            root = remove(&mut p, root, &pk).unwrap();
        }
        let state = load(&p, root).unwrap();
        assert_eq!(state.segments.iter().map(|s| s.rows - s.dead).sum::<u64>(), 0);
        destroy(&mut p, root).unwrap();
        assert!(p.pages.is_empty(), "{} pages leaked", p.pages.len());
    }
}
