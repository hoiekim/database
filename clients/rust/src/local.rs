//! A database held in the client's own process.
//!
//! A `Client` usually reaches its database through a connection to a
//! server. It can also be given the database itself, opened in the
//! application's process by `database_server::Embedded`: then a request
//! is a call, not a message. Nothing is encoded, nothing crosses a
//! socket, and no other thread has to be woken to answer; a query is
//! answered on the thread that asked, before the call returns.
//!
//! These two traits are how the client is given one without knowing how
//! it is made: the server's crate implements them, and depends on this
//! one, not the other way round.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use database_protocol::error::DbResult;
use database_protocol::message::{Request, Response};

/// What a local connection answers a request with, when it is ready: the
/// responses a server would have sent as frames.
pub type Answer<'a> = Pin<Box<dyn Future<Output = DbResult<Vec<Response>>> + Send + 'a>>;

/// A database in this process, as a client is given it.
pub trait Local: Send + Sync + 'static {
    /// Answers `request` here and now if it is one that waits for
    /// nothing and holds nothing: a query that is its own transaction.
    /// Any other is handed back, to be put to a connection. `timeout` is
    /// how long the statement may take; zero for no limit.
    ///
    /// The request comes and goes as the value it is, which is some
    /// hundreds of bytes, and not behind a pointer: a pointer would be an
    /// allocation for every query, to spare a copy on the way that is
    /// not taken for most.
    #[allow(clippy::result_large_err)]
    fn at_once(&self, request: Request, timeout: Duration) -> Result<DbResult<Response>, Request>;

    /// A connection: what a transaction or a named lock is held on, and
    /// what answers whatever `at_once` does not.
    fn connect(&self) -> DbResult<Box<dyn LocalConn>>;

    /// Takes back a connection that holds nothing, for whoever asks
    /// next.
    fn release(&self, conn: Box<dyn LocalConn>);
}

/// One connection to a database in this process.
pub trait LocalConn: Send {
    /// Answers `request`, which must give up after `timeout` (zero:
    /// never). A connection whose answer was not waited for to its end
    /// is of no further use.
    fn call(&mut self, request: Request, timeout: Duration) -> Answer<'_>;

    /// Whether the connection holds nothing a later user would inherit:
    /// no transaction, no named lock.
    fn holds_nothing(&self) -> bool;

    /// Begins a serial transaction on the connection: see
    /// `Client::serial`. Answered with `Response::Ok`.
    fn begin_serial(&mut self, lock_wait: Duration) -> Answer<'_>;
}
