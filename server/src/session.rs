//! One connection: its greeting, its transaction, its locks.
//!
//! **Writes take turns.** A database has one writer at a time, and a
//! connection's writes wait for their turn in the database's `Gate`. A
//! statement that is its own transaction, if it is small, is a job the
//! gate runs back to back with other connections' jobs. A long statement
//! and an exclusive transaction hold the turn themselves.
//!
//! **An optimistic transaction is a fork.** It runs on a private copy of
//! the database without the turn, so its statements, and the waits for
//! its owner between them, hold nobody up. The connection keeps what was
//! asked of it and a digest of each answer. At commit it takes the turn.
//! If nothing was committed since the fork began, the copy becomes the
//! next version as it stands. Otherwise the fork is dropped and the
//! requests are run again, alone, on the newest version: if each answers
//! as it did, the owner was told nothing that is no longer so, and the
//! second run is committed; if one does not, the transaction fails with
//! `Conflict` and nothing of it remains. A fork that grows large, or is
//! asked for something not worth doing twice, is settled the same way
//! early and carries on holding the turn.
//!
//! **A statement may be kept.** A connection keeps the statements it is
//! sent as prepared, decoded, under the numbers its client gives them:
//! run again, one is named by its number with the values for its
//! parameters, and is neither sent nor decoded again. And a transaction
//! whose statements do not wait on each other's answers may be sent
//! whole, as a batch: it runs as one job, with nothing to run twice.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hasher;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use database_engine::db::{Database, ReadTxn, WriteTxn};
use database_engine::dump::{self, Restore};
use database_engine::eval::{Chosen, Drawn, Read};
use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::*;
use database_protocol::query::{Access, Bound, InsertSource, Query};
use database_protocol::schema::IndexKind;
use database_protocol::time::now_micros;
use database_protocol::value::Value;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::access::{same, sha256};
use self::role::As;
use crate::gate::{Gate, Turn};
use crate::State;

/// What a statement answered, in a few bytes: enough to tell whether it
/// answers the same when asked again.
type Digest = (u64, u64, usize);

fn digest(responses: &[Response]) -> Digest {
    let mut bytes = Vec::new();
    for response in responses {
        bytes = encode_response_onto(bytes, response);
    }
    // Two hashes of 64 bits, keyed apart: 128 bits between an answer
    // that changed and a commit that should not have been.
    let mut first = std::collections::hash_map::DefaultHasher::new();
    first.write(&bytes);
    let mut second = std::collections::hash_map::DefaultHasher::new();
    second.write_u64(0x9E37_79B9_7F4A_7C15);
    second.write(&bytes);
    (first.finish(), second.finish(), bytes.len())
}

/// A statement as the connection holds it: sent for this run alone, or
/// one of those it keeps. Either is behind a pointer: a request is
/// several hundred bytes, and a statement is moved from task to job and
/// back on its way to an answer.
enum Held {
    Own(Box<Request>),
    Kept(Arc<Request>),
}

impl std::ops::Deref for Held {
    type Target = Request;
    fn deref(&self) -> &Request {
        match self {
            Held::Own(request) => request,
            Held::Kept(request) => request,
        }
    }
}

/// A statement to run, with the values for its parameters.
struct Stmt {
    request: Held,
    /// Empty unless the statement is a prepared one.
    params: Vec<Value>,
    /// Its size as it was sent; for a kept statement, with the size it
    /// had when it was.
    bytes: usize,
}

/// A statement the connection keeps: see `Request::Prepared`.
struct Kept {
    statement: Arc<Request>,
    bytes: usize,
    /// The count of uses when it was last used: the smallest is the one
    /// to make way.
    used: u64,
}

/// One request a fork answered, kept so that it can be asked again.
struct Step {
    stmt: Stmt,
    /// The random ids and counters' numbers the statement drew.
    drawn: Vec<Drawn>,
    outcome: Result<Digest, ErrorCode>,
}

/// A transaction that runs beside the writers: see the top of this file.
struct Fork {
    /// Behind a pointer, as every transaction a connection holds is: it
    /// is some hundreds of bytes, and what carries a fork to its commit
    /// (the connection's task, the job that commits it) would otherwise
    /// carry all of them, at each step once more.
    txn: Box<WriteTxn>,
    steps: Vec<Step>,
    /// The size of the requests kept in `steps`.
    bytes: usize,
    /// How long its statements took to run.
    spent: Duration,
    /// How long it waits for its turn, when it needs one.
    wait: Duration,
    /// The ticket it was given when it began on a shard, for its part
    /// once sealed; let go of with it when it ends any other way.
    #[cfg(feature = "cluster")]
    reserved: Option<shard::Reservation>,
}

/// The most a fork's requests may take in memory before it is settled.
const FORK_BYTES: usize = 1024 * 1024;
/// The most requests it may hold.
const FORK_STEPS: usize = 4096;
/// The most pages it may hold in memory.
const FORK_PAGES: usize = 128;
/// A fork whose statements took longer than this to run is not run again
/// on a thread that serves other connections too.
const BRIEF_FORK: Duration = Duration::from_micros(500);

impl Fork {
    /// Whether the fork may run a statement as it is: one that is cheap
    /// to run twice, in a fork that is still small.
    fn takes(&self, stmt: &Stmt) -> bool {
        let (request, bytes) = (&*stmt.request, stmt.bytes);
        bytes <= BRIEF_BYTES
            && self.bytes + bytes <= FORK_BYTES
            && self.steps.len() < FORK_STEPS
            && self.txn.private_pages() <= FORK_PAGES
            && match request {
                Request::Query(_) => true,
                Request::Delete(delete) => by_key(&delete.rows),
                Request::Ddl(_) => false,
                other => brief(other, bytes),
            }
    }

    /// Keeps a request the fork has answered.
    fn record(&mut self, stmt: Stmt, outcome: &DbResult<Vec<Response>>, took: Duration) {
        let outcome = match outcome {
            Ok(responses) => Ok(digest(responses)),
            Err(e) => Err(e.code),
        };
        self.bytes += stmt.bytes;
        self.steps.push(Step {
            stmt,
            drawn: self.txn.take_drawn(),
            outcome,
        });
        self.spent += took;
    }
}

fn conflict() -> DbError {
    DbError::new(ErrorCode::Conflict, "another transaction's commit changed what this one had read: nothing of it took effect, and it can be run again")
}

enum Txn {
    Read(ReadTxn),
    /// Dropped in this order: the transaction, then its turn.
    Write(Box<WriteTxn>, Turn),
    Fork(Box<Fork>),
    /// The server ended the transaction, for the reason kept here, and
    /// the connection has yet to end it too.
    Dead(DbError),
}

type RestoreTask = tokio::task::JoinHandle<DbResult<Vec<(String, Vec<u8>)>>>;

/// Reads a restore from what the connection sends, on a thread of its
/// own: the chunks come in on `incoming` as `Some`, and the databases are
/// put in place when `None`, its end, comes, which `RestoreEnd` alone
/// sends. A way that closes with no end keeps nothing.
#[cfg(not(target_family = "wasm"))]
fn restore(state: Arc<State>, replace: bool, mut incoming: mpsc::Receiver<Option<Vec<u8>>>) -> RestoreTask {
    crate::spawn_blocking(move || {
        let mut restore = Restore::new(&state.engine, replace);
        loop {
            match incoming.blocking_recv() {
                Some(Some(chunk)) => restore.feed(&chunk).map_err(|e| e.into_db())?,
                Some(None) => break,
                None => return Err(cut_off()),
            }
        }
        restored(&state, restore)
    })
}

/// The same built for WebAssembly, which has no thread to read it on: a
/// task of the module's runtime, which takes each chunk as it comes, while
/// the request that sent it is being answered.
#[cfg(target_family = "wasm")]
fn restore(state: Arc<State>, replace: bool, mut incoming: mpsc::Receiver<Option<Vec<u8>>>) -> RestoreTask {
    tokio::spawn(async move {
        let mut restore = Restore::new(&state.engine, replace);
        loop {
            match incoming.recv().await {
                Some(Some(chunk)) => restore.feed(&chunk).map_err(|e| e.into_db())?,
                Some(None) => break,
                None => return Err(cut_off()),
            }
        }
        restored(&state, restore)
    })
}

/// Why a restore whose connection ended without asking for its end keeps
/// nothing: what was built is removed as the `Restore` is dropped,
/// however whole the dump was.
fn cut_off() -> DbError {
    DbError::invalid("the restore was cut off before its end was asked for: nothing of it is kept")
}

/// Puts a restore read whole in place, with its databases' passwords.
fn restored(state: &Arc<State>, restore: Restore<'_>) -> DbResult<Vec<(String, Vec<u8>)>> {
    let restored = restore.finish().map_err(|e| e.into_db())?;
    // The passwords come back with the databases.
    {
        let mut access = state.access.lock().unwrap();
        for (name, note) in &restored {
            access.set_note(name, note).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
        }
    }
    #[cfg(feature = "cluster")]
    crate::cluster::note_local(state)?;
    Ok(restored)
}

pub(crate) struct Session {
    id: u64,
    state: Arc<State>,
    /// The database the connection is on. Empty for one that only
    /// administers.
    name: String,
    database: Option<Arc<Database>>,
    /// Its queue of writers, once the connection has written.
    gate: Option<Arc<Gate>>,
    admin: bool,
    /// The role of the database the connection greeted as, if it did:
    /// it then has that role's rights and no other.
    role: Option<Arc<str>>,
    /// For a role's reading or optimistic transaction: the role as it
    /// was when the transaction began.
    began_as: Option<Arc<database_engine::catalog::Role>>,
    txn: Option<Txn>,
    /// The size of the request being answered.
    request_bytes: usize,
    /// The statements the connection keeps, by the numbers its client
    /// gave them, and their sizes together.
    kept: HashMap<u64, Kept>,
    kept_bytes: usize,
    /// How many times a kept statement has been asked for.
    uses: u64,
    /// What the client called itself in its greeting, for the log.
    client: String,
    /// The protocol version the client said in its greeting.
    version: u32,
    /// What the statement being answered has read.
    read: Read,
    /// The named locks this connection holds.
    held: Vec<String>,
    /// A restore under way: the way to its loader, which is sent the
    /// dump's bytes and then `None`, its end, by `RestoreEnd` alone. A
    /// loader whose way closes with no end keeps nothing.
    restore: Option<(mpsc::Sender<Option<Vec<u8>>>, RestoreTask)>,
    /// Whether the connection is one the application made in its own
    /// process (`embedded.rs`): its requests come as values, never as
    /// bytes, and it is the owner of what it holds.
    local: bool,
    /// For a serial transaction (`begin_serial`): the version it began
    /// on, which may not have reached the disk when it began, and must
    /// have before its owner is told how the transaction ended.
    rests_on: Option<u64>,
    /// What the bulk load just answered leaves, to be let go of once its
    /// answer is sent: letting go of a hundred documents took 4.5 ms of
    /// a 40 ms statement. Behind a pointer, as every connection has room
    /// for it.
    leftover: Option<Box<load::Leftover>>,
    /// The database this connection holds for a move, if it holds one.
    #[cfg(feature = "cluster")]
    holding: Option<Holding>,
    /// Whether the connection is to a sharded database, which this
    /// server has none of and answers for (`session/across.rs`).
    #[cfg(feature = "cluster")]
    sharded: bool,
    /// Whether the connection is to a shard that a merge made one with
    /// its sibling (`answer_gone`).
    #[cfg(feature = "cluster")]
    gone: bool,
    /// The transaction of a connection to a sharded database, if it has
    /// begun one here.
    #[cfg(feature = "cluster")]
    spanning: Option<Box<across::Spanning>>,
}

/// A database held for a move to another server (`Admin::Hold`), for as
/// long as the connection that asked lives: however that ends, the
/// database takes writes again, unless it was dropped meanwhile.
#[cfg(feature = "cluster")]
struct Holding(Arc<Database>);

#[cfg(feature = "cluster")]
impl Drop for Holding {
    fn drop(&mut self) {
        self.0.release();
    }
}

fn already_open() -> DbError {
    DbError::invalid("a transaction is already open on this connection")
}

fn denied() -> DbError {
    DbError::new(ErrorCode::AccessDenied, "no such database, or the wrong password")
}

fn not_for_a_role() -> DbError {
    DbError::new(ErrorCode::AccessDenied, "a role cannot ask this: it takes the database's own password, or the administrator's")
}

fn admin_only() -> DbError {
    DbError::new(ErrorCode::AccessDenied, "this needs the administrator's password")
}

/// Runs engine code, which blocks on locks and on the disk, where it
/// holds up no other connection: on this thread, with the thread's other
/// tasks moved elsewhere first where the runtime has threads to move
/// them to. The request never changes threads, which is most of what a
/// small one costs.
///
/// The server's runtime always has such threads. An application that
/// holds the database in its own process (`embedded.rs`) may run it from
/// a runtime of one thread that is the caller's own, which has no other
/// thread to give its tasks to and refuses to be asked: there `f` simply
/// runs, and the tasks wait as they would for any other work of that
/// thread.
///
/// It is a call and not something awaited, though whoever calls it is a
/// task: a task keeps room for whatever it holds across each thing it
/// awaits, the work and its outcome included, and nothing waits here.
pub(crate) fn in_place<T>(f: impl FnOnce() -> T) -> T {
    // The work is compiled once, behind a pointer, and not once for
    // each of the two ways it may be run: it is whole statements, and
    // the server's binary was a twentieth larger for holding each twice.
    let (mut f, mut out) = (Some(f), None);
    run_in_place(&mut || out = f.take().map(|f| f()));
    out.expect("the work was run")
}

fn run_in_place(run: &mut dyn FnMut()) {
    match tokio::runtime::Handle::try_current() {
        #[cfg(not(target_family = "wasm"))]
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(run),
        _ => run(),
    }
}

/// The largest frame taken from a connection that has not yet said who
/// it is: room for a greeting and little else.
const GREETING_FRAME: usize = 16 * 1024;

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut BufReader<R>, largest: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match reader.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > largest {
        return Err(std::io::Error::other("frame larger than allowed"));
    }
    // An ordinary request is read into room made for it at once; a
    // larger one into room grown as the bytes arrive, so that a length
    // alone reserves little.
    const AT_ONCE: usize = 64 * 1024;
    if len <= AT_ONCE {
        let mut frame = vec![0; len];
        reader.read_exact(&mut frame).await?;
        return Ok(Some(frame));
    }
    let mut frame = Vec::with_capacity(AT_ONCE);
    let read = reader.take(len as u64).read_to_end(&mut frame).await?;
    if read != len {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(frame))
}

/// How long a read may run on a thread that serves other connections
/// too, before it is moved to one of its own.
pub(crate) const QUICK: Duration = Duration::from_micros(250);

/// How many times longer than a writing transaction a reading one may
/// sit idle before its connection is closed.
const IDLE_READ_FACTOR: u32 = 10;

