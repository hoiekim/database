//! The database in the application's own process.
//!
//! A server answers over a socket, and for a small request the socket is
//! most of the cost: the request is encoded, written, read by another
//! process whose thread must first be woken, decoded, answered, and the
//! answer makes the same trip back. Measured beside the engine's own
//! work for a lookup by key, that trip was nineteen parts in twenty
//! (`docs/PERFORMANCE.md`, "The SQLite family"). A library that the
//! application calls has none of it, which is the whole of what an
//! embedded database such as SQLite has over any server.
//!
//! So the server can be held instead of connected to. `Embedded` opens a
//! data directory as a server does, with the same recovery, the same
//! log and the same rule that a commit is on disk before it is answered,
//! and gives out `Client`s that are the client an application already
//! has: the same statements, transactions and batches, the same
//! answers. What differs is below the client. A request is handed to a
//! session as the value it is, never as bytes, and the session is the
//! one a connection has in the server (`session.rs`), so a transaction
//! means here exactly what it means there. A query that is its own
//! transaction does not go even that far: it is run on the calling
//! thread and answered before the call returns.
//!
//! One process has a directory at a time: a server and an application
//! that embeds, or two applications, are kept apart by the directory's
//! lock, as two servers are.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use database_client::{Answer, Client, Config, Local, LocalConn};
use database_engine::db::Database;
use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Request, Response};
use database_protocol::query::Query;
use database_protocol::value::Value;
use tokio::sync::watch;

use crate::session::{Session, QUICK};
use crate::{ServerConfig, State};

/// The databases of one data directory, open in this process.
///
/// ```ignore
/// let here = Embedded::open("./data").await?;
/// let db = here.database("shop").await?;      // a `database_client::Client`
/// db.create_table_if_not_exists(TableDef::new("items")..).await?;
/// let rows = db.execute(&by_name, ["nut"]).await?;
/// drop(db);
/// here.close().await?;
/// ```
pub struct Embedded {
    state: Arc<State>,
    stop: watch::Sender<bool>,
    tidy: tokio::task::JoinHandle<()>,
}

impl Embedded {
    /// Opens the databases in `data_dir`, creating the directory if it
    /// is not there and recovering each database, with a server's
    /// defaults: a 32 MB page cache, every commit synced.
    ///
    /// Called from inside a Tokio runtime, which is also where the
    /// clients are used: of any number of threads, or of one.
    pub async fn open(data_dir: impl Into<PathBuf>) -> std::io::Result<Embedded> {
        Embedded::open_with(ServerConfig::new(data_dir, "")).await
    }

    /// Opens as `config` says. What it says of listening (the address,
    /// the socket, TLS) and the administrator's password is not read:
    /// nothing listens, and whoever holds this is the administrator.
    pub async fn open_with(config: ServerConfig) -> std::io::Result<Embedded> {
        let config = ServerConfig { tls: None, socket: None, cluster: None, ..config };
        let state = State::open(config).await?;
        let (stop, stopping) = watch::channel(false);
        let tidy = crate::tidy(&state, &stopping);
        Ok(Embedded { state, stop, tidy })
    }

    /// A client of the database `name`, as its owner. The database is
    /// created if there is none of that name. (It then has no password:
    /// a server later started on the directory serves it to nobody but
    /// the administrator until it is given one, with `database create`
    /// or `Admin::set_password`.)
    ///
    /// The client is cheap to clone and to share between tasks, as one
    /// connected to a server is. It is a client of this database as it
    /// is now: if the database is dropped, or restored over, ask again.
    pub async fn database(&self, name: &str) -> DbResult<Client> {
        self.database_with(name, Config::new("", 0, name, "")).await
    }

    /// `database`, with a configuration of the caller's: how long a
    /// statement may take, how long a write waits for its turn, how
    /// often a transaction runs beside the others before it runs alone.
    pub async fn database_with(&self, name: &str, config: Config) -> DbResult<Client> {
        Ok(Client::local(self.local(name).await?, config))
    }

    /// A client on no database, for what is about all of them: listing,
    /// creating and dropping databases, restoring, the archive.
    pub fn admin(&self) -> Client {
        Client::local(self.local_admin(), Config::new("", 0, "", ""))
    }

