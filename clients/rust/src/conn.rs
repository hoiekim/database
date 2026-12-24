//! One connection to the server, and the pool that shares a few of them.

use std::collections::HashSet;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
#[cfg(feature = "tls")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::*;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
#[cfg(not(target_family = "wasm"))]
use tokio::net::TcpStream;
/// WebAssembly has no sockets: built for it, a connection is only ever to
/// the database held in the process (`Local`), and no `Stream` is made.
#[cfg(target_family = "wasm")]
type TcpStream = tokio::io::Empty;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::config::Config;
use crate::local::{Local, LocalConn};

/// Without the `tls` feature there is nothing to connect through, and no
/// value of this type.
#[cfg(not(feature = "tls"))]
enum Connector {}
#[cfg(feature = "tls")]
use crate::connector::Connector;

fn lost(what: impl std::fmt::Display) -> DbError {
    DbError::new(ErrorCode::Connection, format!("connection to the database lost: {what}"))
}

/// What carries a connection: TCP, in the clear or under TLS, or a Unix
/// domain socket to a server on the same host.
#[cfg_attr(target_family = "wasm", allow(dead_code))]
enum Stream {
    Tcp(TcpStream),
    /// In a box: the TLS state is some kilobytes, which the other kinds
    /// of connection should not be sized for.
    #[cfg(feature = "tls")]
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

impl AsyncRead for Stream {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Stream::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Stream::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Stream::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Stream::Unix(stream) => Pin::new(stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Stream::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Stream::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
        }
    }
}

#[cfg(target_family = "wasm")]
async fn connect(_: &Config, _: Option<&Connector>) -> DbResult<Stream> {
    Err(DbError::new(ErrorCode::Connection, "WebAssembly has no sockets: hold the database in the process instead"))
}

#[cfg(not(target_family = "wasm"))]
async fn connect(config: &Config, tls: Option<&Connector>) -> DbResult<Stream> {
    let unreachable = |e: std::io::Error| DbError::new(ErrorCode::Connection, format!("cannot reach the database at {}: {e}", config.address()));
    let timed_out = || DbError::new(ErrorCode::Connection, format!("timed out connecting to the database at {}", config.address()));
    match &config.socket {
        #[cfg(unix)]
        Some(path) => match tokio::time::timeout(config.connect_timeout, tokio::net::UnixStream::connect(path)).await {
            Ok(stream) => Ok(Stream::Unix(stream.map_err(unreachable)?)),
            Err(_) => Err(timed_out()),
        },
        #[cfg(not(unix))]
        Some(_) => Err(DbError::new(ErrorCode::Connection, "this system has no Unix domain sockets: connect by host and port")),
        None => match tokio::time::timeout(config.connect_timeout, TcpStream::connect((config.host.as_str(), config.port))).await {
            Ok(stream) => {
                let stream = stream.map_err(unreachable)?;
                // Requests are small and each waits for its answer: never
                // delay one to batch it with the next.
                stream.set_nodelay(true).map_err(lost)?;
                #[cfg(feature = "tls")]
                if let Some(tls) = tls {
                    return match tokio::time::timeout(config.connect_timeout, tls.connect(stream, &config.address())).await {
                        Ok(stream) => Ok(Stream::Tls(Box::new(stream?))),
                        Err(_) => Err(timed_out()),
                    };
                }
                #[cfg(not(feature = "tls"))]
                let _ = tls;
                Ok(Stream::Tcp(stream))
            }
            Err(_) => Err(timed_out()),
        },
    }
}

/// What a connection reads from its socket at a time.
const READ_BUFFER: usize = 8 * 1024;

/// The most a connection's buffers keep between requests.
const KEPT_BUFFER: usize = 256 * 1024;

/// How many statements a connection remembers having sent the server to
/// keep before it forgets them all and sends each again when next used.
/// The server keeps fewer, and says so when asked for one it let go.
const REMEMBERED_STATEMENTS: usize = 4 * KEPT_STATEMENTS;

