//! An object store in place of a shared directory: what the server asks
//! of one, the archive kept in one, and what happens when the store
//! fails as stores do. R-O20. A cluster whose catalog and archive are in
//! one is `cluster.rs`, built with this feature.
//!
//! Against the stand-in of `common/store.rs`, or a real store if the
//! environment names one.
//!
//! For a server built with the `objects` feature.
#![cfg(feature = "objects")]

mod common;

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use common::store::Store;
use common::*;
use hoie_database::objects::{ObjectVfs, Objects};
use database_engine::vfs::Vfs;

fn open(store: &Store) -> Arc<Objects> {
    Arc::new(Objects::open(&store.config, &store.bucket).expect("the store opens"))
}

// R-O20: an object is there whole once it is written, is read whole or
// by its bytes, is listed under its prefix one part deep, and is gone
// once removed. Of many writes of one key that are each to be made only
// if the key is free, one is.
#[test]
fn a_store_does_what_is_asked_of_one() {
    let store = Store::new();
    let objects = open(&store);
    let at = |name: &str| format!("{}/{name}", store.prefix);
    assert_eq!(objects.get(&at("none"), None).unwrap(), None);
    assert_eq!(objects.head(&at("none")).unwrap(), None);
    objects.delete(&at("none")).unwrap();

    let bytes: Vec<u8> = (0..100_000u32).flat_map(|n| n.to_le_bytes()).collect();
    assert!(objects.put(&at("a/whole"), &bytes, false).unwrap());
    assert_eq!(objects.head(&at("a/whole")).unwrap(), Some(bytes.len() as u64));
    assert_eq!(objects.get(&at("a/whole"), None).unwrap().as_deref(), Some(&bytes[..]));
    assert_eq!(objects.get(&at("a/whole"), Some((7, 4102))).unwrap().as_deref(), Some(&bytes[7..=4102]));
    assert_eq!(objects.get(&at("a/whole"), Some((399_990, 399_999))).unwrap().as_deref(), Some(&bytes[399_990..]));
    // Written over, unless asked not to.
    assert!(objects.put(&at("a/whole"), b"again", false).unwrap());
    assert!(!objects.put(&at("a/whole"), b"not this", true).unwrap());
    assert_eq!(objects.get(&at("a/whole"), None).unwrap().as_deref(), Some(&b"again"[..]));

    // A listing of more than a store gives at once, and what is deeper.
    for n in 0..120 {
        objects.put(&at(&format!("a/many/{n:03}")), b"", false).unwrap();
    }
    objects.put(&at("a/deeper/still/one"), b"", false).unwrap();
    objects.put(&at("b"), b"", false).unwrap();
    let (mut keys, mut deeper) = objects.list(&at("a/")).unwrap();
    keys.sort();
    deeper.sort();
    assert_eq!((keys, deeper), (vec!["whole".to_string()], vec!["deeper".to_string(), "many".to_string()]));
    let (mut keys, deeper) = objects.list(&at("a/many/")).unwrap();
    keys.sort();
    assert_eq!(keys, (0..120).map(|n| format!("{n:03}")).collect::<Vec<_>>());
    assert!(deeper.is_empty());
    assert_eq!(objects.list(&at("nothing/")).unwrap(), (Vec::new(), Vec::new()));

    // One of many takes a key that is free.
    let took: Vec<bool> = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..16).map(|n| scope.spawn({
            let (objects, key) = (objects.clone(), at("a/first"));
            move || objects.put(&key, format!("writer {n}").as_bytes(), true).unwrap()
        })).collect();
        writers.into_iter().map(|writer| writer.join().unwrap()).collect()
    });
    assert_eq!(took.iter().filter(|took| **took).count(), 1, "{took:?}");
    let winner = took.iter().position(|took| *took).unwrap();
    assert_eq!(objects.get(&at("a/first"), None).unwrap(), Some(format!("writer {winner}").into_bytes()));
    objects.check_conditional(&at("")).unwrap();

    objects.delete(&at("a/whole")).unwrap();
    assert_eq!(objects.get(&at("a/whole"), None).unwrap(), None);
}

