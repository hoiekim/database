//! Reading a database that no server has, where its pages are: in the
//! archive's layers (`docs/SCALING.md`, section 6).
//!
//! A database that nobody uses is let go, and is then all in the
//! archive: a base and the layers after it, each never changed once
//! written (`layer.rs`). A query can read those as they are. Nothing is
//! taken up: no data file is made, no history begun, no record of the
//! cluster changed. The pages are read one at a time, as the query asks
//! for them, into a cache of this read's own that goes with it.
//!
//! What it reads is the database as of its newest checkpoint whose
//! pages are in the archive. A database that was let go ended with
//! one, and that is all of it. One whose log holds commits after it
//! (a server that stopped before its last layer was written) is not
//! read here: its caller takes it up, which applies that log.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use database_protocol::message::RowSet;
use database_protocol::query::Query;
use database_protocol::time::now_micros;
use database_protocol::value::Value;

use crate::archive::{self, Archive};
use crate::cache::PageCache;
use crate::catalog::Catalog;
use crate::columns::Columns;
use crate::error::Result;
use crate::eval::{Cost, Ctx, Read};
use crate::eval::Scope;
use crate::exec;
use crate::layer::Pages;
use crate::page::{PageId, PAGE_SIZE};
use crate::store::{Limits, Store};
use crate::vfs::File;

/// The pages of a history as a data file that is only read. Whatever
/// opening it writes (`Store::open` writes the header again) is kept
/// here, in memory, and read back from here: the archive is not
/// written.
struct InPlace {
    pages: Arc<Pages>,
    written: Mutex<HashMap<PageId, Vec<u8>>>,
}

impl InPlace {
    fn page(&self, page: PageId) -> io::Result<Vec<u8>> {
        if let Some(bytes) = self.written.lock().unwrap().get(&page) {
            return Ok(bytes.clone());
        }
        let mut buf = vec![0u8; PAGE_SIZE];
        // A page no file holds was never written: zeros, as a data file
        // has where nothing was.
        self.pages.read(page, &mut buf).map_err(|e| io::Error::other(e.to_string()))?;
        Ok(buf)
    }
}

impl File for InPlace {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let len = u64::from(self.pages.pages) * PAGE_SIZE as u64;
        let end = (offset + buf.len() as u64).min(len);
        let mut at = offset;
        while at < end {
            let page = (at / PAGE_SIZE as u64) as PageId;
            let within = (at % PAGE_SIZE as u64) as usize;
            let take = (PAGE_SIZE - within).min((end - at) as usize);
            let bytes = self.page(page)?;
            let from = (at - offset) as usize;
            buf[from..from + take].copy_from_slice(&bytes[within..within + take]);
            at += take as u64;
        }
        Ok(end.saturating_sub(offset) as usize)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut at = offset;
        let end = offset + buf.len() as u64;
        while at < end {
            let page = (at / PAGE_SIZE as u64) as PageId;
            let within = (at % PAGE_SIZE as u64) as usize;
            let take = (PAGE_SIZE - within).min((end - at) as usize);
            let mut bytes = self.page(page)?;
            let from = (at - offset) as usize;
            bytes[within..within + take].copy_from_slice(&buf[from..from + take]);
            self.written.lock().unwrap().insert(page, bytes);
            at += take as u64;
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(u64::from(self.pages.pages) * PAGE_SIZE as u64)
    }

    fn set_len(&self, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// How many bytes of pages a read in place keeps while it runs: those
/// at the top of each tree, read again for every row a query looks up.
pub const CACHE_BYTES: usize = 1 << 20;

/// A history opened where it lies, to be queried.
pub struct Asleep {
    store: Store,
    catalog: Arc<Catalog>,
}

impl Asleep {
    /// Opens `history` in `archive` as of its newest checkpoint whose
    /// pages are there. `None` where it cannot be read so: the archive
    /// holds no pages of it, or its log holds commits after them.
    pub fn open(archive: &Arc<Archive>, history: &str) -> Result<Option<Asleep>> {
        let Some((_, uuid)) = archive::parse_history(history) else { return Ok(None) };
        let Some(pages) = Pages::open(archive, history, None)? else { return Ok(None) };
        // The log after those pages: any commit in it is in no page.
        if pages.histories.first().map(String::as_str) == Some(history) {
            for generation in pages.logs.iter().copied().filter(|generation| *generation >= pages.generation) {
                let mut commits = 0u64;
                archive.read_log(history, &uuid, generation, &mut |_| {
                    commits += 1;
                    Ok(())
                })?;
                if commits > 0 {
                    return Ok(None);
                }
            }
        }
        let pages = Arc::new(pages);
        let file: Arc<dyn File> = Arc::new(InPlace { pages: pages.clone(), written: Mutex::new(HashMap::new()) });
        let (store, _, catalog, _) = Store::open(file, Arc::new(PageCache::new(CACHE_BYTES)), 0, Limits::default())?;
        // The columns the archive keeps of it, if a scan asks for any.
        store.keep_columns(Arc::new(Columns::asleep(pages, archive.clone())));
        Ok(Some(Asleep { store, catalog: Arc::new(Catalog::decode(&catalog)?) }))
    }

    /// What it keeps as a shard of a sharded database.
    pub fn shard(&self) -> Arc<crate::aside::Shard> {
        self.catalog.shard.clone()
    }

    /// Runs a query, as `role` if one is named, and returns its rows and
    /// what it read.
    pub fn query(&self, role: Option<&str>, q: &Query, params: &[Value], plan: bool, deadline: Option<Instant>) -> (Result<RowSet>, Read) {
        let role = role.map(|name| crate::catalog::role_in(&self.catalog, name));
        let cost = Cost::default();
        let ctx = Ctx { pages: &self.store, catalog: &self.catalog, now: now_micros(), deadline, tape: None, params, cost: &cost, plan, role: role.as_deref(), watch: None, held: None, given: &[] };
        let rows = exec::query(&ctx, q, &Scope::default());
        (rows, cost.take())
    }
}


impl Asleep {
    /// Its tables, as `role` is told of them (`Request::Describe`).
    pub fn describe(&self, role: Option<&str>) -> Vec<database_protocol::schema::TableDef> {
        let role = role.map(|name| crate::catalog::role_in(&self.catalog, name));
        crate::db::described(&self.catalog, role.as_deref())
    }

    /// Its shard map, as a shard gives it to `role`: of the tables the
    /// role holds a right on (`Shard::Map`).
    pub fn map_text(&self, role: Option<&str>) -> String {
        let shard = &self.catalog.shard;
        let role = role.map(|name| self.catalog.roles.get(name).cloned());
        let told = |table: &str| match &role {
            None => true,
            Some(role) => role.as_ref().is_some_and(|role| !role.rights_on(table).is_empty()),
        };
        let keys: Vec<(String, u32)> = self.catalog.tables.values().filter(|table| told(&table.name)).filter_map(|table| Some((table.name.clone(), *shard.keys.get(&table.id)?))).collect();
        database_protocol::shard::Map::text(shard.map, &[shard.bits], &keys)
    }
}
