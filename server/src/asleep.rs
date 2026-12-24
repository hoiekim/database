//! Shards that sleep, read where they are (`docs/SCALING.md`, section 6).
//!
//! A shard that nobody uses is let go, and is then all in the archive.
//! A query that names no one shard is asked of every shard
//! (`session/across.rs`), and one that no server has would be given to
//! a server and taken up there to answer it, and would stay on that
//! server until it went to sleep again. Instead, the server that answers
//! for the database reads such a shard's pages where they lie, from its
//! layers in the archive, and runs its part of the query on them
//! (`database_engine::asleep`): nothing is taken up, and the shard's
//! record in the catalog is not changed.
//!
//! **How far it reads before it is taken up.** Not by size: a query
//! reads the same pages either way, and taking a shard up costs the
//! requests that open its history, its records in the catalog, and,
//! when it is let go again, a checkpoint. A shard that is read again
//! is another matter: read where it lies, every query reads its pages
//! from the archive again, where taken up it keeps them. So a shard is
//! read where it lies once in the time an unused database stays on a
//! server (`ClusterConfig::idle`, `DATABASE_IDLE_SECONDS`): a shard read
//! as often as that is in use, and the next query takes it up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Request, Response};

use crate::State;

/// The shards this server read where they lie, with when: one read
/// again in the time a database stays awake unused is taken up. And the
/// reads in place that may run at once: each keeps a cache of its pages
/// while it runs (`asleep::CACHE_BYTES`), so a query over a thousand
/// shards that sleep holds that many times no more than `READING`.
pub(crate) struct Slept(Mutex<HashMap<String, Instant>>, tokio::sync::Semaphore);

/// How many shards a server reads where they lie at once.
const READING: usize = 8;

impl Default for Slept {
    fn default() -> Slept {
        Slept(Mutex::default(), tokio::sync::Semaphore::new(READING))
    }
}

impl Slept {
    /// Whether `name` is to be read where it lies now, and if so notes
    /// that it was.
    fn take(&self, name: &str, idle: std::time::Duration) -> bool {
        let mut read = self.0.lock().unwrap();
        read.retain(|_, at| at.elapsed() < idle);
        if read.contains_key(name) {
            return false;
        }
        if !idle.is_zero() {
            read.insert(name.to_string(), Instant::now());
        }
        true
    }

    /// Forgets that `name` was read: it was not, after all.
    fn forget(&self, name: &str) {
        self.0.lock().unwrap().remove(name);
    }
}

/// Answers `request`, a query as it is or prepared, from the shard
/// `name` where its pages lie, as `role` (empty: the database's owner):
/// if no server has the shard and it was not read so a moment ago.
/// `None` where it is to be asked of the server that has it, or of one
/// that takes it up. The caller has asked the server it last found the
/// shard on, if any, and found it there no more.
pub(crate) async fn answer(state: &Arc<State>, name: &str, role: &str, request: &Request) -> DbResult<Option<Vec<Response>>> {
    let (query, params) = match request {
        Request::Query(q) => (q.clone(), Vec::new()),
        Request::Prepared { statement: Some(statement), params, .. } => match &**statement {
            Request::Query(q) => (q.clone(), params.clone()),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let cluster = state.cluster.as_ref().expect("a sharded database is in a cluster");
    let Some((archive, record)) = sleeping(state, name).await? else { return Ok(None) };
    if !cluster.peers.slept.take(name, cluster.idle) {
        return Ok(None);
    }
    let (role, plan, shard) = ((!role.is_empty()).then(|| role.to_string()), state.config.plan, name.to_string());
    let _reading = cluster.peers.slept.1.acquire().await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?;
    let read = crate::cluster::blocking(move || {
        let asleep = database_engine::asleep::Asleep::open(&archive, &record.history)?;
        Ok::<_, database_engine::error::Error>(asleep.map(|asleep| asleep.query(role.as_deref(), &query, &params, plan, None).0))
    })
    .await?;
    match read {
        Ok(Some(rows)) => Ok(Some(vec![Response::Rows { set: rows.map_err(|e| e.into_db())?, more: false }])),
        // Its log holds commits after its pages: it is taken up, which
        // applies them.
        Ok(None) => {
            cluster.peers.slept.forget(&shard);
            Ok(None)
        }
        Err(e) => {
            cluster.peers.slept.forget(&shard);
            let e = e.into_db();
            // What the archive could not give is asked of a server.
            match e.code {
                ErrorCode::Io | ErrorCode::Corrupt | ErrorCode::Unavailable => Ok(None),
                _ => Err(DbError::new(e.code, e.message)),
            }
        }
    }
}

/// The archive, and the record of `name` in the catalog, if no server
/// has it and it can be read where it lies.
async fn sleeping(state: &Arc<State>, name: &str) -> DbResult<Option<(Arc<database_engine::archive::Archive>, crate::cluster::Record)>> {
    let cluster = state.cluster.as_ref().expect("a sharded database is in a cluster");
    let Some(archive) = state.engine.shared_archive() else { return Ok(None) };
    let (catalog, wanted) = (cluster.catalog.clone(), name.to_string());
    let record = crate::cluster::blocking(move || catalog.read(&wanted)).await?.map_err(crate::cluster::io_error)?;
    // One whose record names a server is not asleep but given to it:
    // through the archive, or by its log, whose last commits only the
    // servers that keep it have, and which the archive's pages would
    // answer without. That server is asked. No server has one let go of
    // for want of use.
    Ok(record.filter(|record| !record.loaded && record.node.is_empty() && !record.dropped && !record.sharded() && !record.history.is_empty()).map(|record| (archive, record)))
}

/// The shard map and the tables of the shard `name`, as `role` is told
/// them (empty: the database's owner), where it lies, if no server has
/// it: what a server that answers for its database reads of its first
/// shard. That is not a read of the shard's rows, and is not counted
/// as one (`Slept`).
pub(crate) async fn map_of(state: &Arc<State>, name: &str, role: &str) -> DbResult<Option<(String, Vec<database_protocol::schema::TableDef>)>> {
    let Some((archive, record)) = sleeping(state, name).await? else { return Ok(None) };
    let role = (!role.is_empty()).then(|| role.to_string());
    let cluster = state.cluster.as_ref().expect("a sharded database is in a cluster");
    let _reading = cluster.peers.slept.1.acquire().await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?;
    let read = crate::cluster::blocking(move || {
        let asleep = database_engine::asleep::Asleep::open(&archive, &record.history)?;
        Ok::<_, database_engine::error::Error>(asleep.map(|asleep| (asleep.map_text(role.as_deref()), asleep.describe(role.as_deref()))))
    })
    .await?;
    // What the archive could not give is asked of a server.
    Ok(read.ok().flatten())
}
