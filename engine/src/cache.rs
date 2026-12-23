//! The page cache: the one place the engine's memory use is decided.
//!
//! It holds pages that are also on disk, so any of them can be dropped. All
//! databases of a server share one cache and one budget. Pages not yet on
//! disk live in their store's dirty set instead (see `store.rs`), which
//! writes them out before it grows large.
//!
//! Eviction is CLOCK: a hand sweeps the slots, sparing each page touched
//! since it last passed. The slots are split into shards, each with its own
//! lock. Looking a page up only reads its shard (the mark that the page
//! was touched is an atomic), so readers never wait for each other, on
//! the same page or not: every query goes through the same few pages at
//! the top of each tree. (They still each write to the shard's lock and
//! to the page's count of who shares it; a thread keeps the pages it
//! read last to itself for that reason: see `near.rs`.)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::RwLock;

use crate::page::{Page, PageId, PAGE_SIZE};

const SHARDS: usize = 16;

type Key = (u32, PageId);

struct Slot {
    key: Key,
    page: Page,
    touched: AtomicBool,
}

#[derive(Default)]
struct Shard {
    map: HashMap<Key, usize, crate::page::PageHash>,
    slots: Vec<Slot>,
    hand: usize,
    /// Lookups that did not find their page: each is followed by a read
    /// of the file. The ones that did are not counted: a count is a
    /// write, and every thread that reads would make it to the same
    /// memory for the same few pages at the top of each tree.
    misses: AtomicU64,
}

pub struct PageCache {
    shards: Vec<RwLock<Shard>>,
    per_shard: usize,
}

impl PageCache {
    /// A cache that holds about `bytes` of pages, and at least a few per
    /// shard so a scan can always make progress.
    pub fn new(bytes: usize) -> Self {
        let per_shard = (bytes / PAGE_SIZE / SHARDS).max(4);
        PageCache { shards: (0..SHARDS).map(|_| RwLock::new(Shard::default())).collect(), per_shard }
    }

    fn shard(&self, key: Key) -> &RwLock<Shard> {
        let h = (key.1 as usize).wrapping_mul(0x9E37_79B1) ^ (key.0 as usize).wrapping_mul(0x85EB_CA6B);
        &self.shards[(h >> 7) % SHARDS]
    }