/// How long one frame may take to send. A client that has stopped
/// reading would otherwise hold a dump's snapshot, or a result, for ever.
const SEND_PATIENCE: Duration = Duration::from_secs(300);

/// The most a connection's sending buffer keeps between responses.
const KEPT_BUFFER: usize = 256 * 1024;

/// What a connection reads from its socket at a time.
const READ_BUFFER: usize = 8 * 1024;

/// A request being answered, counted for as long as this lives.
#[cfg(feature = "cluster")]
struct Answering<'a>(&'a crate::cluster::Activity);

#[cfg(feature = "cluster")]
impl Drop for Answering<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The databases `names`, or all there are here where none is named, and
/// what counts them as being read until it is dropped: none of them is
/// let go of for being idle, and the file of one that is let go of is not
/// written again under its reader. Of all, only those still here once
/// they are counted.
#[cfg(feature = "cluster")]
fn read_whole(state: &Arc<State>, names: Vec<String>) -> (Vec<String>, Option<crate::cluster::Reading>) {
    if state.cluster.is_none() {
        return (names, None);
    }
    let all = names.is_empty();
    let mut names = if all { state.engine.names() } else { names };
    let reading = crate::cluster::Cluster::reading(state, &names);
    if all {
        names.retain(|name| state.engine.database(name).is_ok());
    }
    (names, reading)
}

/// Returns when the connection's database has gone from this server;
/// never, for a connection on no database.
#[cfg(feature = "cluster")]
async fn went(gone: &mut Option<watch::Receiver<bool>>) {
    match gone {
        Some(gone) => {
            let _ = gone.wait_for(|gone| *gone).await;
        }
        None => std::future::pending().await,
    }
}

/// Sends one response as a frame. `buf` is the connection's own buffer,
/// used again for each: an answer of ordinary size allocates nothing.
async fn write_response<W: AsyncWrite + Unpin>(writer: &mut W, buf: &mut Vec<u8>, response: &Response) -> std::io::Result<()> {
    let mut frame = std::mem::take(buf);
    frame.clear();
    frame.extend_from_slice(&[0; 4]);
    let mut frame = encode_response_onto(frame, response);
    let len = (frame.len() - 4) as u32;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    // Under TLS a write may leave the end of the frame in the
    // connection's own buffer: the flush sends it. On a socket it is
    // nothing.
    let send = async {
        writer.write_all(&frame).await?;
        writer.flush().await
    };
    let sent = match tokio::time::timeout(SEND_PATIENCE, send).await {
        Ok(sent) => sent,
        Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
    };
    if frame.capacity() <= KEPT_BUFFER {
        *buf = frame;
    }
    sent
}

/// Whether a client of protocol `version` is served.
fn spoken(version: u32) -> DbResult<()> {
    if !(OLDEST_PROTOCOL_VERSION..=PROTOCOL_VERSION).contains(&version) {
        return Err(DbError::new(ErrorCode::ProtocolMismatch, format!("the client speaks protocol {version}, the server {OLDEST_PROTOCOL_VERSION} to {PROTOCOL_VERSION}: upgrade the older of the two")));
    }
    Ok(())
}

/// The answer to a greeting that was taken.
fn welcome() -> Response {
    Response::Hello { version: PROTOCOL_VERSION, server: format!("database {}", env!("CARGO_PKG_VERSION")) }
}

/// A response as a client of protocol `version` reads it. A client
/// older than `COLUMN_FLAGS_VERSION` is described its tables without the
/// columns' `keep_start`, which it could not decode: each column is then
/// the bytes such a client has always read, and it loses nothing it could
/// use, the setting changing where values are stored and not what a
/// query answers.
///
/// A client older than `SUMMARY_VERSION` is described its tables without
/// their summary indexes, whose kind it could not decode. It can still
/// read one by naming it.
fn as_spoken_by(response: &mut Response, version: u32) {
    let Response::Tables(tables) = response else { return };
    if version < SUMMARY_VERSION {
        for table in tables.iter_mut() {
            table.indexes.retain(|index| !matches!(index.kind, IndexKind::Summary { .. }));
        }
    }
    if version < COLUMN_FLAGS_VERSION {
        for column in tables.iter_mut().flat_map(|t| t.columns.iter_mut()) {
            column.keep_start = 0;
        }
    }
}

/// The half of a connection a session reads from, whatever carries it.
pub(crate) type Incoming = Box<dyn AsyncRead + Unpin + Send>;
/// The half of a connection a session writes to.
pub(crate) type Outgoing = Box<dyn AsyncWrite + Unpin + Send>;

/// Serves one connection, over whatever carries it: the two halves of a
/// TCP stream, of a TLS session over one, or of a Unix domain socket's.
/// With a `refusal`, the connection is one the server does not serve as
/// it came: its greeting is read and answered with that, and it is closed.
///
/// The halves come behind pointers, so that serving a session is compiled
/// once and not once for each way a connection is carried, which in a
/// default build is 18 kB of the binary. Reading and writing through a pointer is a call
/// to a function not known ahead, against a call into the kernel.
pub(crate) async fn serve(reader: Incoming, mut writer: Outgoing, state: Arc<State>, id: u64, mut stopping: watch::Receiver<bool>, refusal: Option<DbError>) {
    // A small request arrives whole: its length and its body are then
    // one read from the socket, not two.
    let mut reader = BufReader::with_capacity(READ_BUFFER, reader);
    let mut session = Session {
        id,
        state: state.clone(),
        name: String::new(),
        database: None,
        gate: None,
        admin: false,
        role: None,
        began_as: None,
        txn: None,
        request_bytes: 0,
        kept: HashMap::new(),
        kept_bytes: 0,
        uses: 0,
        client: String::new(),
        version: 0,
        read: Read::default(),
        held: Vec::new(),
        restore: None,
        local: false,
        rests_on: None,
        leftover: None,
        #[cfg(feature = "cluster")]
        holding: None,
        #[cfg(feature = "cluster")]
        sharded: false,
        #[cfg(feature = "cluster")]
        gone: false,
        #[cfg(feature = "cluster")]
        spanning: None,
    };

    // What the greeting is for, in a cluster: a sharded database, or a
    // shard that a merge made one with its sibling.
    #[cfg(feature = "cluster")]
    let mut admitted = Ok(crate::cluster::Admitted::Here);
    #[cfg(not(feature = "cluster"))]
    let mut admitted: DbResult<()> = Ok(());
    // The greeting, within ten seconds.
    let hello = tokio::time::timeout(Duration::from_secs(10), read_frame(&mut reader, GREETING_FRAME)).await;
    let greeted = match hello {
        Ok(Ok(Some(_))) if refusal.is_some() => Err(refusal.unwrap()),
        Ok(Ok(Some(frame))) => match decode_request(&frame) {
            Ok((Request::Hello { version, database, password, client }, _)) => {
                session.client = client;
                session.version = version;
                // One of a cluster first has the database here, if it is
                // this server's to have.
                #[cfg(feature = "cluster")]
                if session.state.cluster.is_some() {
                    // Behind a pointer, as whatever a rare request holds while it
                    // waits: a connection's task keeps room for none of it.
                    admitted = Box::pin(crate::cluster::admit(&session.state, &database, &password)).await;
                }
                #[cfg(feature = "cluster")]
                let admitted = std::mem::replace(&mut admitted, Ok(crate::cluster::Admitted::Here));
                #[cfg(not(feature = "cluster"))]
                let admitted = std::mem::replace(&mut admitted, Ok(()));
                match admitted {
                    #[cfg(feature = "cluster")]
                    Ok(crate::cluster::Admitted::Sharded) => session.greet_sharded(version, &database),
                    #[cfg(feature = "cluster")]
                    Ok(crate::cluster::Admitted::Gone) => session.greet_gone(version, &database),
                    Ok(_) => session.greet(version, database, &password),
                    Err(e) => Err(e),
                }
            }
            Ok(_) => Err(DbError::new(ErrorCode::InvalidRequest, "the first request must be a greeting")),
            Err(e) => Err(e),
        },
        _ => return,
    };
    let reply = match &greeted {
        #[cfg(feature = "cluster")]
        Ok(()) if session.sharded => match welcome() {
            Response::Hello { version, server } => Response::Hello { version, server: format!("{server}{SHARDED}") },
            other => other,
        },
        Ok(()) => welcome(),
        Err(e) => Response::Error(e.clone()),
    };
    let mut sending = Vec::new();
    if write_response(&mut writer, &mut sending, &reply).await.is_err() || greeted.is_err() {
        return;
    }
    // In a cluster, a connection's requests are what keeps its database
    // on this server, and the connection ends when the database goes.
    #[cfg(feature = "cluster")]
    let activity = match (&state.cluster, &session.database) {
        (Some(cluster), Some(_)) => Some(cluster.activity(&state, &session.name)),
        _ => None,
    };
    #[cfg(feature = "cluster")]
    let mut gone = activity.as_ref().map(|activity| activity.gone());

    loop {
        // A connection sitting on the write lock is given only so long.
        // One sitting on a snapshot is given longer, but not for ever:
        // while it is held, no page freed since can be used again.
        // One that holds nothing may wait as long as it likes, and is
        // given no timer.
        let patience = match session.txn {
            Some(Txn::Write(..)) => Some(state.config.idle_transaction),
            // A fork holds a version as a reader does, and nobody up.
            Some(Txn::Read(_) | Txn::Fork(_) | Txn::Dead(_)) => Some(state.config.idle_transaction.saturating_mul(IDLE_READ_FACTOR)),
            None => None,
        };
        // The frame is read whole before anything shared is taken for
        // it: a client slow to send its bytes keeps only itself waiting.
        let reading = async {
            match patience {
                Some(patience) => tokio::time::timeout(patience, read_frame(&mut reader, MAX_FRAME)).await,
                None => Ok(read_frame(&mut reader, MAX_FRAME).await),
            }
        };
        #[cfg(not(feature = "cluster"))]
        let frame = tokio::select! {
            frame = reading => frame,
            _ = stopping.changed() => break,
        };
        #[cfg(feature = "cluster")]
        let frame = tokio::select! {
            frame = reading => frame,
            _ = stopping.changed() => break,
            _ = went(&mut gone) => break,
        };
        let Ok(Ok(Some(frame))) = frame else { break };
        // A large request's share of memory, taken before it is decoded
        // (see `budget`). Whoever holds the turn between requests does
        // not wait for it.
        let holds_turn = matches!(session.txn, Some(Txn::Write(..)));
        let mut share = tokio::select! {
            share = budget::budget().take(frame.len(), !holds_turn) => Some(share),
            _ = stopping.changed() => break,
        };
        state.count_request();
        #[cfg(feature = "cluster")]
        let _answering = activity.as_ref().map(|activity| {
            activity.requests.fetch_add(1, Ordering::Relaxed);
            activity.busy.fetch_add(1, Ordering::Relaxed);
            if let Some(order) = &activity.order {
                order.notify_one();
            }
            Answering(activity)
        });
        let outcome = match decode_request(&frame) {
            Ok((request, timeout_ms)) => {
                // Boxed once here, and moved as a pointer from here on.
                let request = Box::new(request);
                session.request_bytes = frame.len();
                drop(frame);
                // A dump writes to the client as it goes, and may wait on
                // it: nothing shared is held meanwhile.
                if matches!(*request, Request::Admin(Admin::Dump { .. })) {
                    if let Some(share) = share.take() {
                        share.give_back();
                    }
                }
                let deadline = (timeout_ms > 0).then(|| Instant::now() + Duration::from_millis(timeout_ms));
                // The statement of a bulk load goes a way of its own.
                match session.load(request, deadline).await {
                    Ok(answer) => Ok(answer),
                    Err(request) => session.handle(request, deadline, &mut writer).await,
                }
            }
            Err(e) => Ok(vec![Response::Error(e)]),
        };
        // What a bulk load leaves is let go of once its answer is sent,
        // and the share of memory taken for it given back after that.
        let share = match share {
            Some(share) if session.leftover.is_none() => {
                share.give_back();
                None
            }
            share => share,
        };
        let Ok(mut responses) = outcome else { break };
        for response in &mut responses {
            as_spoken_by(response, session.version);
        }
        let mut failed = false;
        for response in &responses {
            failed |= write_response(&mut writer, &mut sending, response).await.is_err();
        }
        if failed {
            break;
        }
        drop(session.leftover.take());
        if let Some(share) = share {
            share.give_back();
        }
    }
}

#[cfg(feature = "cluster")]
mod across;
mod budget;
mod load;
mod role;
#[cfg(feature = "cluster")]
mod shard;
#[cfg(feature = "cluster")]
mod steps;
#[cfg(feature = "cluster")]
pub(crate) use shard::KeptSealed;

fn rows(set: RowSet) -> Vec<Response> {
    rows_responses(set)
}

fn read_only() -> DbError {
    DbError::new(
        ErrorCode::InvalidRequest,
        "a reading transaction cannot write",
    )
}

/// Runs one statement in a transaction that only reads.
fn run_read(txn: &ReadTxn, stmt: &Stmt, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
    Ok(match &*stmt.request {
        Request::Query(q) => rows(txn.query_with(q, &stmt.params, deadline).map_err(|e| e.into_db())?),
        Request::Describe => vec![Response::Tables(txn.describe())],
        Request::Now => vec![Response::Time(txn.now())],
        Request::Insert(_)
        | Request::Update(_)
        | Request::Delete(_)
        | Request::Ddl(_)
        | Request::Savepoint(_)
        | Request::RollbackTo(_)
        | Request::Release(_) => return Err(read_only()),
        _ => return Err(not_a_statement()),
    })
}

/// Runs one statement in a transaction that may write, lending it the
/// values for its parameters while it runs.
fn run_write(txn: &mut WriteTxn, stmt: &mut Stmt, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
    if stmt.params.is_empty() {
        return write_statement(txn, &stmt.request, deadline);
    }
    txn.bind(std::mem::take(&mut stmt.params));
    let outcome = write_statement(txn, &stmt.request, deadline);
    stmt.params = txn.bind(Vec::new());
    outcome
}

/// Tries a query for a moment in a transaction that may write: see
/// `WriteTxn::query_within`.
fn query_within(txn: &mut WriteTxn, q: &Query, params: &mut Vec<Value>, until: Instant) -> Result<Option<RowSet>, database_engine::error::Error> {
    if params.is_empty() {
        return txn.query_within(q, until);
    }
    txn.bind(std::mem::take(params));
    let outcome = txn.query_within(q, until);
    *params = txn.bind(Vec::new());
    outcome
}

