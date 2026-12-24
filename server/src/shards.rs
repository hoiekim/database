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
///
/// As `role` may know it, for a connection of a role: with the tables
/// the role holds a right on, which are those the database describes
/// to it, and nothing of any other. A server that answers for the
/// database goes by that alone for the role's connections, so that it
/// cannot say of a table the role has no right on anything it would
/// not say of a table that is not there.
pub(crate) async fn sharded(state: &Arc<State>, name: &str, role: Option<&str>, fresh: bool) -> DbResult<Arc<Sharded>> {
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    let role = role.unwrap_or("");
    if !fresh {
        if let Some(kept) = cluster.maps.lock().unwrap().get(name).and_then(|kept| kept.get(role)) {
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
    // Every shard has the same tables, split the same way: any says,
    // and says to a role what the role may hear.
    let first = shard_name(name, 0);
    let asked = |request: Request| match role {
        "" => request,
        role => Request::Shard(Shard::As { role: role.to_string(), request: Box::new(request) }),
    };
    let unexpected = |answer: Option<Response>| DbError::new(ErrorCode::Internal, format!("shard {first:?} answered {answer:?}"));
    let text_of = |answer: DbResult<Vec<Response>>| match answer?.pop() {
        Some(Response::Text(said)) => Ok(said),
        other => Err(unexpected(other)),
    };
    let tables_of = |answer: DbResult<Vec<Response>>| match answer?.pop() {
        Some(Response::Tables(tables)) => Ok(tables),
        other => Err(unexpected(other)),
    };
    // Where it was, if this server knows; else where it lies, if no
    // server has it (`asleep.rs`); else of whoever has it or takes it up.
    let (said, tables) = match cluster.peers.ask_where_it_was(&first, &asked(Request::Shard(Shard::Map)), 1).await {
        Some(said) => (text_of(said)?, tables_of(cluster.peers.ask(state, &first, &asked(Request::Describe), 1).await)?),
        None => match crate::asleep::map_of(state, &first, role).await? {
            Some(read) => read,
            None => (text_of(cluster.peers.ask(state, &first, &asked(Request::Shard(Shard::Map)), 1).await)?, tables_of(cluster.peers.ask(state, &first, &asked(Request::Describe), 1).await)?),
        },
    };
    // The shard says its own bits; the record, every shard's.
    let text: String = said.lines().map(|line| if line.starts_with("shards ") { format!("shards {}\n", record.shards.iter().map(u8::to_string).collect::<Vec<_>>().join(",")) } else { format!("{line}\n") }).collect();
    let sharded = Arc::new(Sharded { map: Map::parse(&text, &tables)?, text, tables });
    // Shards split since the map this server kept, for any role: each
    // that was split is a database of its name begun again, and the
    // connections this server kept to the one before are closed. A
    // write sent on one would be answered that the connection broke, as
    // if it might have been run. The maps kept for other roles are as
    // old, and are read again when next asked for.
    let split = {
        let mut maps = cluster.maps.lock().unwrap();
        let kept = maps.entry(name.to_string()).or_default();
        let before = kept.values().map(|before| before.map.bits.len()).max().filter(|_| kept.values().any(|before| before.map.bits != sharded.map.bits));
        if before.is_some() {
            kept.clear();
        }
        kept.insert(role.to_string(), sharded.clone());
        before
    };
    if let Some(before) = split {
        for shard in 0..before.max(sharded.map.bits.len()) {
            cluster.peers.forget(&shard_name(name, shard as u32));
        }
    }
    Ok(sharded)
}
