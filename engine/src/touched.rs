//! What a transaction touched: the keys it read, and the keys it wrote.
//!
//! A fork runs on the version it began on, beside commits it does not
//! see. Whether those commits changed anything it read is asked here, by
//! key: of each tree the fork read, which keys and which ranges of keys;
//! of each commit, which keys of which trees it put or removed. If no
//! key a commit wrote lies in what the fork read, the fork would have
//! read the same after that commit, and so have answered and written the
//! same (see "Transactions" in `docs/DESIGN.md`).
//!
//! A tree is named by its table's number and its place in the table:
//! the rows, or one of the indexes. Those names hold for as long as the
//! schema does, and a commit that changes the schema is not described
//! by keys at all (see `Database::clear_since`).
//!
//! A range is recorded as it was read, not as it was asked for: a scan
//! that stopped at its limit read up to the last key it was given, and
//! a key beyond that is no conflict. A range that was read to its end
//! and held nothing is recorded whole, which is what makes a row that
//! appears in it later (a phantom) a conflict.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

/// A tree: its table's number, and which of the table's trees it is.
pub type Tree = (u32, u32);

/// The tree of a table's rows.
pub const ROWS: u32 = 0;

/// The tree of a table's index, by the index's place in the definition.
pub fn index(i: usize) -> u32 {
    i as u32 + 1
}

/// The most ranges a transaction's reads are kept as, and the most
/// bytes of keys. One that read more is not asked about by key.
const MOST_SPANS: usize = 4096;
const MOST_BYTES: usize = 256 * 1024;

/// Where a key lies in the buffer that holds the keys of what was read.
#[derive(Clone, Copy, Debug)]
struct At {
    from: u32,
    len: u32,
}

impl At {
    fn of(self, buf: &[u8]) -> &[u8] {
        &buf[self.from as usize..][..self.len as usize]
    }
}

/// Where a range that was read ends.
#[derive(Clone, Copy, Debug)]
enum End {
    /// Before this key.
    Before(At),
    /// With this key, which is the last in it.
    Through(At),
    /// At the tree's own end.
    Tree,
}

/// Keys of one tree that were read: from `lo`, which the empty key
/// stands for where the tree's start is meant (no key is less).
#[derive(Clone, Copy, Debug)]
struct Span {
    tree: Tree,
    lo: At,
    end: End,
}

/// The ranges a transaction read, their keys one after another in one
/// buffer: a read is noted without anything being allocated for it.
#[derive(Default)]
struct Kept {
    spans: Vec<Span>,
    keys: Vec<u8>,
}

impl Kept {
    fn put(&mut self, key: &[u8]) -> At {
        let at = At { from: self.keys.len() as u32, len: key.len() as u32 };
        self.keys.extend_from_slice(key);
        at
    }

    /// Whether `key` lies before the end of a range.
    fn before(&self, key: &[u8], end: End) -> bool {
        match end {
            End::Before(hi) => key < hi.of(&self.keys),
            End::Through(last) => key <= last.of(&self.keys),
            End::Tree => true,
        }
    }

    /// Whether one range ends after another does. A range that ends
    /// with a key ends just after one that ends before the same key.
    fn ends_later(&self, a: End, b: End) -> bool {
        let rank = |end: End| match end {
            End::Before(hi) => Some((hi.of(&self.keys), false)),
            End::Through(last) => Some((last.of(&self.keys), true)),
            End::Tree => None,
        };
        match (rank(a), rank(b)) {
            (_, None) => false,
            (None, Some(_)) => true,
            (Some(a), Some(b)) => a > b,
        }
    }
}

/// What a transaction's statements read, as they read it.
///
/// One statement reads at a time. The lock is there so that a
/// transaction can be held by reference across a wait, as its `Tape`
/// is, and is never waited for.
#[derive(Default)]
pub struct Reads {
    kept: Mutex<Kept>,
    /// Set once more was read than is kept.
    over: AtomicBool,
}

/// Room for the reads of a transaction of a few statements, taken at
/// its first.
const ROOM_SPANS: usize = 16;
const ROOM_KEYS: usize = 512;

