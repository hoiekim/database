//! Transactions that run beside each other, against what running them
//! one after another gives.
//!
//! A fork that finds commits made beside it is carried over to the
//! newest version if no key written since is one it read (`db.rs`). If
//! the keys a fork notes left out anything it read, a commit would be
//! let through that had read what another changed: a lost update, or a
//! state that no order of the transactions gives. That fault shows
//! rarely and does not show twice. So:
//!
//! - **The model test** runs random transactions beside each other on
//!   one database, each stepped a statement at a time in a random
//!   order, and then runs those that committed one after another, in
//!   the order of their commits, on a second database. Every statement
//!   must answer on the second as its transaction was answered on the
//!   first, and the two databases must end the same. The transactions
//!   are drawn to meet in every way there is (the same row, a range and
//!   a row that appears in it, an index entry, a unique key, a foreign
//!   key from either side, a counter, a full-text index, a table that
//!   is not logged) and, in other cases, not to meet at all.
//! - **The same on threads**, where the forks really run at once.
//! - **One test for each way of meeting**, in which two transactions
//!   are stepped by hand to the interleaving that matters, and the one
//!   that read what the other changed is not carried.
//!
//! `SERIAL_SEEDS=20000 cargo test -p database-engine --test serial` for
//! a longer hunt.

mod common;

use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};

use common::{open, options, try_open_with, WAIT};
use database_engine::db::{Database, Joined, WriteTxn};
use database_engine::eval::Drawn;
use database_engine::vfs::{MemVfs, Rng};
use database_protocol::error::ErrorCode;
use database_protocol::expr::*;
use database_protocol::message::{Ddl, RowSet};
use database_protocol::query::*;
use database_protocol::schema::*;
use database_protocol::value::{Type, Value};

// ------------------------------------------------------------ the schema

/// A parent table with a unique name, an index by owner, a full-text
/// index and a check.
fn shelves() -> TableDef {
    TableDef::new("shelves")
        .column(ColumnDef::new("id", Type::Int))
        .column(ColumnDef::new("owner", Type::Int))
        .column(ColumnDef::new("name", Type::Text))
        .column(ColumnDef::new("note", Type::Text).default(""))
        .column(ColumnDef::new("stock", Type::Int).default(0))
        .primary_key(["id"])
        .unique("shelves_name", ["name"])
        .index(IndexDef::new("shelves_owner").on(["owner", "id"]))
        .index(IndexDef::new("shelves_search").on(["owner"]).full_text(TextConfig::Simple, [(col("note"), 1.0)]))
        .check("stock_not_negative", col("stock").ge(0))
}

/// A child of `shelves` twice over: deleted with its shelf, and let go
/// of by its spare. Its rows are numbered by a counter and carry a
/// random id and the clock.
fn books() -> TableDef {
    TableDef::new("books")
        .column(ColumnDef::new("id", Type::Int).auto_increment())
        .column(ColumnDef::new("shelf", Type::Int))
        .column(ColumnDef::new("spare", Type::Int).nullable())
        .column(ColumnDef::new("title", Type::Text))
        .column(ColumnDef::new("token", Type::Uuid).default_random_uuid())
        .column(ColumnDef::new("at", Type::Timestamp).default_now())
        .primary_key(["id"])
        .index(IndexDef::new("books_shelf").on(["shelf", "id"]))
        .index(IndexDef::new("books_spare").on(["spare"]))
        .foreign_key(["shelf"], "shelves", OnDelete::Cascade)
        .foreign_key(["spare"], "shelves", OnDelete::SetNull)
}

/// A child of `books` that keeps its book from being deleted, with no
/// index on the book: its rows are found by reading the table.
fn loans() -> TableDef {
    TableDef::new("loans")
        .column(ColumnDef::new("id", Type::Int).auto_increment())
        .column(ColumnDef::new("book", Type::Int))
        .primary_key(["id"])
        .foreign_key(["book"], "books", OnDelete::Restrict)
}

/// A child of `shelves` by its unique name, with no index on the name:
/// the name cannot change, nor the shelf go, while a label holds it.
fn labels() -> TableDef {
    TableDef::new("labels")
        .column(ColumnDef::new("id", Type::Int).auto_increment())
        .column(ColumnDef::new("shelf_name", Type::Text))
        .primary_key(["id"])
        .foreign_key_to(["shelf_name"], "shelves", ["name"], OnDelete::Restrict)
}

/// A child of `shelves` whose own key starts with its shelf's.
fn stamps() -> TableDef {
    TableDef::new("stamps")
        .column(ColumnDef::new("shelf", Type::Int))
        .column(ColumnDef::new("n", Type::Int))
        .primary_key(["shelf", "n"])
        .foreign_key(["shelf"], "shelves", OnDelete::Cascade)
}

/// Counters that need not survive a crash.
fn hits() -> TableDef {
    TableDef::new("hits").column(ColumnDef::new("key", Type::Text)).column(ColumnDef::new("n", Type::Int)).primary_key(["key"]).volatile()
}

const WORDS: [&str; 5] = ["oak", "pine", "birch", "elm", "ash"];

fn shelf(id: i64, owner: i64, name: &str, note: &str, stock: i64) -> Insert {
    Insert::into("shelves").set("id", id).set("owner", owner).set("name", name).set("note", note).set("stock", stock)
}

/// Makes the tables in a new database, with a few rows to begin on.
fn create(engine: &database_engine::engine::Engine, name: &str, rows: i64) -> Arc<Database> {
    let db = engine.create_database(name).unwrap();
    let mut txn = db.begin_write(WAIT, false).unwrap();
    for def in [shelves(), books(), loans(), labels(), stamps(), hits()] {
        txn.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
    }
    for id in 0..rows {
        txn.insert(&shelf(id, id % 3, &format!("seed{id}"), WORDS[id as usize % 5], 5), None).unwrap();
    }
    txn.commit().unwrap();
    db
}

// ------------------------------------------------------- the statements

#[derive(Clone, Debug)]
enum Stmt {
    Query(Query),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
    Ddl(Ddl),
    Savepoint(String),
    RollbackTo(String),
}

/// What a statement answered: its rows, or the kind of its failure.
type Answer = Result<RowSet, ErrorCode>;

fn run(txn: &mut WriteTxn, stmt: &Stmt) -> Answer {
    let nothing = |()| RowSet::default();
    match stmt {
        Stmt::Query(q) => txn.query(q, None),
        Stmt::Insert(ins) => txn.insert(ins, None),
        Stmt::Update(upd) => txn.update(upd, None),
        Stmt::Delete(del) => txn.delete(del, None),
        Stmt::Ddl(ddl) => txn.ddl(ddl, None).map(nothing),
        Stmt::Savepoint(name) => txn.savepoint(name).map(nothing),
        Stmt::RollbackTo(name) => txn.rollback_to(name).map(nothing),
    }
    .map_err(|e| e.into_db().code)
}

/// A statement a transaction ran, what it was answered, and what the
/// statement drew.
#[derive(Clone, Debug)]
struct Ran {
    stmt: Stmt,
    answer: Answer,
    drawn: Vec<Drawn>,
}

/// A transaction that committed: enough to run it again alone.
#[derive(Clone, Debug)]
struct Committed {
    now: i64,
    ran: Vec<Ran>,
}

/// What a transaction is to do next. Most steps are a statement fixed
/// when the transaction was drawn; two depend on what it is answered.
#[derive(Clone, Debug)]
enum Step {
    Do(Stmt),
    /// A statement that may fail, inside a savepoint that is returned
    /// to if it does: the transaction goes on either way.
    Try(Stmt),
    /// Reads a shelf's stock and writes it back one higher, the sum
    /// worked out by the transaction's owner: lost, if another does the
    /// same between the two.
    Bump(i64),
}