/// Calls `f` with each prepared statement a request holds: itself, a
/// transaction's first statement (on a shard too), the statements of a
/// batch.
fn prepared_in(request: &mut Request, f: &mut dyn FnMut(u64, &mut Option<Arc<Request>>)) {
    match request {
        Request::Prepared { id, statement, .. } => f(*id, statement),
        Request::BeginWith { statement, .. } | Request::Explain(statement) => prepared_in(statement, f),
        #[cfg(feature = "cluster")]
        Request::Shard(Shard::BeginWith { statement: Some(statement), .. }) => prepared_in(statement, f),
        Request::Batch(items) => items.iter_mut().for_each(|item| prepared_in(&mut item.statement, f)),
        _ => {}
    }
}

pub(crate) struct Wire {
    /// Read through a buffer: a small answer's length and its body are
    /// then one read from the socket, not two.
    stream: BufReader<Stream>,
    /// Set when the stream can no longer be trusted to be between two
    /// requests: after an I/O error, a timeout, or a caller that went away
    /// mid-request.
    broken: bool,
    /// Set when the server answered `Unavailable`: the database this
    /// connection was opened on was dropped, replaced or moved to
    /// another server, or takes no requests for now. The connection is
    /// not kept for another request: the next one opens its own, which
    /// finds the database where it now is.
    gone: bool,
    last_used: Instant,
    statement_timeout: Duration,
    lock_wait: Duration,
    /// The prepared statements the server keeps for this connection, by
    /// number: named again, one is sent without the statement itself.
    kept: HashSet<u64>,
    /// What requests are encoded into and answers read into, used again
    /// for each.
    sending: Vec<u8>,
    receiving: Vec<u8>,
    /// Whether the last call ended without its request having left: it
    /// was refused here, before a byte of it was written.
    unsent: bool,
    /// Whether the server's welcome said the database is a sharded one.
    #[cfg(feature = "cluster")]
    sharded: bool,
}

impl Wire {
    async fn open(config: &Config, tls: Option<&Connector>) -> DbResult<Wire> {
        let stream = connect(config, tls).await?;
        let mut conn = Wire {
            stream: BufReader::with_capacity(READ_BUFFER, stream),
            broken: false,
            gone: false,
            last_used: Instant::now(),
            statement_timeout: config.statement_timeout,
            lock_wait: config.lock_wait,
            kept: HashSet::new(),
            sending: Vec::new(),
            receiving: Vec::new(),
            unsent: false,
            #[cfg(feature = "cluster")]
            sharded: false,
        };
        let mut hello = Request::Hello {
            version: PROTOCOL_VERSION,
            database: config.greeting_database(),
            password: config.password.clone(),
            client: config.name.clone(),
        };
        match tokio::time::timeout(config.connect_timeout, conn.call(&mut hello)).await {
            #[cfg(feature = "cluster")]
            Ok(Ok(Response::Hello { server, .. })) => {
                conn.sharded = server.ends_with(database_protocol::message::SHARDED);
                Ok(conn)
            }
            #[cfg(not(feature = "cluster"))]
            Ok(Ok(Response::Hello { .. })) => Ok(conn),
            Ok(Ok(_)) => Err(lost("unexpected answer to the greeting")),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(lost("no answer to the greeting")),
        }
    }

    pub(crate) async fn send(&mut self, request: &Request) -> DbResult<()> {
        let mut frame = std::mem::take(&mut self.sending);
        frame.clear();
        frame.extend_from_slice(&[0; 4]);
        let mut frame = encode_request_onto(frame, request, self.statement_timeout.as_millis() as u64);
        let len = frame.len() - 4;
        if len > MAX_FRAME {
            return Err(DbError::invalid(format!("a request of {len} bytes is larger than the {MAX_FRAME} allowed")));
        }
        frame[..4].copy_from_slice(&(len as u32).to_le_bytes());
        self.broken = true;
        self.unsent = false;
        // Under TLS a write may leave the end of the frame in the
        // connection's own buffer: the flush sends it.
        let stream = self.stream.get_mut();
        let sent = match stream.write_all(&frame).await {
            Ok(()) => stream.flush().await.map_err(lost),
            Err(e) => Err(lost(e)),
        };
        if frame.capacity() <= KEPT_BUFFER {
            self.sending = frame;
        }
        sent
    }

