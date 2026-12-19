//! A database moved from one server to another while both run, and the
//! hold it rests on: R-O15.
//!
//! The move is the one thing that touches two servers that share
//! nothing. (Servers of a cluster share an archive, and a database goes
//! between them through it: `cluster.rs`.) These tests start real
//! servers and stand a forwarder in for the name a client reaches its
//! database by: an address that leads to whichever server has it now.
//!
//! For a server built with the `cluster` feature.
#![cfg(feature = "cluster")]

mod common;

use std::collections::BTreeSet;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;

/// A name that leads to a server, and can be pointed at another. A
/// connection made through it stays with the server it reached, as one
/// made through a name in a cluster does.
struct Name {
    port: u16,
    to: Arc<AtomicU16>,
}

impl Name {
    async fn leading_to(server: &TestServer) -> Name {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let to = Arc::new(AtomicU16::new(server.port));
        let target = to.clone();
        tokio::spawn(async move {
            while let Ok((mut from, _)) = listener.accept().await {
                let port = target.load(Ordering::Relaxed);
                tokio::spawn(async move {
                    if let Ok(mut onward) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                        let _ = tokio::io::copy_bidirectional(&mut from, &mut onward).await;
                    }
                });
            }
        });
        Name { port, to }
    }

    fn point_at(&self, server: &TestServer) {
        self.to.store(server.port, Ordering::Relaxed);
    }

    fn url(&self, database: &str) -> String {
        format!("database://{database}:{PASSWORD}@127.0.0.1:{}", self.port)
    }
}

async fn shards(n: usize) -> Vec<TestServer> {
    let mut servers = Vec::new();
    for _ in 0..n {
        servers.push(TestServer::start().await);
    }
    servers
}

fn events() -> TableDef {
    TableDef::new("events").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text).default("")).primary_key(["id"])
}

async fn ids(db: &Client) -> DbResult<BTreeSet<i64>> {
    Ok(column::<i64>(&db.query(Query::table("events").whole()).await?, "id").into_iter().collect())
}