/// How the transactions of a case are drawn to meet.
#[derive(Clone, Copy, Debug)]
struct Shape {
    /// Shelves' ids, names and counters' keys are drawn below this.
    space: u64,
    /// With a lane, a transaction keeps to ids of its own: no two meet.
    lanes: bool,
}

struct Draw<'a> {
    rng: &'a mut Rng,
    shape: Shape,
    /// The transaction's lane: which ids are its own when no two meet.
    lane: u64,
}

impl Draw<'_> {
    fn id(&mut self) -> i64 {
        if self.shape.lanes {
            (1000 * (self.lane + 1) + self.rng.below(4)) as i64
        } else {
            self.rng.below(self.shape.space) as i64
        }
    }

    fn owner(&mut self) -> i64 {
        if self.shape.lanes {
            // An owner of its own too: the index by owner and the
            // full-text index are read by owner.
            (10 + self.lane) as i64
        } else {
            self.rng.below(3) as i64
        }
    }

    fn name(&mut self) -> String {
        if self.shape.lanes {
            format!("lane{}-{}", self.lane, self.rng.below(1_000_000))
        } else {
            format!("n{}", self.rng.below(self.shape.space * 2))
        }
    }

    fn word(&mut self) -> &'static str {
        WORDS[self.rng.below(5) as usize]
    }

    fn note(&mut self) -> String {
        (0..self.rng.below(4)).map(|_| self.word()).collect::<Vec<_>>().join(" ")
    }

    fn book(&mut self) -> i64 {
        1 + self.rng.below(self.shape.space * 2) as i64
    }

    /// One step of a transaction.
    fn step(&mut self) -> Step {
        let lanes = self.shape.lanes;
        // A transaction in a lane makes the first seventeen kinds, and
        // the two after 31, which read by a way in the server chooses
        // and stay in their lane as well.
        let kind = match self.rng.below(if lanes { 19 } else { 36 }) {
            kind if lanes && kind >= 17 => kind + 15,
            kind => kind,
        };
        match kind {
            // A row by its key.
            0 => Step::Do(Stmt::Query(Query::table("shelves").key([self.id()]))),
            // The first rows from a key on, or the last before it: a
            // range that ends where its limit does.
            1 => {
                let limit = 1 + self.rng.below(3);
                // A transaction in a lane reads to the end of its lane.
                if lanes {
                    let lane = 1000 * (self.lane as i64 + 1);
                    let within = KeyRange::new(Bound::included([self.id()]), Bound::excluded([lane + 4]));
                    return Step::Do(Stmt::Query(Query::table("shelves").range(within).limit(limit)));
                }
                let from = KeyRange::new(Bound::included([self.id()]), Bound::Unbounded);
                let till = KeyRange::new(Bound::Unbounded, Bound::excluded([self.id()]));
                Step::Do(Stmt::Query(if self.rng.chance(2) { Query::table("shelves").range(from).limit(limit) } else { Query::table("shelves").range(till).reverse().limit(limit) }))
            }
            // An owner's rows through the index, all or the first few.
            2 => {
                let q = Query::table("shelves").index("shelves_owner", KeyRange::eq([self.owner()])).columns(["id", "stock"]);
                Step::Do(Stmt::Query(if self.rng.chance(2) { q.limit(2) } else { q }))
            }
            // A row by its unique name, there or not.
            3 => Step::Do(Stmt::Query(Query::table("shelves").index("shelves_name", KeyRange::eq([self.name()])))),
            // A search.
            4 => Step::Do(Stmt::Query(Query::table("shelves").search("shelves_search", [self.owner()], self.word()).columns(["id", "note"]))),
            // How many rows an owner has, and their stock together.
            5 => Step::Do(Stmt::Query(Query::table("shelves").index("shelves_owner", KeyRange::eq([self.owner()])).select("n", count()).select("stock", sum(col("stock"))))),
            // A new shelf, which fails if its id or its name is taken.
            6 | 7 => Step::Try(Stmt::Insert(shelf(self.id(), self.owner(), &self.name(), &self.note(), self.rng.below(4) as i64))),
            // The same, giving way to the row that is there.
            8 => Step::Do(Stmt::Insert(shelf(self.id(), self.owner(), &self.name(), &self.note(), 1).on_conflict_do_nothing().returning(["id"]))),
            // The same, adding to the row that is there.
            9 => Step::Try(Stmt::Insert(shelf(self.id(), self.owner(), &self.name(), "", 1).on_conflict_update(PRIMARY).update("stock", col("stock").add(excluded("stock"))).returning(["id", "stock"]))),
            // A change to one row: its stock, its owner, its words, its name.
            10 => Step::Do(Stmt::Update(Update::table("shelves").key([self.id()]).set("stock", col("stock").add(1)).returning(["stock"]))),
            11 => Step::Try(Stmt::Update(Update::table("shelves").key([self.id()]).set("stock", col("stock").add(-3)))),
            12 => Step::Do(Stmt::Update(Update::table("shelves").key([self.id()]).set("note", self.note()).set("owner", self.owner()))),
            13 => Step::Try(Stmt::Update(Update::table("shelves").key([self.id()]).set("name", self.name()))),
            14 => Step::Bump(self.id()),
            // A counter in a table that is not logged.
            15 => {
                let key = if lanes { format!("lane{}", self.lane) } else { format!("k{}", self.rng.below(3)) };
                Step::Do(Stmt::Insert(Insert::into("hits").set("key", key).set("n", 1).on_conflict_update(PRIMARY).update("n", col("n").add(1)).returning(["n"])))
            }
            // A shelf deleted, with its books; refused if one is on loan.
            16 => Step::Try(Stmt::Delete(Delete::from("shelves").key([self.id()]))),
            // From here on, statements that reach across rows, which a
            // transaction that keeps to its lane does not make.
            // A change to all an owner has.
            17 => Step::Do(Stmt::Update(Update::table("shelves").index("shelves_owner", KeyRange::eq([self.owner()])).set("stock", col("stock").add(1)))),
            // A book on a shelf, which fails if the shelf is not there.
            18 | 19 => {
                let spare = if self.rng.chance(2) { val(self.id()) } else { null() };
                Step::Try(Stmt::Insert(Insert::into("books").set("shelf", self.id()).set("spare", spare).set("title", self.note()).returning(["id", "shelf"])))
            }
            // A shelf's books, read and renamed.
            20 => Step::Do(Stmt::Query(Query::table("books").index("books_shelf", KeyRange::eq([self.id()])).columns(["id", "spare", "title"]))),
            21 => Step::Do(Stmt::Update(Update::table("books").index("books_shelf", KeyRange::eq([self.id()])).set("title", self.note()))),
            // A book lent, which fails if the book is not there; a book
            // deleted, which fails if it is lent; a loan ended.
            22 => Step::Try(Stmt::Insert(Insert::into("loans").set("book", self.book()).returning(["id"]))),
            23 => Step::Try(Stmt::Delete(Delete::from("books").key([self.book()]))),
            24 => Step::Do(Stmt::Delete(Delete::from("loans").filter(col("book").eq(self.book())))),
            // Shelves that hold a book, by a query inside the filter.
            25 => Step::Do(Stmt::Query(
                Query::table("shelves").index("shelves_owner", KeyRange::eq([self.owner()])).filter(exists(Query::table("books").index("books_shelf", KeyRange::eq([col("shelves.id")])))).columns(["id"]),
            )),
            // A label on a shelf's name, which fails if no shelf has it;
            // labels taken off.
            26 | 27 => Step::Try(Stmt::Insert(Insert::into("labels").set("shelf_name", self.name()).returning(["id"]))),
            28 => Step::Do(Stmt::Delete(Delete::from("labels").filter(col("shelf_name").eq(self.name())))),
            // A stamp on a shelf, numbered by the transaction's owner;
            // a shelf's stamps.
            29 => Step::Try(Stmt::Insert(Insert::into("stamps").set("shelf", self.id()).set("n", self.rng.below(3) as i64))),
            30 => Step::Do(Stmt::Query(Query::table("stamps").range(KeyRange::eq([self.id()])))),
            // From here on, statements that name no way in: the server
            // reads a range off their filter. An owner's rows, which it
            // finds through the index by owner.
            32 => Step::Do(Stmt::Query(Query::table("shelves").filter(col("owner").eq(self.owner())).columns(["id", "stock"]))),
            // A run of keys, which it reads from the rows themselves.
            33 => {
                let from = self.id();
                Step::Do(Stmt::Query(Query::table("shelves").filter(col("id").ge(from).and(col("id").lt(from + 3))).columns(["id", "name"])))
            }
            // Rows changed that are found the same way.
            34 => Step::Do(Stmt::Update(Update::table("shelves").filter(col("owner").eq(self.owner()).and(col("stock").lt(3))).set("stock", col("stock").add(1)))),
            // The first of an owner's rows in the index's own order.
            35 => Step::Do(Stmt::Query(Query::table("shelves").filter(col("owner").eq(self.owner())).order_by(col("id")).limit(2).columns(["id"]))),
            // Every row past a key deleted, books and all.
            _ => Step::Try(Stmt::Delete(Delete::from("shelves").range(KeyRange::new(Bound::included([self.id()]), Bound::Unbounded)).filter(col("stock").gt(6)))),
        }
    }
}