    /// The database `name` as the clients of `database` are given it,
    /// created if there is none of that name: for a client that is not
    /// this crate's `Client`. The clients in other languages speak the
    /// wire protocol (`docs/PROTOCOL.md`); each frame one of them writes
    /// is decoded into the request for a connection of this, and the
    /// responses are encoded back into frames (`bindings/frames` in the
    /// repository). Such a connection takes the client's greeting,
    /// `Request::Hello`, as a server does, and answers in the version of
    /// the protocol it names; it asks no password.
    ///
    /// It is the database as it is now, as a client of `database` is.
    pub async fn local(&self, name: &str) -> DbResult<Arc<dyn Local>> {
        let database = match self.state.engine.database(name) {
            Ok(database) => database,
            Err(_) => {
                let (state, name) = (self.state.clone(), name.to_string());
                // Creating one writes and syncs files.
                crate::spawn_blocking(move || match state.engine.create_database(&name) {
                    Ok(database) => Ok(database),
                    // Another caller made it meanwhile.
                    Err(e) => state.engine.database(&name).map_err(|_| e.into_db()),
                })
                .await
                .map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??
            }
        };
        Ok(Arc::new(Here::new(self.state.clone(), name, Some(database))))
    }

    /// No database, as `admin` has it: `local` for what is about all of
    /// them.
    pub fn local_admin(&self) -> Arc<dyn Local> {
        Arc::new(Here::new(self.state.clone(), "", None))
    }

    /// Makes the checkpoints that are due, and the merges of full-text
    /// segments, in the caller's thread: built for WebAssembly there is
    /// no thread to make them on, and whoever holds this calls it between
    /// requests, as `bindings/wasm` does after each.
    #[cfg(target_family = "wasm")]
    pub fn tend(&self) {
        self.state.engine.tend();
    }

    /// The names of the databases in the directory.
    pub fn databases(&self) -> Vec<String> {
        self.state.engine.names()
    }

    /// Writes a checkpoint of every database, so that the next opening
    /// has nothing to replay. The files are closed when the last client
    /// made from this has been dropped as well: drop them first.
    ///
    /// Not calling this loses nothing: what was committed is in the log,
    /// and the next opening replays it, as after a crash.
    pub async fn close(mut self) -> DbResult<()> {
        let _ = self.stop.send(true);
        let _ = (&mut self.tidy).await;
        let state = self.state.clone();
        crate::spawn_blocking(move || state.engine.checkpoint_all().map_err(|e| e.into_db())).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?
    }
}

impl Drop for Embedded {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Connections that hold nothing, kept for whoever asks next. They are
/// kept in several lists, and a thread goes to the same one each time:
/// one list for all would be a lock every request of every thread takes.
#[repr(align(64))]
#[derive(Default)]
struct Idle(Mutex<Vec<Box<dyn LocalConn>>>);

const IDLE_LISTS: usize = 16;
/// The most connections one list keeps.
const IDLE_KEPT: usize = 8;

/// The list a thread goes to.
fn near_list() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static NEAR: usize = NEXT.fetch_add(1, Ordering::Relaxed) % IDLE_LISTS;
    }
    NEAR.try_with(|near| *near).unwrap_or(0)
}

/// A database of this process, or none of them, as a client is given it.
struct Here {
    state: Arc<State>,
    name: String,
    database: Option<Arc<Database>>,
    idle: Box<[Idle]>,
    /// The prepared queries that have proved too long to be tried where
    /// they are asked: a bit for each, many to a bit. A query is tried
    /// for a moment on the calling thread and begun again elsewhere if
    /// it is not done; one that is never done in that moment would pay
    /// for the try each time it is run, a quarter of a millisecond for
    /// nothing. A statement marked here goes straight to a session.
    /// (One that shares its bit with such a statement does too, and
    /// loses a little by it: a session costs a short query more than
    /// the calling thread does.) Only read on a query's way: a mark is
    /// set the first time a statement proves long.
    ///
    /// The marks are forgotten every second, and each statement is then
    /// tried once more: a query can be long once without being a long
    /// query (its pages were not in memory yet, the machine was busy),
    /// and one such moment must not cost it the short way for good.
    long: Box<[AtomicU64]>,
    /// The second, counted from the first look, in which the marks were
    /// last forgotten.
    long_since: AtomicU64,
}

/// 4,096 bits.
const LONG_WORDS: usize = 64;