fn write_statement(txn: &mut WriteTxn, request: &Request, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
    Ok(match request {
        Request::Query(q) => rows(txn.query(q, deadline).map_err(|e| e.into_db())?),
        Request::Insert(i) => rows(txn.insert(i, deadline).map_err(|e| e.into_db())?),
        Request::Update(u) => rows(txn.update(u, deadline).map_err(|e| e.into_db())?),
        Request::Delete(d) => rows(txn.delete(d, deadline).map_err(|e| e.into_db())?),
        Request::Ddl(ddl) => {
            txn.ddl(ddl, deadline).map_err(|e| e.into_db())?;
            vec![Response::Ok]
        }
        Request::Describe => vec![Response::Tables(txn.describe().map_err(|e| e.into_db())?)],
        Request::Now => vec![Response::Time(txn.now())],
        Request::Savepoint(name) => {
            txn.savepoint(name).map_err(|e| e.into_db())?;
            vec![Response::Ok]
        }
        Request::RollbackTo(name) => {
            txn.rollback_to(name).map_err(|e| e.into_db())?;
            vec![Response::Ok]
        }
        Request::Release(name) => {
            txn.release(name).map_err(|e| e.into_db())?;
            vec![Response::Ok]
        }
        _ => return Err(not_a_statement()),
    })
}

fn is_write(request: &Request) -> bool {
    matches!(request, Request::Insert(_) | Request::Update(_) | Request::Delete(_) | Request::Ddl(_))
}

/// Whether a request is something a transaction runs, as opposed to
/// something that begins or ends one or is about the connection.
fn is_statement(request: &Request) -> bool {
    matches!(
        request,
        Request::Query(_)
            | Request::Insert(_)
            | Request::Update(_)
            | Request::Delete(_)
            | Request::Ddl(_)
            | Request::Describe
            | Request::Now
            | Request::Savepoint(_)
            | Request::RollbackTo(_)
            | Request::Release(_)
    )
}

fn not_a_statement() -> DbError {
    DbError::invalid("that request is not a statement")
}

/// Only a query is run to be explained: a write would take effect.
fn explainable(statement: &Stmt) -> DbResult<()> {
    match *statement.request {
        Request::Query(_) => Ok(()),
        _ => Err(DbError::invalid("only a query can be explained: explaining runs the statement, and a write would take effect")),
    }
}

/// Whether a statement names its rows by their primary keys, a few of
/// them.
fn by_key(q: &Query) -> bool {
    q.joins.is_empty()
        && matches!(&q.access, Access::Primary { ranges, .. }
            if ranges.len() <= 8 && ranges.iter().all(|r| matches!((&r.lower, &r.upper), (Bound::Included(a), Bound::Included(b)) if a == b)))
}

/// The largest request that counts as small.
const BRIEF_BYTES: usize = 64 * 1024;

/// Whether a statement is sure to be over in a moment, and so may run on
/// a thread that serves other connections too: a few rows inserted, or
/// rows updated by their keys, in a request of ordinary size. A delete is
/// never counted so, for what it may take with it.
fn brief(request: &Request, bytes: usize) -> bool {
    bytes <= BRIEF_BYTES
        && match request {
            Request::Insert(insert) => matches!(&insert.source, InsertSource::Values(rows) if rows.len() <= 8),
            Request::Update(update) => by_key(&update.rows),
            Request::Describe | Request::Now | Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_) => true,
            _ => false,
        }
}

fn lock_timeout(wait: Duration) -> DbError {
    DbError::new(ErrorCode::LockTimeout, format!("waited {wait:?} for the write lock"))
}

fn is_lock_timeout(e: &database_engine::error::Error) -> bool {
    matches!(e, database_engine::error::Error::Db(e) if e.code == ErrorCode::LockTimeout)
}

/// Takes the engine's write lock, which is free to whoever has the turn
/// but for the moments a checkpoint or a check holds it: tried at once,
/// and waited for, with this thread's other tasks moved elsewhere, only
/// then.
fn begin_write(db: &As, wait: Duration, interactive: bool) -> DbResult<WriteTxn> {
    match db.begin_write(Duration::ZERO, interactive) {
        Err(e) if is_lock_timeout(&e) => {
            in_place(|| db.begin_write(wait, interactive)).map_err(|e| e.into_db())
        }
        other => other.map_err(|e| e.into_db()),
    }
}

/// Makes a fork the database's writer if it still can be: see
/// `WriteTxn::attach`. The caller has the turn.
fn attach(txn: &mut WriteTxn, wait: Duration) -> DbResult<bool> {
    match txn.attach(Duration::ZERO) {
        Err(e) if is_lock_timeout(&e) => {
            in_place(|| txn.attach(wait)).map_err(|e| e.into_db())
        }
        other => other.map_err(|e| e.into_db()),
    }
}

/// Runs a fork's requests again in `txn`, which is to stand for it.
/// Fails with `Conflict` if one answers otherwise than the fork's owner
/// was told.
fn replay(txn: &mut WriteTxn, steps: &mut [Step], deadline: Option<Instant>) -> DbResult<()> {
    for step in steps {
        txn.give(&step.drawn);
        let outcome = run_write(txn, &mut step.stmt, deadline);
        txn.take_drawn();
        let same = match (&outcome, &step.outcome) {
            (Ok(responses), Ok(seen)) => digest(responses) == *seen,
            (Err(e), Err(code)) => e.code == *code,
            _ => false,
        };
        if !same {
            return Err(match outcome {
                // Out of time says nothing of what has changed.
                Err(e) if e.code == ErrorCode::Timeout => e,
                _ => conflict(),
            });
        }
    }
    Ok(())
}

/// Runs a statement as a transaction of its own, with the turn held.
/// Returns its answer, and the version that must be on disk before the
/// answer is given: its own commit, or what it read if it made none.
/// Whatever it answers (rows, no rows, an error such as a key already
/// taken) may rest on a commit still on its way to the disk.
fn lone_write(
    db: &As,
    statement: &mut Stmt,
    deadline: Option<Instant>,
    wait: Duration,
) -> Wrote {
    let mut txn = match begin_write(db, wait, false) {
        Ok(txn) => txn,
        Err(e) => return (Err(e), 0, Read::default(), Aside::default()),
    };
    let base = txn.base();
    let outcome = run_write(&mut txn, statement, deadline);
    let read = txn.take_read();
    match outcome {
        Ok(responses) => match txn.commit_start() {
            Ok(committed) => (Ok(responses), committed.map_or(base, |c| c.version()), read, Aside::default()),
            Err(e) => (Err(e.into_db()), base, read, Aside::default()),
        },
        Err(e) => {
            let aside = aside(&txn);
            drop(txn);
            (Err(e), base, read, aside)
        }
    }
}

/// What a write that is a transaction of its own came to: its answer,
/// the version that must be on disk before the answer is given, what it
/// read, and whether it is to be run again (`Aside`).
type Wrote = (DbResult<Vec<Response>>, u64, Read, Aside);

/// On a shard of a sharded database: the position, in the database's
/// order, of the transaction across shards that has set aside a row
/// the write would change. The write did nothing, and is run again once
/// that one has its outcome (`session/shard.rs`).
#[cfg(feature = "cluster")]
type Aside = Option<u64>;
#[cfg(not(feature = "cluster"))]
type Aside = ();

#[cfg_attr(not(feature = "cluster"), allow(clippy::unused_unit))]
fn aside(_txn: &WriteTxn) -> Aside {
    #[cfg(feature = "cluster")]
    return _txn.aside();
}

/// One statement of a batch: see `BatchItem`.
struct Part {
    stmt: Stmt,
    expect: Option<u64>,
}

/// The most statements of a batch that run as one job, on a thread that
/// serves other connections too.
const BRIEF_BATCH: usize = 16;

/// What a batch's statement answered. Fails, naming the statement, if
/// the statement failed or did not affect the rows the batch said it
/// must.
fn part_answer(n: usize, part: &Part, answer: DbResult<Vec<Response>>) -> DbResult<Vec<Response>> {
    let answer = answer.map_err(|mut e| {
        e.message = format!("statement {} of the batch: {}", n + 1, e.message);
        e
    })?;
    let affected = match answer.first() {
        Some(Response::Rows { set, .. }) => set.affected,
        _ => return Err(DbError::invalid(format!("statement {} of the batch is not one a batch can hold", n + 1))),
    };
    match part.expect {
        Some(expected) if expected != affected => Err(DbError::new(
            ErrorCode::Unmet,
            format!("statement {} of the batch affected {affected} rows where it had to affect {expected}: nothing of the batch took effect", n + 1),
        )),
        _ => Ok(answer),
    }
}

/// Runs a batch as a transaction of its own, with the turn held: every
/// statement, then the commit, or nothing. Returns as `lone_write` does.
fn batch_write(db: &As, parts: &mut [Part], deadline: Option<Instant>, wait: Duration) -> Wrote {
    let mut txn = match begin_write(db, wait, false) {
        Ok(txn) => txn,
        Err(e) => return (Err(e), 0, Read::default(), Aside::default()),
    };
    let base = txn.base();
    let mut responses = Vec::with_capacity(parts.len());
    for (n, part) in parts.iter_mut().enumerate() {
        let answer = run_write(&mut txn, &mut part.stmt, deadline);
        match part_answer(n, part, answer) {
            Ok(answer) => responses.extend(answer),
            Err(e) => {
                let (read, aside) = (txn.take_read(), aside(&txn));
                drop(txn);
                return (Err(e), base, read, aside);
            }
        }
    }
    let read = txn.take_read();
    match txn.commit_start() {
        Ok(committed) => (Ok(responses), committed.map_or(base, |c| c.version()), read, Aside::default()),
        Err(e) => (Err(e.into_db()), base, read, Aside::default()),
    }
}

/// Runs a batch that only reads: every query sees the same moment.
fn batch_read(db: &As, parts: &[Part], deadline: Option<Instant>) -> (DbResult<Vec<Response>>, Read) {
    let txn = db.begin_read();
    let mut responses = Vec::with_capacity(parts.len());
    for (n, part) in parts.iter().enumerate() {
        match part_answer(n, part, run_read(&txn, &part.stmt, deadline)) {
            Ok(answer) => responses.extend(answer),
            Err(e) => return (Err(e), txn.take_read()),
        }
    }
    (Ok(responses), txn.take_read())
}

/// The way in a query names, in a few words; `None` if it names none
/// and the server chooses (`plan` says whether it does).
fn named_way(q: &Query, plan: bool) -> Option<String> {
    Some(match &q.access {
        Access::Primary { .. } if plan && q.access.is_unnamed() && !q.table.is_empty() => return None,
        Access::Whole => "the whole table".to_string(),
        Access::Primary { ranges, .. } if ranges.iter().any(|r| matches!((&r.lower, &r.upper), (Bound::Unbounded, Bound::Unbounded))) => "the whole table".to_string(),
        Access::Primary { .. } => "its primary key".to_string(),
        Access::Index { index, .. } => format!("index {index:?}"),
        Access::Walk { .. } => "a tree walk".to_string(),
        Access::Search { index, .. } => format!("a search of {index:?}"),
    })
}

/// What an `Explain` says of the ways in: the query's own if it named
/// one, then each the server chose, for the query or for a join or a
/// subquery of it, marked as chosen.
fn ways(named: Option<String>, chosen: &[Chosen]) -> String {
    named.into_iter().chain(chosen.iter().map(|chosen| format!("{chosen}, chosen"))).collect::<Vec<_>>().join("; ")
}

/// A statement in a few words, for the log: what it is, on which table
/// and by which way in, never its values. A statement can name a table
/// or an index that does not exist, so a name is whatever a client sent:
/// it is written quoted, with anything that would end the line escaped.
/// Where the query names no way in the server chooses one as it runs,
/// and the log says which after what was read.
fn shape(request: &Request, plan: bool) -> String {
    let query = |q: &Query| -> String {
        let way = named_way(q, plan).unwrap_or_else(|| "the server's choice".to_string());
        let mut out = if q.table.is_empty() { format!("no table by {way}") } else { format!("{:?} by {way}", q.table) };
        if !q.joins.is_empty() {
            out.push_str(&format!(", {} joined", q.joins.len()));
        }
        for (has, what) in [(q.filter.is_some(), "filtered"), (q.is_aggregate(), "grouped"), (!q.order_by.is_empty(), "sorted")] {
            if has {
                out.push_str(", ");
                out.push_str(what);
            }
        }
        if let Some(limit) = q.limit {
            out.push_str(&format!(", limit {limit}"));
        }
        out
    };
    match request {
        Request::Query(q) => format!("query {}", query(q)),
        Request::Insert(insert) => match &insert.source {
            InsertSource::Values(rows) => format!("insert into {:?}, {} rows", insert.table, rows.len()),
            InsertSource::Query(q) => format!("insert into {:?} from {}", insert.table, query(q)),
        },
        Request::Update(update) => format!("update {}", query(&update.rows)),
        Request::Delete(delete) => format!("delete from {}", query(&delete.rows)),
        Request::Ddl(_) => "schema change".to_string(),
        _ => "statement".to_string(),
    }
}

/// Commits a fork, with the turn held: as it stands if nothing has been
/// committed since it began, and otherwise by running it again. Returns
/// the outcome and the version that must be on disk before it is told.
fn commit_fork(
    state: &State,
    db: &As,
    fork: Fork,
    deadline: Option<Instant>,
) -> (DbResult<()>, u64, Read) {
    let (outcome, how) = commit_fork_as(db, fork, deadline);
    if let Some(how) = how {
        state.forks[how].fetch_add(1, Ordering::Relaxed);
    }
    outcome
}

/// As it stood, run again, or in conflict: see `State::forks`.
const AS_IT_STOOD: usize = 0;
const RUN_AGAIN: usize = 1;
const IN_CONFLICT: usize = 2;

fn commit_fork_as(
    db: &As,
    fork: Fork,
    deadline: Option<Instant>,
) -> ((DbResult<()>, u64, Read), Option<usize>) {
    let (outcome, how) = commit_fork_how(db, fork, deadline);
    let how = match (&outcome.0, how) {
        (Ok(()), how) => Some(how),
        (Err(e), _) if e.code == ErrorCode::Conflict => Some(IN_CONFLICT),
        _ => None,
    };
    (outcome, how)
}

fn commit_fork_how(
    db: &As,
    fork: Fork,
    deadline: Option<Instant>,
) -> ((DbResult<()>, u64, Read), usize) {
    let Fork {
        mut txn,
        mut steps,
        wait,
        ..
    } = fork;
    // Committed as it stands, the commit itself reads nothing.
    let nothing = Read::default();
    match attach(&mut txn, wait) {
        Err(e) => return ((Err(e), 0, nothing), AS_IT_STOOD),
        Ok(true) => {
            let base = txn.base();
            let outcome = match txn.commit_start() {
                Ok(committed) => (Ok(()), committed.map_or(base, |c| c.version()), nothing),
                Err(e) => (Err(e.into_db()), base, nothing),
            };
            return (outcome, AS_IT_STOOD);
        }
        Ok(false) => {}
    }
    let now = txn.now();
    drop(txn);
    let mut again = match begin_write(db, wait, false) {
        Ok(txn) => txn,
        Err(e) => return ((Err(e), 0, nothing), RUN_AGAIN),
    };
    again.set_now(now);
    let base = again.base();
    let replayed = replay(&mut again, &mut steps, deadline);
    // Run again, the commit read what its statements read once more.
    let read = again.take_read();
    let outcome = match replayed {
        Ok(()) => match again.commit_start() {
            Ok(committed) => (Ok(()), committed.map_or(base, |c| c.version()), read),
            Err(e) => (Err(e.into_db()), base, read),
        },
        Err(e) => {
            drop(again);
            (Err(e), base, read)
        }
    };
    (outcome, RUN_AGAIN)
}