// ------------------------------------------- one transaction, stepped

/// A fork and what is left for it to do.
struct Open {
    txn: WriteTxn,
    steps: Vec<Step>,
    ran: Vec<Ran>,
    /// Savepoints taken so far, for their names.
    savepoints: usize,
}

impl Open {
    fn begin(db: &Arc<Database>, steps: Vec<Step>) -> Open {
        Open { txn: db.begin_fork().unwrap(), steps, ran: Vec::new(), savepoints: 0 }
    }

    /// Runs one statement and keeps it with its answer.
    fn ran(&mut self, stmt: Stmt) -> Answer {
        let answer = run(&mut self.txn, &stmt);
        let drawn = self.txn.take_drawn();
        self.ran.push(Ran { stmt, answer: answer.clone(), drawn });
        answer
    }

    /// Takes the next step. Returns false once nothing is left, or the
    /// transaction has failed and can only be rolled back.
    fn step(&mut self) -> bool {
        if self.steps.is_empty() || self.txn.has_failed() {
            return false;
        }
        match self.steps.remove(0) {
            Step::Do(stmt) => {
                let _ = self.ran(stmt);
            }
            Step::Try(stmt) => {
                self.savepoints += 1;
                let name = format!("s{}", self.savepoints);
                self.ran(Stmt::Savepoint(name.clone())).unwrap();
                if self.ran(stmt).is_err() {
                    self.ran(Stmt::RollbackTo(name)).unwrap();
                }
            }
            Step::Bump(id) => {
                let read = self.ran(Stmt::Query(Query::table("shelves").key([id]).columns(["stock"])));
                if let Ok(RowSet { rows, .. }) = read {
                    if let Some(Value::Int(stock)) = rows.first().map(|row| &row[0]) {
                        let _ = self.ran(Stmt::Update(Update::table("shelves").key([id]).set("stock", stock + 1)));
                    }
                }
            }
        }
        true
    }
}

/// How a fork's commit went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Went {
    /// It had written nothing, or had failed: there was nothing to commit.
    Nothing,
    AsItStood,
    Carried,
    RunAgain,
    Conflict,
}

/// Runs a transaction's statements again in `again`, as the server does
/// for a fork that was not carried: each is given what it drew and must
/// answer as it did.
fn answers_the_same(again: &mut WriteTxn, ran: &[Ran]) -> bool {
    ran.iter().all(|step| {
        again.give(&step.drawn);
        let answer = run(again, &step.stmt);
        again.take_drawn();
        answer == step.answer
    })
}

/// Commits a fork the way the server does: as it stands, carried over,
/// or run again and compared. Returns how it went, and for a commit the
/// version it made.
fn commit(db: &Arc<Database>, open: Open) -> (Went, Option<(u64, Committed)>) {
    let Open { mut txn, ran, .. } = open;
    if txn.has_failed() || !txn.has_written() {
        return (Went::Nothing, None);
    }
    let record = Committed { now: txn.now(), ran };
    let went = match txn.join(WAIT, true).unwrap() {
        Joined::AsItStood => Went::AsItStood,
        Joined::Carried => Went::Carried,
        Joined::No => {
            drop(txn);
            txn = db.begin_write(WAIT, false).unwrap();
            txn.set_now(record.now);
            if !answers_the_same(&mut txn, &record.ran) {
                return (Went::Conflict, None);
            }
            Went::RunAgain
        }
    };
    match txn.commit_start().unwrap() {
        Some(committed) => {
            let version = committed.version();
            committed.wait().unwrap();
            (went, Some((version, record)))
        }
        // Run again, it may come to change nothing: every row it would
        // have written was gone.
        None => (went, None),
    }
}

/// Runs the committed transactions one after another on `alone`, each
/// statement checked against the answer its transaction was given.
fn run_alone(alone: &Arc<Database>, committed: &[Committed], seed: u64) {
    for (n, record) in committed.iter().enumerate() {
        let mut txn = alone.begin_write(WAIT, false).unwrap();
        txn.set_now(record.now);
        for (s, step) in record.ran.iter().enumerate() {
            txn.give(&step.drawn);
            let answer = run(&mut txn, &step.stmt);
            txn.take_drawn();
            assert_eq!(
                answer, step.answer,
                "seed {seed}: statement {s} of the committed transaction {n} was answered otherwise than it answers when the transactions run one after another\n{:#?}",
                step.stmt
            );
        }
        txn.commit().unwrap();
    }
}

/// Everything a database holds, read by key and through each index.
fn contents(db: &Arc<Database>) -> Vec<(String, RowSet)> {
    let txn = db.begin_read();
    let mut out = Vec::new();
    let mut read = |what: String, q: Query| out.push((what, txn.query(&q, None).unwrap()));
    for table in ["shelves", "books", "loans", "labels", "stamps", "hits"] {
        read(table.to_string(), Query::table(table));
    }
    read("shelves by name".to_string(), Query::table("shelves").index("shelves_name", KeyRange::all()));
    read("shelves by owner".to_string(), Query::table("shelves").index("shelves_owner", KeyRange::all()));
    read("books by shelf".to_string(), Query::table("books").index("books_shelf", KeyRange::all()));
    let owners = txn.query(&Query::table("shelves").select("owner", col("owner")).distinct(), None).unwrap();
    for owner in owners.rows.iter().map(|row| row[0].clone()) {
        for word in WORDS {
            let mut found = txn.query(&Query::table("shelves").search("shelves_search", [owner.clone()], word).columns(["id"]), None).unwrap();
            found.rows.sort_by_key(|row| format!("{row:?}"));
            out.push((format!("search for {word} of {owner:?}"), found));
        }
    }
    out
}