    /// Reads one frame. The connection stays marked broken until the
    /// caller has read the last frame of the answer and calls `settle`.
    pub(crate) async fn receive(&mut self) -> DbResult<Response> {
        let mut len = [0u8; 4];
        self.stream.read_exact(&mut len).await.map_err(lost)?;
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_FRAME {
            return Err(lost("the server sent a frame larger than allowed"));
        }
        let mut frame = std::mem::take(&mut self.receiving);
        frame.clear();
        frame.resize(len, 0);
        self.stream.read_exact(&mut frame).await.map_err(lost)?;
        let response = decode_response(&frame).map_err(|e| lost(e.message));
        if frame.capacity() <= KEPT_BUFFER {
            self.receiving = frame;
        }
        response
    }

    pub(crate) fn settle(&mut self) {
        self.broken = false;
        self.last_used = Instant::now();
    }

    /// Whether the last call's request never left this side: the server
    /// knows nothing of it, and the connection is as it was before.
    pub(crate) fn never_left(&self) -> bool {
        self.unsent
    }

    /// Reads one whole answer: a result that came in several frames is
    /// put back together. The outer error is the connection's, the inner
    /// one the server's answer.
    async fn answer(&mut self) -> DbResult<DbResult<Response>> {
        let mut merged: Option<RowSet> = None;
        loop {
            match self.receive().await? {
                Response::Rows { set, more } => {
                    let set = match merged.take() {
                        Some(mut all) => {
                            all.rows.extend(set.rows);
                            all
                        }
                        None => set,
                    };
                    if more {
                        merged = Some(set);
                    } else {
                        return Ok(Ok(Response::Rows { set, more: false }));
                    }
                }
                Response::Error(e) => return Ok(Err(e)),
                other => return Ok(Ok(other)),
            }
        }
    }

    /// How long to wait for an answer. The server enforces the
    /// statement's deadline and answers with an error; this outer limit
    /// only catches a server that went silent.
    fn patience(&self) -> Duration {
        if self.statement_timeout.is_zero() {
            Duration::from_secs(86_400)
        } else {
            self.statement_timeout + self.lock_wait + Duration::from_secs(10)
        }
    }

    /// Sends a request and reads its whole answer. An error from the
    /// server is returned as `Err` and leaves the connection usable.
    ///
    /// The request is lent, not given: it is some hundreds of bytes, and
    /// this is the innermost of several calls it passes through.
    pub(crate) async fn call(&mut self, request: &mut Request) -> DbResult<Response> {
        let held = self.hold_back(request);
        let mut result = self.exchange(request).await;
        if !held.is_empty() && matches!(&result, Err(e) if e.code == ErrorCode::NotPrepared) {
            self.give_back(request, held);
            result = self.exchange(request).await;
        }
        self.note_kept(request, result.as_ref().err());
        self.note_gone(result.as_ref().err());
        result
    }

    fn note_gone(&mut self, error: Option<&DbError>) {
        if matches!(error, Some(e) if e.code == ErrorCode::Unavailable) {
            self.gone = true;
        }
    }

    /// Sends a batch and reads the answer of each of its `statements`.
    pub(crate) async fn call_batch(&mut self, request: &mut Request, statements: usize) -> DbResult<Vec<Response>> {
        let held = self.hold_back(request);
        let mut result = self.exchange_batch(request, statements).await;
        if !held.is_empty() && matches!(&result, Err(e) if e.code == ErrorCode::NotPrepared) {
            self.give_back(request, held);
            result = self.exchange_batch(request, statements).await;
        }
        self.note_kept(request, result.as_ref().err());
        self.note_gone(result.as_ref().err());
        result
    }