impl Here {
    fn new(state: Arc<State>, name: &str, database: Option<Arc<Database>>) -> Here {
        Here { state, name: name.to_string(), database, idle: (0..IDLE_LISTS).map(|_| Idle::default()).collect(), long: (0..LONG_WORDS).map(|_| AtomicU64::new(0)).collect(), long_since: AtomicU64::new(0) }
    }

    /// Whether the statement with this mark is known to be long, as of
    /// this second.
    fn is_long(&self, (word, bit): (usize, u64)) -> bool {
        if self.long[word].load(Ordering::Relaxed) & bit == 0 {
            return false;
        }
        static FIRST: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let second = FIRST.get_or_init(Instant::now).elapsed().as_secs();
        if self.long_since.swap(second, Ordering::Relaxed) == second {
            return true;
        }
        for word in self.long.iter() {
            word.store(0, Ordering::Relaxed);
        }
        false
    }

    /// Where the mark of the prepared statement `id` is.
    fn mark_of(id: u64) -> (usize, u64) {
        let h = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 52;
        ((h >> 6) as usize % LONG_WORDS, 1 << (h & 63))
    }
}

/// A session, as a connection the client holds.
struct Conn(Session);

impl LocalConn for Conn {
    fn call(&mut self, request: Box<Request>, timeout: Duration) -> Answer<'_> {
        Box::pin(self.0.local_call(request, timeout))
    }

    fn holds_nothing(&self) -> bool {
        self.0.holds_nothing()
    }

    fn begin_serial(&mut self, lock_wait: Duration) -> Answer<'_> {
        Box::pin(self.0.begin_serial(lock_wait))
    }
}

impl Local for Here {
    fn at_once(&self, request: Box<Request>, timeout: Duration) -> Result<DbResult<Response>, Box<Request>> {
        let Some(database) = &self.database else { return Err(request) };
        // A statement that is to be logged if slow is timed, described
        // and logged by a session, as every other is.
        if self.state.config.slow_statement.is_some() {
            return Err(request);
        }
        let (query, params, mark): (&Query, &[Value], Option<(usize, u64)>) = match &*request {
            Request::Query(query) => (query, &[], None),
            Request::Prepared { id, statement: Some(statement), params } => match &**statement {
                Request::Query(query) => (query, params, Some(Here::mark_of(*id))),
                _ => return Err(request),
            },
            _ => return Err(request),
        };
        // Known to take longer than it is tried for here.
        if mark.is_some_and(|mark| self.is_long(mark)) {
            return Err(request);
        }
        if database.is_retired() {
            return Ok(Err(DbError::new(ErrorCode::Unavailable, format!("database {:?} was dropped or replaced: ask for it again", self.name))));
        }
        // Tried for a moment, as a server tries a read on the thread
        // that received it: this thread may be one that other tasks of
        // the application wait for. A query that proves long is begun
        // again by a session, which moves those tasks elsewhere first.
        let quick = Instant::now() + QUICK;
        if !timeout.is_zero() && timeout <= QUICK {
            return Err(request);
        }
        match database.query_once(None, query, params, Some(quick)).0 {
            Ok(set) => Ok(Ok(Response::Rows { set, more: false })),
            Err(database_engine::error::Error::Db(e)) if e.code == ErrorCode::Timeout => {
                if let Some((word, bit)) = mark {
                    self.long[word].fetch_or(bit, Ordering::Relaxed);
                }
                Err(request)
            }
            Err(e) => Ok(Err(e.into_db())),
        }
    }

    fn connect(&self) -> DbResult<Box<dyn LocalConn>> {
        if let Some(conn) = self.idle[near_list()].0.lock().unwrap().pop() {
            return Ok(conn);
        }
        Ok(Box::new(Conn(Session::local(self.state.clone(), self.name.clone(), self.database.clone()))))
    }