/// The two databases hold the same, and their files are consistent.
fn assert_same(beside: &Arc<Database>, alone: &Arc<Database>, seed: u64) {
    let (a, b) = (contents(beside), contents(alone));
    for ((what, got), (_, want)) in a.iter().zip(&b) {
        assert_eq!(got, want, "seed {seed}: {what} differs from what the transactions give run one after another");
    }
    assert_eq!(a.len(), b.len(), "seed {seed}");
    beside.check().unwrap_or_else(|e| panic!("seed {seed}: {e:?}"));
    alone.check().unwrap_or_else(|e| panic!("seed {seed}: {e:?}"));
}

#[derive(Default, Debug)]
struct Tally {
    as_it_stood: u64,
    carried: u64,
    run_again: u64,
    conflicts: u64,
    statements: u64,
}

impl Tally {
    fn note(&mut self, went: Went) {
        match went {
            Went::Nothing => {}
            Went::AsItStood => self.as_it_stood += 1,
            Went::Carried => self.carried += 1,
            Went::RunAgain => self.run_again += 1,
            Went::Conflict => self.conflicts += 1,
        }
    }
}

fn seeds(default: u64) -> u64 {
    std::env::var("SERIAL_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

/// One case: a few rounds of transactions stepped beside each other.
fn case(seed: u64, tally: &mut Tally) {
    let mut rng = Rng::new(seed);
    let shape = match seed % 4 {
        // Nothing meets.
        0 => Shape { space: 0, lanes: true },
        // Everything meets.
        1 => Shape { space: 4, lanes: false },
        2 => Shape { space: 12, lanes: false },
        _ => Shape { space: 60, lanes: false },
    };
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let rows = if shape.lanes { 0 } else { shape.space as i64 / 2 };
    let (beside, alone) = (create(&engine, "beside", rows), create(&engine, "alone", rows));
    let mut committed: Vec<(u64, Committed)> = Vec::new();
    let mut lane = 0;
    for _ in 0..1 + rng.below(4) {
        let mut open: Vec<Open> = Vec::new();
        let mut to_begin = 2 + rng.below(4);
        while to_begin > 0 || !open.is_empty() {
            match rng.below(12) {
                // Another transaction begins.
                0..=2 if to_begin > 0 => {
                    to_begin -= 1;
                    lane += 1;
                    let mut draw = Draw { rng: &mut rng, shape, lane };
                    let steps = (0..1 + draw.rng.below(5)).map(|_| draw.step()).collect();
                    open.push(Open::begin(&beside, steps));
                }
                // A transaction that is its own statement, as a writer.
                3 if !shape.lanes => {
                    let mut draw = Draw { rng: &mut rng, shape, lane: 0 };
                    let stmt = if draw.rng.chance(8) {
                        // A change of schema: no fork open beside it is
                        // carried past it.
                        let extra = ColumnDef::new("extra", Type::Int).default(7);
                        let by_stock = IndexDef::new("shelves_stock").on(["stock", "id"]);
                        Stmt::Ddl(match draw.rng.below(4) {
                            0 => Ddl::AddColumn { table: "shelves".into(), column: extra, if_not_exists: true },
                            1 => Ddl::DropColumn { table: "shelves".into(), column: "extra".into(), if_exists: true },
                            2 => Ddl::CreateIndex { table: "shelves".into(), index: by_stock, if_not_exists: true },
                            _ => Ddl::DropIndex { table: "shelves".into(), index: "shelves_stock".into(), if_exists: true },
                        })
                    } else {
                        loop {
                        // Not one that draws: a writer's draws are not kept.
                        match draw.step() {
                            Step::Do(stmt) | Step::Try(stmt) if !matches!(&stmt, Stmt::Insert(ins) if ins.table != "shelves" && ins.table != "hits" && ins.table != "stamps") => break stmt,
                            _ => continue,
                        }
                        }
                    };
                    let mut txn = beside.begin_write(WAIT, false).unwrap();
                    let now = txn.now();
                    let answer = run(&mut txn, &stmt);
                    if answer.is_ok() {
                        if let Some(done) = txn.commit_start().unwrap() {
                            let version = done.version();
                            done.wait().unwrap();
                            committed.push((version, Committed { now, ran: vec![Ran { stmt, answer, drawn: Vec::new() }] }));
                        }
                    }
                }
                // Full-text segments merged beside them, or a checkpoint.
                4 => {
                    if rng.chance(3) {
                        let _ = beside.merge_text_segments(&|| false).unwrap();
                    } else if rng.chance(4) {
                        beside.checkpoint().unwrap();
                    }
                }
                // One of them takes a step, or commits if it has none left.
                _ if !open.is_empty() => {
                    let at = rng.below(open.len() as u64) as usize;
                    tally.statements += 1;
                    if !open[at].step() {
                        let done = open.swap_remove(at);
                        if rng.chance(12) {
                            continue;
                        }
                        let (went, record) = commit(&beside, done);
                        tally.note(went);
                        if shape.lanes {
                            assert!(matches!(went, Went::Nothing | Went::AsItStood | Went::Carried), "seed {seed}: a transaction that met no other was not carried: {went:?}");
                        }
                        committed.extend(record);
                    }
                }
                _ => {}
            }
        }
    }
    committed.sort_by_key(|(version, _)| *version);
    let committed: Vec<Committed> = committed.into_iter().map(|(_, record)| record).collect();
    run_alone(&alone, &committed, seed);
    assert_same(&beside, &alone, seed);
    assert_eq!(beside.carries_failed.load(Relaxed), 0, "seed {seed}: a fork no key had touched could not be carried");
    // And what was acknowledged is what a restart finds, after a power
    // cut that loses everything not yet synced.
    if seed.is_multiple_of(3) {
        let image = vfs.crash_image_with(&mut |_| database_engine::vfs::Fate::Lost);
        drop((beside, alone, engine));
        let engine = try_open_with(&image, options()).unwrap();
        let (beside, alone) = (engine.database("beside").unwrap(), engine.database("alone").unwrap());
        // Counters that are not logged are empty on both.
        assert_same(&beside, &alone, seed);
    }
}

#[test]
fn transactions_stepped_beside_each_other_give_what_some_order_of_them_gives() {
    // R-X2, R-X1, R-X10
    let mut tally = Tally::default();
    let cases = seeds(600);
    for seed in 0..cases {
        case(seed, &mut tally);
    }
    println!("{cases} cases: {tally:?}");
    // Each way a commit can go was gone, many times.
    if cases >= 600 {
        assert!(tally.carried > 300 && tally.as_it_stood > 100 && tally.run_again > 30 && tally.conflicts > 100, "{tally:?}");
    }
}

#[test]
fn transactions_on_threads_give_what_the_order_of_their_commits_gives() {
    // R-X2
    let rounds = seeds(600) / 100;
    let mut tally = Tally::default();
    for seed in 0..rounds.max(2) {
        let shape = if seed % 2 == 0 { Shape { space: 16, lanes: false } } else { Shape { space: 0, lanes: true } };
        let vfs = MemVfs::new();
        let engine = open(&vfs);
        let rows = if shape.lanes { 0 } else { 8 };
        let (beside, alone) = (create(&engine, "beside", rows), create(&engine, "alone", rows));
        let committed: Arc<Mutex<Vec<(u64, Committed)>>> = Arc::default();
        let went: Arc<Mutex<Vec<Went>>> = Arc::default();
        let threads: Vec<_> = (0..4u64)
            .map(|thread| {
                let (beside, committed, went) = (beside.clone(), committed.clone(), went.clone());
                std::thread::spawn(move || {
                    let mut rng = Rng::new(seed * 31 + thread);
                    for n in 0..60 {
                        let mut draw = Draw { rng: &mut rng, shape, lane: thread * 1000 + n };
                        let steps = (0..1 + draw.rng.below(4)).map(|_| draw.step()).collect();
                        let mut open = Open::begin(&beside, steps);
                        while open.step() {
                            if rng.chance(3) {
                                std::thread::yield_now();
                            }
                        }
                        let (how, record) = commit(&beside, open);
                        went.lock().unwrap().push(how);
                        committed.lock().unwrap().extend(record);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        for how in went.lock().unwrap().iter() {
            tally.note(*how);
            if shape.lanes {
                assert!(matches!(how, Went::Nothing | Went::AsItStood | Went::Carried), "seed {seed}: a transaction that met no other was not carried: {how:?}");
            }
        }
        let mut committed = std::mem::take(&mut *committed.lock().unwrap());
        committed.sort_by_key(|(version, _)| *version);
        let committed: Vec<Committed> = committed.into_iter().map(|(_, record)| record).collect();
        run_alone(&alone, &committed, seed);
        assert_same(&beside, &alone, seed);
        assert_eq!(beside.carries_failed.load(Relaxed), 0, "seed {seed}");
    }
    println!("{tally:?}");
    assert!(tally.carried > 0, "{tally:?}");
}

// ------------------------------------- each way of meeting, by hand

/// A database with shelves 0 to 5, owned by 0, 1 and 2 in turn, named
/// `seed0` to `seed5`, each with one word and a stock of 5.
fn six_shelves() -> (database_engine::engine::Engine, Arc<Database>) {
    let engine = open(&MemVfs::new());
    let db = create(&engine, "beside", 6);
    (engine, db)
}

fn fork_that_ran(db: &Arc<Database>, stmts: &[Stmt]) -> Open {
    let mut open = Open::begin(db, stmts.iter().cloned().map(Step::Do).collect());
    while open.step() {}
    open
}

/// Begins two forks on one version, runs the statements of each, and
/// commits the first and then the second. Returns how the second's
/// commit went, and the database.
fn second_beside_first(first: &[Stmt], second: &[Stmt]) -> (Went, Arc<Database>) {
    let (engine, db) = six_shelves();
    let (a, b) = (fork_that_ran(&db, first), fork_that_ran(&db, second));
    assert_eq!(commit(&db, a).0, Went::AsItStood);
    let went = commit(&db, b).0;
    assert_eq!(db.carries_failed.load(Relaxed), 0);
    db.check().unwrap();
    drop(engine);
    (went, db)
}

fn stock(db: &Arc<Database>, id: i64) -> Option<i64> {
    let rows = db.begin_read().query(&Query::table("shelves").key([id]).columns(["stock"]), None).unwrap().rows;
    rows.first().map(|row| if let Value::Int(n) = row[0] { n } else { panic!("{row:?}") })
}

fn rows_of(db: &Arc<Database>, q: Query) -> usize {
    db.begin_read().query(&q, None).unwrap().rows.len()
}

fn read(q: Query) -> Stmt {
    Stmt::Query(q)
}

fn add_stock(id: i64, n: i64) -> Stmt {
    Stmt::Update(Update::table("shelves").key([id]).set("stock", col("stock").add(n)))
}

fn new_shelf(id: i64, owner: i64, name: &str, note: &str) -> Stmt {
    Stmt::Insert(shelf(id, owner, name, note, 1))
}

fn new_book(shelf: i64) -> Stmt {
    Stmt::Insert(Insert::into("books").set("shelf", shelf).set("title", "a book").returning(["id"]))
}

#[test]
fn transactions_on_different_rows_are_both_committed_and_the_second_is_not_run_again() {
    // R-X2
    let (went, db) = second_beside_first(&[add_stock(1, 10)], &[read(Query::table("shelves").key([2])), add_stock(2, 100)]);
    assert_eq!(went, Went::Carried);
    assert_eq!((stock(&db, 1), stock(&db, 2)), (Some(15), Some(105)));
}

#[test]
fn a_row_read_and_then_changed_by_another_is_a_conflict() {
    // R-X2: the second read shelf 1 to decide what to write to shelf 2.
    let reads_one = [read(Query::table("shelves").key([1]).columns(["stock"])), add_stock(2, 100)];
    let (went, db) = second_beside_first(&[add_stock(1, 10)], &reads_one);
    assert_eq!(went, Went::Conflict);
    assert_eq!((stock(&db, 1), stock(&db, 2)), (Some(15), Some(5)));
    // A row beside the one it read is no conflict.
    assert_eq!(second_beside_first(&[add_stock(0, 10)], &reads_one).0, Went::Carried);
    assert_eq!(second_beside_first(&[add_stock(3, 10)], &reads_one).0, Went::Carried);
}

#[test]
fn of_two_that_read_a_row_and_write_it_back_changed_the_second_loses() {
    // R-X2, R-X3: neither update is lost.
    let bump = |db: &Arc<Database>| {
        let mut open = Open::begin(db, vec![Step::Bump(1)]);
        while open.step() {}
        open
    };
    let (_engine, db) = six_shelves();
    let (a, b) = (bump(&db), bump(&db));
    assert_eq!(commit(&db, a).0, Went::AsItStood);
    assert_eq!(commit(&db, b).0, Went::Conflict);
    assert_eq!(stock(&db, 1), Some(6));
}

#[test]
fn two_that_write_one_row_without_reading_it_first_are_not_carried_past_each_other() {
    // R-X2: both add to the row; run again, the second adds to what the
    // first left.
    let (went, db) = second_beside_first(&[add_stock(1, 10)], &[add_stock(1, 100)]);
    assert_eq!(went, Went::RunAgain);
    assert_eq!(stock(&db, 1), Some(115));
}

#[test]
fn a_row_that_appears_in_a_range_that_was_read_is_a_conflict() {
    // R-X2: a phantom. The range held nothing when it was read.
    let range = |from: i64, to: i64| Query::table("shelves").range(KeyRange::new(Bound::included([from]), Bound::excluded([to]))).select("n", count());
    let counts = [read(range(10, 20)), add_stock(2, 100)];
    assert_eq!(second_beside_first(&[new_shelf(15, 0, "new", "")], &counts).0, Went::Conflict);
    assert_eq!(second_beside_first(&[new_shelf(10, 0, "new", "")], &counts).0, Went::Conflict);
    // At its end and past it, a row is outside.
    assert_eq!(second_beside_first(&[new_shelf(20, 0, "new", "")], &counts).0, Went::Carried);
    assert_eq!(second_beside_first(&[new_shelf(9, 0, "new", "")], &counts).0, Went::Carried);
    // A row deleted from a range that was read is one too.
    let counts = [read(range(0, 3)), add_stock(4, 100)];
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([1]))], &counts).0, Went::Conflict);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([3]))], &counts).0, Went::Carried);
}

