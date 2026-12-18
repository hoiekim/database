//! A sharded database, as its client sees it: one database, whose
//! statements the client sends each to the shard that has its rows.
//!
//! A sharded database is made of shards, each a database on some server
//! of a cluster. A connection that names the database itself reaches a
//! server that answers for all of it, at the price of that server
//! sending each statement on. So a client that is told the database is
//! sharded (the server's welcome says so) asks once for its **map**,
//! which says how many shards there are and which columns of each table
//! decide a row's shard, and from then on sends a statement that names
//! those columns straight to its shard: it then costs what it costs on
//! any database. Whatever names no one shard still goes to a server
//! that answers for the whole database.
//!
//! A shard that is sent a row that is not its own refuses it
//! (`ErrorCode::WrongShard`): the map changed. The client reads the map
//! again, and the statement goes by the long way that once.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Request, Response, Shard};
use database_protocol::shard::{Map, Route};

use crate::conn::Pool;

/// The shard that holds the rows with this shard key, in a sharded
/// database made with `shards` shards and not split since: for whoever
/// lays data out by shard before it is loaded. A statement finds its
/// shard by the database's own map, which this does not read.
pub fn shard_of(key: &[database_protocol::value::Value], shards: u32) -> u32 {
    database_protocol::shard::hash(key) & shards.saturating_sub(1)
}

/// What a client keeps of the sharded database it is connected to.
pub(crate) struct Shards {
    map: Mutex<Arc<Map>>,
    /// The connections to each shard this client has sent something.
    pools: Mutex<HashMap<u32, Arc<Pool>>>,
    /// Which shard is next asked what any shard can answer.
    next: AtomicU32,
}

/// The name of shard `n` of `database`, as a connection to it gives it.
fn shard_name(database: &str, n: u32) -> String {
    format!("{database}--{n}")
}

async fn read_map(whole: &Arc<Pool>) -> DbResult<Map> {
    let mut conn = whole.acquire().await?;
    let text = match conn.conn().call(Request::Shard(Shard::Map)).await? {
        Response::Text(text) => text,
        _ => return Err(DbError::new(ErrorCode::Internal, "the server gave no shard map")),
    };
    let tables = match conn.conn().call(Request::Describe).await? {
        Response::Tables(tables) => tables,
        _ => return Err(DbError::new(ErrorCode::Internal, "the server gave no tables with its shard map")),
    };
    Map::parse(&text, &tables)
}

impl Shards {
    /// Reads the database's map through `whole`, the connections to the
    /// database itself.
    pub(crate) async fn read(whole: &Arc<Pool>) -> DbResult<Shards> {
        Ok(Shards { map: Mutex::new(Arc::new(read_map(whole).await?)), pools: Mutex::new(HashMap::new()), next: AtomicU32::new(0) })
    }

    /// Reads the map again: a shard has said that the one kept is old.
    pub(crate) async fn read_again(&self, whole: &Arc<Pool>) -> DbResult<()> {
        let map = read_map(whole).await?;
        *self.map.lock().unwrap() = Arc::new(map);
        Ok(())
    }

    /// The shard a request can be sent straight to, if there is one:
    /// the one that holds every row it names, or any shard for what
    /// reads only tables that every shard holds whole.
    pub(crate) fn shard_for(&self, request: &Request) -> Option<u32> {
        let map = self.map.lock().unwrap().clone();
        match map.route(request, &[]) {
            Route::Any => Some(self.next.fetch_add(1, Ordering::Relaxed) % map.bits.len() as u32),
            route => route.one(),
        }
    }

    /// The connections to one shard, as `whole` is configured.
    pub(crate) fn pool(&self, whole: &Pool, shard: u32) -> Arc<Pool> {
        let mut pools = self.pools.lock().unwrap();
        pools
            .entry(shard)
            .or_insert_with(|| {
                let mut config = whole.config.clone();
                config.database = shard_name(&config.database, shard);
                Arc::new(Pool::new(config, None))
            })
            .clone()
    }

    pub(crate) fn clear(&self) {
        self.pools.lock().unwrap().values().for_each(|pool| pool.clear());
    }
}