// R-O20: what is read of a file of the archive is asked for as it is
// read. A file of 8 MiB or less is fetched whole at its first read past
// what opening it fetched; in a larger one, a page read here and there
// costs a request for a little beyond it, and reads that go forward are
// fetched far ahead. A file opened with its end, as a layer's index is
// read, has its end without another request. And a listing that stops
// at a name asks for no page of names past it.
#[cfg(feature = "cluster")]
#[test]
fn a_file_is_read_as_far_ahead_as_how_it_is_read_asks() {
    let store = Store::new();
    let Some(faults) = store.faults.clone() else { return };
    // Each request takes a few milliseconds, as across a network: what
    // the store's requests take is what makes them worth making at once.
    faults.latency.store(3000, Ordering::Relaxed);
    let objects = open(&store);
    let vfs = ObjectVfs::new(objects.clone());
    let at = |name: &str| format!("{}/{name}", store.prefix);
    let asked = || faults.requests.load(Ordering::Relaxed);
    let bytes: Vec<u8> = (0..(24u32 << 20) / 4).flat_map(|n| n.to_le_bytes()).collect();
    objects.put(&at("large"), &bytes, false).unwrap();
    objects.put(&at("small"), &bytes[..3 << 20], false).unwrap();
    let read = |file: &dyn database_engine::vfs::File, offset: usize, len: usize| {
        let mut buf = vec![0u8; len];
        assert_eq!(file.read_at(&mut buf, offset as u64).unwrap(), len);
        assert!(buf == bytes[offset..offset + len], "the bytes at {offset}");
    };

    // Small: one request to open, one more for all the rest.
    let before = asked();
    let small = vfs.open(Path::new(&at("small")), false).unwrap();
    read(&*small, (3 << 20) - 4096, 4096);
    read(&*small, 1 << 20, 4096);
    read(&*small, 3 << 19, 4096);
    assert_eq!(asked() - before, 2, "opened, then fetched whole");

    // Opened with its end where it is no longer than what opening it
    // fetches: one request, which has its end too.
    objects.put(&at("tiny"), &bytes[..50_000], false).unwrap();
    let before = asked();
    let tiny = vfs.open_with_tail(Path::new(&at("tiny")), 6000, 100 << 10).unwrap();
    read(&*tiny, 50_000 - 6000, 6000);
    assert_eq!(asked() - before, 1, "its end came with the rest");

    // Large, opened with its end: the end is there.
    let before = asked();
    let large = vfs.open_with_tail(Path::new(&at("large")), 6000, bytes.len() as u64).unwrap();
    assert_eq!(asked() - before, 2, "its beginning and its end, at once");
    read(&*large, bytes.len() - 6000, 6000);
    read(&*large, 100, 4096);
    assert_eq!(asked() - before, 2, "neither asked for again");
    // A page in the middle: a request, for a little beyond it.
    read(&*large, 12 << 20, 4096);
    assert_eq!(asked() - before, 3);
    read(&*large, (12 << 20) + (64 << 10), 4096);
    assert_eq!(asked() - before, 3, "what followed it came with it");
    // Read on forward, past what came: fetched far ahead.
    read(&*large, (12 << 20) + (256 << 10), 4096);
    read(&*large, (12 << 20) + (4 << 20), 4096);
    assert_eq!(asked() - before, 4, "8 MiB fetched at the read that went on");
    // Several stretches are kept: the one before is read without asking.
    read(&*large, (12 << 20) + 8192, 4096);
    assert_eq!(asked() - before, 4);

    // Names past a point are not asked for.
    for n in 0..120 {
        objects.put(&at(&format!("names/a-{n:03}")), b"", false).unwrap();
        objects.put(&at(&format!("names/wal-{n:03}")), b"", false).unwrap();
    }
    let before = asked();
    let (all, _) = objects.list(&at("names/")).unwrap();
    assert_eq!(all.len(), 240);
    let pages = asked() - before;
    let before = asked();
    let (names, _) = objects.list_between(&at("names/"), None, Some("wal-")).unwrap();
    assert_eq!(names, (0..120).map(|n| format!("a-{n:03}")).collect::<Vec<_>>());
    assert!(asked() - before < pages, "{} pages of names, against {pages} for all", asked() - before);
    assert_eq!(vfs.list_before(Path::new(&at("names")), "wal-").unwrap().len(), 120);
    // Nor those up to one.
    let before = asked();
    assert_eq!(vfs.list_after(Path::new(&at("names")), "wal-117").unwrap(), ["wal-118", "wal-119"]);
    assert_eq!(asked() - before, 1);
}

