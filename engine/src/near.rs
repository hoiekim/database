//! The pages a thread has read lately, kept at hand between its queries.
//!
//! Every query goes through the same few pages at the top of each tree,
//! and so does every thread. Found in the shared cache, such a page costs
//! each reader several writes to memory that all of them watch: the lock
//! of its part of the cache taken and let go, a count of the hit, a share
//! in the page taken and given back. None of those waits for anyone, but
//! each moves a cache line from one processor to the next, and with a
//! handful of them per page and a handful of pages per lookup, four
//! threads read no more rows a second than one did.
//!
//! So a thread keeps what it read last, in memory only it touches: a
//! page found here is read with no write that another thread sees. A
//! branch is kept as a copy of the thread's own, since even the count of
//! who shares a page is such a write, made by every scan that goes down
//! through it; a leaf is kept as the share it was read with.
//!
//! **Why what is kept is still the page.** A page is never changed once
//! committed, so a number names the same bytes for as long as it names a
//! page at all. It can come to name another only by being freed and
//! given out again (`Store::take_page`), and each time any number is,
//! the process counts it (`store::reuses`). A thread lets go of all it
//! keeps when that count has moved since it last looked. A reader holds
//! a version while it reads, and no page its version can reach is given
//! out again meanwhile: so the bytes kept under a number were read
//! before that number could be given out, the count moves when it is,
//! and whoever looks here afterwards finds nothing kept.
//!
//! Under writes the count moves with nearly every commit, and little is
//! found here: but then the top of a written tree is a new page with
//! every commit anyway. What this is for is the reading that goes on
//! between writes, and beside the writes to other trees.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use crate::error::Result;
use crate::page::{kind, Page, PageId, KIND_BRANCH};
use crate::store::{reuses, Store};

/// As many pages as a thread keeps: a quarter of a megabyte, of which
/// what the shared cache also holds is counted there.
const KEPT: usize = 32;

/// One multiplication for each part of a key: the parts are numbers the
/// engine hands out in order.
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(u64::from(*byte));
        }
    }
    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0 ^ n).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 32)
    }
}

/// A store, by what tells it from every other, and a page of it.
type Key = (u64, PageId);

#[derive(Default)]
struct Near {
    /// `store::reuses` when the pages kept were last known to be what
    /// their numbers name.
    reuses: u64,
    pages: HashMap<Key, Page, BuildHasherDefault<KeyHasher>>,
}

impl Near {
    /// Lets go of everything if a page number has been given out again
    /// since this last looked.
    fn current(&mut self) {
        let now = reuses();
        if self.reuses != now {
            self.pages.clear();
            self.reuses = now;
        }
    }

    fn keep(&mut self, key: Key, page: Page) {
        if self.pages.len() >= KEPT {
            // The leaves go: each is read once or a few times. The pages
            // above them are read again for every row looked up, and
            // stay unless they alone fill the room.
            self.pages.retain(|_, page| kind(page) == KIND_BRANCH);
            if self.pages.len() >= KEPT / 2 {
                self.pages.clear();
            }
        }
        self.pages.insert(key, page);
    }
}

thread_local! {
    static NEAR: RefCell<Near> = RefCell::new(Near::default());
}

/// Reads a page from the store and keeps it for this thread's next look.
fn fetch(store: &Store, key: Key) -> Result<Page> {
    let page = store.read(key.1)?;
    // A copy of the thread's own for a branch: see the top of this file.
    let page = if kind(&page) == KIND_BRANCH { Page::from(&page[..]) } else { page };
    // What is kept is kept under the count as this thread last saw it,
    // which is the count now or an earlier one: a number given out again
    // since is then noticed at the next look.
    let _ = NEAR.try_with(|near| {
        if let Ok(mut near) = near.try_borrow_mut() {
            near.keep(key, page.clone());
        }
    });
    Ok(page)
}

/// Page `id` of `store`, for a reader that holds a version it can be
/// reached from.
pub(crate) fn page(store: &Store, id: PageId) -> Result<Page> {
    let key = (store.uid(), id);
    let kept = NEAR.try_with(|near| {
        let mut near = near.try_borrow_mut().ok()?;
        near.current();
        near.pages.get(&key).cloned()
    });
    match kept {
        Ok(Some(page)) => Ok(page),
        // Not kept; or this thread is ending and keeps nothing.
        _ => fetch(store, key),
    }
}

