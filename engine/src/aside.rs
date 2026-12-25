//! What a shard keeps of the order: the entries it has voted on and not
//! yet seen the outcome of, and the rows each of them sets aside.
//!
//! A transaction across shards is an entry of its database's order, and
//! each shard it touches runs its part at the entry's place
//! (`docs/SCALING.md`, section 5). A shard runs its part once: what the
//! part wrote is not made, but kept with the shard's vote, as the log
//! records a transaction's writes. The rows the part read and wrote are
//! then **set aside** until the entry's outcome is known: a transaction
//! of the shard's own that would write one of them is refused
//! (`Error::Aside`), to be run again after the outcome, and so is a
//! later entry's part that would read what the entry writes. When the
//! entry commits, its writes are made from the vote's record, on rows
//! nobody has written since.
//!
//! The votes are part of the catalog, so that a checkpoint keeps them
//! as it keeps the roles, and every version of the database has those
//! of its moment.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use database_protocol::codec::{Reader, Writer};
use database_protocol::error::DbResult;

/// A run of keys of one tree of one table. `tree` 0 is the table's rows
/// by their primary key; `i + 1` is its index `i`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub table: u32,
    pub tree: u32,
    /// The first key of the run.
    pub start: Vec<u8>,
    /// The first key past it; `None` if it runs to the end of the tree.
    pub end: Option<Vec<u8>>,
}

impl Span {
    /// One key.
    pub fn key(table: u32, tree: u32, key: &[u8]) -> Span {
        let mut end = key.to_vec();
        end.push(0);
        Span { table, tree, start: key.to_vec(), end: Some(end) }
    }

    /// Every key that begins with `prefix`: the entries of an index
    /// that hold one value of its columns.
    pub fn prefix(table: u32, tree: u32, prefix: &[u8]) -> Span {
        Span { table, tree, start: prefix.to_vec(), end: crate::keys::successor(prefix) }
    }

    /// Every row of a table: what a statement reads that comes to its
    /// rows by anything but their primary key.
    pub fn table(table: u32) -> Span {
        Span { table, tree: 0, start: Vec::new(), end: None }
    }

    fn meets(&self, other: &Span) -> bool {
        self.table == other.table
            && self.tree == other.tree
            && other.end.as_deref().is_none_or(|end| self.start.as_slice() < end)
            && self.end.as_deref().is_none_or(|end| other.start.as_slice() < end)
    }

    fn put(&self, w: &mut Writer) {
        w.u32(self.table);
        w.varint(u64::from(self.tree));
        w.bytes(&self.start);
        match &self.end {
            Some(end) => {
                w.u8(1);
                w.bytes(end);
            }
            None => w.u8(0),
        }
    }

    fn get(r: &mut Reader) -> DbResult<Span> {
        let table = r.u32()?;
        let tree = r.varint()? as u32;
        let start = r.bytes()?.to_vec();
        let end = if r.bool()? { Some(r.bytes()?.to_vec()) } else { None };
        Ok(Span { table, tree, start, end })
    }
}

/// A shard's vote on an entry of the order, with what the entry's part
/// did here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Vote {
    /// What the server keeps with the vote: whether it is yes, and what
    /// the part answered. The engine only keeps it.
    pub word: Vec<u8>,
    /// What the part wrote, as a log record holds a transaction's
    /// writes: made when the entry commits.
    pub writes: Vec<u8>,
    /// The part changes the tables themselves or the roles: everything
    /// is set aside until its outcome.
    pub all: bool,
    /// What the part read.
    pub read: Vec<Span>,
    /// The keys the part wrote.
    pub wrote: Vec<Span>,
}

impl Vote {
    pub fn put(&self, w: &mut Writer) {
        w.bytes(&self.word);
        w.bytes(&self.writes);
        w.bool(self.all);
        for spans in [&self.read, &self.wrote] {
            w.varint(spans.len() as u64);
            for span in spans {
                span.put(w);
            }
        }
    }

    pub fn get(r: &mut Reader) -> DbResult<Vote> {
        let mut vote = Vote { word: r.bytes()?.to_vec(), writes: r.bytes()?.to_vec(), all: r.bool()?, ..Vote::default() };
        for spans in [&mut vote.read, &mut vote.wrote] {
            for _ in 0..r.count()? {
                spans.push(Span::get(r)?);
            }
        }
        Ok(vote)
    }
}