    fn release(&self, conn: Box<dyn LocalConn>) {
        let mut idle = self.idle[near_list()].0.lock().unwrap();
        if idle.len() < IDLE_KEPT {
            idle.push(conn);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_client::{col, ColumnDef, Db, Insert, Query, TableDef, Type, Update};
    use database_engine::engine::{Engine, EngineOptions};
    use database_engine::vfs::{File, MemVfs, Vfs};
    use std::path::Path;
    use std::sync::Condvar;
    use tokio::sync::mpsc;

    /// What the syncs of the log do: go through, wait, or fail.
    #[derive(Default)]
    struct Syncs {
        held: bool,
        failing: bool,
    }

    /// A disk whose syncs of the log can be held open, and made to fail:
    /// a commit is then in the log and not on disk for as long as a test
    /// likes, which on a real disk is a few hundred microseconds.
    #[derive(Clone)]
    struct Disk {
        files: Arc<MemVfs>,
        syncs: Arc<(Mutex<Syncs>, Condvar)>,
    }

    impl Disk {
        fn new() -> Disk {
            Disk { files: Arc::new(MemVfs::new()), syncs: Arc::default() }
        }

        /// Holds the syncs until `release` or `fail`, or until what
        /// this returns is dropped: a test that fails while they are
        /// held must not leave them so, or the threads that wait on
        /// the disk never end and the test hangs where it should fail.
        #[must_use]
        fn hold(&self) -> Held {
            self.syncs.0.lock().unwrap().held = true;
            Held(self.clone())
        }

        fn release(&self) {
            self.syncs.0.lock().unwrap().held = false;
            self.syncs.1.notify_all();
        }

        /// Fails the syncs that wait and every one after.
        fn fail(&self) {
            self.syncs.0.lock().unwrap().failing = true;
            self.release();
        }
    }

    struct Held(Disk);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    /// What a transaction says it read, or a failure if it says nothing
    /// in good time: it is then stuck, and the test is not to be.
    async fn said(seen: &mut mpsc::UnboundedReceiver<i64>) -> i64 {
        tokio::time::timeout(Duration::from_secs(20), seen.recv()).await.expect("a transaction did not get as far as its read").expect("a transaction ended without reading")
    }

    struct LogFile {
        file: Arc<dyn File>,
        syncs: Arc<(Mutex<Syncs>, Condvar)>,
    }

    impl File for LogFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.file.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            self.file.write_at(buf, offset)
        }
        fn sync(&self) -> std::io::Result<()> {
            let mut syncs = self.syncs.0.lock().unwrap();
            while syncs.held {
                syncs = self.syncs.1.wait(syncs).unwrap();
            }
            if syncs.failing {
                return Err(std::io::Error::other("the disk failed under a sync"));
            }
            drop(syncs);
            self.file.sync()
        }
        fn len(&self) -> std::io::Result<u64> {
            self.file.len()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.file.set_len(len)
        }
    }