// R-O15: a held database takes no write, by any way a write comes, and
// goes on answering reads; let go of, it takes writes again.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_database_takes_no_write_until_it_is_let_go() -> DbResult<()> {
    let (server, db) = fresh().await;
    db.create_table(events()).await?;
    db.insert(Insert::into("events").set("id", 1)).await?;
    // Begun before the hold, beside the writers: it has read, and holds
    // no lock for the hold to wait on.
    let beside = db.begin_optimistic().await?;
    beside.insert(Insert::into("events").set("id", 2)).await?;

    let admin = server.admin().await;
    let held = admin.admin().hold("test").await?;
    assert_eq!(held.name(), "test");

    let refused = db.insert(Insert::into("events").set("id", 3)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unavailable);
    assert!(refused.message.contains("being moved"), "{}", refused.message);
    assert_eq!(beside.commit().await.unwrap_err().code, ErrorCode::Unavailable, "a transaction that began before the hold does not commit past it");
    assert_eq!(db.update(Update::table("events").key([1]).set("body", "x")).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(db.delete(Delete::from("events").key([1])).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(db.batch(Batch::new().add(Insert::into("events").set("id", 4))).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(db.begin().await.err().map(|e| e.code), Some(ErrorCode::Unavailable));
    assert_eq!(db.create_table(TableDef::new("more").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(db.roles().create("reader", "role-password").await.unwrap_err().code, ErrorCode::Unavailable, "a change of roles is a write");
    // Reads go on, and so does what looks after the files.
    assert_eq!(ids(&db).await?, BTreeSet::from([1]));
    let reading = db.begin_read().await?;
    assert_eq!(reading.query(Query::table("events").whole()).await?.len(), 1);
    reading.rollback().await?;
    admin.admin().checkpoint().await?;
    admin.admin().check().await?;

    // One holder at a time, and only the administrator.
    let other = server.admin().await;
    assert_eq!(other.admin().hold("test").await.err().map(|e| e.code), Some(ErrorCode::Unavailable));
    assert_eq!(db.admin().hold("test").await.err().map(|e| e.code), Some(ErrorCode::AccessDenied));
    assert_eq!(admin.admin().hold("nothing").await.err().map(|e| e.code), Some(ErrorCode::NotFound));

    held.release();
    // The server lets go when it sees the connection close.
    let mut taken = false;
    for _ in 0..200 {
        match db.insert(Insert::into("events").set("id", 3)).await {
            Ok(_) => {
                taken = true;
                break;
            }
            Err(e) => assert_eq!(e.code, ErrorCode::Unavailable),
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(taken, "a database let go of takes writes again");
    assert_eq!(ids(&db).await?, BTreeSet::from([1, 3]));
    // And can be held again.
    other.admin().hold("test").await?.release();
    Ok(())
}

// R-O15: a hold waits for the writer there is, no longer than a write
// would, and holds nothing if it gives up.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_waits_its_turn_behind_the_writer() -> DbResult<()> {
    let server = TestServer::start_with(TempDir::new(), |config| config.lock_wait = Duration::from_millis(300)).await;
    let db = server.client("test").await;
    db.create_table(events()).await?;
    let admin = server.admin().await;

    let writing = db.begin().await?;
    writing.insert(Insert::into("events").set("id", 1)).await?;
    assert_eq!(admin.admin().hold("test").await.err().map(|e| e.code), Some(ErrorCode::LockTimeout));
    writing.commit().await?;
    db.insert(Insert::into("events").set("id", 2)).await?;

    // A writer that ends in time: its commit is before the hold.
    let writing = db.begin().await?;
    writing.insert(Insert::into("events").set("id", 3)).await?;
    let holder = admin.admin();
    let (held, committed) = tokio::join!(holder.hold("test"), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        writing.commit().await
    });
    committed?;
    let held = held?;
    assert_eq!(ids(&db).await?, BTreeSet::from([1, 2, 3]));
    assert_eq!(db.insert(Insert::into("events").set("id", 4)).await.unwrap_err().code, ErrorCode::Unavailable);
    held.release();
    Ok(())
}

// R-O15: a moved database is at the destination with everything it
// held, and gone from the source.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_moves_with_everything_it_holds() -> DbResult<()> {
    let shards = shards(3).await;
    let (from, to) = (&shards[0], &shards[2]);
    let name = Name::leading_to(from).await;
    from.admin().await.admin().create_database("shop", PASSWORD).await?;
    let stays = from.client("stays").await;
    stays.create_table(events()).await?;
    stays.insert(Insert::into("events").set("id", 7)).await?;

    let shop = Client::connect_url(&name.url("shop")).await?;
    shop.create_table(TableDef::new("orders").column(ColumnDef::new("id", Type::Int).auto_increment()).column(ColumnDef::new("item", Type::Text)).primary_key(["id"]).index(IndexDef::new("orders_item").on(["item"]))).await?;
    for item in ["tea", "milk", "bread"] {
        shop.insert(Insert::into("orders").set("item", item)).await?;
    }
    shop.delete(Delete::from("orders").key([3])).await?;
    shop.roles().create("reporting", "role-password").await?;
    shop.roles().grant("reporting", Rights::READ, "orders").await?;

    let bytes = move_database(&from.admin().await, &to.admin().await, "shop").await?;
    assert!(bytes > 0);
    assert_eq!(from.admin().await.admin().list_databases().await?, ["stays"]);
    assert_eq!(shards[1].admin().await.admin().list_databases().await?, Vec::<String>::new());
    assert_eq!(to.admin().await.admin().list_databases().await?, ["shop"]);
    to.admin().await.admin().check().await?;

    // The client that was connected is told so, once, and is refused by
    // the server that no longer has the database until the name leads
    // to the one that has.
    assert_eq!(shop.query(Query::table("orders").whole()).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(shop.query(Query::table("orders").whole()).await.unwrap_err().code, ErrorCode::AccessDenied);
    name.point_at(to);
    let orders = shop.query(Query::table("orders").whole()).await?;
    assert_eq!(column::<String>(&orders, "item"), ["tea", "milk"]);
    assert_eq!(column::<String>(&shop.query(Query::table("orders").index("orders_item", KeyRange::eq(["milk"]))).await?, "item"), ["milk"]);
    // The counter goes on from where it was, past the row that was deleted.
    let next: i64 = shop.insert(Insert::into("orders").set("item", "jam").returning(["id"])).await?.one()?.get("id")?;
    assert_eq!(next, 4);
    // The role came too, with its password and its rights.
    let reporting = Client::connect_url(&format!("database://shop:role-password@127.0.0.1:{}?role=reporting", name.port)).await?;
    assert_eq!(reporting.query(Query::table("orders").whole()).await?.len(), 3);
    assert_eq!(reporting.insert(Insert::into("orders").set("item", "x")).await.unwrap_err().code, ErrorCode::AccessDenied);
    // What was not moved is where it was, untouched.
    assert_eq!(ids(&stays).await?, BTreeSet::from([7]));
    Ok(())
}

// R-O15: every commit acknowledged before or during a move is at the
// destination after it, and nothing else is; and R-O16: clients that go
// by the database's name carry on by themselves once the name leads to
// the server that has it.
#[tokio::test(flavor = "multi_thread")]
async fn no_acknowledged_commit_is_lost_to_a_move_under_load() -> DbResult<()> {
    let shards = shards(2).await;
    let (from, to) = (&shards[0], &shards[1]);
    let name = Name::leading_to(from).await;
    from.client("shop").await.create_table(events()).await?;

    let stop = Arc::new(AtomicBool::new(false));
    let acknowledged = Arc::new(Mutex::new(BTreeSet::new()));
    let unknown = Arc::new(Mutex::new(BTreeSet::new()));
    let refusals = Arc::new(Mutex::new(BTreeSet::new()));
    let mut writers = Vec::new();
    for writer in 0..4i64 {
        // Each writer keeps the one client it began with, through the move.
        let db = Client::connect_url(&name.url("shop")).await?;
        let (stop, acknowledged, unknown, refusals) = (stop.clone(), acknowledged.clone(), unknown.clone(), refusals.clone());
        writers.push(tokio::spawn(async move {
            let mut n = 0i64;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let id = writer * 1_000_000 + n;
                // Every other write is a transaction of its own making.
                let outcome = if n % 2 == 0 {
                    db.insert(Insert::into("events").set("id", id)).await.map(|_| ())
                } else {
                    db.transaction(|tx| async move { tx.insert(Insert::into("events").set("id", id)).await.map(|_| ()) }).await
                };
                match outcome {
                    Ok(()) => {
                        acknowledged.lock().unwrap().insert(id);
                    }
                    Err(e) => {
                        // An answer that was lost says nothing either way.
                        if e.code == ErrorCode::Connection {
                            unknown.lock().unwrap().insert(id);
                        }
                        refusals.lock().unwrap().insert(format!("{:?}", e.code));
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            }
        }));
    }
    let count = |set: &Arc<Mutex<BTreeSet<i64>>>| set.lock().unwrap().len();
    while count(&acknowledged) < 300 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    move_database(&from.admin().await, &to.admin().await, "shop").await?;
    // Nobody is being answered now: the source has dropped the database
    // and the name still leads there.
    let at_the_move = acknowledged.lock().unwrap().clone();
    let moved = ids(&to.client("shop").await).await?;
    name.point_at(to);
    while count(&acknowledged) < at_the_move.len() + 300 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.await.unwrap();
    }

    let unknown = unknown.lock().unwrap().clone();
    assert!(moved.is_superset(&at_the_move), "acknowledged and not moved: {:?}", at_the_move.difference(&moved).collect::<Vec<_>>());
    assert!(moved.difference(&at_the_move).all(|id| unknown.contains(id)), "moved and never acknowledged: {:?}", moved.difference(&at_the_move).collect::<Vec<_>>());
    let acknowledged = acknowledged.lock().unwrap().clone();
    let there = ids(&to.client("shop").await).await?;
    assert!(there.is_superset(&acknowledged));
    assert!(there.difference(&acknowledged).all(|id| unknown.contains(id)));
    assert!(from.admin().await.admin().list_databases().await?.is_empty());
    // What the writers were told meanwhile: that the database takes no
    // writes or is gone (`Unavailable`), that the server they reached
    // has no such database (`AccessDenied`), and nothing else but a
    // connection cut by the drop.
    let refusals = refusals.lock().unwrap().clone();
    assert!(refusals.contains("Unavailable"), "{refusals:?}");
    assert!(refusals.iter().all(|code| ["Unavailable", "AccessDenied", "Connection"].contains(&code.as_str())), "{refusals:?}");
    Ok(())
}

// R-O15: a move that cannot be made changes nothing on either server.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_that_fails_leaves_the_database_where_it_was() -> DbResult<()> {
    let shards = shards(2).await;
    let (from, to) = (&shards[0], &shards[1]);
    let shop = from.client("shop").await;
    shop.create_table(events()).await?;
    shop.insert(Insert::into("events").set("id", 1)).await?;
    let other = to.client("shop").await;
    other.create_table(events()).await?;
    other.insert(Insert::into("events").set("id", 99)).await?;

    // The destination has a database of that name: it is not replaced.
    let refused = move_database(&from.admin().await, &to.admin().await, "shop").await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::AlreadyExists);
    // To the server it is on: likewise.
    assert_eq!(move_database(&from.admin().await, &from.admin().await, "shop").await.unwrap_err().code, ErrorCode::AlreadyExists);
    // A database the source does not have.
    assert_eq!(move_database(&from.admin().await, &to.admin().await, "nothing").await.unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(to.admin().await.admin().list_databases().await?, ["shop"]);
    // A database's own password moves nothing.
    let mine = from.client("mine").await;
    assert_eq!(move_database(&mine, &to.admin().await, "mine").await.unwrap_err().code, ErrorCode::AccessDenied);

    // Both are as they were, and the source takes writes.
    shop.insert(Insert::into("events").set("id", 2)).await?;
    assert_eq!(ids(&shop).await?, BTreeSet::from([1, 2]));
    assert_eq!(ids(&other).await?, BTreeSet::from([99]));

    // A destination that stops taking the copy half way: the source is
    // let go of and nothing of the copy is left.
    let gone = TestServer::start().await;
    let destination = gone.admin().await;
    let big = from.client("big").await;
    big.create_table(events()).await?;
    let body = "x".repeat(4000);
    for chunk in 0..40 {
        let mut insert = Insert::into("events").columns(["id", "body"]);
        for n in 0..100 {
            insert = insert.values([Value::Int(chunk * 100 + n), Value::Text(body.clone())]);
        }
        big.insert(insert).await?;
    }
    let source = from.admin().await;
    let (moved, ()) = tokio::join!(move_database(&source, &destination, "big"), async {
        tokio::time::sleep(Duration::from_millis(3)).await;
        destination.close();
    });
    if let Err(e) = moved {
        assert!(e.message.contains("was not moved"), "{}", e.message);
        let mut names = from.admin().await.admin().list_databases().await?;
        names.sort();
        assert_eq!(names, ["big", "mine", "shop"]);
        big.insert(Insert::into("events").set("id", -1)).await?;
    } else {
        // The copy was through before the connection went: then it is moved.
        assert_eq!(from.admin().await.admin().list_databases().await?, ["mine", "shop"]);
    }
    Ok(())
}

// R-O15: a connection to the destination lost during the restore. The
// command cannot tell from here whether the restore's end reached the
// destination, which then put the database in place, so it says what to
// look at; this one is cut before the end, and the destination has none.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_whose_connection_to_the_destination_is_lost_says_what_to_look_at() -> DbResult<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let shards = shards(2).await;
    let (from, to) = (&shards[0], &shards[1]);
    let shop = from.client("shop").await;
    shop.create_table(events()).await?;
    let body = "x".repeat(4000);
    let mut insert = Insert::into("events").columns(["id", "body"]);
    for id in 0..100 {
        insert = insert.values([Value::Int(id), Value::Text(body.clone())]);
    }
    shop.insert(insert).await?;

    // The destination reached through a forwarder that cuts a connection
    // once it has carried 64 KiB to the server: part way through the
    // dump of 400 KB, and long after the greeting.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let onward = to.port;
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let Ok(server) = tokio::net::TcpStream::connect(("127.0.0.1", onward)).await else { return };
                let ((mut from_read, mut from_write), (mut to_read, mut to_write)) = (client.into_split(), server.into_split());
                let back = tokio::spawn(async move { tokio::io::copy(&mut to_read, &mut from_write).await });
                let mut buf = vec![0u8; 8192];
                let mut carried = 0;
                while carried < 64 << 10 {
                    match from_read.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if to_write.write_all(&buf[..n]).await.is_err() {
                                break;
                            }
                            carried += n;
                        }
                    }
                }
                // Both ways closed, as a network cut leaves them.
                back.abort();
            });
        }
    });
    let destination = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}")).await?;

    let lost = move_database(&from.admin().await, &destination, "shop").await.unwrap_err();
    assert_eq!(lost.code, ErrorCode::Connection, "{}", lost.message);
    assert!(lost.message.starts_with("database \"shop\" was not moved: the connection to the destination was lost ("), "{}", lost.message);
    assert!(lost.message.ends_with("); it takes writes again here; if the destination now has \"shop\" (`database list` there), drop it there"), "{}", lost.message);
    // It is here, taking writes once the source has seen the holding
    // connection close; and cut before its end, the restore kept nothing
    // there.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while let Err(e) = shop.insert(Insert::into("events").set("id", 100)).await {
        assert!(e.code == ErrorCode::Unavailable && std::time::Instant::now() < deadline, "{}", e.message);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(ids(&shop).await?.len(), 101);
    assert!(to.admin().await.admin().list_databases().await?.is_empty());
    Ok(())
}