/// What the catalog of a shard keeps beyond what any database's does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Shard {
    /// The shard's number among those of its database, and how many low
    /// bits of a shard key's hash say that a row is this shard's
    /// (`database_protocol::shard`).
    pub number: u32,
    pub bits: u8,
    /// The version of its database's shard map that it is at: one more
    /// with each change of the tables' shard keys or of the shards.
    pub map: u64,
    /// For each of its tables, by the table's id: how many leading
    /// columns of the primary key are its shard key. 0 is a reference
    /// table, which every shard holds whole.
    pub keys: BTreeMap<u32, u32>,
    /// The position of the last entry of the order the shard ran its
    /// part of.
    pub ran: u64,
    /// Its votes on the entries whose outcome it has not recorded, by
    /// their positions.
    pub votes: BTreeMap<u64, Arc<Vote>>,
    /// The outcomes it has recorded, by position, for as long as
    /// another shard of the entry may still ask: whether each
    /// committed. Those of entries that every shard has recorded are
    /// let go of with the next vote (`Tx::vote`).
    pub decided: BTreeMap<u64, bool>,
    /// What the shard answered with its vote on each entry of `decided`
    /// that committed, kept as long as its outcome: the server that
    /// carried the entry is given it whenever it asks, though another
    /// server recorded the outcome before it heard the vote.
    pub answered: BTreeMap<u64, Arc<[u8]>>,
    /// The position of the newest entry whose outcome here was that it
    /// committed: a read at the place of an entry before it would find
    /// that entry's writes, which are not of its moment
    /// (`docs/SCALING.md`, section 6, "One moment").
    pub committed: u64,
}

impl Shard {
    /// Whether the database is no shard, or one that nothing was yet
    /// asked of as one: it is then stored as any database is.
    pub fn is_empty(&self) -> bool {
        *self == Shard::default()
    }

    /// The first number at or after `from` that this shard deals from a
    /// counter: those one more than a number whose low bits are the
    /// shard's, so that no two shards deal the same and each shard's
    /// numbers rise.
    pub fn dealt_from(&self, from: i64) -> i64 {
        if self.bits == 0 || self.bits > 62 || from < 1 {
            return from;
        }
        let (stride, own) = (1i64 << self.bits, i64::from(self.number) & ((1i64 << self.bits) - 1));
        // The numbers dealt are own + 1, own + 1 + stride, and so on.
        let past = (from - 1 - own).max(0);
        // Never before `from`, where there is no such number left.
        (past.saturating_add(stride - 1) / stride).saturating_mul(stride).saturating_add(own + 1).max(from)
    }

    /// The shard has voted on the entry at `position`, and every entry
    /// up to `settled` has its outcome wherever it ran.
    pub fn voted(&mut self, position: u64, settled: u64, vote: Vote) {
        self.ran = position;
        self.votes.insert(position, Arc::new(vote));
        self.decided.retain(|decided, _| *decided > settled);
        self.answered.retain(|decided, _| *decided > settled);
    }

    /// The entry at `position`, which the shard voted on, has its
    /// outcome: its vote, which is let go of, if it had one.
    pub fn decide(&mut self, position: u64, commit: bool) -> Option<Arc<Vote>> {
        let vote = self.votes.remove(&position)?;
        self.decided.insert(position, commit);
        if commit {
            self.answered.insert(position, Arc::from(vote.word.as_slice()));
            self.committed = self.committed.max(position);
        }
        Some(vote)
    }

    /// Whether this version of the shard is at the place in the order
    /// of the entry at `position`, as far as anything here says: every
    /// entry before it that touched the shard has its outcome here, and
    /// no entry after it has committed here. `prev` is the last entry
    /// before it that touched the shard. `None` if the shard is not
    /// there yet: it has not run `prev`, or an entry before it waits
    /// for its outcome here. `Some(false)` if it is past it.
    pub fn at_place_of(&self, position: u64, prev: u64) -> Option<bool> {
        if self.committed > position {
            return Some(false);
        }
        if self.ran < prev || self.votes.range(..position).next().is_some() {
            return None;
        }
        Some(true)
    }

    /// The entry that has set a key of this run aside, if one has: by
    /// reading it, or by being about to write it.
    pub fn sets_aside(&self, span: &Span) -> Option<u64> {
        self.votes.iter().find(|(_, vote)| vote.all || vote.read.iter().chain(&vote.wrote).any(|held| held.meets(span))).map(|(position, _)| *position)
    }

    /// The entry that is about to write a key of this run, if one is.
    pub fn writes_within(&self, span: &Span) -> Option<u64> {
        self.votes.iter().find(|(_, vote)| vote.all || vote.wrote.iter().any(|wrote| wrote.meets(span))).map(|(position, _)| *position)
    }