// R-O20: a file the archive writes is an object once it is renamed, and
// nothing until then, whatever its size; and reads as it was written.
#[test]
fn a_file_of_the_archive_is_an_object_whole_or_not_at_all() {
    let store = Store::new();
    let vfs = ObjectVfs::new(open(&store));
    let dir = Path::new(&store.prefix).join("archive").join("shop.history");
    // One part, and several: an upload's parts are 8 MiB.
    for (name, len) in [("small", 70_000usize), ("large", 19 << 20), ("none", 0)] {
        let bytes: Vec<u8> = (0..len).map(|n| (n * 31 % 251) as u8).collect();
        let writing = dir.join(format!("{name}--writing"));
        let file = vfs.open(&writing, true).unwrap();
        file.set_len(0).unwrap();
        let mut at = 0;
        for piece in bytes.chunks(1 << 20) {
            file.write_at(piece, at).unwrap();
            at += piece.len() as u64;
        }
        assert!(file.write_at(b"elsewhere", at + 5).is_err(), "a file is written in order");
        file.sync().unwrap();
        assert!(!vfs.exists(&dir.join(name)) && vfs.list(&dir).unwrap().iter().all(|listed| listed != name), "{name} is not there before it has its name");
        drop(file);
        vfs.rename(&writing, &dir.join(name)).unwrap();
        vfs.sync_dir(&dir).unwrap();
        assert!(vfs.exists(&dir.join(name)));
        let file = vfs.open(&dir.join(name), false).unwrap();
        assert_eq!(file.len().unwrap(), len as u64);
        // Read as the archive reads: from the front in pieces, the end
        // first now and then, and past the end.
        let mut read = vec![0u8; len];
        if len > 40 {
            let mut tail = [0u8; 40];
            assert_eq!(file.read_at(&mut tail, len as u64 - 40).unwrap(), 40);
            assert_eq!(tail[..], bytes[len - 40..]);
        }
        let mut at = 0;
        while at < len {
            let n = file.read_at(&mut read[at..(at + 777_777).min(len)], at as u64).unwrap();
            assert!(n > 0);
            at += n;
        }
        assert!(read == bytes, "{name} reads as it was written");
        assert_eq!(file.read_at(&mut [0u8; 8], len as u64).unwrap(), 0);
    }
    let mut listed = vfs.list(&dir).unwrap();
    listed.sort();
    assert_eq!(listed, ["large", "none", "small"]);
    assert_eq!(vfs.list_dirs(&Path::new(&store.prefix).join("archive")).unwrap(), ["shop.history"]);

    // Given up before it had its name, at any size: it never was.
    for len in [10usize, 9 << 20] {
        let writing = dir.join("given-up--writing");
        let file = vfs.open(&writing, true).unwrap();
        file.write_at(&vec![1u8; len], 0).unwrap();
        vfs.remove(&writing).unwrap();
        drop(file);
        assert!(vfs.rename(&writing, &dir.join("given-up")).is_err());
        assert!(!vfs.exists(&dir.join("given-up")));
    }
    assert_eq!(vfs.open(&dir.join("never"), false).err().map(|e| e.kind()), Some(std::io::ErrorKind::NotFound));
    vfs.remove(&dir.join("small")).unwrap();
    assert!(!vfs.exists(&dir.join("small")));
}

