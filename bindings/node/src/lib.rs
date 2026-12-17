//! The native module of the npm package `@hoie/database`: `hoie_database_frames` for Node.
//! `lib/index.ts` is what an application imports; it hands these
//! connections to the TypeScript client in place of sockets.

use std::time::Duration;

use napi::bindgen_prelude::Buffer;
use napi::{Error, Result};
use napi_derive::napi;

/// How the directory is opened: what `lib/index.ts` makes of the
/// application's settings, times in seconds. What is not given is a
/// server's default.
#[napi(object)]
pub struct Settings {
    pub cache_mb: Option<i64>,
    pub sync: Option<bool>,
    pub lock_wait: Option<f64>,
    pub slow_statement: Option<f64>,
    pub plan: Option<bool>,
    pub archive: Option<String>,
    pub archive_every: Option<f64>,
    pub archive_keep: Option<f64>,
}

/// A setting that cannot be: `lib/index.ts` makes it a `DbError` of
/// `InvalidRequest` by the start of its message.
fn invalid(why: impl std::fmt::Display) -> Error {
    Error::from_reason(format!("invalid setting of the directory: {why}"))
}

/// `seconds` as a time, or why it is not one.
fn seconds(seconds: f64, what: &str) -> Result<Duration> {
    Duration::try_from_secs_f64(seconds).map_err(|_| invalid(format!("{what} is not a number of seconds from 0 up: {seconds}")))
}

impl Settings {
    fn read(self) -> Result<hoie_database_frames::Settings> {
        let mut out = hoie_database_frames::Settings::default();
        if let Some(mb) = self.cache_mb {
            out.cache_mb = u64::try_from(mb).map_err(|_| invalid(format!("cacheMb is not a number of megabytes from 0 up: {mb}")))?;
        }
        out.sync = self.sync.unwrap_or(out.sync);
        if let Some(wait) = self.lock_wait {
            out.lock_wait = seconds(wait, "lockWait")?;
        }
        if let Some(slow) = self.slow_statement {
            out.slow_statement = Some(seconds(slow, "slowStatement")?);
        }
        out.plan = self.plan.unwrap_or(out.plan);
        out.archive = self.archive.map(Into::into);
        if let Some(every) = self.archive_every {
            out.archive_every = seconds(every, "archiveEvery")?;
        }
        if let Some(keep) = self.archive_keep {
            out.archive_keep = seconds(keep, "archiveKeep")?;
        }
        Ok(out)
    }
}

/// Opens the data directory at `path`, creating it if it is not there,
/// with `settings`.
#[napi]
pub async fn open(path: String, settings: Option<Settings>) -> Result<Directory> {
    let settings = settings.map(Settings::read).transpose()?.unwrap_or_default();
    match hoie_database_frames::Directory::open_with(path.into(), &settings).await {
        Ok(inner) => Ok(Directory { inner }),
        // Settings only the frames could tell cannot be, as a page cache
        // larger than this machine can address.
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Err(invalid(e)),
        Err(e) => Err(e.into()),
    }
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

    /// Begins a serial transaction on the connection, waiting up to
    /// `lock_wait_ms` for the write lock: the frame of `Ok`, or of the
    /// error, as `call` answers.
    #[napi]
    pub async fn begin_serial(&self, lock_wait_ms: i64) -> Result<Buffer> {
        let wait = u64::try_from(lock_wait_ms).map_err(|_| Error::from_reason(format!("a lock wait of {lock_wait_ms} ms")))?;
        let answer = self.inner.begin_serial(Duration::from_millis(wait)).await.map_err(|e| Error::from_reason(e.to_string()))?;
        Ok(answer.into())
    }

    #[napi]
    pub fn close(&self) {
        self.inner.close();
    }
}
