//! What a server knows of a sharded database it answers for: its shard
//! map and its tables (`docs/SCALING.md`, section 2).
//!
//! Any server of the cluster answers a connection that names a sharded
//! database. It has none of the database: the shards are databases of
//! their own, each on some server. What it needs to send each request
//! to its shard it reads from the cluster's record of the database (how
//! many shards, and which keys each holds) and from one of the shards
//! (how each table is split, and the tables' definitions), and keeps
//! until something says it is out of date.

use std::sync::Arc;

use database_engine::engine::shard_name;
use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Request, Response, Shard};
use database_protocol::schema::TableDef;
use database_protocol::shard::Map;

use crate::State;

/// A sharded database, as a server that answers for it knows it.
pub(crate) struct Sharded {
    pub map: Map,
    /// The map as a client is given it (`Shard::Map`).
    pub text: String,
    pub tables: Vec<TableDef>,
}

/// The shard map of the sharded database `name`: the one this server
/// keeps, or with `fresh` the one the cluster has now.
pub(crate) async fn sharded(state: &Arc<State>, name: &str, fresh: bool) -> DbResult<Arc<Sharded>> {
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    if !fresh {
        if let Some(kept) = cluster.maps.lock().unwrap().get(name) {
            return Ok(kept.clone());
        }
    }
    let (catalog, known) = (cluster.catalog.clone(), name.to_string());
    let record = tokio::task::spawn_blocking(move || catalog.read(&known))
        .await
        .map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?
        .map_err(|e| DbError::new(ErrorCode::Io, format!("the cluster's catalog: {e}")))?
        .filter(|record| record.sharded())
        .ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("database {name:?} was dropped or replaced; reconnect")))?;
    // Every shard has the same tables, split the same way: any says.
    let first = shard_name(name, 0);
    let unexpected = |answer: Option<Response>| DbError::new(ErrorCode::Internal, format!("shard {first:?} answered {answer:?}"));
    let said = match cluster.peers.ask(state, &first, &Request::Shard(Shard::Map), 1).await?.pop() {
        Some(Response::Text(said)) => said,
        other => return Err(unexpected(other)),
    };
    let tables = match cluster.peers.ask(state, &first, &Request::Describe, 1).await?.pop() {
        Some(Response::Tables(tables)) => tables,
        other => return Err(unexpected(other)),
    };
    // The shard says its own bits; the record, every shard's.
    let text: String = said.lines().map(|line| if line.starts_with("shards ") { format!("shards {}\n", record.shards.iter().map(u8::to_string).collect::<Vec<_>>().join(",")) } else { format!("{line}\n") }).collect();
    let sharded = Arc::new(Sharded { map: Map::parse(&text, &tables)?, text, tables });
    cluster.maps.lock().unwrap().insert(name.to_string(), sharded.clone());
    Ok(sharded)
}