    impl Vfs for Disk {
        fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn File>> {
            let file = self.files.open(path, create)?;
            // The log's files alone: a data file is synced by a
            // checkpoint, which these tests do not wait for.
            if path.to_string_lossy().contains(".wal-") {
                return Ok(Arc::new(LogFile { file, syncs: self.syncs.clone() }));
            }
            Ok(file)
        }
        fn remove(&self, path: &Path) -> std::io::Result<()> {
            self.files.remove(path)
        }
        fn exists(&self, path: &Path) -> bool {
            self.files.exists(path)
        }
        fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.files.list(dir)
        }
        fn list_dirs(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.files.list_dirs(dir)
        }
        fn remove_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.files.remove_dir(dir)
        }
        fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
            self.files.create_dir_all(dir)
        }
        fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.files.sync_dir(dir)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.files.rename(from, to)
        }
    }

    /// A database on such a disk, with one account of 100, and a client
    /// of it as an application that holds it has one.
    async fn bank(disk: &Disk) -> (Arc<Database>, Client) {
        let options = EngineOptions { merging_paused: true, ..EngineOptions::default() };
        let engine = Engine::open_with(Arc::new(disk.clone()), Path::new("/data"), options, None).unwrap();
        let database = engine.create_database("bank").unwrap();
        // No passwords are kept: the directory named holds no file of them.
        let access = crate::access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, ServerConfig::new("/data", "")));
        let db = Client::local(Arc::new(Here::new(state, "bank", Some(database.clone()))), Config::new("", 0, "bank", ""));
        db.create_table(TableDef::new("accounts").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::Int)).primary_key(["id"])).await.unwrap();
        db.insert(Insert::into("accounts").set("id", 1).set("balance", 100)).await.unwrap();
        (database, db)
    }

    async fn balance(db: &impl Db) -> DbResult<i64> {
        db.query_one(Query::table("accounts").key([1])).await?.get("balance")
    }

    /// Empties the account in a statement of its own, whose sync the
    /// disk holds: returns the commit's version once it is in the log,
    /// and the statement, which waits.
    async fn unsynced_withdrawal(database: &Arc<Database>, db: &Client) -> (u64, tokio::task::JoinHandle<DbResult<()>>) {
        let writer = {
            let db = db.clone();
            tokio::spawn(async move { db.update(Update::table("accounts").key([1]).set("balance", 0)).await.map(|_| ()) })
        };
        loop {
            let newest = database.latest_version();
            if !database.is_published(newest) {
                return (newest, writer);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    // What `Client::serial` promises: the transaction reads the newest
    // commit whether or not that is on disk, and its caller hears
    // nothing of how it ended before it is. Three ways it ends: having
    // only read, rolled back by its own error, and with a write.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_serial_transaction_tells_its_caller_nothing_before_what_it_read_is_on_disk() {
        let disk = Disk::new();
        let (database, db) = bank(&disk).await;
        let _held = disk.hold();
        let (unsynced, writer) = unsynced_withdrawal(&database, &db).await;

        // Each says what it read while it is still inside, and what was
        // on disk when its call returned.
        let (saw, mut seen) = mpsc::unbounded_channel::<i64>();
        let mut waiting = Vec::new();
        for ending in ["read", "error", "write"] {
            let (database, db, saw) = (database.clone(), db.clone(), saw.clone());
            waiting.push(tokio::spawn(async move {
                let ended = db
                    .serial(|tx| async move {
                        let balance = balance(&tx).await?;
                        saw.send(balance).unwrap();
                        match ending {
                            "error" => return Err(DbError::invalid("insufficient funds")),
                            "write" => drop(tx.update(Update::table("accounts").key([1]).set("balance", col("balance") + 1)).await?),
                            _ => {}
                        }
                        Ok(balance)
                    })
                    .await;
                (ending, ended, database.is_published(unsynced))
            }));
            // Inside, each reads the withdrawal that no disk holds yet.
            assert_eq!(said(&mut seen).await, 0, "the transaction that ends with a {ending}");
        }

        // None of the callers has been told anything, nor has the
        // withdrawal's: the disk has not said the commit is on it.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!database.is_published(unsynced));
        assert!(!writer.is_finished(), "the withdrawal was answered before it was on disk");
        for call in &waiting {
            assert!(!call.is_finished(), "a serial transaction was answered before what it read was on disk");
        }

        disk.release();
        writer.await.unwrap().unwrap();
        for call in waiting {
            let (ending, ended, on_disk) = call.await.unwrap();
            assert!(on_disk, "the transaction that ends with a {ending} was answered before the commit it read was on disk");
            match ending {
                "error" => assert_eq!(ended.unwrap_err().message, "insufficient funds"),
                _ => assert_eq!(ended.unwrap(), 0),
            }
        }
        assert_eq!(balance(&db).await.unwrap(), 1);
    }

    // And if the disk never takes the commit: what the transaction made
    // of it is nobody's to act on. The caller is told of the disk, not
    // "insufficient funds" about an account that, on disk, has funds.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_serial_transaction_that_read_what_never_reached_the_disk_fails_with_the_disk_s_error() {
        let disk = Disk::new();
        let (database, db) = bank(&disk).await;
        let _held = disk.hold();
        let (_, writer) = unsynced_withdrawal(&database, &db).await;

        let (saw, mut seen) = mpsc::unbounded_channel::<i64>();
        let mut waiting = Vec::new();
        for ending in ["read", "error"] {
            let (db, saw) = (db.clone(), saw.clone());
            waiting.push(tokio::spawn(async move {
                db.serial(|tx| async move {
                    let balance = balance(&tx).await?;
                    saw.send(balance).unwrap();
                    if ending == "error" {
                        return Err(DbError::invalid("insufficient funds"));
                    }
                    Ok(balance)
                })
                .await
            }));
            assert_eq!(said(&mut seen).await, 0);
        }
        // Both have ended inside and wait for the disk. It fails.
        tokio::time::sleep(Duration::from_millis(100)).await;
        disk.fail();

        assert!(writer.await.unwrap().is_err(), "a commit the disk refused was answered as made");
        for call in waiting {
            let refused = call.await.unwrap().expect_err("a transaction was answered though what it read is not on disk");
            assert!(matches!(refused.code, ErrorCode::Io | ErrorCode::Unavailable), "{refused:?}");
            assert_ne!(refused.message, "insufficient funds");
        }
    }
}