    /// Takes out of a request the prepared statements the server keeps
    /// for this connection: their numbers are enough.
    fn hold_back(&self, request: &mut Request) -> Vec<Arc<Request>> {
        let mut held = Vec::new();
        if !self.kept.is_empty() {
            prepared_in(request, &mut |id, statement| {
                if self.kept.contains(&id) {
                    held.extend(statement.take());
                }
            });
        }
        held
    }

    /// Puts back what `hold_back` took: the server keeps fewer statements
    /// than this connection thought, and is sent them again.
    fn give_back(&mut self, request: &mut Request, held: Vec<Arc<Request>>) {
        let mut held = held.into_iter();
        prepared_in(request, &mut |id, statement| {
            if statement.is_none() {
                *statement = held.next();
                self.kept.remove(&id);
            }
        });
    }

    /// Remembers which statements the server now keeps: those sent with
    /// a request that it took in. A request refused as it stood, before
    /// its statements were looked at, proves nothing.
    fn note_kept(&mut self, request: &mut Request, error: Option<&DbError>) {
        if matches!(error, Some(e) if matches!(e.code, ErrorCode::Connection | ErrorCode::InvalidRequest | ErrorCode::NotPrepared | ErrorCode::Unavailable)) {
            return;
        }
        prepared_in(request, &mut |id, statement| {
            if statement.is_some() {
                if self.kept.len() >= REMEMBERED_STATEMENTS {
                    self.kept.clear();
                }
                self.kept.insert(id);
            }
        });
    }

    async fn exchange(&mut self, request: &Request) -> DbResult<Response> {
        let patience = self.patience();
        let exchange = async {
            self.begin_exchange(request).await?;
            let answer = self.answer().await?;
            self.settle();
            answer
        };
        match tokio::time::timeout(patience, exchange).await {
            Ok(result) => result,
            Err(_) => Err(lost("no answer in time")),
        }
    }

    async fn exchange_batch(&mut self, request: &Request, statements: usize) -> DbResult<Vec<Response>> {
        let patience = self.patience();
        let exchange = async {
            self.begin_exchange(request).await?;
            let mut answers = Vec::with_capacity(statements);
            for _ in 0..statements {
                match self.answer().await? {
                    Ok(answer) => answers.push(answer),
                    // A batch that failed is answered with its error and
                    // nothing else.
                    Err(e) => {
                        self.settle();
                        return Err(e);
                    }
                }
            }
            self.settle();
            Ok(answers)
        };
        match tokio::time::timeout(patience, exchange).await {
            Ok(result) => result,
            Err(_) => Err(lost("no answer in time")),
        }
    }

    async fn begin_exchange(&mut self, request: &Request) -> DbResult<()> {
        // An earlier call that was abandoned midway (its future dropped
        // by a timeout, say) left its answer unread on this connection:
        // the next answer read would be that one. The connection is of
        // no further use, and whatever transaction it carried is over.
        self.unsent = true;
        if self.broken {
            return Err(lost("an earlier request on this connection was abandoned before its answer was read"));
        }
        self.send(request).await
    }
}

/// A connection in the application's own process (`local.rs`), as the
/// client holds one.
pub(crate) struct Near {
    conn: Box<dyn LocalConn>,
    statement_timeout: Duration,
    lock_wait: Duration,
    /// Set while a request is being answered. A caller that went away
    /// meanwhile leaves it set, and the connection is then not used
    /// again: what it was in the middle of is not known.
    busy: bool,
}