    pub fn put(&self, w: &mut Writer) {
        w.u32(self.number);
        w.u8(self.bits);
        w.varint(self.map);
        w.varint(self.keys.len() as u64);
        for (table, key) in &self.keys {
            w.u32(*table);
            w.varint(u64::from(*key));
        }
        w.varint(self.ran);
        w.varint(self.votes.len() as u64);
        for (position, vote) in &self.votes {
            w.varint(*position);
            vote.put(w);
        }
        w.varint(self.decided.len() as u64);
        for (position, committed) in &self.decided {
            w.varint(*position);
            w.bool(*committed);
        }
        // Last, so that a build from before it reads the rest and stops.
        w.varint(self.answered.len() as u64);
        for (position, word) in &self.answered {
            w.varint(*position);
            w.bytes(word);
        }
        // After it, so that a shard stored before it was kept reads as
        // one that has committed no entry since.
        w.varint(self.committed);
    }

    pub fn get(r: &mut Reader) -> DbResult<Shard> {
        let mut shard = Shard { number: r.u32()?, bits: r.u8()?, map: r.varint()?, ..Shard::default() };
        for _ in 0..r.count()? {
            let table = r.u32()?;
            shard.keys.insert(table, r.varint()? as u32);
        }
        shard.ran = r.varint()?;
        for _ in 0..r.count()? {
            let position = r.varint()?;
            shard.votes.insert(position, Arc::new(Vote::get(r)?));
        }
        for _ in 0..r.count()? {
            let position = r.varint()?;
            shard.decided.insert(position, r.bool()?);
        }
        // Stored by a build from before it: the outcomes it holds are
        // said without what the shard answered.
        if !r.is_empty() {
            for _ in 0..r.count()? {
                let position = r.varint()?;
                shard.answered.insert(position, Arc::from(r.bytes()?));
            }
        }
        if !r.is_empty() {
            shard.committed = r.varint()?;
        }
        Ok(shard)
    }
}

/// What a transaction that runs an entry's part has read and written so
/// far: what its vote will set aside.
#[derive(Debug, Default)]
pub struct Watch {
    pub read: Mutex<Vec<Span>>,
    pub wrote: Mutex<Vec<Span>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_set_aside_by_the_vote_that_read_or_wrote_it_and_by_no_other() {
        let mut order = Shard::default();
        order.votes.insert(7, Arc::new(Vote { read: vec![Span::key(1, 0, b"b"), Span::prefix(2, 1, b"k")], wrote: vec![Span::key(1, 0, b"d")], ..Vote::default() }));
        order.votes.insert(9, Arc::new(Vote { read: vec![Span::table(3)], ..Vote::default() }));
        // The keys themselves, and no neighbour of theirs.
        assert_eq!(order.sets_aside(&Span::key(1, 0, b"b")), Some(7));
        assert_eq!(order.sets_aside(&Span::key(1, 0, b"d")), Some(7));
        for free in [&b"a"[..], b"b\0", b"c", b"e", b""] {
            assert_eq!(order.sets_aside(&Span::key(1, 0, free)), None, "{free:?}");
        }
        // Another tree of the table, and another table, are other keys.
        assert_eq!(order.sets_aside(&Span::key(1, 1, b"b")), None);
        assert_eq!(order.sets_aside(&Span::key(4, 0, b"b")), None);
        // A prefix holds every key that begins with it, and none past it.
        assert_eq!(order.sets_aside(&Span::key(2, 1, b"k")), Some(7));
        assert_eq!(order.sets_aside(&Span::key(2, 1, b"kz\xff")), Some(7));
        assert_eq!(order.sets_aside(&Span::key(2, 1, b"l")), None);
        assert_eq!(order.sets_aside(&Span::key(2, 1, b"j\xff")), None);
        // A table read whole sets every row of it aside.
        assert_eq!(order.sets_aside(&Span::key(3, 0, b"")), Some(9));
        assert_eq!(order.sets_aside(&Span::key(3, 0, b"\xff\xff")), Some(9));
        // What was only read is not about to be written.
        assert_eq!(order.writes_within(&Span::key(1, 0, b"b")), None);
        assert_eq!(order.writes_within(&Span::key(1, 0, b"d")), Some(7));
        assert_eq!(order.writes_within(&Span::table(1)), Some(7));
        assert_eq!(order.writes_within(&Span { table: 1, tree: 0, start: b"a".to_vec(), end: Some(b"d".to_vec()) }), None);
        assert_eq!(order.writes_within(&Span { table: 1, tree: 0, start: b"a".to_vec(), end: Some(b"d\0".to_vec()) }), Some(7));
        assert_eq!(order.writes_within(&Span { table: 1, tree: 0, start: b"d\0".to_vec(), end: None }), None);
        // A part that changes the tables sets everything aside.
        order.votes.insert(3, Arc::new(Vote { all: true, ..Vote::default() }));
        assert_eq!(order.sets_aside(&Span::key(4, 0, b"b")), Some(3));
        assert_eq!(order.writes_within(&Span::table(5)), Some(3));
    }