#[test]
fn a_range_cut_short_by_its_limit_was_read_only_as_far_as_it_went() {
    // R-X2, R-Q4
    let first_two = [read(Query::table("shelves").range(KeyRange::new(Bound::included([1]), Bound::Unbounded)).limit(2).columns(["id"])), add_stock(5, 100)];
    // Shelves 1 and 2 were given. A row between them, or one of them,
    // changes the answer; a row after them does not.
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([2]))], &first_two).0, Went::Conflict);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([1]))], &first_two).0, Went::Conflict);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([3]))], &first_two).0, Went::Carried);
    assert_eq!(second_beside_first(&[new_shelf(7, 0, "new", "")], &first_two).0, Went::Carried);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([0]))], &first_two).0, Went::Carried);
    // Backwards from a key: shelves 3 and 2.
    let last_two = [read(Query::table("shelves").range(KeyRange::new(Bound::Unbounded, Bound::excluded([4]))).reverse().limit(2).columns(["id"])), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([2]))], &last_two).0, Went::Conflict);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([1]))], &last_two).0, Went::Carried);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([4]))], &last_two).0, Went::Carried);
}

#[test]
fn an_entry_that_joins_or_leaves_a_range_of_an_index_that_was_read_is_a_conflict() {
    // R-X2: shelves 1 and 4 are owner 1's.
    let of_owner_1 = [read(Query::table("shelves").index("shelves_owner", KeyRange::eq([1])).columns(["id"])), add_stock(5, 100)];
    let give = |id: i64, owner: i64| Stmt::Update(Update::table("shelves").key([id]).set("owner", owner));
    assert_eq!(second_beside_first(&[give(0, 1)], &of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[give(4, 2)], &of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[new_shelf(9, 1, "new", "")], &of_owner_1).0, Went::Conflict);
    // Another owner's entries are another range of the index.
    assert_eq!(second_beside_first(&[give(0, 2)], &of_owner_1).0, Went::Carried);
    assert_eq!(second_beside_first(&[new_shelf(9, 2, "new", "")], &of_owner_1).0, Went::Carried);
}