/// Waits as `durable` does for what a write's answer rests on, once the
/// turn has gone on; first writes out the pages commits left in memory,
/// if too many wait (`Database::write_out`), so that the next writer does
/// not wait for them. The thread is given up for the writes only when
/// there are some: each time cost a small write as much CPU
/// again as the rest of it.
async fn durable_commit(db: &As, version: u64) -> DbResult<()> {
    if db.has_pages_to_write_out() {
        in_place(|| db.write_out()).map_err(|e| e.into_db())?;
    }
    durable(db, version).await
}

/// Waits, without holding a thread, until everything up to `version` is
/// on disk and visible to readers.
async fn durable(db: &As, version: u64) -> DbResult<()> {
    if db.is_published(version) {
        return Ok(());
    }
    let (tell, told) = tokio::sync::oneshot::channel();
    let lead = db.when_durable(
        version,
        Box::new(move |outcome| {
            let _ = tell.send(outcome);
        }),
    );
    if lead {
        // Nobody is syncing the log, so this thread does, once: in a
        // quiet moment that is the whole of it, and the commit has not
        // changed threads. If more commits came meanwhile, a thread of
        // its own carries on for them.
        //
        // While the sync runs, this thread serves nobody else. That is no
        // matter where the runtime has other threads: they go on reading
        // and committing beside the sync, and share the next one. Where it
        // has only this one (on one CPU), the connections that share it
        // are first moved to another, or they would wait for every sync
        // and each commit would take a sync of its own. The move is made
        // while the sync runs, when the CPU would otherwise be idle.
        #[cfg(not(target_family = "wasm"))]
        let more = {
            let runtime = tokio::runtime::Handle::current();
            let alone = runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread && runtime.metrics().num_workers() == 1;
            // A sync that also waits for another server is longer than
            // one of the disk: the thread is given up for it.
            #[cfg(feature = "cluster")]
            let alone = alone || (runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread && db.log_is_kept_elsewhere());
            if alone {
                tokio::task::block_in_place(|| db.sync_waiters(1))
            } else {
                db.sync_waiters(1)
            }
        };
        // One thread, which no connection can be moved off.
        #[cfg(target_family = "wasm")]
        let more = db.sync_waiters(1);
        if more {
            let db = db.clone();
            crate::spawn_blocking(move || {
                db.sync_waiters(usize::MAX);
            });
        }
    }
    told.await.map_err(|_| DbError::new(ErrorCode::Internal, "the commit's outcome was lost"))?
}

/// Hands a dump to the connection as it is produced.
struct ChunkWriter {
    out: mpsc::Sender<Vec<u8>>,
    buffer: Vec<u8>,
}

impl Write for ChunkWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buffer.extend_from_slice(bytes);
        if self.buffer.len() >= 256 * 1024 {
            self.flush()?;
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buffer.is_empty() {
            // Waits when the connection reads slowly, so that the dump
            // is never held in memory.
            self.out.blocking_send(std::mem::take(&mut self.buffer)).map_err(|_| std::io::Error::other("the client went away"))?;
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
    }
}

impl Session {
    /// A connection made by the application that holds the server's
    /// state in its own process, to `database` or to none: it has said
    /// no password, and may do what the administrator may.
    pub(crate) fn local(state: Arc<State>, name: String, database: Option<Arc<Database>>) -> Session {
        let id = state.connections.fetch_add(1, Ordering::Relaxed) + 1;
        Session {
            id,
            state,
            name,
            database,
            gate: None,
            admin: true,
            role: None,
            began_as: None,
            txn: None,
            request_bytes: 0,
            kept: HashMap::new(),
            kept_bytes: 0,
            uses: 0,
            client: String::new(),
            version: PROTOCOL_VERSION,
            read: Read::default(),
            held: Vec::new(),
            restore: None,
            #[cfg(feature = "cluster")]
            holding: None,
            #[cfg(feature = "cluster")]
            sharded: false,
            #[cfg(feature = "cluster")]
            gone: false,
            #[cfg(feature = "cluster")]
            spanning: None,
            local: true,
            rests_on: None,
            leftover: None,
        }
    }

    /// Whether the connection holds nothing: no transaction, no named
    /// lock, no restore under way. Another may then use it.
    pub(crate) fn holds_nothing(&self) -> bool {
        self.txn.is_none() && self.held.is_empty() && self.restore.is_none() && self.rests_on.is_none()
    }

    /// Begins a transaction that is the database's only writer until it
    /// ends, as an exclusive one is, but on the newest commit as it
    /// stands, without waiting for that commit to reach the disk.
    ///
    /// An exclusive transaction shows its owner what it reads, so all of
    /// it must be on disk first: it begins by waiting for the sync of
    /// the commit before it, with the turn held, and transactions that
    /// queue for the turn then take one sync each. This one is for an
    /// owner that is part of the transaction: code that does nothing
    /// with what it reads but decide what to write, and is told how the
    /// transaction ended (committed, rolled back, failed) only once the
    /// version it began on is on disk, and its own commit with it. The
    /// transactions of such owners follow each other as fast as they
    /// run, and share the syncs.
    pub(crate) async fn begin_serial(&mut self, wait: Duration) -> DbResult<Vec<Response>> {
        if self.txn.is_some() {
            return Err(already_open());
        }
        let db = self.database()?;
        self.began_as = None;
        let turn = self.turn(wait).await?;
        let txn = begin_write(&db, wait, false)?;
        self.rests_on = Some(txn.base());
        self.txn = Some(Txn::Write(Box::new(txn), turn));
        Ok(vec![Response::Ok])
    }

    /// Answers a request of a local connection, which must give up
    /// after `timeout` (zero: never): what `serve` does with a frame,
    /// for a request that was never one.
    pub(crate) async fn local_call(&mut self, request: Box<Request>, timeout: Duration) -> DbResult<Vec<Response>> {
        if let Request::Hello { version, database, client, .. } = &*request {
            return self.greet_local(*version, database, client);
        }
        self.state.count_request();
        self.request_bytes = 0;
        let deadline = (!timeout.is_zero()).then(|| Instant::now() + timeout);
        if matches!(*request, Request::Admin(Admin::Dump { .. })) {
            return Err(DbError::invalid("a dump is streamed to a connection, and this one is in the application's own process: take it with `database dump` from a server on the same directory, or copy the directory while nothing has it open"));
        }
        // The statement of a bulk load goes a way of its own.
        let mut answer = match self.load(request, deadline).await {
            Ok(answer) => Ok(answer),
            Err(request) => self.answer(request, deadline).await,
        };
        drop(self.leftover.take());
        if self.version < PROTOCOL_VERSION {
            for response in answer.iter_mut().flatten() {
                as_spoken_by(response, self.version);
            }
        }
        answer
    }

    /// The greeting of a client in another language that was handed a
    /// local connection in place of a socket (`Embedded::local`): it
    /// says which version of the protocol the answers are to be in.
    /// Whoever holds the directory is its administrator, so no password
    /// is asked for; the database named is the one the connection is to.
    fn greet_local(&mut self, version: u32, database: &str, client: &str) -> DbResult<Vec<Response>> {
        spoken(version)?;
        if database != self.name {
            return Err(DbError::invalid(format!("this connection is to the database {:?}, and its greeting names {database:?}", self.name)));
        }
        self.version = version;
        self.client = client.to_string();
        Ok(vec![welcome()])
    }

    fn greet(&mut self, version: u32, database: String, password: &str) -> DbResult<()> {
        spoken(version)?;
        if password.is_empty() {
            return Err(denied());
        }
        // A greeting that names a role is that role's or nobody's: the
        // password is then compared with the role's alone, so that the
        // administrator's password, sent with a role's name by mistake,
        // opens nothing more than the role does.
        if let Some((database, role)) = database.split_once(ROLE_SEPARATOR) {
            let db = self.state.engine.database(database).ok();
            let secret = db.as_ref().and_then(|db| db.begin_read().catalog().roles.get(role).map(|role| role.secret.clone()));
            if !crate::access::matches(secret.as_deref(), password) {
                return Err(denied());
            }
            self.database = db;
            self.name = database.to_string();
            self.role = Some(Arc::from(role));
            return Ok(());
        }
        self.admin = !self.state.config.admin_password.is_empty() && same(&sha256(password.as_bytes()), &sha256(self.state.config.admin_password.as_bytes()));
        if database.is_empty() {
            return if self.admin { Ok(()) } else { Err(denied()) };
        }
        let allowed = self.admin || self.state.access.lock().unwrap().check(&database, password);
        let db = self.state.engine.database(&database).map_err(|_| denied())?;
        if !allowed {
            return Err(denied());
        }
        self.database = Some(db);
        self.name = database;
        Ok(())
    }

    /// Greets a connection to a sharded database, whose password
    /// `cluster::admit` has checked against the cluster's record of it.
    #[cfg(feature = "cluster")]
    fn greet_sharded(&mut self, version: u32, database: &str) -> DbResult<()> {
        spoken(version)?;
        let (name, role) = match database.split_once(ROLE_SEPARATOR) {
            Some((name, role)) => (name, Some(role)),
            None => (database, None),
        };
        self.name = name.to_string();
        self.role = role.map(Arc::from);
        self.sharded = true;
        Ok(())
    }

    /// Greets a connection to a shard that a merge made one with its
    /// sibling, whose password `cluster::admit` has checked against the
    /// record of its database.
    #[cfg(feature = "cluster")]
    fn greet_gone(&mut self, version: u32, database: &str) -> DbResult<()> {
        spoken(version)?;
        self.name = database.split_once(ROLE_SEPARATOR).map_or(database, |(name, _)| name).to_string();
        self.gone = true;
        Ok(())
    }

    /// Answers a request on a connection to a shard that a merge made
    /// one with its sibling (`cluster::Admitted::Gone`). Each statement,
    /// and each part of an entry of its database's order, is refused as
    /// a shard refuses rows that are not its own: its client, or the
    /// server that brought the entry, reads the map again. What begins,
    /// ends or marks a transaction is answered, so that a client's
    /// transaction comes to its first statement and is refused there.
    #[cfg(feature = "cluster")]
    fn answer_gone(&self, request: Request) -> DbResult<Vec<Response>> {
        let gone = || DbError::new(ErrorCode::WrongShard, format!("{:?} is no shard of its database's map: it was merged into another", self.name));
        match request {
            Request::Ping | Request::Begin { .. } | Request::Commit | Request::Rollback | Request::Savepoint(_) | Request::RollbackTo(_) | Request::Release(_) => Ok(vec![Response::Ok]),
            Request::Now => Ok(vec![Response::Time(now_micros())]),
            Request::Shard(Shard::Begin { at }) => Ok(vec![Response::Time(at.unwrap_or_else(now_micros))]),
            Request::Shard(Shard::Decide { .. }) => Ok(vec![Response::Ok]),
            Request::Shard(Shard::Run { .. }) => Ok(vec![Response::Chunk(crate::order::Word::No { step: 0, error: gone() }.encode())]),
            Request::Shard(Shard::As { request, .. }) => self.answer_gone(*request),
            _ => Err(gone()),
        }
    }

    /// The connection's database, as the connection may use it: every
    /// transaction begun through what this returns runs as the
    /// connection's role, if it has one.
    fn database(&self) -> DbResult<As> {
        let db = self.database.clone().ok_or_else(|| DbError::invalid("this connection is on no database"))?;
        // The name may have been given to another database since. The
        // database itself says so: looking the name up would take, for
        // every statement of every connection, the one lock that guards
        // the engine's list of them.
        if db.is_retired() {
            return Err(DbError::new(ErrorCode::Unavailable, format!("database {:?} was dropped or replaced; reconnect", self.name)));
        }
        Ok(As::new(db, self.role.clone()))
    }

    /// Answers a request. `Err` means the connection must close.
    async fn handle<W: AsyncWrite + Unpin>(&mut self, request: Box<Request>, deadline: Option<Instant>, writer: &mut W) -> Result<Vec<Response>, ()> {
        let answer = match *request {
            #[cfg(feature = "cluster")]
            _ if self.sharded => Box::pin(self.across(request, deadline)).await,
            #[cfg(feature = "cluster")]
            _ if self.gone => self.answer_gone(*request),
            Request::Admin(Admin::Dump { databases }) => return self.dump(databases, writer).await,
            _ => self.answer(request, deadline).await,
        };
        Ok(answer.unwrap_or_else(|e| vec![Response::Error(e)]))
    }

