//! A large insert on its own: the statement of a bulk load.
//!
//! Much of what such an insert costs needs nothing but the insert:
//! cutting its texts into words, where its table has a full-text index,
//! and putting its JSON documents into their stored order, and the large
//! ones into the bytes they are stored as, packed. Done under the
//! database's one turn to write, as every other part of the insert must
//! be, each kept every other writer waiting: cutting for a tenth of a
//! second per megabyte, ordering documents for about as long again as
//! storing them, and making and packing a statement of a hundred
//! documents of 8 kB for 5.6 ms of the 8.6 its turn took. So all of it
//! is done here first, on the connection's own thread, beside whoever
//! has the turn; several connections that load at once then work on as
//! many cores, and take turns only to store rows. The turn takes the
//! documents into the rows it stores rather than copy them, and gives
//! them back; the insert is let go of only once the statement is
//! answered (`Session::leftover`).
//!
//! The words are used for a row only if the row's text, when it is
//! written, is the text they were cut from (`fts::RowAhead`): what was
//! cut ahead can save work, never decide what is stored. Making a
//! document ready ahead decides nothing either: a document is stored in
//! that order, as those bytes, whenever it is stored, and is stored
//! nowhere else; its bytes are taken only for the column it is the value
//! of, and its packed bytes only for a column of those very bytes.

use database_engine::fts;
use database_engine::write::{documents_ahead, Ahead, Documents};
use database_protocol::expr::Expr;
use database_protocol::query::Insert;

use super::*;

/// What a bulk load leaves once it is answered: the insert, its
/// documents given back to it, and what was made of it ahead. Let go of
/// once the answer is sent, on the thread that made most of it.
pub(super) type Leftover = (Insert, Option<fts::Ahead>, Option<Documents>);

/// Whether `insert` gives a JSON document as it is, to be stored.
fn gives_json(insert: &Insert) -> bool {
    let InsertSource::Values(rows) = &insert.source else { return false };
    rows.iter().flatten().any(|e| matches!(e, Expr::Value(Value::Json(_))))
}

/// The statement, with its turn held: begun, run and committed as far as
/// the log. Returns as `lone_write` does.
fn write(db: &As, insert: &mut Insert, ahead: Ahead, deadline: Option<Instant>, wait: Duration) -> (DbResult<Vec<Response>>, u64, Read) {
    let mut txn = match begin_write(db, wait, false) {
        Ok(txn) => txn,
        Err(e) => return (Err(e), 0, Read::default()),
    };
    let base = txn.base();
    let outcome = txn.insert_taking(insert, ahead, deadline);
    let read = txn.take_read();
    match outcome {
        Ok(set) => match txn.commit_start() {
            Ok(committed) => (Ok(rows(set)), committed.map_or(base, |c| c.version()), read),
            Err(e) => (Err(e.into_db()), base, read),
        },
        Err(e) => {
            drop(txn);
            (Err(e.into_db()), base, read)
        }
    }
}

impl Session {
    /// Answers a large insert that is a transaction of its own, into a
    /// table with text to cut into words or of JSON documents. Any other
    /// request is handed back, to be answered the usual way.
    pub(super) async fn load(&mut self, request: Box<Request>, deadline: Option<Instant>) -> Result<Vec<Response>, Box<Request>> {
        let Request::Insert(insert) = &*request else { return Err(request) };
        if self.txn.is_some() || brief(&request, self.request_bytes) || !matches!(insert.source, InsertSource::Values(_)) {
            return Err(request);
        }
        let Ok(db) = self.database() else { return Err(request) };
        // Timed, and logged if slow, as any other statement is
        // (`timed`): from before its words are cut.
        let started = Instant::now();
        // The table as the newest readable version has it. Should it
        // change before the insert's turn comes, words were cut for
        // nothing, and the rows are cut as they are written.
        let catalog = db.begin_read().catalog().clone();
        let ahead = in_place(|| fts::cut_ahead(&catalog, insert));
        drop(catalog);
        if ahead.is_none() && !gives_json(insert) {
            return Err(request);
        }
        // Described only where slow statements are logged at all.
        let described = self.state.config.slow_statement.map(|_| shape(&request, self.state.config.plan));
        let Request::Insert(mut insert) = *request else { unreachable!("seen above to be an insert") };
        let documents = in_place(|| documents_ahead(&mut insert));
        self.read = Read::default();
        // Behind a pointer: every request passes through here, and all
        // but a bulk load's would otherwise be given room for one.
        let answer = Box::pin(self.loaded(db, insert, ahead, documents, deadline)).await;
        self.slow(started, || described.unwrap_or_default());
        Ok(answer.unwrap_or_else(|e| vec![Response::Error(e)]))
    }

    async fn loaded(&mut self, db: As, mut insert: Insert, words: Option<fts::Ahead>, documents: Option<Documents>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let wait = self.state.config.lock_wait;
        #[cfg(not(feature = "cluster"))]
        let turn = self.turn(wait).await?;
        // On a shard, once no transaction across shards holds rows of
        // it: what was cut ahead is not kept to be written twice.
        #[cfg(feature = "cluster")]
        let turn = Box::pin(self.turn_alone(&db, wait)).await?;
        let writing = db.clone();
        // The insert and what was made of it come back with the outcome,
        // to be let go of once the answer is sent (`Session::leftover`),
        // not while the turn is held nor before the answer goes.
        let ((result, version, read), leftover) = in_place(move || {
            let outcome = write(&writing, &mut insert, Ahead { words: words.as_ref(), documents: documents.as_ref() }, deadline, wait);
            (outcome, (insert, words, documents))
        });
        drop(turn);
        self.read = read;
        self.leftover = Some(Box::new(leftover));
        durable_commit(&db, version).await?;
        result
    }
}