/// The responses to one request as one answer: a result that came in
/// several parts is put back together, and an error is the answer's.
#[inline(never)]
fn whole(responses: Vec<Response>) -> DbResult<Vec<Response>> {
    // Nearly every answer is whole as it comes, and is given on as it
    // is: no error among its responses, none cut in parts.
    if !responses.iter().any(|response| matches!(response, Response::Error(_) | Response::Rows { more: true, .. })) {
        return Ok(responses);
    }
    let mut answers: Vec<Response> = Vec::with_capacity(responses.len());
    let mut open = false;
    for response in responses {
        match response {
            Response::Error(e) => return Err(e),
            Response::Rows { set, more } => {
                match answers.last_mut() {
                    Some(Response::Rows { set: all, .. }) if open => all.rows.extend(set.rows),
                    _ => answers.push(Response::Rows { set, more: false }),
                }
                open = more;
            }
            other => {
                answers.push(other);
                open = false;
            }
        }
    }
    Ok(answers)
}

/// The one answer to a request that has one.
#[inline(never)]
fn only(mut answers: Vec<Response>) -> DbResult<Response> {
    match (answers.pop(), answers.is_empty()) {
        (Some(answer), true) => Ok(answer),
        _ => Err(lost("one request was answered with several answers, or none")),
    }
}

impl Near {
    /// The connection's answer to `request`, when it is ready: the
    /// future the connection gives, behind its pointer, so that nothing
    /// of a local connection is compiled into whoever waits for it.
    #[inline(never)]
    fn ask(&mut self, request: Box<Request>) -> crate::local::Answer<'_> {
        self.busy = true;
        self.conn.call(request, self.statement_timeout)
    }

    async fn answers(&mut self, request: Box<Request>) -> DbResult<Vec<Response>> {
        let responses = self.ask(request).await;
        self.busy = false;
        whole(responses?)
    }

    async fn call(&mut self, request: Box<Request>) -> DbResult<Response> {
        only(self.answers(request).await?)
    }
}

/// A connection: to a server, or to a database in this process.
pub(crate) enum Conn {
    /// In a box: its buffers and its stream are some hundred bytes that
    /// a local connection, which is two words, should not be sized for.
    Wire(Box<Wire>),
    Near(Near),
}

impl Conn {
    /// Sends a request and gives its whole answer. An error from the
    /// database is returned as `Err` and leaves the connection usable.
    pub(crate) async fn call(&mut self, mut request: Request) -> DbResult<Response> {
        match self {
            Conn::Wire(wire) => wire.call(&mut request).await,
            Conn::Near(near) => near.call(Box::new(request)).await,
        }
    }

    /// `call` for a request that is behind a pointer already, as every
    /// statement is by the time it comes to a connection: neither kind
    /// of connection then moves it.
    pub(crate) async fn call_boxed(&mut self, mut request: Box<Request>) -> DbResult<Response> {
        match self {
            Conn::Wire(wire) => wire.call(&mut request).await,
            Conn::Near(near) => near.call(request).await,
        }
    }

    /// `call_batch` for a request that is only lent: whoever sends it
    /// may send it again elsewhere.
    #[cfg(feature = "cluster")]
    pub(crate) async fn call_lent(&mut self, request: &mut Request, answers: usize) -> DbResult<Vec<Response>> {
        match self {
            Conn::Wire(wire) => wire.call_batch(request, answers).await,
            Conn::Near(_) => Err(lost("a database in this process is not sharded")),
        }
    }

    /// Sends a batch and gives the answer of each of its `statements`.
    pub(crate) async fn call_batch(&mut self, mut request: Request, statements: usize) -> DbResult<Vec<Response>> {
        match self {
            Conn::Wire(wire) => wire.call_batch(&mut request, statements).await,
            Conn::Near(near) => {
                let answers = near.answers(Box::new(request)).await?;
                if answers.len() != statements {
                    return Err(lost(format!("a batch of {statements} statements was given {} answers", answers.len())));
                }
                Ok(answers)
            }
        }
    }