    async fn answer(&mut self, request: Box<Request>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        match *request {
            Request::Hello { .. } => Err(DbError::invalid("already greeted")),
            Request::Ping => Ok(vec![Response::Ok]),
            Request::Begin { kind, lock_wait_ms } => {
                if self.txn.is_some() {
                    return Err(already_open());
                }
                // A begin that waited for the write lock is as slow as a
                // statement that did.
                let started = Instant::now();
                self.read = Read::default();
                let begun = self.begin(kind, Duration::from_millis(lock_wait_ms)).await;
                self.slow(started, || "begin".to_string());
                begun?;
                Ok(vec![Response::Ok])
            }
            Request::BeginWith { kind, lock_wait_ms, statement } => {
                if self.txn.is_some() {
                    return Err(already_open());
                }
                // What the begin waits for, the write lock, is part of what
                // its first statement took.
                let started = Instant::now();
                // The first statement may be one to explain.
                let (statement, explain) = match *statement {
                    Request::Explain(statement) => (statement, true),
                    _ => (statement, false),
                };
                // The client takes it that a transaction is open from
                // here on, whatever this answers, and sends the rest of
                // the transaction's statements as such. So a refusal, of
                // the statement or of the begin, leaves a dead transaction
                // that can only be ended: nothing sent after it may run
                // outside the transaction it was meant for. The one
                // exception is a statement the connection does not keep:
                // that is said before anything begins, the client sends
                // the same request again with the statement, and it is
                // that one which begins the transaction.
                let allowed = match self.resolve(statement) {
                    Err(e) if e.code == ErrorCode::NotPrepared => return Err(e),
                    Ok(statement) if explain => explainable(&statement).map(|()| statement),
                    Ok(statement) if !is_statement(&statement.request) => Err(not_a_statement()),
                    other => other,
                };
                // (Each refusal is dealt with where it is found, and not
                // carried to one place: carried across the wait for the
                // begin, it would be room every request's task keeps.)
                let statement = match allowed {
                    Ok(statement) => statement,
                    Err(e) => {
                        self.txn = Some(Txn::Dead(e.clone()));
                        return Err(e);
                    }
                };
                if let Err(e) = self.begin(kind, Duration::from_millis(lock_wait_ms)).await {
                    self.txn = Some(Txn::Dead(e.clone()));
                    return Err(e);
                }
                if explain {
                    // Behind a pointer, here and below: explaining is
                    // rare, and what it holds while it waits would
                    // otherwise be room every request's answer is given.
                    Box::pin(self.explain(started, statement, deadline)).await
                } else {
                    self.timed(started, statement, deadline).await
                }
            }
            Request::Batch(items) => {
                let started = Instant::now();
                self.read = Read::default();
                let statements = items.len();
                let answer = self.batch(items, deadline).await;
                self.slow(started, || format!("batch of {statements} statements"));
                answer
            }
            Request::Explain(statement) => {
                let statement = self.resolve(statement)?;
                explainable(&statement)?;
                Box::pin(self.explain(Instant::now(), statement, deadline)).await
            }
            Request::Commit => {
                // A commit waits for the disk, and an optimistic one may
                // first wait for its turn and run its statements again:
                // it can be what was slow, and is logged as one is.
                let started = Instant::now();
                self.read = Read::default();
                let committed = self.commit(deadline).await;
                self.slow(started, || "commit".to_string());
                committed
            }
            Request::Rollback => {
                if let Some(txn) = self.txn.take() {
                    // Dropping it gives pages back: off the async thread.
                    in_place(move || drop(txn));
                }
                // What a serial transaction read decided that it was
                // rolled back: that must be on disk before its owner
                // hears of it.
                if let Some(version) = self.rests_on.take() {
                    durable(&self.database()?, version).await?;
                }
                Ok(vec![Response::Ok])
            }
            Request::Now if self.txn.is_none() => Ok(vec![Response::Time(now_micros())]),
            Request::Lock { name, wait_ms } => {
                // A named lock is how writers keep out of each other's
                // way (one migration at a time). A role that can change
                // nothing has no part in that, and could only hold a
                // lock to keep those who can from their work.
                if let Some(role) = self.role.as_ref().and(self.database()?.role_now()) {
                    if !role.changes_something() {
                        return Err(DbError::new(ErrorCode::AccessDenied, format!("role {:?} can only read, and a named lock is for those who write", role.name)));
                    }
                }
                self.lock(name, Duration::from_millis(wait_ms)).await
            }
            Request::Unlock { name } => {
                self.unlock(&name);
                Ok(vec![Response::Ok])
            }
            // (Behind a pointer, as explaining is.)
            Request::Admin(admin) => Box::pin(self.admin(admin)).await,
            // What a server asks another about a copy of a log it
            // keeps: of the server, and of no database it has.
            #[cfg(feature = "cluster")]
            Request::Shard(Shard::Follow { name, term, history, ask }) => {
                if !self.admin {
                    return Err(admin_only());
                }
                let state = self.state.clone();
                let cluster = state.cluster.as_ref().ok_or_else(|| DbError::invalid("only a server of a cluster keeps a copy of another's log"))?;
                Ok(vec![in_place(|| cluster.following.answer(&state, &name, term, &history, ask))?])
            }
            #[cfg(feature = "cluster")]
            Request::Shard(shard) => Box::pin(self.shard(shard, deadline)).await,
            _ => {
                let statement = self.resolve(request)?;
                self.timed(Instant::now(), statement, deadline).await
            }
        }
    }

    /// Runs a query and answers with what it read: see `Request::Explain`.
    async fn explain(&mut self, started: Instant, statement: Stmt, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let plan = self.state.config.plan;
        // The way in as the query names it, noted before the query is
        // run and given away: none where the server is to choose.
        let named = match &*statement.request {
            Request::Query(q) if !q.table.is_empty() => named_way(q, plan).map(|way| match &q.access {
                // A summary index's rows are its groups.
                Access::Index { index, .. } if self.database().is_ok_and(|db| db.is_summary_index(&q.table, index)) => format!("{:?} by summary index {index:?}", q.table),
                _ => format!("{:?} by {way}", q.table),
            }),
            _ => None,
        };
        let answer = self.timed(started, statement, deadline).await?;
        let micros = started.elapsed().as_micros() as i64;
        let returned = match answer.first() {
            Some(Response::Rows { set, .. }) => set.affected,
            _ => 0,
        };
        let figures = [self.read.entries as i64, self.read.rows as i64, returned as i64, micros];
        let mut columns: Vec<String> = EXPLAIN_COLUMNS.iter().map(|c| c.to_string()).collect();
        let mut row: Vec<Value> = figures.into_iter().map(Value::Int).collect();
        // A client older than the column reads the four it knows.
        if self.version >= CHOSEN_WAY_VERSION {
            columns.push(EXPLAIN_WAY.to_string());
            row.push(Value::Text(ways(named, &self.read.chosen)));
        }
        Ok(rows(RowSet { columns, rows: vec![row], affected: 1, total: None }))
    }

    /// Runs a statement, noting what it read, and says so in the log if
    /// it was slow, counting from `started`.
    async fn timed(&mut self, started: Instant, statement: Stmt, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        self.read = Read::default();
        // Described before it runs, since running it gives it away; and
        // only where slow statements are logged at all.
        let described = self.state.config.slow_statement.map(|_| shape(&statement.request, self.state.config.plan));
        let answer = self.statement(statement, deadline).await;
        self.slow(started, || described.unwrap_or_default());
        answer
    }

    /// Writes a line to the server's log about what has just been
    /// answered, if it took as long as the server was told to call slow:
    /// how long it took, for whom, what it was, what it read, and the
    /// ways in the server chose where the statement named none. What it
    /// read is what there is to explain it by: an index range that takes
    /// in too much, a filter over a whole table.
    fn slow(&self, started: Instant, what: impl FnOnce() -> String) {
        let Some(limit) = self.state.config.slow_statement else { return };
        let took = started.elapsed();
        if took < limit {
            return;
        }
        let client = if self.client.is_empty() { String::new() } else { format!(", client {:?}", self.client) };
        let chosen = if self.read.chosen.is_empty() { String::new() } else { format!("; chose {}", self.read.chosen.iter().map(|chosen| chosen.to_string()).collect::<Vec<_>>().join("; ")) };
        eprintln!(
            "database: slow: {} ms, database {:?}{client}: {}: read {} index entries and {} rows{chosen}",
            took.as_millis(),
            self.name,
            what(),
            self.read.entries,
            self.read.rows
        );
    }

    /// Commits the connection's transaction, of whatever kind.
    async fn commit(&mut self, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        match self.txn.take() {
            Some(Txn::Write(txn, turn)) => {
                let db = self.database()?;
                let rests_on = self.rests_on.take();
                let committed = txn.commit_start().map_err(|e| e.into_db());
                // The next writer may start while this reaches the disk.
                drop(turn);
                // A serial transaction's owner is told nothing, not even
                // that its commit failed or wrote nothing, before what
                // it read is on disk. Its own commit, if it made one, is
                // later in the log than all of that.
                let version = match &committed {
                    Ok(Some(committed)) => Some(committed.version()),
                    _ => rests_on,
                };
                if let Some(version) = version {
                    durable_commit(&db, version).await?;
                }
                committed?;
                Ok(vec![Response::Ok])
            }
            Some(Txn::Fork(fork)) => self.commit_fork(*fork, deadline).await,
            Some(Txn::Read(_)) => Ok(vec![Response::Ok]),
            Some(Txn::Dead(e)) => Err(e),
            None => Err(DbError::new(ErrorCode::TransactionAborted, "no transaction is open")),
        }
    }

    /// Starts a transaction on the connection, which has none.
    async fn begin(&mut self, kind: TxnKind, wait: Duration) -> DbResult<()> {
        let db = self.database()?;
        self.began_as = None;
        let txn = match kind {
            TxnKind::Read => Txn::Read(db.begin_read()),
            TxnKind::Exclusive => {
                #[cfg(not(feature = "cluster"))]
                let turn = self.turn(wait).await?;
                #[cfg(feature = "cluster")]
                let turn = Box::pin(self.turn_alone(&db, wait)).await?;
                // It will show its owner what it reads before it
                // commits: all of that must be on disk first.
                durable(&db, db.latest_version()).await?;
                Txn::Write(Box::new(begin_write(&db, wait, true)?), turn)
            }
            // A fork reads what is on disk, and waits for nobody.
            TxnKind::Optimistic => Txn::Fork(Box::new(Fork {
                txn: Box::new(db.begin_fork().map_err(|e| e.into_db())?),
                steps: Vec::new(),
                bytes: 0,
                spent: Duration::ZERO,
                wait,
                #[cfg(feature = "cluster")]
                reserved: None,
            })),
        };
        // A transaction that stays on the version it began at stays on
        // the rights of that version: what they were is kept, to be
        // compared with what they are when its next statement comes.
        self.began_as = match &txn {
            Txn::Read(txn) => txn.role().cloned(),
            Txn::Fork(fork) => fork.txn.role().cloned(),
            _ => None,
        };
        self.txn = Some(txn);
        Ok(())
    }

    /// Ends a role's reading or optimistic transaction if the role has
    /// been changed, or dropped, since the transaction began. Such a
    /// transaction reads the version it began at, and with it the rights
    /// of that version; without this, a statement sent after a revoke
    /// was answered would still be run by the rights from before it. An
    /// exclusive transaction needs none of it: while it holds the turn
    /// no change of rights can commit.
    fn role_still_stands(&mut self, db: &As) -> DbResult<()> {
        if !matches!(self.txn, Some(Txn::Read(_) | Txn::Fork(_))) {
            return Ok(());
        }
        let Some(began) = &self.began_as else { return Ok(()) };
        // A role is the same allocation in every version from one change
        // of it to the next. A change of its password alone is a change
        // too, and takes no right from anyone: then what it holds is
        // compared.
        if db.role_now().is_some_and(|now| Arc::ptr_eq(&now, began) || (now.everywhere == began.everywhere && now.tables == began.tables)) {
            return Ok(());
        }
        let e = DbError::new(ErrorCode::AccessDenied, format!("the rights of role {:?} have changed since this transaction began: it was rolled back, and can be begun again", began.name));
        self.txn = Some(Txn::Dead(e.clone()));
        Err(e)
    }

    /// What a request asks to be run: itself, or the kept statement it
    /// names, which is kept first if it came with the request.
    fn resolve(&mut self, request: Box<Request>) -> DbResult<Stmt> {
        match *request {
            Request::Prepared { id, statement, params } => self.prepared(id, statement, params),
            _ => Ok(Stmt { request: Held::Own(request), params: Vec::new(), bytes: self.request_bytes }),
        }
    }

    /// `resolve` for a statement that is not in a box of its own: one of
    /// a batch.
    fn resolve_unboxed(&mut self, request: Request) -> DbResult<Stmt> {
        match request {
            Request::Prepared { id, statement, params } => self.prepared(id, statement, params),
            request => self.resolve(Box::new(request)),
        }
    }