// R-O20: a store that says it is busy is asked again; one that did what
// it was asked and never said so is asked again and its answer read for
// what it is; and a store that knows nothing of conditions is not one a
// catalog is kept in.
#[test]
fn a_store_that_fails_is_not_taken_at_its_word() {
    let store = Store::new();
    let Some(faults) = store.faults.clone() else {
        eprintln!("skipped: a real store fails when it will, not when asked to");
        return;
    };
    let objects = open(&store);
    let at = |name: &str| format!("{}/{name}", store.prefix);

    faults.busy.store(3, Ordering::Relaxed);
    assert!(objects.put(&at("busy"), b"written all the same", false).unwrap());
    faults.busy.store(2, Ordering::Relaxed);
    assert_eq!(objects.get(&at("busy"), None).unwrap().as_deref(), Some(&b"written all the same"[..]));
    // Busy for longer than it is asked: the answer is passed on.
    faults.busy.store(1000, Ordering::Relaxed);
    assert!(objects.get(&at("busy"), None).unwrap_err().to_string().contains("503"));
    faults.busy.store(0, Ordering::Relaxed);

    // The write was made, the answer lost: asked again, the store says
    // the key is taken, and it is taken by this.
    faults.silent.store(1, Ordering::Relaxed);
    assert!(objects.put(&at("record/1"), b"mine", true).unwrap(), "the record is this writer's");
    assert_eq!(objects.get(&at("record/1"), None).unwrap().as_deref(), Some(&b"mine"[..]));
    // And taken by another, it is not this writer's, lost answer or not.
    assert!(!objects.put(&at("record/1"), b"another's", true).unwrap());
    objects.put(&at("record/2"), b"another's", false).unwrap();
    faults.silent.store(0, Ordering::Relaxed);
    assert!(!objects.put(&at("record/2"), b"mine", true).unwrap());

    // The same of a connection just made, which no earlier request
    // had opened: the answer lost is the first there would have been.
    let fresh = open(&store);
    faults.silent.store(1, Ordering::Relaxed);
    assert!(fresh.put(&at("record/3"), b"mine", true).unwrap(), "the record is this writer's");
    // Asked twice and refused, with another's record there: read back,
    // it is not what this writer sent, and so not this writer's.
    objects.put(&at("record/4"), b"another's", false).unwrap();
    for client in [&objects, &open(&store)] {
        faults.dropped.store(1, Ordering::Relaxed);
        assert!(!client.put(&at("record/4"), b"mine", true).unwrap(), "another's record is not taken for this writer's");
        assert_eq!(faults.dropped.load(Ordering::Relaxed), 0, "the request was sent twice");
    }
    assert_eq!(objects.get(&at("record/4"), None).unwrap().as_deref(), Some(&b"another's"[..]));
    // A store that never answers is given up on, and said to be so.
    faults.dropped.store(1000, Ordering::Relaxed);
    assert!(open(&store).put(&at("record/5"), b"mine", true).is_err());
    faults.dropped.store(0, Ordering::Relaxed);

    // A store that gives all of an object where some bytes were asked
    // for: the bytes asked for are found in it, or the read fails.
    let bytes: Vec<u8> = (0..50_000u32).flat_map(|n| n.to_le_bytes()).collect();
    objects.put(&at("whole"), &bytes, false).unwrap();
    faults.no_ranges.store(true, Ordering::Relaxed);
    assert_eq!(objects.get(&at("whole"), Some((7, 4102))).unwrap().as_deref(), Some(&bytes[7..=4102]));
    assert_eq!(objects.get(&at("whole"), Some((199_990, 199_999))).unwrap().as_deref(), Some(&bytes[199_990..]));
    assert!(objects.get(&at("whole"), Some((200_000, 200_010))).is_err());
    let vfs = ObjectVfs::new(objects.clone());
    let file = vfs.open(Path::new(&at("whole")), false).unwrap();
    let mut read = [0u8; 100];
    assert_eq!(file.read_at(&mut read, 150_000).unwrap(), 100);
    assert_eq!(read[..], bytes[150_000..150_100]);
    faults.no_ranges.store(false, Ordering::Relaxed);

    // A file that could not be written is given up at the store too,
    // by whichever of its writer and the archive notices: no upload is
    // left open, and nothing is kept for it here.
    let dir = Path::new(&store.prefix).join("uploads");
    let part = vec![7u8; 8 << 20];
    let file = vfs.open(&dir.join("failed--writing"), true).unwrap();
    file.write_at(&part, 0).unwrap();
    assert_eq!(faults.uploads.load(Ordering::Relaxed), 1);
    // Busy for exactly as long as one request is asked again.
    faults.busy.store(5, Ordering::Relaxed);
    assert!(file.write_at(&part, 8 << 20).unwrap_err().to_string().contains("503"));
    assert_eq!(faults.busy.load(Ordering::Relaxed), 0);
    assert_eq!(faults.uploads.load(Ordering::Relaxed), 0, "given up when a write failed");
    assert!(file.write_at(&part, 16 << 20).is_err() && vfs.rename(&dir.join("failed--writing"), &dir.join("failed")).is_err());
    let file = vfs.open(&dir.join("left--writing"), true).unwrap();
    file.write_at(&part, 0).unwrap();
    drop(file);
    assert_eq!(faults.uploads.load(Ordering::Relaxed), 1);
    vfs.abandon(&dir.join("left--writing"));
    assert_eq!(faults.uploads.load(Ordering::Relaxed), 0, "given up when its writer said so");
    // And one begun again under its name gives up the one before.
    let first = vfs.open(&dir.join("again--writing"), true).unwrap();
    first.write_at(&part, 0).unwrap();
    drop(first);
    let second = vfs.open(&dir.join("again--writing"), true).unwrap();
    assert_eq!(faults.uploads.load(Ordering::Relaxed), 0);
    second.write_at(b"whole", 0).unwrap();
    drop(second);
    vfs.rename(&dir.join("again--writing"), &dir.join("again")).unwrap();
    assert_eq!(objects.get(&format!("{}/uploads/again", store.prefix), None).unwrap().as_deref(), Some(&b"whole"[..]));
    assert!(!vfs.exists(&dir.join("failed")) && !vfs.exists(&dir.join("left")));

    // A catalog is not kept where two could each be told they were first.
    objects.check_conditional(&at("cluster/")).expect("a store that keeps conditions takes a catalog");
    faults.unconditional.store(true, Ordering::Relaxed);
    let refused = objects.check_conditional(&at("cluster/")).unwrap_err().to_string();
    assert!(refused.contains("If-None-Match"), "{refused}");
}