    /// Whether the last call's request never left this side: see
    /// `Wire::never_left`. What is asked of a database in this process
    /// has always been asked.
    pub(crate) fn never_left(&self) -> bool {
        match self {
            Conn::Wire(wire) => wire.never_left(),
            Conn::Near(_) => false,
        }
    }

    /// Begins a serial transaction (`Client::serial`) if the connection
    /// is one that can: to a database in this process. Returns whether
    /// it did.
    pub(crate) async fn begin_serial(&mut self) -> DbResult<bool> {
        match self {
            Conn::Wire(_) => Ok(false),
            Conn::Near(near) => {
                near.busy = true;
                let begun = near.conn.begin_serial(near.lock_wait).await;
                near.busy = false;
                whole(begun?)?;
                Ok(true)
            }
        }
    }

    /// The connection as one to a server, for what is streamed over it
    /// frame by frame.
    pub(crate) fn wire(&mut self, what: &str) -> DbResult<&mut Wire> {
        match self {
            Conn::Wire(wire) => Ok(wire),
            Conn::Near(_) => Err(DbError::invalid(format!("{what} is streamed over a connection to a server, and this database is in the application's own process: run it against a server on the same directory"))),
        }
    }

    /// Whether the connection can be used for another request.
    fn usable(&self) -> bool {
        match self {
            // Not one that was answered `Unavailable`: see `Wire::gone`.
            Conn::Wire(wire) => !wire.broken && !wire.gone,
            Conn::Near(near) => !near.busy && near.conn.holds_nothing(),
        }
    }
}

pub(crate) struct Pool {
    pub(crate) config: Config,
    /// The database itself, where it is in this process: connections
    /// are then asked of it and not opened to a server.
    pub(crate) local: Option<Arc<dyn Local>>,
    /// What connections are opened through when the client asks for TLS:
    /// made when the first one is.
    #[cfg(feature = "tls")]
    tls: OnceLock<Connector>,
    idle: Mutex<Vec<Wire>>,
    permits: Arc<Semaphore>,
    /// How often transactions have lately conflicted on their first run:
    /// see `Pool::contended`.
    conflicts: AtomicU32,
    /// Whether a server has said the database is a sharded one, and
    /// what the client then keeps of it (`shards.rs`).
    #[cfg(feature = "cluster")]
    sharded: std::sync::atomic::AtomicBool,
    #[cfg(feature = "cluster")]
    shards: tokio::sync::OnceCell<Arc<crate::shards::Shards>>,
    /// Counts the transactions begun while conflicts were the rule: see
    /// `Pool::first_run`.
    begun_contended: AtomicU32,
}

/// Where `Pool::conflicts` stops rising, and from where it counts as
/// contention.
const CONFLICTS_MOST: u32 = 16;
const CONFLICTS_MANY: u32 = 8;
/// While conflicts are the rule, one transaction in this many is still
/// run beside the others first.
const PROBE_EVERY: u32 = 8;

impl Pool {
    pub(crate) fn new(config: Config, local: Option<Arc<dyn Local>>) -> Pool {
        let permits = Arc::new(Semaphore::new(config.pool_size.max(1)));
        Pool {
            config,
            local,
            #[cfg(feature = "tls")]
            tls: OnceLock::new(),
            idle: Mutex::new(Vec::new()), permits,
            conflicts: AtomicU32::new(0),
            #[cfg(feature = "cluster")]
            sharded: std::sync::atomic::AtomicBool::new(false),
            #[cfg(feature = "cluster")]
            shards: tokio::sync::OnceCell::new(),
            begun_contended: AtomicU32::new(0),
        }
    }

    /// Whether a server has said that the database is a sharded one.
    #[cfg(feature = "cluster")]
    pub(crate) fn is_sharded(&self) -> bool {
        self.sharded.load(Ordering::Relaxed)
    }