// R-O15, with R-O8: a source that keeps an archive hands it the moved
// database's log before it lets the database go, so what the database
// was on that server can still be had from there.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_database_is_still_in_the_archive_of_the_server_it_left() -> DbResult<()> {
    let archives = [TempDir::new(), TempDir::new()];
    let mut shards = Vec::new();
    for archive in &archives {
        let path = archive.path().to_path_buf();
        shards.push(TestServer::start_with(TempDir::new(), move |config| config.archive = Some(path)).await);
    }
    let (from, to) = (&shards[0], &shards[1]);
    let shop = from.client("shop").await;
    shop.create_table(events()).await?;
    for id in 1..=20 {
        shop.insert(Insert::into("events").set("id", id)).await?;
    }
    move_database(&from.admin().await, &to.admin().await, "shop").await?;
    assert_eq!(ids(&to.client("shop").await).await?.len(), 20);
    // Where it went, it has a history of its own to be restored from.
    to.admin().await.admin().checkpoint().await?;
    assert!(to.admin().await.admin().archive("shop", false).await?.contains("whole"));
    // Where it was, its history has ended and holds all of it.
    let report = from.admin().await.admin().recover("shop", Moment::End, "shop_then", false, PASSWORD).await?;
    assert!(!report.is_empty());
    assert_eq!(ids(&from.client("shop_then").await).await?.len(), 20);
    Ok(())
}

