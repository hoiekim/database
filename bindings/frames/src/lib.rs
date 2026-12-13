//! The database held in this process, for a client in another language.
//!
//! The TypeScript and Python clients speak the wire protocol
//! (`docs/PROTOCOL.md`) over a socket. Given a `Connection` of this crate
//! in its place, a client writes the same frames and reads the same
//! answers: each frame is decoded into the request it carries and put to
//! a connection of `hoie_database::Embedded`, the one a Rust client of the
//! directory is given, and the responses are encoded back into frames.
//! Nothing above the client's socket changes, and a database that cannot
//! be had is refused as a server refuses it: its connections answer with
//! an error frame, which the client reads as its own `DbError`. The Node
//! and Python modules are this crate, with each language's way of
//! calling it.

use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hoie_database::{DbError, DbResult, Embedded, ErrorCode, Local, LocalConn};
use hoie_database_protocol::message::{decode_request, encode_response_onto, Response, MAX_FRAME};
use tokio::sync::RwLock;

fn closed() -> DbError {
    DbError::new(ErrorCode::Unavailable, "the directory was closed: open it again")
}

/// A data directory, open in this process.
pub struct Directory(RwLock<Option<Embedded>>);

impl Directory {
    /// Opens the directory at `path` as `Embedded::open` does, from inside
    /// a Tokio runtime of several threads.
    pub async fn open(path: PathBuf) -> std::io::Result<Directory> {
        Ok(Directory(RwLock::new(Some(Embedded::open(path).await?))))
    }

    /// The database `name` as it is now, created if there is none of
    /// that name.
    pub async fn database(&self, name: &str) -> Database {
        let here = self.0.read().await;
        let local = match here.as_ref() {
            Some(here) => here.local(name).await,
            None => Err(closed()),
        };
        Database(Mutex::new(local))
    }

    /// No database: for creating, dropping and listing them.
    pub async fn admin(&self) -> Database {
        let here = self.0.read().await;
        Database(Mutex::new(here.as_ref().map(Embedded::local_admin).ok_or_else(closed)))
    }

    /// `Embedded::tend`: what the engine's threads do elsewhere, done
    /// here between requests, since WebAssembly has no threads.
    #[cfg(target_family = "wasm")]
    pub fn tend(&self) {
        // Only while nobody is opening or closing the directory: then
        // it is tended at the next request.
        if let Ok(here) = self.0.try_read() {
            if let Some(here) = here.as_ref() {
                here.tend();
            }
        }
    }

    /// Writes a last checkpoint, as `Embedded::close` does, and makes no
    /// more databases. The files are let go of once every `Database` and
    /// `Connection` made from this has been let go of as well.
    pub async fn close(&self) -> DbResult<()> {
        match self.0.write().await.take() {
            Some(here) => here.close().await,
            None => Ok(()),
        }
    }
}

/// A database of a directory, or none of them, as it was when it was
/// asked for: if it is dropped, or restored over, its connections are
/// told so, and it is to be asked for again. Or the reason there is no
/// such database, which each of its connections answers with.
pub struct Database(Mutex<DbResult<Arc<dyn Local>>>);

impl Database {
    /// A connection, whose first request is a greeting (`Request::Hello`),
    /// as on a server's socket.
    pub fn connect(&self) -> Connection {
        let slot = match &*self.0.lock().unwrap() {
            Ok(local) => local.connect().map_or_else(Slot::Refused, Slot::Idle),
            Err(refused) => Slot::Refused(refused.clone()),
        };
        Connection(Arc::new(Mutex::new(slot)))
    }

    /// Makes no more connections: the ones asked for after this are
    /// refused. The ones made go on until they close.
    pub fn release(&self) {
        *self.0.lock().unwrap() = Err(closed());
    }
}

enum Slot {
    Idle(Box<dyn LocalConn>),
    /// A request is being answered: the connection is with its answer.
    Busy,
    /// Every request is answered with this.
    Refused(DbError),
    Closed,
}

/// One connection to a database of the directory.
#[derive(Clone)]
pub struct Connection(Arc<Mutex<Slot>>);

impl Connection {
    /// Answers `written`, a request as a client writes it to a socket: a
    /// frame after its four bytes of length. The answer is what a server
    /// writes back, one frame or several, each after its length. An
    /// `Err` is the connection's end, as a socket's error is.
    ///
    /// The future owns what it needs, so that it can be run to its end
    /// apart from whoever asked: a connection whose answer was not waited
    /// for is of no further use, and is closed.
    pub fn call(&self, written: Vec<u8>) -> impl Future<Output = std::io::Result<Vec<u8>>> + Send + 'static {
        let slot = self.0.clone();
        async move {
            let mut conn = {
                let mut slot = slot.lock().unwrap();
                match std::mem::replace(&mut *slot, Slot::Busy) {
                    Slot::Idle(conn) => conn,
                    other => {
                        let answer = match &other {
                            Slot::Refused(refused) => frames(&[Response::Error(refused.clone())]),
                            Slot::Busy => Err(std::io::Error::other("a request is already being answered on this connection")),
                            _ => Err(std::io::Error::other("the connection was closed")),
                        };
                        *slot = other;
                        return answer;
                    }
                }
            };
            let answer = answer(&mut *conn, &written).await;
            let mut slot = slot.lock().unwrap();
            // Closed while it was answering: the connection ends here.
            if matches!(*slot, Slot::Busy) {
                *slot = Slot::Idle(conn);
            }
            answer
        }
    }

    /// Ends the connection, at once or after the request it is
    /// answering: its transaction is rolled back and its named locks are
    /// let go of, as a server does when a socket closes.
    pub fn close(&self) {
        *self.0.lock().unwrap() = Slot::Closed;
    }
}

async fn answer(conn: &mut dyn LocalConn, written: &[u8]) -> std::io::Result<Vec<u8>> {
    let frame = match written.split_first_chunk::<4>() {
        Some((len, frame)) if u32::from_le_bytes(*len) as usize == frame.len() && frame.len() <= MAX_FRAME => frame,
        _ => return Err(std::io::Error::other("a request that is not one whole frame")),
    };
    let responses = match decode_request(frame) {
        Ok((request, timeout_ms)) => conn.call(Box::new(request), Duration::from_millis(timeout_ms)).await.unwrap_or_else(|e| vec![Response::Error(e)]),
        Err(e) => vec![Response::Error(e)],
    };
    frames(&responses)
}

/// The responses as a server writes them: each frame after its length.
fn frames(responses: &[Response]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    for response in responses {
        let at = out.len();
        out.extend_from_slice(&[0; 4]);
        out = encode_response_onto(out, response);
        let len = u32::try_from(out.len() - at - 4).map_err(|_| std::io::Error::other("an answer too large for a frame"))?;
        out[at..at + 4].copy_from_slice(&len.to_le_bytes());
    }
    Ok(out)
}