    /// What the client keeps of the sharded database this pool is
    /// connected to, read from the server the first time it is asked
    /// for: `None` if no server has said that the database is one.
    #[cfg(feature = "cluster")]
    pub(crate) async fn shards(self: &Arc<Pool>) -> DbResult<Option<&Arc<crate::shards::Shards>>> {
        if !self.sharded.load(Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(Some(self.shards.get_or_try_init(|| async { Ok::<_, DbError>(Arc::new(crate::shards::Shards::read(self).await?)) }).await?))
    }

    /// Notes how a transaction's first run beside other writers ended.
    /// A conflict counts for two commits, so that the count rises while
    /// more than a third of the transactions conflict. A commit counts
    /// for the transactions the run `stood_for`: one, or those that went
    /// straight to the lock around it (`first_run`).
    pub(crate) fn note_first_run(&self, conflicted: bool, stood_for: u32) {
        let _ = self.conflicts.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| Some(if conflicted { (n + 2).min(CONFLICTS_MOST) } else { n.saturating_sub(stood_for) }));
    }

    /// Whether conflicts have lately been the rule. A transaction that
    /// conflicts then is not run beside the others a second time, where
    /// it would conflict again: it goes straight to the write lock.
    pub(crate) fn contended(&self) -> bool {
        self.conflicts.load(Ordering::Relaxed) >= CONFLICTS_MANY
    }

    /// Whether a transaction that begins now is run beside the other
    /// writers first, and how many transactions that run then stands
    /// for: always, and for itself, unless conflicts have lately been
    /// the rule. Then one in `PROBE_EVERY` still is, so that the client
    /// goes on learning how such runs end and notices when the
    /// conflicts are over, and the others go straight to the write lock
    /// (`None`): a first run that conflicts costs its statements twice,
    /// once on the server at its commit, and that second time is spent
    /// holding the turn every other writer waits for.
    pub(crate) fn first_run(&self) -> Option<u32> {
        if !self.contended() {
            return Some(1);
        }
        self.begun_contended.fetch_add(1, Ordering::Relaxed).is_multiple_of(PROBE_EVERY).then_some(PROBE_EVERY)
    }

    pub(crate) async fn acquire(self: &Arc<Pool>) -> DbResult<PooledConn> {
        if let Some(local) = &self.local {
            return self.acquire_near(local);
        }
        let permit = self.permits.clone().acquire_owned().await.map_err(|_| lost("the client was closed"))?;
        loop {
            let candidate = self.idle.lock().unwrap().pop();
            let Some(mut conn) = candidate else { break };
            // A connection that sat idle may have been closed by a server
            // restart: find out before a real request is lost on it.
            if conn.last_used.elapsed() > Duration::from_secs(20) && conn.call(&mut Request::Ping).await.is_err() {
                continue;
            }
            return Ok(PooledConn { conn: Some(Conn::Wire(Box::new(conn))), pool: self.clone(), _permit: Some(permit), held: false });
        }
        let conn = Wire::open(&self.config, self.connector()?).await?;
        #[cfg(feature = "cluster")]
        if conn.sharded {
            self.sharded.store(true, Ordering::Relaxed);
        }
        Ok(PooledConn { conn: Some(Conn::Wire(Box::new(conn))), pool: self.clone(), _permit: Some(permit), held: false })
    }

    /// A connection to the database in this process, which hands out
    /// its own, as many as are asked for: there is no server to spare.
    ///
    /// Out of line, as is whatever else here is only for such a
    /// database: every statement a program makes passes through
    /// `acquire` and through a connection's `call`, each compiled into
    /// it once more, and a client of a server should not carry in each
    /// of them the code for a database it does not hold.
    #[inline(never)]
    fn acquire_near(self: &Arc<Pool>, local: &Arc<dyn Local>) -> DbResult<PooledConn> {
        let near = Near { conn: local.connect()?, statement_timeout: self.config.statement_timeout, lock_wait: self.config.lock_wait, busy: false };
        Ok(PooledConn { conn: Some(Conn::Near(near)), pool: self.clone(), _permit: None, held: false })
    }