/// Shows page `id` of `store` to `read`, taking no share in a page that
/// is kept. `read` must not ask for pages: what is kept is held while it
/// looks. (If it does, it is given them from the store.)
pub(crate) fn view(store: &Store, id: PageId, read: &mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let key = (store.uid(), id);
    let shown = NEAR.try_with(|near| {
        let mut near = near.try_borrow_mut().ok()?;
        near.current();
        near.pages.get(&key).map(|page| read(page))
    });
    match shown {
        Ok(Some(outcome)) => outcome,
        _ => read(&fetch(store, key)?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::PagesMut;
    use crate::cache::PageCache;
    use crate::page::{new_buf, HEADER, KIND_LEAF, PAGE_SIZE};
    use crate::store::{Limits, Writer};
    use crate::vfs::{MemVfs, Vfs};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn store() -> Arc<Store> {
        let file = MemVfs::new().open(std::path::Path::new("near.db"), true).unwrap();
        Arc::new(Store::create(file, Arc::new(PageCache::new(1 << 20)), 1, [3; 16], Limits::default()).unwrap())
    }

    fn page_of(kind: u8, fill: u8) -> Vec<u8> {
        let mut page = new_buf(kind);
        page[HEADER..].fill(fill);
        page
    }

    fn fill_of(store: &Store, id: PageId) -> u8 {
        let mut fill = 0;
        view(store, id, &mut |page| {
            fill = page[PAGE_SIZE - 1];
            Ok(())
        })
        .unwrap();
        assert_eq!(page(store, id).unwrap()[PAGE_SIZE - 1], fill);
        fill
    }

    #[test]
    fn a_number_given_out_again_is_not_read_as_the_page_it_named() {
        let store = store();
        let mut writer = Writer::new(store.clone());
        let leaf = writer.alloc(page_of(KIND_LEAF, 0xA1)).unwrap();
        let branch = writer.alloc(page_of(KIND_BRANCH, 0xB1)).unwrap();
        writer.commit(1).unwrap();
        store.publish(1);

        // A reader of version 1 reads both, and this thread keeps them.
        let reader = store.pin();
        assert_eq!((fill_of(&store, leaf), fill_of(&store, branch)), (0xA1, 0xB1));
        // Both are freed; while the reader holds its version neither
        // number is given out, and both still read as they did.
        let mut writer = Writer::new(store.clone());
        writer.free(leaf);
        writer.free(branch);
        writer.commit(2).unwrap();
        store.publish(2);
        let mut writer = Writer::new(store.clone());
        let other = writer.alloc(page_of(KIND_LEAF, 0xC3)).unwrap();
        assert!(other != leaf && other != branch);
        writer.commit(3).unwrap();
        store.publish(3);
        assert_eq!((fill_of(&store, leaf), fill_of(&store, branch)), (0xA1, 0xB1));
        store.unpin(reader);

        // Now they are given out again, to pages of the other kind each.
        let mut writer = Writer::new(store.clone());
        let (first, second) = (writer.alloc(page_of(KIND_BRANCH, 0xD4)).unwrap(), writer.alloc(page_of(KIND_LEAF, 0xE4)).unwrap());
        let mut given = [first, second];
        given.sort();
        let mut freed = [leaf, branch];
        freed.sort();
        assert_eq!(given, freed, "the freed numbers are the ones given out");
        writer.commit(4).unwrap();
        store.publish(4);
        let reader = store.pin();
        assert_eq!((fill_of(&store, first), fill_of(&store, second)), (0xD4, 0xE4));
        store.unpin(reader);
    }

    // The rule the two halves of the reader's path rest on, held to
    // real threads: a reader that holds a version reads, for as long as
    // it holds it, the pages of that version, from the store and from
    // what its thread keeps alike, while a writer frees each page with
    // the next commit and is given the freed numbers again as soon as
    // nothing holds them back. A hold that the writer could miss
    // (`Store::pin`), or a page kept past its number's next use, would
    // be read here as the page of a later version. The writer waits for
    // the readers at every step of its way: on a busy machine it would
    // otherwise be done before they had read.
    #[test]
    fn readers_beside_a_writer_read_the_pages_of_the_version_they_hold() {
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
        const VERSIONS: u64 = 20_000;
        // The readers are to read more versions than this, and the writer
        // takes as many steps, one for each.
        const WANTED: u64 = 100;
        const STEP: u64 = VERSIONS / WANTED;
        const PATIENCE: Duration = Duration::from_secs(60);
        let store = store();
        // The one page of each version, by the version: version `v` is
        // a page that says `v`, and the commit of `v + 1` frees it.
        let page_of_version: Arc<Vec<AtomicU32>> = Arc::new((0..=VERSIONS).map(|_| AtomicU32::new(0)).collect());
        let says = |page: &[u8]| u64::from_le_bytes(page[HEADER..HEADER + 8].try_into().unwrap());
        let (done, read) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(0)));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let (store, page_of_version, done, read) = (store.clone(), page_of_version.clone(), done.clone(), read.clone());
                std::thread::spawn(move || {
                    while !done.load(Ordering::Relaxed) {
                        let held = store.pin();
                        let version = held.version();
                        if version > 0 {
                            let id = page_of_version[version as usize].load(Ordering::Acquire);
                            for _ in 0..3 {
                                assert_eq!(says(&store.read(id).unwrap()), version, "the store's page {id}, read by a holder of version {version}");
                                assert_eq!(says(&page(&store, id).unwrap()), version, "the page {id} a thread kept, read by a holder of version {version}");
                                let mut seen = 0;
                                view(&store, id, &mut |page| {
                                    seen = says(page);
                                    Ok(())
                                })
                                .unwrap();
                                assert_eq!(seen, version, "the page {id} a thread kept, shown to a holder of version {version}");
                                std::thread::yield_now();
                            }
                            read.fetch_add(1, Ordering::Relaxed);
                        }
                        store.unpin(held);
                    }
                })
            })
            .collect();
        let mut reused = 0;
        let mut highest = 0;
        // Until `done`, a reader ends only by a panic, which its join
        // below hands on.
        let ended = || readers.iter().any(|reader| reader.is_finished());
        for version in 1..=VERSIONS {
            // Waited for before this version is made, so that the reads
            // are done while there are still numbers to give out.
            if version % STEP == 0 {
                let wanted = version / STEP;
                let waiting = Instant::now();
                while read.load(Ordering::Relaxed) <= wanted && !ended() {
                    if waiting.elapsed() > PATIENCE {
                        done.store(true, Ordering::Relaxed);
                        panic!("the readers read {} versions by version {version}, and not more than {wanted} after {PATIENCE:?} of waiting for them", read.load(Ordering::Relaxed));
                    }
                    std::thread::yield_now();
                }
                if ended() {
                    break;
                }
            }
            let mut writer = Writer::new(store.clone());
            // Leaves and branches by turns: a thread keeps the two
            // differently.
            let mut page = new_buf(if version % 2 == 0 { KIND_BRANCH } else { KIND_LEAF });
            page[HEADER..HEADER + 8].copy_from_slice(&version.to_le_bytes());
            let id = writer.alloc(page).unwrap();
            reused += u64::from(id <= highest);
            highest = highest.max(id);
            if version > 1 {
                writer.free(page_of_version[version as usize - 1].load(Ordering::Acquire));
            }
            page_of_version[version as usize].store(id, Ordering::Release);
            writer.commit(version).unwrap();
            store.publish(version);
        }
        done.store(true, Ordering::Relaxed);
        for reader in readers {
            reader.join().unwrap();
        }
        // The test is of numbers given out again while readers read:
        // it must have seen both.
        assert!(reused > VERSIONS / 2, "only {reused} of {VERSIONS} pages took a number that had been another's");
        assert!(read.load(Ordering::Relaxed) > WANTED, "the readers read {} versions", read.load(Ordering::Relaxed));
    }

    #[test]
    fn two_stores_with_the_same_numbers_are_kept_apart() {
        let (one, two) = (store(), store());
        let mut ids = Vec::new();
        for (store, fill) in [(&one, 0x11), (&two, 0x22)] {
            let mut writer = Writer::new(store.clone());
            ids.push(writer.alloc(page_of(KIND_BRANCH, fill)).unwrap());
            writer.commit(1).unwrap();
            store.publish(1);
        }
        assert_eq!(ids[0], ids[1]);
        for _ in 0..3 {
            assert_eq!((fill_of(&one, ids[0]), fill_of(&two, ids[1])), (0x11, 0x22));
        }
    }

    #[test]
    fn a_thread_keeps_no_more_than_its_share() {
        let store = store();
        let mut writer = Writer::new(store.clone());
        let ids: Vec<PageId> = (0..4 * KEPT).map(|n| writer.alloc(page_of(if n % 8 == 0 { KIND_BRANCH } else { KIND_LEAF }, n as u8)).unwrap()).collect();
        writer.commit(1).unwrap();
        store.publish(1);
        for round in 0..3 {
            for (n, id) in ids.iter().enumerate() {
                assert_eq!(fill_of(&store, *id), n as u8, "round {round}");
                assert!(NEAR.with(|near| near.borrow().pages.len()) <= KEPT);
            }
        }
    }
}