#[test]
fn a_row_reached_through_an_index_and_changed_where_the_index_does_not_look_is_a_conflict() {
    // R-X2: the entry stays as it is; the row it leads to does not.
    let stock_of_owner_1 = [read(Query::table("shelves").index("shelves_owner", KeyRange::eq([1])).columns(["stock"])), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[add_stock(4, 1)], &stock_of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[add_stock(3, 1)], &stock_of_owner_1).0, Went::Carried);
}

#[test]
fn of_two_that_take_one_unique_key_the_second_loses() {
    // R-X2, R-S3, R-X3
    let (went, db) = second_beside_first(&[new_shelf(50, 0, "taken", "")], &[new_shelf(51, 0, "taken", "")]);
    assert_eq!(went, Went::Conflict);
    assert_eq!(rows_of(&db, Query::table("shelves").index("shelves_name", KeyRange::eq(["taken"]))), 1);
    // Another name is another key.
    assert_eq!(second_beside_first(&[new_shelf(50, 0, "taken", "")], &[new_shelf(51, 0, "free", "")]).0, Went::Carried);
    // A name given up is a change to what was read as well: the insert
    // that gave way to it would now go in.
    let gives_way = Stmt::Insert(shelf(51, 0, "seed1", "", 1).on_conflict_do_nothing_on("shelves_name").returning(["id"]));
    let renames = Stmt::Update(Update::table("shelves").key([1]).set("name", "other"));
    assert_eq!(second_beside_first(&[renames], &[gives_way, add_stock(5, 1)]).0, Went::Conflict);
    // And a name taken by an update.
    let takes = |name: &str| Stmt::Update(Update::table("shelves").key([2]).set("name", name));
    assert_eq!(second_beside_first(&[new_shelf(50, 0, "taken", "")], &[takes("taken")]).0, Went::Conflict);
    assert_eq!(second_beside_first(&[new_shelf(50, 0, "taken", "")], &[takes("free")]).0, Went::Carried);
}

#[test]
fn of_two_that_insert_one_primary_key_the_second_loses() {
    // R-X2, R-X3
    let (went, db) = second_beside_first(&[new_shelf(50, 0, "one", "")], &[new_shelf(50, 1, "two", "")]);
    assert_eq!(went, Went::Conflict);
    assert_eq!(rows_of(&db, Query::table("shelves").key([50]).filter(col("name").eq("one"))), 1);
}

#[test]
fn a_parent_deleted_beside_an_insert_of_its_child_is_a_conflict() {
    // R-X2, R-S6: carried, the book would stand on a shelf that is gone.
    let (went, db) = second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([1]))], &[new_book(1)]);
    assert_eq!(went, Went::Conflict);
    assert_eq!(rows_of(&db, Query::table("books")), 0);
    let (went, db) = second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([2]))], &[new_book(1)]);
    assert_eq!(went, Went::Carried);
    assert_eq!(rows_of(&db, Query::table("books").index("books_shelf", KeyRange::eq([1]))), 1);
    // A parent named by a unique key that is not its primary key: the
    // name given up, or the shelf deleted.
    let label = Stmt::Insert(Insert::into("labels").set("shelf_name", "seed1"));
    let rename = |id: i64| Stmt::Update(Update::table("shelves").key([id]).set("name", "other"));
    assert_eq!(second_beside_first(&[rename(1)], std::slice::from_ref(&label)).0, Went::Conflict);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([1]))], std::slice::from_ref(&label)).0, Went::Conflict);
    assert_eq!(second_beside_first(&[rename(2)], std::slice::from_ref(&label)).0, Went::Carried);
}

#[test]
fn a_child_inserted_beside_the_delete_of_its_parent_is_not_left_without_one() {
    // R-X2, R-S6. The delete looked for children and found none, by
    // each of the three ways it looks. Run again it finds the child,
    // and deletes it or is refused.
    let delete = Stmt::Delete(Delete::from("shelves").key([1]));
    // Through the index on the foreign key: the book goes with the shelf.
    let (went, db) = second_beside_first(&[new_book(1)], std::slice::from_ref(&delete));
    assert_eq!(went, Went::RunAgain);
    assert_eq!((rows_of(&db, Query::table("books")), stock(&db, 1)), (0, None));
    // By the start of the child's own key.
    let stamp = Stmt::Insert(Insert::into("stamps").set("shelf", 1).set("n", 1));
    let (went, db) = second_beside_first(&[stamp], std::slice::from_ref(&delete));
    assert_eq!(went, Went::RunAgain);
    assert_eq!((rows_of(&db, Query::table("stamps")), stock(&db, 1)), (0, None));
    // By reading the child table, which has no index: the label refuses.
    let label = Stmt::Insert(Insert::into("labels").set("shelf_name", "seed1"));
    let (went, db) = second_beside_first(&[label], std::slice::from_ref(&delete));
    assert_eq!(went, Went::Conflict);
    assert_eq!((rows_of(&db, Query::table("labels")), stock(&db, 1)), (1, Some(5)));
    // A child of another shelf is nothing to this delete, where the
    // children are found by key. (Where the whole child table is read,
    // any child is.)
    assert_eq!(second_beside_first(&[new_book(2)], std::slice::from_ref(&delete)).0, Went::Carried);
    let stamp = Stmt::Insert(Insert::into("stamps").set("shelf", 2).set("n", 1));
    assert_eq!(second_beside_first(&[stamp], std::slice::from_ref(&delete)).0, Went::Carried);
    // The same for a name that changes while a label takes it.
    let rename = Stmt::Update(Update::table("shelves").key([1]).set("name", "other"));
    let label = Stmt::Insert(Insert::into("labels").set("shelf_name", "seed1"));
    assert_eq!(second_beside_first(&[label], &[rename]).0, Went::Conflict);
}

#[test]
fn a_counter_gives_two_forks_different_numbers_and_both_commit() {
    // R-X2, R-S5
    let (went, db) = second_beside_first(&[new_book(1)], &[new_book(2)]);
    assert_eq!(went, Went::Carried);
    let ids = db.begin_read().query(&Query::table("books").columns(["id", "shelf"]), None).unwrap().rows;
    assert_eq!(ids.len(), 2, "{ids:?}");
    assert_ne!(ids[0][0], ids[1][0]);
    // A number a fork drew, taken meanwhile by a row that names it
    // outright: the fork was told the number, and loses.
    let (_engine, db) = six_shelves();
    let drew = fork_that_ran(&db, &[new_book(2)]);
    let Ok(RowSet { rows, .. }) = &drew.ran[0].answer else { panic!() };
    let named = Stmt::Insert(Insert::into("books").set("id", rows[0][0].clone()).set("shelf", 1).set("title", "named"));
    assert_eq!(commit(&db, fork_that_ran(&db, &[named])).0, Went::AsItStood);
    assert_eq!(commit(&db, drew).0, Went::Conflict);
}