impl Reads {
    /// Notes one range, whose keys `span` puts in the buffer.
    fn note(&self, span: impl FnOnce(&mut Kept) -> Span) {
        if self.over.load(Relaxed) {
            return;
        }
        let mut kept = self.kept.lock().unwrap();
        if kept.spans.len() >= MOST_SPANS || kept.keys.len() > MOST_BYTES {
            self.over.store(true, Relaxed);
            *kept = Kept::default();
            return;
        }
        if kept.spans.capacity() == 0 {
            kept.spans.reserve(ROOM_SPANS);
            kept.keys.reserve(ROOM_KEYS);
        }
        let span = span(&mut kept);
        kept.spans.push(span);
    }

    /// One key was looked up, whether or not it was there.
    pub fn key(&self, tree: Tree, key: &[u8]) {
        // Its start and its end are the one key, kept once.
        self.note(|kept| {
            let at = kept.put(key);
            Span { tree, lo: at, end: End::Through(at) }
        });
    }

    /// Every key from `lo` up to but not including `hi` was read; `None`
    /// is the tree's own end.
    pub fn range(&self, tree: Tree, lo: Option<&[u8]>, hi: Option<&[u8]>) {
        self.note(|kept| Span { tree, lo: kept.put(lo.unwrap_or(&[])), end: hi.map_or(End::Tree, |hi| End::Before(kept.put(hi))) });
    }

    /// Every key from `lo` up to and including `last` was read.
    pub fn through(&self, tree: Tree, lo: Option<&[u8]>, last: &[u8]) {
        self.note(|kept| Span { tree, lo: kept.put(lo.unwrap_or(&[])), end: End::Through(kept.put(last)) });
    }

    /// The whole tree was read, or may have been.
    pub fn all(&self, tree: Tree) {
        self.range(tree, None, None);
    }

    /// Whether more was read than is kept: nothing can then be said of
    /// what the transaction read.
    pub fn is_over(&self) -> bool {
        self.over.load(Relaxed)
    }

    /// What was read, put in order to be asked about, with the keys of
    /// `own` beside it: `None` if more was read than is kept. The reads
    /// are put in order where they are kept, and stay so: nothing is
    /// copied.
    pub fn in_order<'a>(&'a self, own: &'a Writes) -> Option<InOrder<'a>> {
        if self.is_over() {
            return None;
        }
        let mut kept = self.kept.lock().unwrap();
        let Kept { spans, keys } = &mut *kept;
        spans.sort_unstable_by(|a, b| (a.tree, a.lo.of(keys)).cmp(&(b.tree, b.lo.of(keys))));
        // Ranges of one tree that overlap become one, so that those left
        // lie apart and in order, and a key is in at most one.
        let mut apart = 0;
        for next in 0..kept.spans.len() {
            let span = kept.spans[next];
            let overlaps = apart > 0 && {
                let last = kept.spans[apart - 1];
                last.tree == span.tree && kept.before(span.lo.of(&kept.keys), last.end)
            };
            if !overlaps {
                kept.spans[apart] = span;
                apart += 1;
            } else if kept.ends_later(span.end, kept.spans[apart - 1].end) {
                kept.spans[apart - 1].end = span.end;
            }
        }
        kept.spans.truncate(apart);
        let mut own: Vec<(Tree, &[u8])> = own.keys().collect();
        own.sort_unstable();
        Some(InOrder { kept, own })
    }
}

/// A transaction's reads in order, and the keys it wrote: see
/// `Reads::in_order`.
pub struct InOrder<'a> {
    kept: MutexGuard<'a, Kept>,
    own: Vec<(Tree, &'a [u8])>,
}

impl InOrder<'_> {
    /// Whether `key` of `tree` is among what was read, or was written.
    pub fn holds(&self, tree: Tree, key: &[u8]) -> bool {
        // The last range that starts at or before the key is the only
        // one that can hold it.
        let kept = &*self.kept;
        let after = kept.spans.partition_point(|span| (span.tree, span.lo.of(&kept.keys)) <= (tree, key));
        let read = after > 0 && {
            let span = kept.spans[after - 1];
            span.tree == tree && kept.before(key, span.end)
        };
        read || self.own.binary_search(&(tree, key)).is_ok()
    }

    /// Whether any key in `writes` is among them.
    pub fn meets(&self, writes: &Writes) -> bool {
        writes.keys().any(|(tree, key)| self.holds(tree, key))
    }
}