    /// What the next connection is opened through: nothing, or TLS. A
    /// configuration that asks for TLS of a client built without it is
    /// an error here, before anything is connected to: the password is
    /// not sent in the clear to a server the user wanted verified.
    fn connector(&self) -> DbResult<Option<&Connector>> {
        let Some(tls) = &self.config.tls else { return Ok(None) };
        if self.config.socket.is_some() {
            return Err(DbError::invalid("a Unix domain socket is not encrypted: configure a socket or TLS, not both"));
        }
        #[cfg(feature = "tls")]
        {
            if let Some(connector) = self.tls.get() {
                return Ok(Some(connector));
            }
            let connector = Connector::new(&self.config, tls)?;
            Ok(Some(self.tls.get_or_init(|| connector)))
        }
        #[cfg(not(feature = "tls"))]
        {
            let _ = tls;
            Err(DbError::new(ErrorCode::Connection, "this client was built without TLS and will not connect in the clear in its place: build it with the `tls` feature (hoie-database-client = { version = \"0.1\", features = [\"tls\"] })"))
        }
    }

    /// Closes the idle connections. Ones in use close when released.
    pub(crate) fn clear(&self) {
        self.idle.lock().unwrap().clear();
        #[cfg(feature = "cluster")]
        if let Some(shards) = self.shards.get() {
            shards.clear();
        }
    }
}

/// A connection out of the pool. Dropped, it goes back, unless it is
/// broken or still holds a transaction or a lock, in which case it is
/// closed and the server undoes what it held.
pub(crate) struct PooledConn {
    conn: Option<Conn>,
    pool: Arc<Pool>,
    /// Its place among the connections to a server; none for one to a
    /// database in this process.
    _permit: Option<OwnedSemaphorePermit>,
    /// The server holds state for this connection: an open transaction or
    /// a named lock.
    pub(crate) held: bool,
}

impl PooledConn {
    pub(crate) fn conn(&mut self) -> &mut Conn {
        self.conn.as_mut().expect("connection is present until dropped")
    }
}

impl Drop for PooledConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.put_back(conn);
        }
    }
}

impl PooledConn {
    /// Gives the connection back for the next request, if it can serve
    /// one. Out of line: a connection is dropped wherever one was held.
    #[inline(never)]
    fn put_back(&mut self, conn: Conn) {
        if self.held || !conn.usable() {
            return;
        }
        match conn {
            Conn::Wire(wire) => self.pool.idle.lock().unwrap().push(*wire),
            Conn::Near(near) => {
                if let Some(local) = &self.pool.local {
                    local.release(near.conn);
                }
            }
        }
    }
}

#[cfg(all(test, feature = "cluster"))]
mod tests {
    use super::*;

    // A shard begun with a prepared statement holds it as a transaction's
    // first statement does: kept, it goes by its number alone.
    #[test]
    fn a_prepared_statement_a_shard_is_begun_with_is_found() {
        let statement = Arc::new(Request::Ping);
        let mut request = Request::Shard(Shard::BeginWith {
            at: None,
            statement: Some(Box::new(Request::Prepared { id: 7, statement: Some(statement), params: Vec::new() })),
        });
        let mut found = Vec::new();
        prepared_in(&mut request, &mut |id, statement| found.push((id, statement.take().is_some())));
        assert_eq!(found, [(7, true)]);
        let Request::Shard(Shard::BeginWith { statement: Some(inner), .. }) = &request else { unreachable!() };
        assert!(matches!(**inner, Request::Prepared { statement: None, .. }));
        // Begun alone, it holds none.
        let mut alone = Request::Shard(Shard::BeginWith { at: None, statement: None });
        prepared_in(&mut alone, &mut |_, _| panic!("no statement"));
    }
}