    /// The statement a `Request::Prepared` names, kept from now on if it
    /// brings it.
    fn prepared(&mut self, id: u64, statement: Option<Arc<Request>>, params: Vec<Value>) -> DbResult<Stmt> {
        let bytes = self.request_bytes;
        // In the application's own process the statement is the client's
        // own, decoded by nobody and shared as it is: there is nothing to
        // keep, and each request brings it.
        if self.local {
            return match statement {
                Some(statement) if matches!(*statement, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_)) => Ok(Stmt { request: Held::Kept(statement), params, bytes }),
                Some(_) => Err(DbError::invalid("only a query, an insert, an update or a delete can be prepared")),
                None => Err(DbError::new(ErrorCode::NotPrepared, format!("this connection keeps no statement numbered {id}: send it again with the statement"))),
            };
        }
        self.uses += 1;
        let (statement, bytes) = match statement {
            Some(statement) => {
                if !matches!(*statement, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_)) {
                    return Err(DbError::invalid("only a query, an insert, an update or a delete can be prepared"));
                }
                // Its own size, which the request's does not tell: a
                // batch may bring several.
                let size = encode_request(&statement, 0).len();
                if size > KEPT_STATEMENT_BYTES {
                    return Err(DbError::invalid(format!("a statement of {size} bytes is more than a connection keeps ({KEPT_STATEMENT_BYTES}): send it as an ordinary request")));
                }
                if let Some(replaced) = self.kept.remove(&id) {
                    self.kept_bytes -= replaced.bytes;
                }
                // Room is made by the ones used longest ago.
                while self.kept.len() >= KEPT_STATEMENTS || self.kept_bytes + size > KEPT_BYTES {
                    let Some(oldest) = self.kept.iter().min_by_key(|(_, kept)| kept.used).map(|(id, _)| *id) else { break };
                    if let Some(gone) = self.kept.remove(&oldest) {
                        self.kept_bytes -= gone.bytes;
                    }
                }
                self.kept_bytes += size;
                self.kept.insert(id, Kept { statement: statement.clone(), bytes: size, used: self.uses });
                (statement, bytes)
            }
            None => match self.kept.get_mut(&id) {
                Some(kept) => {
                    kept.used = self.uses;
                    (kept.statement.clone(), bytes + kept.bytes)
                }
                None => return Err(DbError::new(ErrorCode::NotPrepared, format!("this connection keeps no statement numbered {id}: send it again with the statement"))),
            },
        };
        Ok(Stmt { request: Held::Kept(statement), params, bytes })
    }

    /// Runs a batch: see `Request::Batch`.
    async fn batch(&mut self, items: Vec<BatchItem>, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        if self.txn.is_some() {
            return Err(DbError::invalid("a batch is a transaction of its own: it cannot be sent inside another"));
        }
        if items.is_empty() {
            return Err(DbError::invalid("a batch of no statements"));
        }
        let db = self.database()?;
        // Every statement is found before any is run: one that is not
        // kept is said so with nothing done.
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            let stmt = self.resolve_unboxed(item.statement)?;
            if !matches!(*stmt.request, Request::Query(_) | Request::Insert(_) | Request::Update(_) | Request::Delete(_)) {
                return Err(DbError::invalid("a batch holds queries, inserts, updates and deletes"));
            }
            parts.push(Part { stmt, expect: item.expect });
        }
        if parts.iter().all(|part| matches!(*part.stmt.request, Request::Query(_))) {
            let (result, read) = in_place(move || batch_read(&db, &parts, deadline));
            self.read = read;
            return result;
        }
        let wait = self.state.config.lock_wait;
        let brief = self.request_bytes <= BRIEF_BYTES
            && parts.len() <= BRIEF_BATCH
            && parts.iter().all(|part| match &*part.stmt.request {
                Request::Query(q) => by_key(q),
                other => brief(other, part.stmt.bytes),
            });
        #[cfg(not(feature = "cluster"))]
        let (result, version, read, ()) = if brief {
            let db = db.clone();
            // The statements come back with the outcome, to be taken
            // apart here and not while the turn is held.
            let (outcome, _parts) = self
                .in_turn(wait, move || {
                    let outcome = batch_write(&db, &mut parts, deadline, wait);
                    (outcome, parts)
                })
                .await?;
            outcome
        } else {
            let turn = self.turn(wait).await?;
            let db = db.clone();
            let outcome = in_place(move || batch_write(&db, &mut parts, deadline, wait));
            drop(turn);
            outcome
        };
        // On a shard, the same, again for as long as a transaction
        // across shards holds a row the batch would write.
        #[cfg(feature = "cluster")]
        let (result, version, read) = {
            let started = Instant::now();
            loop {
                let ((result, version, read, aside), back) = if brief {
                    let db = db.clone();
                    self.in_turn(wait, move || {
                        let outcome = batch_write(&db, &mut parts, deadline, wait);
                        (outcome, parts)
                    })
                    .await?
                } else {
                    let turn = self.turn(wait).await?;
                    let db = db.clone();
                    let outcome = in_place(move || {
                        let outcome = batch_write(&db, &mut parts, deadline, wait);
                        (outcome, parts)
                    });
                    drop(turn);
                    outcome
                };
                let Some(position) = aside else { break (result, version, read) };
                // (Behind a pointer: it is rare.)
                Box::pin(self.outcome_of(&db, position, started)).await?;
                parts = back;
            }
        };
        self.read = read;
        durable_commit(&db, version).await?;
        result
    }

    async fn statement(&mut self, mut statement: Stmt, deadline: Option<Instant>) -> DbResult<Vec<Response>> {
        let db = self.database()?;
        self.role_still_stands(&db)?;
        #[cfg(feature = "cluster")]
        if matches!(*statement.request, Request::Ddl(_)) {
            self.not_on_a_shard("its tables")?;
        }
        match &self.txn {
            Some(Txn::Dead(e)) => {
                return Err(DbError::new(
                    ErrorCode::TransactionAborted,
                    format!(
                        "the transaction was rolled back and can only be ended: {}",
                        e.message
                    ),
                ))
            }
            // A fork asked for more than is worth doing twice becomes the
            // writer first.
            // (Behind a pointer: it is rare, and what runs a fork's
            // statements again is more than every other statement's
            // task should keep room for.)
            Some(Txn::Fork(fork)) if !fork.takes(&statement) => Box::pin(self.settle(deadline)).await?,
            _ => {}
        }
        // A read is tried first on this thread, for a moment. Most take
        // microseconds, and handing one to another thread would cost
        // more than running it. One that proves long is begun again
        // where it may take its time: a read changes nothing, so nothing
        // is lost but the moment.
        if let Request::Query(q) = &*statement.request {
            let started = Instant::now();
            let quick = started + QUICK;
            if deadline.is_none_or(|d| d > quick) {
                let params = &mut statement.params;
                // What the try read is the statement's count if the try
                // is its answer, and forgotten if it is begun again.
                let (tried, read) = match &mut self.txn {
                    Some(Txn::Read(txn)) => (txn.query_within(q, params, quick), txn.take_read()),
                    Some(Txn::Write(txn, _)) => (query_within(txn, q, params, quick), txn.take_read()),
                    Some(Txn::Fork(fork)) => (query_within(&mut fork.txn, q, params, quick), fork.txn.take_read()),
                    Some(Txn::Dead(_)) => unreachable!("answered above"),
                    None => {
                        let txn = db.begin_read();
                        (txn.query_within(q, params, quick), txn.take_read())
                    }
                };
                let outcome: Option<DbResult<Vec<Response>>> = match tried {
                    Ok(Some(set)) => Some(Ok(rows(set))),
                    Ok(None) => None,
                    Err(e) => Some(Err(e.into_db())),
                };
                if let Some(outcome) = outcome {
                    self.read = read;
                    if let Some(Txn::Fork(fork)) = &mut self.txn {
                        fork.record(statement, &outcome, started.elapsed());
                    }
                    return outcome;
                }
            }
        }
        let brief = brief(&statement.request, statement.bytes);
        // In a transaction a statement waits for nothing: it runs, here
        // or with the thread's other tasks moved away. That is settled
        // first, so that the transaction is not something the task keeps
        // room for across the waits of a statement that has none.
        if let Some(txn) = self.txn.take() {
            return match txn {
                Txn::Fork(mut fork) => {
                    let started = Instant::now();
                    let (mut fork, statement, result) = if brief {
                        let result = run_write(&mut fork.txn, &mut statement, deadline);
                        (fork, statement, result)
                    } else {
                        in_place(move || {
                            let result = run_write(&mut fork.txn, &mut statement, deadline);
                            (fork, statement, result)
                        })
                    };
                    self.read = fork.txn.take_read();
                    fork.record(statement, &result, started.elapsed());
                    self.txn = Some(Txn::Fork(fork));
                    result
                }
                mut txn => {
                    let mut run = move |txn: &mut Txn| match txn {
                        Txn::Read(txn) => run_read(txn, &statement, deadline),
                        Txn::Write(txn, _) => run_write(txn, &mut statement, deadline),
                        Txn::Fork(_) | Txn::Dead(_) => unreachable!("answered above"),
                    };
                    let (txn, result) = if brief {
                        let result = run(&mut txn);
                        (txn, result)
                    } else {
                        in_place(move || {
                            let result = run(&mut txn);
                            (txn, result)
                        })
                    };
                    self.read = match &txn {
                        Txn::Read(txn) => txn.take_read(),
                        Txn::Write(txn, _) => txn.take_read(),
                        Txn::Fork(_) | Txn::Dead(_) => Read::default(),
                    };
                    self.txn = Some(txn);
                    result
                }
            };
        }
        // A statement alone is its own transaction. A read runs and is
        // answered.
        if !is_write(&statement.request) {
            let (result, read) = in_place(move || {
                let txn = db.begin_read();
                let result = run_read(&txn, &statement, deadline);
                (result, txn.take_read())
            });
            self.read = read;
            return result;
        }
        // A write takes its turn, runs, and answers once it is on disk.
        let wait = self.state.config.lock_wait;
        #[cfg(not(feature = "cluster"))]
        let (result, version, read, ()) = if brief {
            let db = db.clone();
            // The request comes back with the outcome, to be taken apart
            // here and not while the turn is held.
            let (outcome, _statement) = self
                .in_turn(wait, move || {
                    let outcome = lone_write(&db, &mut statement, deadline, wait);
                    (outcome, statement)
                })
                .await?;
            outcome
        } else {
            let turn = self.turn(wait).await?;
            let db = db.clone();
            let outcome = in_place(move || lone_write(&db, &mut statement, deadline, wait));
            drop(turn);
            outcome
        };
        // On a shard, the same, again for as long as a transaction
        // across shards holds a row the statement would write.
        #[cfg(feature = "cluster")]
        let (result, version, read) = {
            let started = Instant::now();
            loop {
                let ((result, version, read, aside), back) = if brief {
                    let db = db.clone();
                    self.in_turn(wait, move || {
                        let outcome = lone_write(&db, &mut statement, deadline, wait);
                        (outcome, statement)
                    })
                    .await?
                } else {
                    let turn = self.turn(wait).await?;
                    let db = db.clone();
                    let outcome = in_place(move || {
                        let outcome = lone_write(&db, &mut statement, deadline, wait);
                        (outcome, statement)
                    });
                    drop(turn);
                    outcome
                };
                let Some(position) = aside else { break (result, version, read) };
                // (Behind a pointer: it is rare.)
                Box::pin(self.outcome_of(&db, position, started)).await?;
                statement = back;
            }
        };
        self.read = read;
        durable_commit(&db, version).await?;
        result
    }

    /// Commits the connection's fork.
    async fn commit_fork(
        &mut self,
        fork: Fork,
        deadline: Option<Instant>,
    ) -> DbResult<Vec<Response>> {
        let db = self.database()?;
        if fork.txn.has_failed() {
            in_place(move || drop(fork));
            return Err(DbError::new(
                ErrorCode::TransactionAborted,
                "an earlier statement failed: the transaction can only be rolled back",
            ));
        }
        if !fork.txn.has_written() {
            // It only read, and all of it from one version that was on
            // disk: there is nothing to check and nothing to wait for.
            in_place(move || drop(fork));
            return Ok(vec![Response::Ok]);
        }
        // On a shard that transactions across shards hold rows of, it
        // may have to wait for one of them and be run again.
        #[cfg(feature = "cluster")]
        if !db.shard().votes.is_empty() {
            return Box::pin(self.commit_fork_beside(fork, deadline)).await;
        }
        let wait = fork.wait;
        let (result, version, read) = if fork.spent <= BRIEF_FORK {
            let (db, state) = (db.clone(), self.state.clone());
            self.in_turn(wait, move || commit_fork(&state, &db, fork, deadline))
                .await?
        } else {
            let turn = self.turn(wait).await?;
            let (db, state) = (db.clone(), self.state.clone());
            let outcome = in_place(move || commit_fork(&state, &db, fork, deadline));
            drop(turn);
            outcome
        };
        self.read = read;
        durable_commit(&db, version).await?;
        result.map(|()| vec![Response::Ok])
    }

    /// Makes the connection's fork the database's writer, holding the
    /// turn from here on: as it stands, or run again on the newest
    /// version. If that finds a conflict the transaction is dead.
    async fn settle(&mut self, deadline: Option<Instant>) -> DbResult<()> {
        let Some(Txn::Fork(fork)) = self.txn.take() else {
            return Ok(());
        };
        match self.settle_fork(*fork, deadline).await {
            Ok((txn, turn)) => {
                self.txn = Some(Txn::Write(txn, turn));
                Ok(())
            }
            Err(e) => {
                self.txn = Some(Txn::Dead(e.clone()));
                Err(e)
            }
        }
    }

    async fn settle_fork(
        &mut self,
        fork: Fork,
        deadline: Option<Instant>,
    ) -> DbResult<(Box<WriteTxn>, Turn)> {
        let db = self.database()?;
        let wait = fork.wait;
        #[cfg(not(feature = "cluster"))]
        let turn = self.turn(wait).await?;
        #[cfg(feature = "cluster")]
        let turn = Box::pin(self.turn_alone(&db, wait)).await?;
        // From here on it shows its owner the newest version, which must
        // be on disk first.
        durable(&db, db.latest_version()).await?;
        let txn = in_place(move || {
            let Fork { mut txn, mut steps, .. } = fork;
            if attach(&mut txn, wait)? {
                return Ok(txn);
            }
            let now = txn.now();
            drop(txn);
            let mut again = begin_write(&db, wait, true)?;
            again.set_now(now);
            replay(&mut again, &mut steps, deadline)?;
            // What running it again read was counted when each statement
            // first ran: it is not the next statement's to report.
            again.take_read();
            Ok::<_, DbError>(Box::new(again))
        })?;
        Ok((txn, turn))
    }

    fn gate(&mut self) -> Arc<Gate> {
        match &self.gate {
            Some(gate) => gate.clone(),
            None => {
                let gate = self
                    .state
                    .gates
                    .lock()
                    .unwrap()
                    .entry(self.name.clone())
                    .or_insert_with(Gate::new)
                    .clone();
                self.gate = Some(gate.clone());
                gate
            }
        }
    }

    /// Waits for this connection's turn to write to its database.
    async fn turn(&mut self, wait: Duration) -> DbResult<Turn> {
        self.gate()
            .turn(wait)
            .await
            .ok_or_else(|| lock_timeout(wait))
    }

    /// Runs `work` when the connection's turn to write comes, wherever
    /// the turn finds it (see `Gate::run`), and returns what it returned.
    /// `work` must be brief. Fails if the turn has not come within `wait`.
    ///
    /// The work is handed to the gate here, before anything is awaited,
    /// and what is awaited is only its outcome: so the task that waits
    /// keeps room for neither the work nor what it returns, which are a
    /// statement and its answer.
    fn in_turn<T: Send + 'static>(&mut self, wait: Duration, work: impl FnOnce() -> T + Send + 'static) -> impl Future<Output = DbResult<T>> + Send {
        const WAITING: u8 = 0;
        const BEGUN: u8 = 1;
        const GIVEN_UP: u8 = 2;
        let state = Arc::new(AtomicU8::new(WAITING));
        let (tell, mut told) = oneshot::channel();
        let job_state = state.clone();
        self.gate().run(Box::new(move || {
            // Not if its connection has stopped waiting for it.
            if job_state.compare_exchange(WAITING, BEGUN, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                let _ = tell.send(work());
            }
        }));
        async move {
            let lost = || DbError::new(ErrorCode::Internal, "the outcome of a write was lost");
            // With nobody ahead of it, it has run already.
            match told.try_recv() {
                Ok(outcome) => return Ok(outcome),
                Err(oneshot::error::TryRecvError::Closed) => return Err(lost()),
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            if let Ok(outcome) = tokio::time::timeout(wait, &mut told).await {
                return outcome.map_err(|_| lost());
            }
            if state.compare_exchange(WAITING, GIVEN_UP, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return Err(lock_timeout(wait));
            }
            // It began just as the wait ran out: it will finish.
            told.await.map_err(|_| lost())
        }
    }

    async fn lock(&mut self, name: String, wait: Duration) -> DbResult<Vec<Response>> {
        let key = (self.name.clone(), name.clone());
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Ask to be told of a release before looking, so that one
            // between the look and the wait is not missed.
            let freed = self.state.lock_freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            {
                let mut locks = self.state.locks.lock().unwrap();
                match locks.get(&key) {
                    None => {
                        locks.insert(key, self.id);
                        self.held.push(name);
                        return Ok(vec![Response::Flag(true)]);
                    }
                    Some(owner) if *owner == self.id => return Ok(vec![Response::Flag(true)]),
                    Some(_) => {}
                }
            }
            if tokio::time::timeout_at(deadline, freed).await.is_err() {
                return Ok(vec![Response::Flag(false)]);
            }
        }
    }

    fn unlock(&mut self, name: &str) {
        if let Some(at) = self.held.iter().position(|h| h == name) {
            self.held.remove(at);
            self.state.locks.lock().unwrap().remove(&(self.name.clone(), name.to_string()));
            self.state.lock_freed.notify_waiters();
        }
    }

    /// Releases what the connection held when it ends. Called as the
    /// session is dropped, so that it also runs if the task serving the
    /// connection panics.
    fn end(&mut self) {
        // An open transaction rolls back as it is dropped: on a thread
        // that may block, where there is a runtime to give it one. (A
        // connection of the application's own may be dropped where there
        // is none.)
        if let Some(txn) = self.txn.take() {
            #[cfg(not(target_family = "wasm"))]
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => drop(runtime.spawn_blocking(move || drop(txn))),
                Err(_) => drop(txn),
            }
            // There is no thread to give it but this one.
            #[cfg(target_family = "wasm")]
            drop(txn);
        }
        if self.held.is_empty() {
            return;
        }
        for name in std::mem::take(&mut self.held) {
            self.state.locks.lock().unwrap().remove(&(self.name.clone(), name));
        }
        self.state.lock_freed.notify_waiters();
    }

    /// The databases an admin request is about: the connection's own, or
    /// all of them on a connection that is on none.
    fn targets(&self) -> DbResult<Vec<Arc<Database>>> {
        match &self.database {
            Some(_) => Ok(vec![self.database()?.database().clone()]),
            None => self.state.engine.names().iter().map(|n| self.state.engine.database(n).map_err(|e| e.into_db())).collect(),
        }
    }

    async fn admin(&mut self, request: Admin) -> DbResult<Vec<Response>> {
        let state = self.state.clone();
        // A role has its rights on tables and nothing else: what follows
        // is about the database or the server whole.
        if self.role.is_some() {
            return Err(not_for_a_role());
        }
        let about_roles = matches!(request, Admin::CreateRole { .. } | Admin::DropRole { .. } | Admin::SetRolePassword { .. } | Admin::Grant { .. } | Admin::Revoke { .. } | Admin::ListRoles);
        // A database's own password is enough to look after it, and to
        // say who else may use it.
        if !self.admin && !about_roles && !matches!(request, Admin::Checkpoint | Admin::Check | Admin::Stats) {
            return Err(admin_only());
        }
        #[cfg(feature = "cluster")]
        if about_roles && !matches!(request, Admin::ListRoles) {
            self.not_on_a_shard("its roles")?;
        }
        match request {
            Admin::CreateRole { name, password, if_not_exists } => {
                let secret = crate::access::secret(&password).ok_or_else(|| DbError::invalid("a role's password must not be empty"))?;
                self.change_roles(move |tx| tx.create_role(&name, &secret, if_not_exists)).await
            }
            Admin::DropRole { name, if_exists } => self.change_roles(move |tx| tx.drop_role(&name, if_exists)).await,
            Admin::SetRolePassword { name, password } => {
                let secret = crate::access::secret(&password).ok_or_else(|| DbError::invalid("a role's password must not be empty"))?;
                self.change_roles(move |tx| tx.set_role_secret(&name, &secret)).await
            }
            Admin::Grant { role, table, rights } => self.change_roles(move |tx| tx.grant(&role, table.as_deref(), rights)).await,
            Admin::Revoke { role, table, rights } => self.change_roles(move |tx| tx.revoke(&role, table.as_deref(), rights)).await,
            Admin::ListRoles => {
                let roles = self.database()?.database().begin_read().catalog().roles.clone();
                let rights = |rights: database_protocol::rights::Rights| Value::List(rights.names().into_iter().map(|name| Value::Text(name.to_string())).collect());
                let mut listed = Vec::new();
                for role in roles.values() {
                    listed.push(vec![Value::Text(role.name.clone()), Value::Null, rights(role.everywhere)]);
                    for (table, held) in &role.tables {
                        listed.push(vec![Value::Text(role.name.clone()), Value::Text(table.clone()), rights(*held)]);
                    }
                }
                let affected = listed.len() as u64;
                Ok(rows(RowSet { columns: ROLES_COLUMNS.iter().map(|c| c.to_string()).collect(), rows: listed, affected, total: None }))
            }
            Admin::CreateDatabase { name, password, if_not_exists } => {
                if password.is_empty() {
                    return Err(DbError::invalid("a database's password must not be empty"));
                }
                if state.engine.database(&name).is_ok() {
                    return if if_not_exists { Ok(vec![Response::Ok]) } else { Err(DbError::new(ErrorCode::AlreadyExists, format!("database {name:?} already exists"))) };
                }
                in_place(move || {
                    // In a cluster the name is taken for all its servers
                    // before anything is made under it here.
                    #[cfg(feature = "cluster")]
                    if state.cluster.is_some() {
                        database_engine::engine::check_database_name(&name).map_err(|e| e.into_db())?;
                        if !crate::cluster::claim(&state, &name)? {
                            return if if_not_exists { Ok(()) } else { Err(DbError::new(ErrorCode::AlreadyExists, format!("database {name:?} already exists"))) };
                        }
                        let made = state.engine.create_database(&name).map_err(|e| e.into_db()).and_then(|_| state.access.lock().unwrap().set(&name, &password).map_err(|e| DbError::new(ErrorCode::Io, e.to_string())));
                        return match made {
                            Ok(()) => crate::cluster::note_local(&state),
                            Err(e) => {
                                let _ = state.engine.drop_database(&name);
                                let _ = crate::cluster::forget(&state, &name);
                                Err(e)
                            }
                        };
                    }
                    state.engine.create_database(&name).map_err(|e| e.into_db())?;
                    state.access.lock().unwrap().set(&name, &password).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))
                })?;
                Ok(vec![Response::Ok])
            }
            Admin::DropDatabase { name, if_exists } => {
                if state.engine.database(&name).is_err() {
                    // In a cluster, a database that no server has is
                    // dropped where it is: in the archive; and a sharded
                    // one is dropped shard by shard.
                    #[cfg(feature = "cluster")]
                    if state.cluster.is_some() {
                        let (work, asked) = (state.clone(), name.clone());
                        if let Some(record) = in_place(move || crate::cluster::sharded_record(&work, &asked))? {
                            Box::pin(crate::cluster::drop_sharded(&state, &name, &record)).await?;
                            return Ok(vec![Response::Ok]);
                        }
                        let found = in_place(move || crate::cluster::drop_elsewhere(&state, &name))?;
                        return if found || if_exists { Ok(vec![Response::Ok]) } else { Err(DbError::not_found("no such database")) };
                    }
                    return if if_exists { Ok(vec![Response::Ok]) } else { Err(DbError::not_found(format!("no database {name:?}"))) };
                }
                in_place(move || {
                    state.engine.drop_database(&name).map_err(|e| e.into_db())?;
                    state.access.lock().unwrap().remove(&name).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
                    #[cfg(feature = "cluster")]
                    if state.cluster.is_some() {
                        crate::cluster::forget(&state, &name)?;
                    }
                    Ok::<_, DbError>(())
                })?;
                Ok(vec![Response::Ok])
            }
            Admin::SetPassword { name, password } => {
                if password.is_empty() {
                    return Err(DbError::invalid("a database's password must not be empty"));
                }
                #[cfg(feature = "cluster")]
                if state.cluster.is_some() && state.engine.database(&name).is_err() {
                    let (work, asked) = (state.clone(), name.clone());
                    if let Some(record) = in_place(move || crate::cluster::sharded_record(&work, &asked))? {
                        Box::pin(crate::cluster::set_sharded_password(&state, &name, &record, &password)).await?;
                        return Ok(vec![Response::Ok]);
                    }
                    in_place(move || crate::cluster::set_password_elsewhere(&state, &name, &password))?;
                    return Ok(vec![Response::Ok]);
                }
                state.engine.database(&name).map_err(|e| e.into_db())?;
                in_place(move || {
                    state.access.lock().unwrap().set(&name, &password).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
                    #[cfg(feature = "cluster")]
                    crate::cluster::note_local(&state)?;
                    Ok::<_, DbError>(())
                })?;
                Ok(vec![Response::Ok])
            }
            Admin::ListDatabases => {
                // In a cluster: every database of it, wherever it is.
                #[cfg(feature = "cluster")]
                if let Some(cluster) = &state.cluster {
                    let all = cluster.catalog.all().map_err(|e| DbError::new(ErrorCode::Io, format!("the cluster's catalog: {e}")))?;
                    // A shard and an order are a sharded database's, which is
                    // listed in their place.
                    return Ok(vec![Response::Names(all.into_iter().map(|(name, _)| name).filter(|name| database_engine::engine::sharded_of(name).is_none()).collect())]);
                }
                Ok(vec![Response::Names(state.engine.names())])
            }
            Admin::Checkpoint => {
                let targets = self.targets()?;
                in_place(move || targets.iter().try_for_each(|db| db.checkpoint())).map_err(|e| e.into_db())?;
                Ok(vec![Response::Ok])
            }
            Admin::Check => {
                #[cfg(feature = "cluster")]
                let _reading = self.database.is_none().then(|| read_whole(&state, Vec::new()));
                let targets = self.targets()?;
                let report = in_place(move || targets.iter().map(|db| db.check()).collect::<Result<String, _>>()).map_err(|e| e.into_db())?;
                Ok(vec![Response::Text(report)])
            }
            Admin::Stats => {
                let mut report: String = self.targets()?.iter().map(|db| db.stats()).collect();
                let (held, capacity) = state.engine.cache_usage();
                report.push_str(&format!("cache: {held} of {capacity} pages\n"));
                let (mapped, free) = crate::memory::pages_held();
                if mapped > 0 {
                    report.push_str(&format!("memory for pages: {:.1} MB, of it free {:.1} MB\n", mapped as f64 / 1_048_576.0, free as f64 / 1_048_576.0));
                }
                let forks = |how: usize| state.forks[how].load(Ordering::Relaxed);
                report.push_str(&format!("optimistic transactions: {} committed as they stood, {} run again, {} in conflict\n", forks(AS_IT_STOOD), forks(RUN_AGAIN), forks(IN_CONFLICT)));
                report.push_str(&format!("requests: {}\n", state.requests.load(Ordering::Relaxed)));
                Ok(vec![Response::Text(report)])
            }
            Admin::RestoreBegin { replace } => {
                if self.restore.is_some() {
                    return Err(DbError::invalid("a restore is already under way on this connection"));
                }
                let (chunks, incoming) = mpsc::channel::<Option<Vec<u8>>>(4);
                self.restore = Some((chunks, restore(state, replace, incoming)));
                Ok(vec![Response::Ok])
            }
            Admin::RestoreChunk(bytes) => {
                let Some((chunks, _)) = &self.restore else { return Err(DbError::invalid("no restore is under way")) };
                if chunks.send(Some(bytes)).await.is_err() {
                    // The loader stopped: it has the reason.
                    let (_, task) = self.restore.take().unwrap();
                    return Err(task.await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?.err().unwrap_or_else(|| DbError::new(ErrorCode::Internal, "the restore stopped early")));
                }
                Ok(vec![Response::Ok])
            }
            Admin::RestoreEnd => {
                let Some((chunks, task)) = self.restore.take() else { return Err(DbError::invalid("no restore is under way")) };
                // A loader that stopped took no end, and has the reason.
                let _ = chunks.send(None).await;
                task.await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??;
                Ok(vec![Response::Ok])
            }
            Admin::Dump { .. } => unreachable!("handled by the caller"),
            #[cfg(feature = "cluster")]
            Admin::Hold { name } => {
                if self.holding.is_some() {
                    return Err(DbError::invalid("this connection already holds a database for a move: one at a time"));
                }
                let db = state.engine.database(&name).map_err(|e| e.into_db())?;
                let wait = state.config.lock_wait;
                let held = db.clone();
                let version = in_place(move || held.hold(wait)).map_err(|e| e.into_db())?;
                // From here the connection's end lets go of it, whatever
                // becomes of this request.
                self.holding = Some(Holding(db.clone()));
                // The commits made just before the hold may still be on
                // their way to the disk: the answer waits for them, so
                // that a dump begun after it holds them all.
                if let Err(e) = Box::pin(durable(&As::new(db, None), version)).await {
                    self.holding = None;
                    return Err(e);
                }
                Ok(vec![Response::Ok])
            }
            #[cfg(feature = "cluster")]
            Admin::Attach { name, force } => {
                if state.cluster.is_none() {
                    return Err(DbError::invalid("this server is not one of a cluster: it was started without DATABASE_CLUSTER"));
                }
                Box::pin(crate::cluster::attach(&state, &name, false, force)).await?;
                Ok(vec![Response::Ok])
            }
            #[cfg(feature = "cluster")]
            Admin::Detach { name } => {
                if state.cluster.is_none() {
                    return Err(DbError::invalid("this server is not one of a cluster: it was started without DATABASE_CLUSTER"));
                }
                if state.engine.database(&name).is_err() {
                    return Err(DbError::not_found(format!("this server does not have a database {name:?}")));
                }
                Box::pin(crate::cluster::detach(&state, &name)).await?;
                Ok(vec![Response::Ok])
            }
            #[cfg(feature = "cluster")]
            Admin::Shard { name, shards, tables } => {
                if state.cluster.is_none() {
                    return Err(DbError::invalid("a database is sharded in a cluster: this server was started without DATABASE_CLUSTER"));
                }
                crate::split::shard(&state, &name, shards, tables).await?;
                Ok(vec![Response::Ok])
            }
            #[cfg(feature = "cluster")]
            Admin::CreateSharded { name, password, shards, if_not_exists } => {
                if state.cluster.is_none() {
                    return Err(DbError::invalid("a sharded database is made in a cluster: this server was started without DATABASE_CLUSTER"));
                }
                database_engine::engine::check_database_name(&name).map_err(|e| e.into_db())?;
                let made = Box::pin(crate::cluster::create_sharded(&state, &name, &password, shards)).await?;
                if !made && !if_not_exists {
                    return Err(DbError::new(ErrorCode::AlreadyExists, "a database of that name exists"));
                }
                Ok(vec![Response::Ok])
            }
            #[cfg(not(feature = "cluster"))]
            Admin::Hold { .. } | Admin::Attach { .. } | Admin::Detach { .. } => Err(DbError::invalid("this server was built without `cluster`: build it with `cargo build --release -p hoie-database --features cluster`")),
            Admin::Base { databases } => {
                let report = in_place(move || state.engine.base_copy(&databases)).map_err(|e| e.into_db())?;
                Ok(vec![Response::Text(report)])
            }
            Admin::Archive { history, commits } => {
                let report = in_place(move || state.engine.archive_report(&history, commits)).map_err(|e| e.into_db())?;
                Ok(vec![Response::Text(report)])
            }
            Admin::Recover { from, to, target, replace, password } => {
                let report = in_place(move || {
                    // A database that is replaced keeps its password;
                    // one that is new needs one before it has a name.
                    let known = !state.access.lock().unwrap().note(&target).is_empty();
                    if !known && password.is_empty() {
                        return Err(DbError::invalid(format!("database {target:?} has no password yet: give one for it")));
                    }
                    let report = state.engine.recover_database(&from, to, &target, replace).map_err(|e| e.into_db())?;
                    if !known {
                        state.access.lock().unwrap().set(&target, &password).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
                    }
                    #[cfg(feature = "cluster")]
                    crate::cluster::note_local(&state)?;
                    Ok(report)
                })?;
                Ok(vec![Response::Text(report)])
            }
            // What only a build with `cluster` is asked, where the
            // protocol's crate was built to read it for something else
            // in the same program: there is none of it otherwise.
            #[cfg(not(feature = "cluster"))]
            #[allow(unreachable_patterns)]
            _ => Err(DbError::invalid("this server was built without `cluster`: build it with `cargo build --release -p hoie-database --features cluster`")),
        }
    }

    /// Changes the roles of the connection's database, as a transaction
    /// of its own: it waits its turn as any write does, and is answered
    /// when it is on disk and every statement that begins from then on
    /// runs by it.
    async fn change_roles(&mut self, change: impl FnOnce(&mut database_engine::write::Tx) -> database_engine::error::Result<()> + Send + 'static) -> DbResult<Vec<Response>> {
        if self.txn.is_some() {
            return Err(DbError::invalid("a change of roles is a transaction of its own: it cannot be sent inside another"));
        }
        let db = self.database()?;
        let wait = self.state.config.lock_wait;
        let turn = self.turn(wait).await?;
        let writing = db.clone();
        let version = in_place(move || {
            let mut txn = begin_write(&writing, wait, false)?;
            let base = txn.base();
            txn.change_roles(change).map_err(|e| e.into_db())?;
            Ok::<_, DbError>(txn.commit_start().map_err(|e| e.into_db())?.map_or(base, |committed| committed.version()))
        });
        drop(turn);
        durable_commit(&db, version?).await?;
        // The cluster's record holds the roles too: a role's password is
        // checked against it on a server that does not have the database.
        #[cfg(feature = "cluster")]
        if self.state.cluster.is_some() {
            let (state, name) = (self.state.clone(), db.name().to_string());
            in_place(move || crate::cluster::note(&state, &name))?;
        }
        Ok(vec![Response::Ok])
    }

    /// Streams a dump: chunks, then `Ok` or the error that stopped it.
    async fn dump<W: AsyncWrite + Unpin>(&mut self, databases: Vec<String>, writer: &mut W) -> Result<Vec<Response>, ()> {
        // A dump holds every table, and the roles' passwords as stored.
        if self.role.is_some() {
            return Ok(vec![Response::Error(not_for_a_role())]);
        }
        // A database's own connection may dump that database.
        let own = self.database.is_some() && (databases.is_empty() || databases == [self.name.clone()]);
        if !self.admin && !own {
            return Ok(vec![Response::Error(admin_only())]);
        }
        let names = if own && !self.admin || (databases.is_empty() && self.database.is_some()) { vec![self.name.clone()] } else { databases };
        // The connection's own database must still be the one it signed
        // in to: a database restored over it since has another password,
        // which this connection never gave.
        if self.database.is_some() {
            if let Err(e) = self.database() {
                return Ok(vec![Response::Error(e)]);
            }
        }
        let state = self.state.clone();
        #[cfg(feature = "cluster")]
        let (names, reading) = read_whole(&state, names);
        let (out, mut chunks) = mpsc::channel::<Vec<u8>>(4);
        let task = crate::spawn_blocking(move || {
            // Until the last page is read, which is after the client went,
            // if it goes.
            #[cfg(feature = "cluster")]
            let _reading = reading;
            let mut sink = ChunkWriter { out, buffer: Vec::new() };
            let note = |name: &str| state.access.lock().unwrap().note(name);
            dump::dump(&state.engine, &names, &note, &mut sink).map_err(|e| e.into_db())?;
            sink.flush().map_err(|e| DbError::new(ErrorCode::Connection, e.to_string()))
        });
        while let Some(chunk) = chunks.recv().await {
            if write_response(writer, &mut Vec::new(), &Response::Chunk(chunk)).await.is_err() {
                return Err(());
            }
        }
        Ok(vec![match task.await {
            Ok(Ok(())) => Response::Ok,
            Ok(Err(e)) => Response::Error(e),
            Err(e) => Response::Error(DbError::new(ErrorCode::Internal, e.to_string())),
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use database_engine::engine::{Engine, EngineOptions};
    use database_engine::vfs::{File, MemVfs, Vfs};
    use database_protocol::query::Insert;
    use database_protocol::schema::{ColumnDef, TableDef};
    use database_protocol::value::Type;
    use std::path::Path;

    /// A disk whose syncs take as long as a real one's, or longer.
    struct SlowSyncs(MemVfs);

    struct SlowFile(Arc<dyn File>);

    const SYNC: Duration = Duration::from_millis(2);

    impl File for SlowFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.0.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            self.0.write_at(buf, offset)
        }
        fn sync(&self) -> std::io::Result<()> {
            std::thread::sleep(SYNC);
            self.0.sync()
        }
        fn len(&self) -> std::io::Result<u64> {
            self.0.len()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.0.set_len(len)
        }
    }

    impl Vfs for SlowSyncs {
        fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn File>> {
            Ok(Arc::new(SlowFile(self.0.open(path, create)?)))
        }
        fn remove(&self, path: &Path) -> std::io::Result<()> {
            self.0.remove(path)
        }
        fn exists(&self, path: &Path) -> bool {
            self.0.exists(path)
        }
        fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.0.list(dir)
        }
        fn list_dirs(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.0.list_dirs(dir)
        }
        fn remove_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.0.remove_dir(dir)
        }
        fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
            self.0.create_dir_all(dir)
        }
        fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.0.sync_dir(dir)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.0.rename(from, to)
        }
    }

    // What a connection costs the server in memory while it is open
    // and idle is mostly its task, and a task keeps room for the
    // largest thing a request may hold across a wait. A transaction or
    // a request carried by value through the calls that answer it is
    // held once in each of them, and so is whatever a rare request (a
    // bulk load, an explanation, a fork run again) holds while it
    // waits, unless that is behind a pointer: the task was 5,040 bytes
    // so, and a call into a session held in the application's process
    // 4,688, allocated anew for every statement.
    #[tokio::test]
    async fn a_connection_s_task_stays_small() {
        let engine = Engine::open_with(Arc::new(MemVfs::new()), Path::new("/data"), EngineOptions { merging_paused: true, ..EngineOptions::default() }, None).unwrap();
        let access = crate::access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, crate::ServerConfig::new("/data", "")));
        let (reader, writer) = tokio::io::duplex(64);
        let (_stop, stopping) = watch::channel(false);
        let task = serve(Box::new(reader), Box::new(writer), state.clone(), 1, stopping, None);
        let mut session = Session::local(state, String::new(), None);
        let call = session.local_call(Box::new(Request::Ping), Duration::ZERO);
        let (task, call) = (std::mem::size_of_val(&task), std::mem::size_of_val(&call));
        // They are 2,720 and 896 as this is written. The second bound
        // is not a round number by chance: up to about a kilobyte, the
        // system's allocator gives memory out and takes it back from a
        // list the thread keeps for itself, in some tens of
        // instructions, and past it each takes several hundred.
        assert!(task <= 3072, "a connection's task is {task} bytes");
        assert!(call <= 1024, "a call into a local session is {call} bytes");
    }

    /// A disk whose writes to data files wait while `held` says so.
    struct HeldPages {
        vfs: MemVfs,
        held: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    struct HeldFile {
        file: Arc<dyn File>,
        held: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl File for HeldFile {
        fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
            self.file.read_at(buf, offset)
        }
        fn write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()> {
            let (held, free) = &*self.held;
            drop(free.wait_while(held.lock().unwrap(), |held| *held).unwrap());
            self.file.write_at(buf, offset)
        }
        fn sync(&self) -> std::io::Result<()> {
            self.file.sync()
        }
        fn len(&self) -> std::io::Result<u64> {
            self.file.len()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.file.set_len(len)
        }
    }

    impl Vfs for HeldPages {
        fn open(&self, path: &Path, create: bool) -> std::io::Result<Arc<dyn File>> {
            let file = self.vfs.open(path, create)?;
            if path.extension().is_some_and(|e| e == "db") {
                return Ok(Arc::new(HeldFile { file, held: self.held.clone() }));
            }
            Ok(file)
        }
        fn remove(&self, path: &Path) -> std::io::Result<()> {
            self.vfs.remove(path)
        }
        fn exists(&self, path: &Path) -> bool {
            self.vfs.exists(path)
        }
        fn list(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.vfs.list(dir)
        }
        fn list_dirs(&self, dir: &Path) -> std::io::Result<Vec<String>> {
            self.vfs.list_dirs(dir)
        }
        fn remove_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.vfs.remove_dir(dir)
        }
        fn create_dir_all(&self, dir: &Path) -> std::io::Result<()> {
            self.vfs.create_dir_all(dir)
        }
        fn sync_dir(&self, dir: &Path) -> std::io::Result<()> {
            self.vfs.sync_dir(dir)
        }
        fn rename(&self, from: &Path, to: &Path) -> std::io::Result<()> {
            self.vfs.rename(from, to)
        }
    }

    // A commit that leaves more pages in memory than may writes them out
    // once its turn has gone on: a write on another connection takes the
    // turn meanwhile and commits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn the_next_write_takes_its_turn_while_a_commit_writes_its_pages_out() {
        let held = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let mut options = EngineOptions { merging_paused: true, ..EngineOptions::default() };
        // Every page a commit leaves in memory is one too many, and no
        // checkpoint comes meanwhile to write them.
        options.db.limits.max_dirty = 0;
        options.db.checkpoint_bytes = u64::MAX;
        let engine = Engine::open_with(Arc::new(HeldPages { vfs: MemVfs::new(), held: held.clone() }), Path::new("/data"), options, None).unwrap();
        let db = engine.create_database("test").unwrap();
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        let table = TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]);
        txn.ddl(&Ddl::CreateTable { def: table, if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let access = crate::access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, crate::ServerConfig::new("/data", "")));
        let insert = |id: i64| Box::new(Request::Insert(Insert::into("notes").set("id", id)));
        let reaches = |version: u64| {
            let db = db.clone();
            async move {
                for _ in 0..200 {
                    if db.latest_version() >= version {
                        return true;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                false
            }
        };
        let base = db.latest_version();
        *held.0.lock().unwrap() = true;
        let mut first = Session::local(state.clone(), "test".to_string(), Some(db.clone()));
        let one = tokio::spawn(async move { first.local_call(insert(1), Duration::ZERO).await });
        assert!(reaches(base + 1).await, "the first write commits");
        let mut second = Session::local(state, "test".to_string(), Some(db.clone()));
        let two = tokio::spawn(async move { second.local_call(insert(2), Duration::ZERO).await });
        let went_on = reaches(base + 2).await;
        *held.0.lock().unwrap() = false;
        held.1.notify_all();
        assert!(went_on, "the second write waited for the pages of the first");
        for answer in [one.await.unwrap(), two.await.unwrap()] {
            assert!(!answer.unwrap().iter().any(|r| matches!(r, Response::Error(_))));
        }
        assert_eq!(db.begin_read().query(&Query::table("notes").whole(), None).unwrap().rows.len(), 2);
        assert_eq!(db.store().dirty_pages(), 0, "the pages were written out");
    }

    // Letting go of a bulk load's insert, its documents given back to
    // it, waits for its answer, and no longer: a connection that then
    // sits idle holds none of it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_holds_nothing_of_a_bulk_load_once_it_is_answered() {
        let engine = Engine::open_with(Arc::new(MemVfs::new()), Path::new("/data"), EngineOptions { merging_paused: true, ..EngineOptions::default() }, None).unwrap();
        let db = engine.create_database("test").unwrap();
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        let table = TableDef::new("documents").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("doc", Type::Json)).primary_key(["id"]);
        txn.ddl(&Ddl::CreateTable { def: table, if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let access = crate::access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, crate::ServerConfig::new("/data", "")));
        let mut session = Session::local(state, "test".to_string(), Some(db.clone()));
        let mut insert = Insert::into("documents").columns(["id", "doc"]);
        for n in 0..100 {
            insert = insert.values([Value::Int(n), Value::Json(database_protocol::json!({ "n": n, "text": "words ".repeat(200) }))]);
        }
        let answer = session.local_call(Box::new(Request::Insert(insert)), Duration::ZERO).await.unwrap();
        assert!(!answer.iter().any(|r| matches!(r, Response::Error(_))), "{answer:?}");
        assert_eq!(db.begin_read().query(&Query::table("documents").whole(), None).unwrap().rows.len(), 100);
        assert!(session.leftover.is_none(), "the connection still holds the load it answered");
    }

    #[test]
    fn a_greeting_with_an_empty_password_is_refused_even_against_an_empty_admin_password() {
        let engine = Engine::open_with(Arc::new(MemVfs::new()), Path::new("/data"), EngineOptions { merging_paused: true, ..EngineOptions::default() }, None).unwrap();
        engine.create_database("test").unwrap();
        let access = crate::access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, crate::ServerConfig::new("/data", "")));
        let mut session = Session::local(state, String::new(), None);
        session.admin = false;
        session.local = false;
        for database in ["", "test", "test/reader"] {
            let err = session.greet(PROTOCOL_VERSION, database.to_string(), "").unwrap_err();
            assert_eq!(err.code, ErrorCode::AccessDenied, "{database:?}");
            assert!(!session.admin, "{database:?}");
        }
    }

    /// The count `stats` gives for the log's syncs.
    fn syncs(db: &Database) -> u64 {
        let stats = db.stats();
        let before = stats.split(" syncs of the log").next().unwrap();
        before.rsplit(' ').next().unwrap().parse().unwrap()
    }

    // R-X10: each commit is answered only once it is on disk, and the
    // commits of many connections share the syncs that put them there,
    // even where the server has one thread to serve them all (one CPU).
    #[test]
    fn commits_share_syncs_when_the_server_has_one_thread() {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let options = EngineOptions { merging_paused: true, ..EngineOptions::default() };
        let engine = Engine::open_with(Arc::new(SlowSyncs(MemVfs::new())), Path::new("/data"), options, None).unwrap();
        let db = engine.create_database("test").unwrap();
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        let table = TableDef::new("entries").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]);
        txn.ddl(&database_protocol::message::Ddl::CreateTable { def: table, if_not_exists: false }, None).unwrap();
        txn.commit().unwrap();
        let before = syncs(&db);
        const CONNECTIONS: i64 = 16;
        const COMMITS: i64 = 10;
        runtime.block_on(async {
            let mut tasks = Vec::new();
            for connection in 0..CONNECTIONS {
                let db = As::new(db.clone(), None);
                tasks.push(tokio::spawn(async move {
                    for i in 0..COMMITS {
                        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
                        txn.insert(&Insert::into("entries").set("id", connection * COMMITS + i), None).unwrap();
                        let version = txn.commit_start().unwrap().unwrap().version();
                        durable(&db, version).await.unwrap();
                        assert!(db.is_published(version), "answered before it was on disk");
                    }
                }));
            }
            for task in tasks {
                task.await.unwrap();
            }
        });
        let made = syncs(&db) - before;
        let commits = (CONNECTIONS * COMMITS) as u64;
        assert!(made * 4 <= commits, "{commits} commits took {made} syncs of the log");
    }
}