#[test]
fn a_row_that_joins_a_search_that_was_made_is_a_conflict() {
    // R-X2, R-Q17: shelf 1 is owner 1's and holds "pine"; shelf 4 is
    // owner 1's and holds "ash".
    let pine_of_owner_1 = [read(Query::table("shelves").search("shelves_search", [1], "pine").columns(["id"])), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[new_shelf(9, 1, "new", "pine and oak")], &pine_of_owner_1).0, Went::Conflict);
    let reword = |id: i64, note: &str| Stmt::Update(Update::table("shelves").key([id]).set("note", note));
    assert_eq!(second_beside_first(&[reword(4, "pine")], &pine_of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[reword(1, "elm")], &pine_of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[Stmt::Delete(Delete::from("shelves").key([1]))], &pine_of_owner_1).0, Went::Conflict);
    let give = |id: i64, owner: i64| Stmt::Update(Update::table("shelves").key([id]).set("owner", owner));
    assert_eq!(second_beside_first(&[give(1, 2)], &pine_of_owner_1).0, Went::Conflict);
    // Another owner's rows are searched under other leading keys.
    assert_eq!(second_beside_first(&[new_shelf(9, 2, "new", "pine and oak")], &pine_of_owner_1).0, Went::Carried);
    assert_eq!(second_beside_first(&[reword(2, "pine")], &pine_of_owner_1).0, Went::Carried);
    // A row of that owner whose words stay as they are has not changed
    // the index.
    assert_eq!(second_beside_first(&[add_stock(4, 1)], &pine_of_owner_1).0, Went::Carried);
}

#[test]
fn a_change_of_schema_carries_no_fork_past_it() {
    // R-X2, R-S8
    let (_engine, db) = six_shelves();
    let fork = fork_that_ran(&db, &[add_stock(1, 10)]);
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::AddColumn { table: "shelves".into(), column: ColumnDef::new("extra", Type::Int).default(7), if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
    assert_eq!(commit(&db, fork).0, Went::RunAgain);
    let row = db.begin_read().query(&Query::table("shelves").key([1]).columns(["stock", "extra"]), None).unwrap().rows;
    assert_eq!(row, [[Value::Int(15), Value::Int(7)]]);
    db.check().unwrap();
}

#[test]
fn counters_in_a_table_that_is_not_logged_are_carried_and_counted_once_each() {
    // R-X2, R-S10
    let hit = |key: &str| Stmt::Insert(Insert::into("hits").set("key", key).set("n", 1).on_conflict_update(PRIMARY).update("n", col("n").add(1)).returning(["n"]));
    let n = |db: &Arc<Database>, key: &str| db.begin_read().query(&Query::table("hits").key([key]).columns(["n"]), None).unwrap().rows;
    let (went, db) = second_beside_first(&[hit("a")], &[hit("b")]);
    assert_eq!(went, Went::Carried);
    assert_eq!((n(&db, "a"), n(&db, "b")), (vec![vec![Value::Int(1)]], vec![vec![Value::Int(1)]]));
    // Both count one key: the second was told 1, and it is 2.
    let (went, db) = second_beside_first(&[hit("a")], &[hit("a")]);
    assert_eq!(went, Went::Conflict);
    assert_eq!(n(&db, "a"), vec![vec![Value::Int(1)]]);
}

#[test]
fn what_a_fork_undid_to_a_savepoint_is_not_carried_and_what_it_read_there_still_counts() {
    // R-X2, R-X6
    let (_engine, db) = six_shelves();
    let mut fork = Open::begin(&db, Vec::new());
    fork.ran(Stmt::Savepoint("s".into())).unwrap();
    fork.ran(new_shelf(60, 0, "undone", "")).unwrap();
    fork.ran(Stmt::RollbackTo("s".into())).unwrap();
    fork.ran(new_shelf(61, 0, "kept", "")).unwrap();
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(1, 10)])).0, Went::AsItStood);
    assert_eq!(commit(&db, fork).0, Went::Carried);
    assert_eq!((stock(&db, 60), stock(&db, 61), stock(&db, 1)), (None, Some(1), Some(15)));
    // A statement that was undone was still answered: what it read counts.
    let mut fork = Open::begin(&db, Vec::new());
    fork.ran(Stmt::Savepoint("s".into())).unwrap();
    fork.ran(read(Query::table("shelves").key([2]).columns(["stock"]))).unwrap();
    fork.ran(Stmt::RollbackTo("s".into())).unwrap();
    fork.ran(add_stock(3, 1)).unwrap();
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(2, 10)])).0, Went::AsItStood);
    assert_eq!(commit(&db, fork).0, Went::Conflict);
    db.check().unwrap();
}

#[test]
fn a_fork_is_not_carried_past_a_commit_that_kept_no_keys() {
    // R-X2: a writer that began with no fork open keeps no keys. A fork
    // that begins before it commits cannot be told untouched, and is
    // run again.
    let (_engine, db) = six_shelves();
    let mut writer = db.begin_write(WAIT, false).unwrap();
    let fork = std::thread::scope(|scope| scope.spawn(|| fork_that_ran(&db, &[add_stock(2, 100)])).join().unwrap());
    run(&mut writer, &add_stock(1, 10)).unwrap();
    writer.commit().unwrap();
    assert_eq!(commit(&db, fork).0, Went::RunAgain);
    // One that began with the fork open keeps them.
    let fork = fork_that_ran(&db, &[add_stock(2, 100)]);
    let mut writer = db.begin_write(WAIT, false).unwrap();
    run(&mut writer, &add_stock(1, 10)).unwrap();
    writer.commit().unwrap();
    assert_eq!(commit(&db, fork).0, Went::Carried);
    assert_eq!((stock(&db, 1), stock(&db, 2)), (Some(25), Some(205)));
}

#[test]
fn a_fork_that_read_more_than_is_kept_is_run_again() {
    // R-X2
    let (_engine, db) = six_shelves();
    let mut fork = Open::begin(&db, Vec::new());
    for id in 0..5000 {
        fork.ran(read(Query::table("shelves").key([100 + id]))).unwrap();
    }
    fork.ran(add_stock(2, 100)).unwrap();
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(1, 10)])).0, Went::AsItStood);
    assert_eq!(commit(&db, fork).0, Went::RunAgain);
    assert_eq!((stock(&db, 1), stock(&db, 2)), (Some(15), Some(105)));
}

#[test]
fn a_fork_carried_before_its_end_goes_on_as_the_writer_on_the_newest_version() {
    // R-X2, R-X1
    let (_engine, db) = six_shelves();
    let mut fork = fork_that_ran(&db, &[add_stock(2, 100)]);
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(1, 10)])).0, Went::AsItStood);
    assert_eq!(fork.txn.join(WAIT, false).unwrap(), Joined::Carried);
    assert!(!fork.txn.is_fork());
    // It reads what was committed beside it, and its own changes.
    let seen = fork.ran(read(Query::table("shelves").range(KeyRange::new(Bound::included([1]), Bound::included([2]))).columns(["stock"]))).unwrap();
    assert_eq!(seen.rows, [[Value::Int(15)], [Value::Int(105)]]);
    fork.ran(add_stock(1, 1)).unwrap();
    fork.txn.commit().unwrap();
    assert_eq!((stock(&db, 1), stock(&db, 2)), (Some(16), Some(105)));

    // With a savepoint to return to it is not carried: its owner runs
    // it again, savepoints and all.
    let mut fork = fork_that_ran(&db, &[Stmt::Savepoint("s".into()), add_stock(2, 100)]);
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(1, 10)])).0, Went::AsItStood);
    assert_eq!(fork.txn.join(WAIT, false).unwrap(), Joined::No);
    assert!(fork.txn.is_fork());
    // At its commit the savepoint no longer matters.
    assert_eq!(fork.txn.join(WAIT, true).unwrap(), Joined::Carried);
    fork.txn.commit().unwrap();
    assert_eq!(stock(&db, 2), Some(205));
    db.check().unwrap();
}