    #[test]
    fn each_shard_deals_the_numbers_of_its_own_stride() {
        let shard = |number: u32, bits: u8| Shard { number, bits, ..Shard::default() };
        // Of four shards, shard 0 deals 1, 5, 9; shard 3 deals 4, 8, 12.
        assert_eq!([1, 2, 5, 6, 9].map(|from| shard(0, 2).dealt_from(from)), [1, 5, 5, 9, 9]);
        assert_eq!([1, 4, 5, 8, 9].map(|from| shard(3, 2).dealt_from(from)), [4, 4, 8, 8, 12]);
        // Every number is dealt by exactly one shard.
        for n in 1..200i64 {
            assert_eq!((0..8).filter(|number| shard(*number, 3).dealt_from(n) == n).count(), 1, "{n}");
        }
        // A database that is no shard, or of one shard, deals them all.
        assert_eq!(shard(0, 0).dealt_from(7), 7);
        // And at the end of the numbers there are, none before `from`.
        assert_eq!(shard(5, 3).dealt_from(i64::MAX - 1), i64::MAX - 1);
        assert_eq!(shard(5, 3).dealt_from(i64::MAX), i64::MAX);
    }

    #[test]
    fn a_prefix_of_bytes_that_cannot_be_raised_runs_to_the_end() {
        assert_eq!(Span::prefix(1, 1, b"a\xff").end, Some(b"b".to_vec()));
        assert_eq!(Span::prefix(1, 1, b"\xff\xff").end, None);
        assert_eq!(Span::prefix(1, 1, b"").end, None);
    }

    #[test]
    fn what_the_catalog_keeps_of_the_order_is_read_back_as_it_was_written() {
        let mut order = Shard { number: 3, bits: 2, map: 9, keys: BTreeMap::from([(1, 2), (4, 0)]), ran: 12, votes: BTreeMap::new(), decided: BTreeMap::from([(8, true), (10, false)]), answered: BTreeMap::from([(8, Arc::from(&[1u8, 0, 4][..]))]), committed: 8 };
        order.votes.insert(11, Arc::new(Vote { word: vec![1, 2], writes: vec![3], all: false, read: vec![Span::key(1, 0, b"b"), Span::table(2)], wrote: vec![Span::prefix(1, 2, b"k")] }));
        order.votes.insert(12, Arc::new(Vote { all: true, ..Vote::default() }));
        let mut w = Writer::new();
        order.put(&mut w);
        let mut r = Reader::new(&w.buf);
        assert_eq!(Shard::get(&mut r).unwrap(), order);
        assert!(r.is_empty());
        // As a build from before the newest entry committed here was
        // kept stored it, its answers last: read with none committed.
        let answers_last = Shard { committed: 0, ..order.clone() };
        let mut w = Writer::new();
        answers_last.put(&mut w);
        assert_eq!(w.buf.pop(), Some(0), "the newest entry committed, which such a build did not write");
        let mut r = Reader::new(&w.buf);
        assert_eq!(Shard::get(&mut r).unwrap(), answers_last);
        assert!(r.is_empty());
        // As a build from before the answers were kept stored it: its
        // outcomes are read, with no answers.
        let before = Shard { answered: BTreeMap::new(), committed: 0, ..order };
        let mut w = Writer::new();
        before.put(&mut w);
        assert_eq!(w.buf.pop(), Some(0), "the newest entry committed, which such a build did not write");
        assert_eq!(w.buf.pop(), Some(0), "the count of answers, which such a build did not write");
        let mut r = Reader::new(&w.buf);
        assert_eq!(Shard::get(&mut r).unwrap(), before);
        assert!(r.is_empty());
    }

    use crate::cache::PageCache;
    use crate::db::{Database, Options};
    use crate::error::Error;
    use crate::vfs::MemVfs;
    use database_protocol::expr::col;
    use database_protocol::query::{Delete, Insert, Query, Update};
    use database_protocol::schema::{ColumnDef, TableDef};
    use database_protocol::value::Type;
    use database_protocol::value::Value;
    use std::path::Path;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(10);