// R-O15: the command, as it is run beside the server that has the database.
#[tokio::test(flavor = "multi_thread")]
async fn the_command_moves_a_database_to_the_server_it_names() -> DbResult<()> {
    let shards = shards(2).await;
    let (from, to) = (&shards[0], &shards[1]);
    let shop = from.client("shop").await;
    shop.create_table(events()).await?;
    shop.insert(Insert::into("events").set("id", 1)).await?;
    let command = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_database"))
            .args(args)
            .env("DATABASE_LISTEN", format!("127.0.0.1:{}", from.port))
            .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
            .env_remove("DATABASE_HOST")
            .env_remove("DATABASE_SOCKET")
            .env_remove("DATABASE_TLS_CERT")
            .env_remove("DATABASE_TO_ADMIN_PASSWORD")
            .output()
            .expect("the command runs");
        (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let there = format!("127.0.0.1:{}", to.port);
    let (ok, said) = command(&["move", "shop"]);
    assert!(!ok && said.contains("--to"), "{said}");
    let (ok, said) = command(&["move", "nothing", "--to", &there]);
    assert!(!ok && said.contains("nothing"), "{said}");
    // A server that is not there: nothing is held, nothing is moved.
    let (ok, said) = command(&["move", "shop", "--to", "127.0.0.1:1"]);
    assert!(!ok && said.contains("127.0.0.1:1"), "{said}");
    shop.insert(Insert::into("events").set("id", 2)).await?;

    let (ok, said) = command(&["move", "shop", "--to", &there]);
    assert!(ok, "{said}");
    assert!(said.contains("moved shop"), "{said}");
    assert!(from.admin().await.admin().list_databases().await?.is_empty());
    assert_eq!(ids(&to.client("shop").await).await?, BTreeSet::from([1, 2]));
    // Run again, it has nothing to move.
    let (ok, _) = command(&["move", "shop", "--to", &there]);
    assert!(!ok);
    Ok(())
}