#[test]
fn a_carried_commit_is_in_the_log_as_a_commit_like_any_other() {
    // R-X10: the log is all that holds it when the power is cut.
    let vfs = MemVfs::new();
    let engine = open(&vfs);
    let db = create(&engine, "beside", 6);
    let (a, b) = (fork_that_ran(&db, &[add_stock(1, 10), new_book(1)]), fork_that_ran(&db, &[add_stock(2, 100), new_book(2), new_shelf(9, 1, "new", "pine and oak")]));
    assert_eq!(commit(&db, a).0, Went::AsItStood);
    assert_eq!(commit(&db, b).0, Went::Carried);
    let before = contents(&db);
    let image = vfs.crash_image_with(&mut |_| database_engine::vfs::Fate::Lost);
    drop((db, engine));
    let engine = try_open_with(&image, options()).unwrap();
    let db = engine.database("beside").unwrap();
    assert_eq!(contents(&db), before);
    assert_eq!((stock(&db, 1), stock(&db, 2), rows_of(&db, Query::table("books"))), (Some(15), Some(105), 2));
    db.check().unwrap();
}

#[test]
fn a_commit_older_than_the_newest_is_asked_about_too() {
    // R-X2: three forks on one version. The third read what the first
    // wrote, and the second, which touched neither, commits in between.
    let (_engine, db) = six_shelves();
    let (a, b) = (fork_that_ran(&db, &[add_stock(1, 10)]), fork_that_ran(&db, &[add_stock(2, 10)]));
    let c = fork_that_ran(&db, &[read(Query::table("shelves").key([1]).columns(["stock"])), add_stock(3, 100)]);
    assert_eq!(commit(&db, a).0, Went::AsItStood);
    assert_eq!(commit(&db, b).0, Went::Carried);
    assert_eq!(commit(&db, c).0, Went::Conflict);
    assert_eq!((stock(&db, 1), stock(&db, 2), stock(&db, 3)), (Some(15), Some(15), Some(5)));
}

#[test]
fn a_fork_that_changed_the_schema_is_not_carried() {
    // R-X2, R-S8: its changes to rows are kept to be made again, and a
    // change of schema is not among them.
    let (_engine, db) = six_shelves();
    let extra = Stmt::Ddl(Ddl::AddColumn { table: "shelves".into(), column: ColumnDef::new("extra", Type::Int).default(7), if_not_exists: false });
    let mut fork = fork_that_ran(&db, &[extra, add_stock(2, 100)]);
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(1, 10)])).0, Went::AsItStood);
    assert_eq!(fork.txn.join(WAIT, true).unwrap(), Joined::No);
    assert_eq!(commit(&db, fork).0, Went::RunAgain);
    let row = db.begin_read().query(&Query::table("shelves").key([2]).columns(["stock", "extra"]), None).unwrap().rows;
    assert_eq!(row, [[Value::Int(105), Value::Int(7)]]);
    db.check().unwrap();
}

#[test]
fn a_role_carried_over_keeps_its_rights_and_a_change_of_roles_carries_no_fork() {
    // R-X2: a role's fork is carried over as its owner would make its
    // changes, and goes on as the role.
    use database_protocol::rights::Rights;
    let (_engine, db) = six_shelves();
    let mut roles = db.begin_write(WAIT, false).unwrap();
    roles.change_roles(|tx| tx.create_role("clerk", &[], false).and_then(|()| tx.grant("clerk", Some("shelves"), Rights::READ | Rights::UPDATE))).unwrap();
    roles.commit().unwrap();

    let mut fork = Open::begin(&db, Vec::new());
    fork.txn.set_role(Some("clerk"));
    fork.ran(add_stock(2, 100)).unwrap();
    assert_eq!(commit(&db, fork_that_ran(&db, &[add_stock(1, 10)])).0, Went::AsItStood);
    assert_eq!(fork.txn.join(WAIT, false).unwrap(), Joined::Carried);
    assert_eq!(fork.txn.role().map(|role| role.name.as_str()), Some("clerk"));
    assert_eq!(fork.ran(new_shelf(70, 0, "not the clerk's to make", "")), Err(ErrorCode::AccessDenied));
    drop(fork);

    // Rights taken from a role beside its fork: carried, the fork would
    // commit what the role may no longer do.
    let mut fork = Open::begin(&db, Vec::new());
    fork.txn.set_role(Some("clerk"));
    fork.ran(add_stock(3, 100)).unwrap();
    let mut roles = db.begin_write(WAIT, false).unwrap();
    roles.change_roles(|tx| tx.revoke("clerk", Some("shelves"), Rights::UPDATE)).unwrap();
    roles.commit().unwrap();
    assert_eq!(fork.txn.join(WAIT, true).unwrap(), Joined::No);
    assert_eq!(stock(&db, 3), Some(5));
}

#[test]
fn a_way_in_the_server_chose_has_read_what_that_way_read() {
    // R-X2, R-Q23: the queries name no way in. Shelves 1 and 4 are
    // owner 1's.
    let give = |id: i64, owner: i64| Stmt::Update(Update::table("shelves").key([id]).set("owner", owner));
    // Through the index by owner: every entry of that owner's.
    let of_owner_1 = [read(Query::table("shelves").filter(col("owner").eq(1)).columns(["id"])), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[give(0, 1)], &of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[new_shelf(9, 1, "new", "")], &of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[add_stock(4, 1)], &of_owner_1).0, Went::RunAgain);
    assert_eq!(second_beside_first(&[give(0, 2)], &of_owner_1).0, Went::Carried);
    assert_eq!(second_beside_first(&[new_shelf(9, 2, "new", "")], &of_owner_1).0, Went::Carried);
    // A run of primary keys, read from the rows.
    let some_ids = [read(Query::table("shelves").filter(col("id").ge(10).and(col("id").lt(20))).select("n", count())), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[new_shelf(15, 0, "new", "")], &some_ids).0, Went::Conflict);
    assert_eq!(second_beside_first(&[new_shelf(20, 0, "new", "")], &some_ids).0, Went::Carried);
    assert_eq!(second_beside_first(&[add_stock(3, 1)], &some_ids).0, Went::Carried);
    // A sorted page read in the index's own order has read as far as
    // its limit took it: shelf 1, and no entry after it.
    let first_of_owner_1 = [read(Query::table("shelves").filter(col("owner").eq(1)).order_by(col("id")).limit(1).columns(["id"])), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[give(1, 2)], &first_of_owner_1).0, Went::Conflict);
    assert_eq!(second_beside_first(&[new_shelf(9, 1, "new", "")], &first_of_owner_1).0, Went::Carried);
    assert_eq!(second_beside_first(&[give(4, 2)], &first_of_owner_1).0, Went::Carried);
    // With no range to be had the whole table is read, and any row is one.
    let by_stock = [read(Query::table("shelves").filter(col("stock").gt(100)).columns(["id"])), add_stock(5, 100)];
    assert_eq!(second_beside_first(&[new_shelf(9, 2, "new", "")], &by_stock).0, Went::RunAgain);
}