    fn open(vfs: &Arc<MemVfs>, create: bool) -> Arc<Database> {
        let (dir, cache) = (Path::new("/data"), Arc::new(PageCache::new(1 << 20)));
        if !create {
            return Database::open(vfs.clone(), dir, "shop--0", cache, 1, Options::default()).unwrap();
        }
        let db = Database::create(vfs.clone(), dir, "shop--0", cache, 1, Options::default()).unwrap();
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let accounts = TableDef::new("accounts").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::Int)).column(ColumnDef::new("owner", Type::Text)).primary_key(["id"]).unique("accounts_owner", ["owner"]);
        txn.ddl(&database_protocol::message::Ddl::CreateTable { def: accounts, if_not_exists: false }, None).unwrap();
        for (id, owner) in [(1, "ann"), (2, "bo"), (3, "cy")] {
            txn.insert(&Insert::into("accounts").set("id", id).set("balance", 100).set("owner", owner), None).unwrap();
        }
        txn.commit().unwrap();
        db
    }

    fn balances(db: &Arc<Database>) -> Vec<(i64, i64)> {
        let rows = db.begin_read().query(&Query::table("accounts").planned().columns(["id", "balance"]), None).unwrap().rows;
        rows.iter().map(|row| match (&row[0], &row[1]) {
            (Value::Int(id), Value::Int(balance)) => (*id, *balance),
            other => panic!("{other:?}"),
        }).collect()
    }

    /// Runs `part` as the part of the entry at `position`, and casts
    /// the shard's vote with what it did: or says which entry held it.
    fn run(db: &Arc<Database>, position: u64, part: impl FnOnce(&mut crate::db::WriteTxn) -> crate::error::Result<()>) -> Result<(), u64> {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.watch().unwrap();
        if let Err(e) = part(&mut txn) {
            return Err(txn.aside().unwrap_or_else(|| panic!("{e}")));
        }
        let vote = crate::aside::Vote { word: answer(position), ..txn.watched().unwrap() };
        drop(txn);
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.vote(position, 0, vote).unwrap();
        txn.commit().unwrap();
        Ok(())
    }

    /// What the server keeps with the vote on the entry at `position`,
    /// as `run` casts it.
    fn answer(position: u64) -> Vec<u8> {
        format!("answered at {position}").into_bytes()
    }

    fn decide(db: &Arc<Database>, position: u64, commit: bool) {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.outcome(position, commit).unwrap();
        txn.commit().unwrap();
    }

    /// What a transaction of the shard's own is told when it tries this
    /// write: the entry that holds it off, if one does.
    fn held(db: &Arc<Database>, write: impl FnOnce(&mut crate::db::WriteTxn) -> crate::error::Result<()>) -> Option<u64> {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        match write(&mut txn) {
            Ok(()) => None,
            Err(Error::Aside(position)) => {
                assert_eq!(txn.aside(), Some(position));
                Some(position)
            }
            Err(e) => panic!("{e}"),
        }
    }

    fn pay(id: i64, by: i64) -> Update {
        Update::table("accounts").key([id]).set("balance", col("balance") + by)
    }

    #[test]
    fn a_part_s_writes_are_made_when_its_entry_commits_and_what_it_touched_is_set_aside_until_then() {
        let vfs = Arc::new(MemVfs::new());
        let mut db = open(&vfs, true);
        run(&db, 7, |txn| {
            txn.update(&pay(1, -30), None)?;
            txn.insert(&Insert::into("accounts").set("id", 5).set("balance", 30).set("owner", "eve"), None)?;
            txn.query(&Query::table("accounts").key([2]), None).map(|_| ())
        })
        .unwrap();
        // The vote is cast and nothing is written: with the database
        // open, after it was closed, and after a checkpoint and a close.
        for round in 0..3 {
            assert_eq!(db.shard().ran, 7);
            assert_eq!(db.shard().votes.keys().copied().collect::<Vec<_>>(), [7]);
            assert_eq!(balances(&db), [(1, 100), (2, 100), (3, 100)]);
            // What the part wrote, what it read, the key it is about to
            // take and the name it is about to take are all held; a row
            // it did not touch is not, and reading is never held.
            assert_eq!(held(&db, |txn| txn.update(&pay(1, 1), None).map(|_| ())), Some(7));
            assert_eq!(held(&db, |txn| txn.update(&pay(2, 1), None).map(|_| ())), Some(7));
            assert_eq!(held(&db, |txn| txn.delete(&Delete::from("accounts").key([2]), None).map(|_| ())), Some(7));
            assert_eq!(held(&db, |txn| txn.insert(&Insert::into("accounts").set("id", 5).set("balance", 0).set("owner", "fay"), None).map(|_| ())), Some(7));
            assert_eq!(held(&db, |txn| txn.insert(&Insert::into("accounts").set("id", 6).set("balance", 0).set("owner", "eve"), None).map(|_| ())), Some(7));
            assert_eq!(held(&db, |txn| txn.update(&pay(3, 1), None).map(|_| ())), None);
            assert_eq!(held(&db, |txn| txn.query(&Query::table("accounts").key([1]), None).map(|_| ())), None);
            if round == 1 {
                db.checkpoint().unwrap();
            }
            drop(db);
            db = open(&vfs, false);
        }
        // A fork is not taken as it stands while a vote waits: its
        // writes were held to nothing.
        let mut fork = db.begin_fork().unwrap();
        fork.update(&pay(3, 5), None).unwrap();
        assert!(!fork.attach(WAIT).unwrap());
        drop(fork);

        decide(&db, 7, true);
        assert!(db.shard().votes.is_empty());
        assert_eq!(db.shard().ran, 7);
        assert_eq!(balances(&db), [(1, 70), (2, 100), (3, 100), (5, 30)]);
        assert_eq!(held(&db, |txn| txn.update(&pay(1, 1), None).map(|_| ())), None);
        // And once more from the log alone, and from a checkpoint.
        for _ in 0..2 {
            drop(db);
            db = open(&vfs, false);
            assert_eq!(balances(&db), [(1, 70), (2, 100), (3, 100), (5, 30)]);
            assert_eq!(db.shard().ran, 7);
            assert!(db.shard().votes.is_empty());
            assert_eq!(db.shard().answered, BTreeMap::from([(7, Arc::from(answer(7)))]), "what the part answered is kept with the outcome");
            db.checkpoint().unwrap();
        }
        // The outcome is kept until a later vote says every shard has it,
        // and what the part answered with it; an entry that did not
        // commit keeps no answer.
        assert_eq!(db.shard().decided, BTreeMap::from([(7, true)]));
        for (position, settled, kept) in [(8, 6, vec![7, 8]), (9, 7, vec![8, 9]), (10, 20, vec![])] {
            run(&db, position, |_| Ok(())).unwrap();
            let mut txn = db.begin_write(WAIT, false).unwrap();
            txn.outcome(position, false).unwrap();
            txn.commit().unwrap();
            let mut txn = db.begin_write(WAIT, false).unwrap();
            txn.vote(position + 100, settled, Vote::default()).unwrap();
            assert_eq!(txn.raw().unwrap().catalog.shard.decided.keys().copied().collect::<Vec<_>>(), kept, "{position}");
            assert_eq!(txn.raw().unwrap().catalog.shard.answered.keys().copied().collect::<Vec<_>>(), if kept.contains(&7) { vec![7] } else { vec![] }, "{position}");
        }
        drop(db);
        db = open(&vfs, false);
        assert_eq!(db.shard().decided, BTreeMap::from([(7, true), (8, false), (9, false), (10, false)]));
        // An entry is run once.
        let mut txn = db.begin_write(WAIT, false).unwrap();
        assert!(txn.vote(7, 0, Vote::default()).is_err());
        drop(txn);
        let mut txn = db.begin_write(WAIT, false).unwrap();
        assert!(txn.outcome(7, true).is_err());
    }

    #[test]
    fn a_part_whose_entry_does_not_commit_writes_nothing_and_lets_its_rows_go() {
        let vfs = Arc::new(MemVfs::new());
        let db = open(&vfs, true);
        run(&db, 3, |txn| txn.update(&pay(1, -30), None).map(|_| ())).unwrap();
        assert_eq!(held(&db, |txn| txn.update(&pay(1, 1), None).map(|_| ())), Some(3));
        decide(&db, 3, false);
        assert_eq!(balances(&db), [(1, 100), (2, 100), (3, 100)]);
        assert_eq!(held(&db, |txn| txn.update(&pay(1, 1), None).map(|_| ())), None);
        drop(db);
        assert_eq!(balances(&open(&vfs, false)), [(1, 100), (2, 100), (3, 100)]);
    }

    #[test]
    fn a_later_part_waits_for_an_earlier_one_only_where_one_of_them_writes() {
        let vfs = Arc::new(MemVfs::new());
        let db = open(&vfs, true);
        run(&db, 1, |txn| {
            txn.update(&pay(1, -30), None)?;
            txn.query(&Query::table("accounts").key([2]), None).map(|_| ())
        })
        .unwrap();
        // It may read what the earlier one read, and touch what it did not.
        run(&db, 2, |txn| {
            txn.query(&Query::table("accounts").key([2]), None)?;
            txn.update(&pay(3, 1), None).map(|_| ())
        })
        .unwrap();
        // It may not read what the earlier one is about to write, by its
        // key or by a way in that reads the whole table, nor write what
        // the earlier one read.
        assert_eq!(run(&db, 3, |txn| txn.query(&Query::table("accounts").key([1]), None).map(|_| ())), Err(1));
        assert_eq!(run(&db, 3, |txn| txn.query(&Query::table("accounts").index("accounts_owner", database_protocol::query::KeyRange::eq(["ann"])), None).map(|_| ())), Err(1));
        assert_eq!(run(&db, 3, |txn| txn.query(&Query::table("accounts").planned().filter(col("balance").gt(0)), None).map(|_| ())), Err(1));
        assert_eq!(run(&db, 3, |txn| txn.update(&pay(2, 1), None).map(|_| ())), Err(1));
        assert_eq!(run(&db, 3, |txn| txn.update(&pay(3, 1), None).map(|_| ())), Err(2));
        // A part that read a table by an index has set all of it aside.
        decide(&db, 1, true);
        decide(&db, 2, true);
        run(&db, 3, |txn| txn.query(&Query::table("accounts").index("accounts_owner", database_protocol::query::KeyRange::eq(["ann"])), None).map(|_| ())).unwrap();
        assert_eq!(held(&db, |txn| txn.update(&pay(3, 1), None).map(|_| ())), Some(3));
        decide(&db, 3, true);
        assert_eq!(balances(&db), [(1, 70), (2, 100), (3, 101)]);
    }

    /// What the log holds of a transaction that does `what`, which is
    /// committed.
    fn logged(db: &Arc<Database>, what: impl FnOnce(&mut crate::db::WriteTxn)) -> Vec<u8> {
        let mut txn = db.begin_write(WAIT, false).unwrap();
        what(&mut txn);
        let record = txn.raw().unwrap().log.buf.clone();
        txn.commit().unwrap();
        record
    }

    // A half of a split, and the shard two are merged into, are given the
    // log of the shard they are made from, any part of it in a commit of
    // its own: also a vote alone, and an outcome that writes no row.
    #[test]
    fn a_shard_made_of_another_has_each_vote_and_outcome_it_is_given() {
        type Replay = fn(&mut crate::write::Tx, &[u8]) -> crate::error::Result<()>;
        for replay in [crate::write::Tx::replay_held as Replay, crate::write::Tx::replay_merged] {
            let (from, made) = (open(&Arc::new(MemVfs::new()), true), open(&Arc::new(MemVfs::new()), true));
            let give = |record: &[u8]| {
                let mut txn = made.begin_write(WAIT, false).unwrap();
                replay(txn.raw().unwrap(), record).unwrap();
                txn.commit().unwrap();
            };
            // One that writes and does not commit, and one that commits
            // and wrote nothing.
            for (position, writes, commit) in [(3, true, false), (4, false, true)] {
                let mut txn = from.begin_write(WAIT, false).unwrap();
                txn.watch().unwrap();
                if writes {
                    txn.update(&pay(1, -30), None).unwrap();
                }
                let vote = crate::aside::Vote { word: answer(position), ..txn.watched().unwrap() };
                drop(txn);
                give(&logged(&from, |txn| txn.vote(position, 0, vote).unwrap()));
                assert_eq!(made.shard().votes.keys().copied().collect::<Vec<_>>(), [position]);
                assert_eq!(made.shard().ran, position);
                give(&logged(&from, |txn| _ = txn.outcome(position, commit).unwrap()));
                assert!(made.shard().votes.is_empty(), "it waits for an outcome it was given");
                assert_eq!(made.shard(), from.shard());
            }
            assert_eq!(balances(&made), [(1, 100), (2, 100), (3, 100)]);
        }
    }

    // What such a shard is given, and rid of, was let through by the
    // shard it is made from: a vote it has too holds none of it off.
    #[test]
    fn a_shard_being_made_is_not_held_off_by_the_votes_it_has() {
        let made = open(&Arc::new(MemVfs::new()), true);
        let mut txn = made.begin_write(WAIT, false).unwrap();
        txn.raw().unwrap().set_shard_key("accounts", 1).unwrap();
        txn.commit().unwrap();
        // Another of the same tables, with rows of its own.
        let other = open(&Arc::new(MemVfs::new()), true);
        let mut txn = other.begin_write(WAIT, false).unwrap();
        txn.raw().unwrap().set_shard_key("accounts", 1).unwrap();
        txn.delete(&Delete::from("accounts").whole(), None).unwrap();
        txn.insert(&Insert::into("accounts").set("id", 9).set("balance", 5).set("owner", "ida"), None).unwrap();
        txn.commit().unwrap();
        // Every row of the table is set aside.
        run(&made, 3, |txn| txn.query(&Query::table("accounts").planned(), None).map(|_| ())).unwrap();
        assert_eq!(held(&made, |txn| txn.update(&pay(1, 1), None).map(|_| ())), Some(3));
        let mut txn = made.begin_write(WAIT, false).unwrap();
        assert_eq!(txn.raw().unwrap().take_rows(&other.begin_read(), 10, &mut Default::default()).unwrap(), 1);
        txn.commit().unwrap();
        assert_eq!(balances(&made).len(), 4);
        let mut txn = made.begin_write(WAIT, false).unwrap();
        let tx = txn.raw().unwrap();
        tx.set_shard(1, 1);
        let mine = [1i64, 2, 3, 9].into_iter().filter(|id| database_protocol::shard::hash(&[Value::Int(*id)]) & 1 == 1).count();
        assert_eq!(tx.remove_foreign(10, &mut Default::default()).unwrap(), 4 - mine);
        txn.commit().unwrap();
        assert_eq!(balances(&made).len(), mine);
        assert!(mine < 4, "no row to be rid of");
        // Its own transactions are held off as before.
        assert_eq!(held(&made, |txn| txn.delete(&Delete::from("accounts").whole(), None).map(|_| ())), Some(3));
    }

    #[test]
    fn a_shard_takes_the_rows_whose_key_is_its_own_and_refuses_the_others() {
        let vfs = Arc::new(MemVfs::new());
        let mut db = open(&vfs, true);
        let mut txn = db.begin_write(WAIT, false).unwrap();
        let orders = TableDef::new("orders").column(ColumnDef::new("customer", Type::Int)).column(ColumnDef::new("n", Type::Int)).column(ColumnDef::new("price", Type::Float)).primary_key(["customer", "n"]);
        txn.ddl(&database_protocol::message::Ddl::CreateTable { def: orders, if_not_exists: false }, None).unwrap();
        let tx = txn.raw().unwrap();
        // Shard 1 of two: the keys whose hash ends in a 1.
        tx.set_shard(1, 1);
        tx.set_shard_key("orders", 1).unwrap();
        // The accounts are a reference table: every shard has every row.
        tx.set_shard_key("accounts", 0).unwrap();
        tx.set_map(4);
        // A key is columns of the primary key, of a type with one form.
        assert!(tx.set_shard_key("orders", 3).is_err());
        assert!(tx.set_shard_key("missing", 1).is_err());
        txn.commit().unwrap();

        let mine = |customer: i64| database_protocol::shard::hash(&[Value::Int(customer)]) & 1 == 1;
        for round in 0..2 {
            let mut taken = 0;
            for customer in 0..40i64 {
                let mut txn = db.begin_write(WAIT, false).unwrap();
                let inserted = txn.insert(&Insert::into("orders").set("customer", customer).set("n", round).set("price", 1.5), None);
                match inserted {
                    Ok(_) => {
                        assert!(mine(customer), "{customer}");
                        txn.commit().unwrap();
                        taken += 1;
                    }
                    Err(e) => {
                        assert!(!mine(customer), "{customer}");
                        let e = e.into_db();
                        assert_eq!(e.code, database_protocol::error::ErrorCode::WrongShard);
                        assert!(e.message.contains("version 4 of the map"), "{}", e.message);
                    }
                }
            }
            assert!((10..30).contains(&taken), "{taken}");
            let mut txn = db.begin_write(WAIT, false).unwrap();
            txn.insert(&Insert::into("accounts").set("id", 10 + round).set("balance", 0).set("owner", format!("o{round}")), None).unwrap();
            txn.commit().unwrap();
            if round == 0 {
                db.checkpoint().unwrap();
            }
            drop(db);
            db = open(&vfs, false);
            let shard = db.shard();
            assert_eq!((shard.number, shard.bits, shard.map, shard.keys.len()), (1, 1, 4, 2));
        }
        // A table that is dropped takes its key with it.
        let mut txn = db.begin_write(WAIT, false).unwrap();
        txn.ddl(&database_protocol::message::Ddl::DropTable { name: "orders".into(), if_exists: false }, None).unwrap();
        txn.commit().unwrap();
        assert_eq!(db.shard().keys.len(), 1);
    }
}