    pub fn get(&self, store: u32, id: PageId) -> Option<Page> {
        let key = (store, id);
        let shard = self.shard(key).read().unwrap();
        match shard.map.get(&key).copied() {
            Some(i) => {
                let slot = &shard.slots[i];
                // Written only when it changes: a page read over and
                // over stays marked, and its cache line stays shared.
                if !slot.touched.load(Ordering::Relaxed) {
                    slot.touched.store(true, Ordering::Relaxed);
                }
                Some(slot.page.clone())
            }
            None => {
                shard.misses.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    pub fn insert(&self, store: u32, id: PageId, page: Page) {
        let key = (store, id);
        let mut shard = self.shard(key).write().unwrap();
        let shard = &mut *shard;
        if let Some(i) = shard.map.get(&key).copied() {
            shard.slots[i].page = page;
            *shard.slots[i].touched.get_mut() = true;
            return;
        }
        if shard.slots.len() < self.per_shard {
            let i = shard.slots.len();
            shard.slots.push(Slot { key, page, touched: AtomicBool::new(false) });
            shard.map.insert(key, i);
            return;
        }
        // Full: sweep for a page not touched since the hand last passed.
        loop {
            let i = shard.hand;
            shard.hand = (i + 1) % shard.slots.len();
            if std::mem::take(shard.slots[i].touched.get_mut()) {
                continue;
            }
            let old = shard.slots[i].key;
            shard.map.remove(&old);
            shard.slots[i] = Slot { key, page, touched: AtomicBool::new(false) };
            shard.map.insert(key, i);
            return;
        }
    }

    pub fn remove(&self, store: u32, id: PageId) {
        let key = (store, id);
        // Most pages freed were never in the cache: look before locking
        // the readers out.
        if !self.shard(key).read().unwrap().map.contains_key(&key) {
            return;
        }
        let mut shard = self.shard(key).write().unwrap();
        let Some(i) = shard.map.remove(&key) else { return };
        let last = shard.slots.len() - 1;
        shard.slots.swap_remove(i);
        if i != last {
            let moved = shard.slots[i].key;
            shard.map.insert(moved, i);
        }
        if shard.hand >= shard.slots.len() {
            shard.hand = 0;
        }
    }

    /// Drops every page of one store, when its database is closed or dropped.
    /// Its pages go one by one, as `remove` takes one: the shard's other
    /// pages stay where they are, and readers are kept out for as long
    /// as it takes to look through the shard's slots, not to build its
    /// map again.
    pub fn remove_store(&self, store: u32) {
        for shard in &self.shards {
            if !shard.read().unwrap().slots.iter().any(|slot| slot.key.0 == store) {
                continue;
            }
            let mut shard = shard.write().unwrap();
            let shard = &mut *shard;
            let mut i = 0;
            while i < shard.slots.len() {
                if shard.slots[i].key.0 != store {
                    i += 1;
                    continue;
                }
                let key = shard.slots[i].key;
                shard.map.remove(&key);
                shard.slots.swap_remove(i);
                // The last slot is in this one's place now, and is
                // looked at next.
                if i < shard.slots.len() {
                    let moved = shard.slots[i].key;
                    shard.map.insert(moved, i);
                }
            }
            if shard.hand >= shard.slots.len() {
                shard.hand = 0;
            }
        }
    }

    /// Pages held right now.
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().unwrap().slots.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn capacity(&self) -> usize {
        self.per_shard * SHARDS
    }

    /// Lookups that did not find their page.
    pub fn misses(&self) -> u64 {
        self.shards.iter().map(|s| s.read().unwrap().misses.load(Ordering::Relaxed)).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn page(tag: u8) -> Page {
        Arc::from(vec![tag; PAGE_SIZE])
    }

    #[test]
    fn holds_no_more_than_its_capacity() {
        let cache = PageCache::new(64 * PAGE_SIZE);
        for id in 0..10_000 {
            cache.insert(1, id, page(id as u8));
        }
        assert!(cache.len() <= cache.capacity());
        assert!(cache.len() >= cache.capacity() / 2);
    }

    #[test]
    fn a_page_in_use_outlives_its_idle_neighbours() {
        let cache = PageCache::new(64 * PAGE_SIZE);
        cache.insert(1, 7, page(7));
        for id in 100..5_000 {
            cache.get(1, 7);
            cache.insert(1, id, page(0));
        }
        assert_eq!(cache.get(1, 7).unwrap()[0], 7);
    }

    #[test]
    fn removal_leaves_the_rest_reachable() {
        let cache = PageCache::new(1024 * PAGE_SIZE);
        for id in 0..200 {
            cache.insert(1, id, page(id as u8));
            cache.insert(2, id, page(id as u8));
        }
        for id in (0..200).step_by(2) {
            cache.remove(1, id);
        }
        for id in 0..200 {
            assert_eq!(cache.get(1, id).is_some(), id % 2 == 1);
            assert_eq!(cache.get(2, id).unwrap()[0], id as u8);
        }
        cache.remove_store(2);
        for id in 0..200 {
            assert!(cache.get(2, id).is_none());
            assert_eq!(cache.get(1, id).map(|page| page[0]), (id % 2 == 1).then_some(id as u8));
        }
        assert_eq!(cache.len(), 100);
        // What is left is found where the map says, and goes as it would.
        for id in (1..200).step_by(4) {
            cache.remove(1, id);
        }
        for id in 0..200 {
            assert_eq!(cache.get(1, id).map(|page| page[0]), (id % 4 == 3).then_some(id as u8));
        }
        cache.insert(3, 9, page(9));
        cache.remove_store(1);
        assert_eq!((cache.len(), cache.get(3, 9).map(|page| page[0])), (1, Some(9)));
    }
}