// R-O20: a server keeps its archive in a store as it does in a
// directory: the log goes there, the archive checks whole, a moment is
// restored from it, and a dropped database is had back.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_keeps_its_archive_in_a_store() -> DbResult<()> {
    let store = Store::new();
    let (place, objects) = (store.place("archive"), store.config.clone());
    let server = TestServer::start_with(TempDir::new(), |config| {
        config.archive = Some(place);
        config.objects = Some(objects);
        config.sync = true;
    })
    .await;
    let admin = server.admin().await;
    let db = server.client("shop").await;
    db.create_table(TableDef::new("orders").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("item", Type::Text)).primary_key(["id"])).await?;
    for id in 0..10 {
        db.insert(Insert::into("orders").set("id", id).set("item", "tea")).await?;
    }
    admin.admin().checkpoint().await?;
    db.delete(Delete::from("orders").whole().filter(col("id").ge(5))).await?;
    admin.admin().checkpoint().await?;
    let listed = admin.admin().archive("shop", true).await?;
    assert!(listed.contains("whole: 1 bases"), "{listed}");
    let positions: Vec<&str> = listed.lines().filter(|line| line.contains(" bytes") && !line.contains("base")).map(|line| line.split_whitespace().next().unwrap()).collect();
    assert_eq!(positions.len(), 12, "the table, ten rows and the delete: {listed}");
    let (generation, offset) = positions[10].split_once(':').unwrap();
    let before = Moment::Position { generation: generation.parse().unwrap(), offset: offset.parse().unwrap() };

    // The archive is in the store, and nowhere on the server's disk.
    let held = Objects::open(&store.config, &store.bucket).unwrap();
    let histories = held.list(&format!("{}/archive/", store.prefix)).unwrap().1;
    assert!(matches!(&histories[..], [history] if history.starts_with("shop.")), "{histories:?}");
    let (mut files, _) = held.list(&format!("{}/archive/{}/", store.prefix, histories[0])).unwrap();
    files.sort();
    assert!(files.first().is_some_and(|file| file.starts_with("base-")) && files.iter().filter(|file| file.starts_with("wal-")).count() >= 2, "{files:?}");
    assert!(files.iter().all(|file| !file.ends_with("--writing")), "{files:?}");
    assert!(!server.dir.path().join("s3:").exists(), "the place was not taken for a directory");

    // The moment before the delete, beside the database as it is.
    admin.admin().recover("shop", before, "then", false, PASSWORD).await?;
    assert_eq!(server.client("then").await.query(Query::table("orders").whole()).await?.len(), 10);
    assert_eq!(db.query(Query::table("orders").whole()).await?.len(), 5);

    // Dropped, it is in the store to its last commit.
    db.insert(Insert::into("orders").set("id", 99).set("item", "milk")).await?;
    let history = histories[0].clone();
    admin.admin().drop_database("shop").await?;
    admin.admin().recover(&history, Moment::End, "shop", false, PASSWORD).await?;
    let back = Client::connect_url(&server.url("shop")).await?;
    assert_eq!(back.query(Query::table("orders").whole()).await?.len(), 6);

    // And a database larger than one part of an upload: its base goes
    // in several, and comes back the same.
    let big = server.client("big").await;
    big.create_table(TableDef::new("blobs").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"])).await?;
    let body = "x".repeat(60_000);
    for id in 0..400 {
        big.insert(Insert::into("blobs").set("id", id).set("body", body.as_str())).await?;
    }
    admin.admin().base(&["big"]).await?;
    assert!(admin.admin().archive("big", false).await?.contains("whole"));
    admin.admin().recover("big", Moment::End, "big-again", false, PASSWORD).await?;
    let again = server.client("big-again").await;
    assert_eq!(again.query(Query::table("blobs").whole()).await?.len(), 400);
    Ok(())
}

// A build with the feature still keeps an archive in a directory.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_is_still_a_directory() -> DbResult<()> {
    let archive = TempDir::new();
    let path = archive.path().to_path_buf();
    let server = TestServer::start_with(TempDir::new(), |config| config.archive = Some(path)).await;
    let db = server.client("shop").await;
    db.create_table(TableDef::new("orders").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await?;
    server.admin().await.admin().checkpoint().await?;
    assert!(std::fs::read_dir(archive.path()).unwrap().flatten().any(|entry| entry.file_name().to_string_lossy().starts_with("shop.")));
    Ok(())
}
