//! The native module of the npm package `@hoie/database`: `hoie_database_frames` for Node.
//! `lib/index.ts` is what an application imports; it hands these
//! connections to the TypeScript client in place of sockets.

use napi::bindgen_prelude::Buffer;
use napi::{Error, Result};
use napi_derive::napi;

/// Opens the data directory at `path`, creating it if it is not there.
#[napi]
pub async fn open(path: String) -> Result<Directory> {
    Ok(Directory { inner: hoie_database_frames::Directory::open(path.into()).await? })
}

#[napi]
pub struct Directory {
    inner: hoie_database_frames::Directory,
}

/// Why a directory could not be closed as asked: an error the client's
/// `DbError` is made from.
#[napi(object)]
pub struct Refusal {
    pub code: u32,
    pub message: String,
}

#[napi]
impl Directory {
    /// The database `name`, created if there is none of that name.
    #[napi]
    pub async fn database(&self, name: String) -> Database {
        Database { inner: self.inner.database(&name).await }
    }

    /// No database: for creating, dropping and listing them.
    #[napi]
    pub async fn admin(&self) -> Database {
        Database { inner: self.inner.admin().await }
    }

    /// Writes a last checkpoint and makes no more databases.
    #[napi]
    pub async fn close(&self) -> Option<Refusal> {
        self.inner.close().await.err().map(|e| Refusal { code: e.code as u32, message: e.message })
    }
}

#[napi]
pub struct Database {
    inner: hoie_database_frames::Database,
}

#[napi]
impl Database {
    #[napi]
    pub fn connect(&self) -> Connection {
        Connection { inner: self.inner.connect() }
    }

    /// Makes no more connections.
    #[napi]
    pub fn release(&self) {
        self.inner.release();
    }
}

#[napi]
pub struct Connection {
    inner: hoie_database_frames::Connection,
}

#[napi]
impl Connection {
    /// Answers a request frame, as a client writes it, with the frames a
    /// server would write back.
    #[napi]
    pub async fn call(&self, frame: Buffer) -> Result<Buffer> {
        let answer = self.inner.call(frame.to_vec()).await.map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(answer.into())
    }

    #[napi]
    pub fn close(&self) {
        self.inner.close();
    }
}