/// The keys a transaction put or removed, one after another in one
/// buffer: a table's number, the tree, the key's length, the key.
#[derive(Clone, Debug, Default)]
pub struct Writes {
    buf: Vec<u8>,
}

/// Room for the keys of a transaction of a few rows, taken at once.
const ROOM: usize = 256;

impl Writes {
    /// Nothing written yet, with room for a few keys.
    pub fn new() -> Writes {
        Writes { buf: Vec::with_capacity(ROOM) }
    }

    pub fn key(&mut self, tree: Tree, key: &[u8]) {
        self.buf.extend_from_slice(&tree.0.to_le_bytes());
        self.buf.extend_from_slice(&tree.1.to_le_bytes());
        self.buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(key);
    }

    /// How much is held, to return to with `cut`.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Forgets the keys noted since `len` was `at`.
    pub fn cut(&mut self, at: usize) {
        self.buf.truncate(at);
    }

    /// The keys, in the order they were noted.
    pub fn keys(&self) -> impl Iterator<Item = (Tree, &[u8])> {
        let word = |at: usize| u32::from_le_bytes(self.buf[at..at + 4].try_into().unwrap());
        let mut at = 0;
        std::iter::from_fn(move || {
            (at < self.buf.len()).then(|| {
                let (tree, len) = ((word(at), word(at + 4)), word(at + 8) as usize);
                let key = &self.buf[at + 12..at + 12 + len];
                at += 12 + len;
                (tree, key)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Tree = (7, ROWS);

    /// The least key greater than `key`.
    fn after(key: &[u8]) -> Vec<u8> {
        [key, &[0]].concat()
    }

    /// What `f` read, to be asked about.
    struct Read(Reads);

    fn reads(f: impl FnOnce(&Reads)) -> Read {
        let reads = Reads::default();
        f(&reads);
        Read(reads)
    }

    impl Read {
        /// Put in order anew each time: asking twice changes nothing.
        fn holds(&self, tree: Tree, key: &[u8]) -> bool {
            self.0.in_order(&Writes::default()).unwrap().holds(tree, key)
        }
    }

    #[test]
    fn a_key_looked_up_is_read_and_its_neighbours_are_not() {
        let read = reads(|r| r.key(T, b"b"));
        assert!(read.holds(T, b"b"));
        assert!(!read.holds(T, b"a"));
        assert!(!read.holds(T, b"b\0"));
        assert!(!read.holds(T, b"ba"));
        assert!(!read.holds((7, index(0)), b"b"), "another tree of the table");
        assert!(!read.holds((8, ROWS), b"b"), "another table");
    }

    #[test]
    fn a_range_holds_its_start_and_not_its_end() {
        let read = reads(|r| r.range(T, Some(b"b"), Some(b"d")));
        assert!(read.holds(T, b"b"));
        assert!(read.holds(T, b"czz"));
        assert!(!read.holds(T, b"d"));
        assert!(!read.holds(T, b"a"));
    }

    #[test]
    fn a_range_read_through_a_key_holds_that_key_and_nothing_after() {
        let read = reads(|r| r.through(T, None, b"c"));
        assert!(read.holds(T, b""));
        assert!(read.holds(T, b"c"));
        assert!(!read.holds(T, b"c\0"));
    }

    #[test]
    fn ranges_without_ends_reach_the_ends_of_their_tree_only() {
        let read = reads(|r| {
            r.range(T, Some(b"m"), None);
            r.all((9, ROWS));
        });
        assert!(read.holds(T, b"m"));
        assert!(read.holds(T, &[0xFF; 40]));
        assert!(!read.holds(T, b"l"));
        assert!(read.holds((9, ROWS), b""));
        assert!(read.holds((9, ROWS), b"anything"));
        assert!(!read.holds((8, ROWS), b"anything"));
        assert!(!read.holds((9, index(0)), b"anything"));
    }

    #[test]
    fn ranges_that_overlap_or_lie_inside_each_other_are_all_held() {
        let read = reads(|r| {
            r.range(T, Some(b"a"), Some(b"z"));
            r.key(T, b"c");
            r.range(T, Some(b"x"), Some(b"zz"));
            r.key(T, b"zzz");
            r.range((6, ROWS), Some(b"q"), None);
            r.key((6, ROWS), b"r");
        });
        for key in [&b"a"[..], b"b", b"c", b"d", b"y", b"z", b"zzz", b"x"] {
            assert!(read.holds(T, key), "{key:?}");
        }
        assert!(!read.holds(T, b"zz"));
        assert!(!read.holds(T, b"zzzz"));
        assert!(read.holds((6, ROWS), b"zzzz"));
        assert!(!read.holds((6, ROWS), b"p"));
    }

    #[test]
    fn what_a_transaction_wrote_counts_as_read_by_it() {
        let reads = Reads::default();
        let mut own = Writes::default();
        own.key(T, b"k");
        let read = reads.in_order(&own).unwrap();
        assert!(read.holds(T, b"k"));
        let mut other = Writes::default();
        other.key(T, b"j");
        assert!(!read.meets(&other));
        other.key(T, b"k");
        assert!(read.meets(&other));
    }

    #[test]
    fn writes_are_given_back_as_noted_and_cut_where_asked() {
        let mut writes = Writes::default();
        writes.key(T, b"one");
        let mark = writes.len();
        writes.key((1, index(2)), b"");
        writes.key(T, &[0xFF, 0, 1]);
        let seen = |writes: &Writes| writes.keys().map(|(tree, key)| (tree, key.to_vec())).collect::<Vec<_>>();
        assert_eq!(seen(&writes), [(T, b"one".to_vec()), ((1, 3), Vec::new()), (T, vec![0xFF, 0, 1])]);
        writes.cut(mark);
        assert_eq!(seen(&writes), [(T, b"one".to_vec())]);
    }

    #[test]
    fn a_transaction_that_read_more_than_is_kept_says_so() {
        let reads = Reads::default();
        for n in 0..=MOST_SPANS as u32 {
            reads.key(T, &n.to_be_bytes());
        }
        assert!(reads.is_over());
        assert!(reads.in_order(&Writes::default()).is_none());
    }

    #[test]
    fn asking_agrees_with_checking_every_range() {
        // Random ranges and keys over a small alphabet, against the
        // plain definition.
        let mut rng = crate::vfs::Rng::new(11);
        for _ in 0..2000 {
            let reads = Reads::default();
            let mut plain: Vec<(Tree, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
            let key = |rng: &mut crate::vfs::Rng| -> Vec<u8> { (0..rng.next() % 3).map(|_| (rng.next() % 3) as u8).collect() };
            for _ in 0..rng.next() % 6 {
                let tree = (1, (rng.next() % 2) as u32);
                let (a, b) = (key(&mut rng), key(&mut rng));
                match rng.next() % 4 {
                    0 => {
                        reads.key(tree, &a);
                        plain.push((tree, a.clone(), Some(after(&a))));
                    }
                    1 => {
                        reads.range(tree, Some(&a), Some(&b));
                        plain.push((tree, a, Some(b)));
                    }
                    2 => {
                        reads.through(tree, None, &a);
                        plain.push((tree, Vec::new(), Some(after(&a))));
                    }
                    _ => {
                        reads.range(tree, Some(&a), None);
                        plain.push((tree, a, None));
                    }
                }
            }
            let none = Writes::default();
            let read = reads.in_order(&none).unwrap();
            for _ in 0..20 {
                let (tree, k) = ((1, (rng.next() % 2) as u32), key(&mut rng));
                let expected = plain.iter().any(|(t, lo, hi)| *t == tree && *lo <= k && hi.as_ref().is_none_or(|hi| k < *hi));
                assert_eq!(read.holds(tree, &k), expected, "{k:?} of {tree:?} in {plain:?}");
            }
        }
    }
}
