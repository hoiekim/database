//! A cluster: several servers that share an archive and a catalog, and
//! a router in front of them. A database is on one server at a time or
//! on none, comes to a server when a connection asks for it, and leaves
//! when nobody uses it. R-O16 to R-O19. And a database split over them
//! into shards, with transactions across all of it: R-O21 and R-O22.
//!
//! Real servers, a real router, and a directory they share.
//!
//! For a server built with the `cluster` feature.
#![cfg(feature = "cluster")]

mod common;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use hoie_database::cluster::{Catalog, Record};
use hoie_database::route::{Router, RouterConfig};
use hoie_database::ClusterConfig;

/// How long the servers of a test that waits for it leave a
/// transaction across shards to whoever began it, before the one that
/// has the order finishes it: a moment, where a server's own setting
/// is ten seconds. Every other test has ten: on a machine that runs
/// these tests all at once, a server is that slow now and then, and a
/// transaction finished for it has answered nobody its statements.
const SETTLE_AFTER: Duration = Duration::from_millis(400);

/// What the servers of one cluster share: the archive and the catalog.
///
/// A directory. Built with `objects`, the tests of this file keep both
/// in an object store instead (`common/store.rs`), and prove the same of
/// a cluster whose servers share nothing but that.
struct Shared {
    #[cfg_attr(feature = "objects", allow(dead_code))]
    dir: TempDir,
    warm: u64,
    /// How long a writer of these servers waits for its turn, where
    /// that is not a server's own setting.
    lock_wait: Option<Duration>,
    /// See `SETTLE_AFTER`.
    settle_after: Duration,
    /// How often these servers look whether another has far less to
    /// do, and give it databases: never, unless a test is of that.
    balance: Duration,
    /// What splits a shard by itself, and so merges two: nothing, unless
    /// a test is of that (`ClusterConfig::split_bytes`, `split_commits`).
    split: (u64, u64),
    /// On how many servers a part's log is kept, where there are three.
    copies: u8,
    /// Under how many requests a second a server gives nothing away
    /// (`ClusterConfig::worth_balancing`): low in a test of placement
    /// whose load is paced, so that it holds however slow the machine.
    worth_balancing: u64,
    /// How long a server waits before it takes up a database it takes
    /// over from its copy of the log (`ClusterConfig::hold_take_up`).
    hold_take_up: Duration,
    /// How long a commit may wait before its log goes to the archive,
    /// where not the server's own (`ServerConfig::archive_every`).
    archive_every: Option<Duration>,
    /// Whether a commit waits for its pages to reach the disk: not in a
    /// test whose load must clear a rate however slow the runner's disk
    /// (`ServerConfig::sync`): what a server answers is the same either
    /// way, short of a crash of its machine.
    sync: bool,
    /// How much a query answered in steps may hold on these servers.
    steps: u64,
    #[cfg(feature = "objects")]
    store: common::store::Store,
}

impl Shared {
    fn new() -> Shared {
        Shared::keeping(0)
    }

    /// One whose servers keep the files of what they let go, up to `warm` bytes.
    fn keeping(warm: u64) -> Shared {
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.path().join("archive")).unwrap();
        Shared {
            dir,
            warm,
            lock_wait: None,
            settle_after: Duration::from_secs(10),
            balance: Duration::ZERO,
            split: (0, 0),
            copies: 3,
            worth_balancing: 200,
            hold_take_up: Duration::ZERO,
            archive_every: None,
            sync: true,
            steps: 64 << 20,
            #[cfg(feature = "objects")]
            store: common::store::Store::new(),
        }
    }

    #[cfg(not(feature = "objects"))]
    fn archive(&self) -> std::path::PathBuf {
        self.dir.path().join("archive")
    }

    #[cfg(not(feature = "objects"))]
    fn cluster(&self) -> std::path::PathBuf {
        self.dir.path().join("cluster")
    }

    #[cfg(feature = "objects")]
    fn archive(&self) -> std::path::PathBuf {
        self.store.place("archive")
    }

    #[cfg(feature = "objects")]
    fn cluster(&self) -> std::path::PathBuf {
        self.store.place("cluster")
    }

    /// How the store is reached, where there is one.
    fn objects(&self) -> Option<hoie_database::ObjectsConfig> {
        #[cfg(feature = "objects")]
        return Some(self.store.config.clone());
        #[cfg(not(feature = "objects"))]
        None
    }

    /// Requests the stand-in store has answered, where that is what the
    /// cluster shares: what a step asks of a store, whatever the store
    /// then takes to answer.
    fn asked(&self) -> Option<u64> {
        #[cfg(feature = "objects")]
        return self.store.faults.as_ref().map(|faults| faults.requests.load(Ordering::Relaxed));
        #[cfg(not(feature = "objects"))]
        None
    }

    /// Makes every request of the stand-in store wait this long before
    /// it is answered, as one across a network does. Nothing where the
    /// store is a directory or a real one.
    #[cfg_attr(not(feature = "objects"), allow(unused_variables))]
    fn slow_store(&self, latency: Duration) {
        #[cfg(feature = "objects")]
        if let Some(faults) = &self.store.faults {
            faults.latency.store(latency.as_micros() as u64, Ordering::Relaxed);
        }
    }

    fn catalog(&self) -> Catalog {
        Catalog::at(&self.cluster(), self.objects().as_ref()).unwrap()
    }

    /// A server of the cluster, on a directory of its own.
    async fn node(&self, idle: Duration) -> TestServer {
        self.node_on(TempDir::new(), free_port(), idle).await
    }

    async fn node_on(&self, dir: TempDir, port: u16, idle: Duration) -> TestServer {
        let (archive, cluster, warm, objects, lock_wait, settle_after, balance, (split_bytes, split_commits), copies, sync, worth_balancing, hold_take_up, archive_every) = (self.archive(), self.cluster(), self.warm, self.objects(), self.lock_wait, self.settle_after, self.balance, self.split, self.copies, self.sync, self.worth_balancing, self.hold_take_up, self.archive_every);
        let steps = self.steps;
        TestServer::start_with(dir, move |config| {
            config.lock_wait = lock_wait.unwrap_or(config.lock_wait);
            config.sync = sync;
            config.archive_every = archive_every.unwrap_or(config.archive_every);
            config.objects = objects;
            config.listen = ([127, 0, 0, 1], port).into();
            config.archive = Some(archive);
            config.cluster = Some(ClusterConfig { idle, warm, settle_after, balance, split_bytes, split_commits, copies, worth_balancing, hold_take_up, steps, ..ClusterConfig::new(cluster, &format!("127.0.0.1:{port}")) });
        })
        .await
    }

    /// A server that listens at `port`, and that every server reaches,
    /// itself too, through what stands `between`.
    async fn node_behind(&self, port: u16, between: &Between) -> TestServer {
        let (archive, cluster, objects, settle_after) = (self.archive(), self.cluster(), self.objects(), self.settle_after);
        TestServer::start_with(TempDir::new(), move |config| {
            config.objects = objects;
            config.listen = ([127, 0, 0, 1], port).into();
            config.archive = Some(archive);
            config.cluster = Some(ClusterConfig { idle: Duration::ZERO, settle_after, ..ClusterConfig::new(cluster, &format!("127.0.0.1:{}", between.port)) });
        })
        .await
    }

    async fn router(&self) -> Router {
        Router::start(RouterConfig { objects: self.objects(), ..RouterConfig::new(self.cluster()) }).await.unwrap()
    }
}

fn at(server: &TestServer) -> String {
    format!("127.0.0.1:{}", server.port)
}

fn url(router: &Router, database: &str) -> String {
    format!("database://{database}:{PASSWORD}@{}", router.addr())
}

async fn admin(router: &Router) -> Client {
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", router.addr())).await.expect("an administrator reaches the cluster")
}

fn events() -> TableDef {
    TableDef::new("events").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text).default("")).primary_key(["id"])
}

async fn ids(db: &Client) -> DbResult<BTreeSet<i64>> {
    Ok(column::<i64>(&db.query(Query::table("events").whole()).await?, "id").into_iter().collect())
}

/// Whether a server has the database's files.
fn has_files(server: &TestServer, database: &str) -> bool {
    server.dir.path().join(format!("{database}.db")).exists()
}

async fn until(what: &str, mut holds: impl FnMut() -> bool) {
    for _ in 0..600 {
        if holds() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited six seconds for {what}");
}

/// Asks again while the database is being let go, or has just been,
/// as an application does that is told so. These servers let a
/// database go a third of a second after its last request: one that
/// was woken a moment ago may be on its way out again before the
/// first request of whoever woke it, when the machine is busy. A
/// write is asked again only where it was refused before anything of
/// it was done (`Unavailable`); a read also where its connection went
/// with the database.
async fn again<T, F: std::future::Future<Output = DbResult<T>>>(reads: bool, mut ask: impl FnMut() -> F) -> DbResult<T> {
    let began = std::time::Instant::now();
    loop {
        match ask().await {
            Err(e) if (e.code == ErrorCode::Unavailable || (reads && e.code == ErrorCode::Connection)) && began.elapsed() < Duration::from_secs(6) => tokio::time::sleep(Duration::from_millis(10)).await,
            other => return other,
        }
    }
}

// R-O17, R-O18: a database nobody uses is on no server, and the first
// connection to it has it restored on one, with everything it held.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_leaves_when_nobody_uses_it_and_comes_back_when_asked_for() -> DbResult<()> {
    let shared = Shared::new();
    let idle = Duration::from_millis(300);
    let nodes = [shared.node(idle).await, shared.node(idle).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_database("shop", PASSWORD).await?;
    let made = catalog.read("shop").unwrap().unwrap();
    assert!(made.loaded && !made.history.is_empty());
    let first = nodes.iter().position(|node| at(node) == made.node).expect("it is on one of the servers");

    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(events().index(IndexDef::new("events_body").on(["body"]))).await?;
    for id in 1..=50 {
        shop.insert(Insert::into("events").set("id", id).set("body", format!("b{id}"))).await?;
    }
    shop.roles().create("reporting", "role-password").await?;
    shop.roles().grant("reporting", Rights::READ, "events").await?;
    assert!(has_files(&nodes[first], "shop") && !has_files(&nodes[1 - first], "shop"));

    // While requests come it stays, however long.
    for _ in 0..12 {
        tokio::time::sleep(idle / 4).await;
        assert_eq!(ids(&shop).await?.len(), 50);
    }
    assert!(has_files(&nodes[first], "shop"));

    // With no request for a while it goes, though its client is still
    // connected: an application's idle pool does not keep it. No server
    // has its files, and the catalog says so.
    until("the idle database to be let go", || catalog.read("shop").unwrap().is_some_and(|now| now.node.is_empty())).await;
    assert!(!has_files(&nodes[0], "shop") && !has_files(&nodes[1], "shop"));
    let away = catalog.read("shop").unwrap().unwrap();
    assert!(!away.loaded && !away.history.is_empty() && away.note.len() == 48);
    // Its connections were closed, which a client that has sat idle
    // finds out before it sends a request on one (after twenty seconds,
    // in the Rust client; this one has not sat so long, and is told).
    assert_eq!(shop.query(Query::table("events").whole()).await.unwrap_err().code, ErrorCode::Connection);
    shop.close();
    drop(shop);
    // It is still a database of the cluster.
    assert_eq!(admin(&router).await.admin().list_databases().await?, ["shop"]);
    assert!(!has_files(&nodes[0], "shop") && !has_files(&nodes[1], "shop"), "and asking for the list wakes nothing");

    // Asked for with the wrong password, it wakes for nobody.
    let wrong = Client::connect_url(&format!("database://shop:not-the-password@{}", router.addr())).await;
    assert_eq!(wrong.err().map(|e| e.code), Some(ErrorCode::AccessDenied));
    assert!(!has_files(&nodes[0], "shop") && !has_files(&nodes[1], "shop"));
    assert_eq!(Client::connect_url(&url(&router, "nothing")).await.err().map(|e| e.code), Some(ErrorCode::AccessDenied));

    // Nor for a role without its password, nor for a role it has not got:
    // what a role's password is known by is in the catalog while the
    // database is in the archive.
    for (role, password) in [("reporting", "not-the-password"), ("reporting", PASSWORD), ("nobody", "role-password"), ("nobody", "")] {
        let refused = Client::connect_url(&format!("database://shop:{password}@{}?role={role}", router.addr())).await;
        assert_eq!(refused.err().map(|e| e.code), Some(ErrorCode::AccessDenied), "{role} with {password:?}");
        assert!(!has_files(&nodes[0], "shop") && !has_files(&nodes[1], "shop"), "{role} with {password:?} woke it");
        assert!(catalog.read("shop").unwrap().is_some_and(|now| !now.loaded));
    }
    // A name no database could have is refused as any other, at any length.
    let long = "x".repeat(8000);
    for name in ["Shop", "sh op", "shop--asleep", long.as_str()] {
        let refused = Client::connect_url(&format!("database://{PASSWORD}@{}/{name}", router.addr())).await;
        assert_eq!(refused.err().map(|e| e.code), Some(ErrorCode::AccessDenied), "{}", &name[..name.len().min(20)]);
    }
    // A role with its password wakes it, as the database's own does.
    let reporting = Client::connect_url(&format!("database://shop:role-password@{}?role=reporting", router.addr())).await?;
    assert_eq!(again(true, || reporting.query(Query::table("events").whole())).await?.len(), 50);
    drop(reporting);
    let holder = catalog.read("shop").unwrap().unwrap().node;
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{holder}")).await?.admin().detach("shop").await?;
    let away = catalog.read("shop").unwrap().unwrap();

    // Asked for by its owner, it is back: rows, index, counters, roles.
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(again(true, || ids(&shop)).await?, (1..=50).collect());
    assert_eq!(column::<i64>(&shop.query(Query::table("events").index("events_body", KeyRange::eq(["b7"]))).await?, "id"), [7]);
    let back = catalog.read("shop").unwrap().unwrap();
    assert!(back.loaded && back.history != away.history, "it carries on as a history of its own");
    assert_eq!(nodes.iter().filter(|node| has_files(node, "shop")).count(), 1);
    let reporting = Client::connect_url(&format!("database://shop:role-password@{}?role=reporting", router.addr())).await?;
    assert_eq!(reporting.query(Query::table("events").whole()).await?.len(), 50);
    assert_eq!(reporting.insert(Insert::into("events").set("id", 99)).await.unwrap_err().code, ErrorCode::AccessDenied);
    again(false, || shop.insert(Insert::into("events").set("id", 51))).await?;
    // Many times over, it is the same database.
    drop(reporting);
    for round in 0..3 {
        shop.close();
        until("the idle database to be let go", || catalog.read("shop").unwrap().is_some_and(|now| now.node.is_empty())).await;
        again(false, || shop.insert(Insert::into("events").set("id", 100 + round))).await?;
    }
    assert_eq!(ids(&shop).await?.len(), 54);
    admin(&router).await.admin().check().await?;
    Ok(())
}

// R-O18: a server that kept the file of a database it let go has it
// back from the file, if no server has had it since, and never
// otherwise: what it then has is what the archive has.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_is_resumed_from_the_file_its_server_kept_only_while_that_is_the_database() -> DbResult<()> {
    let shared = Shared::keeping(64 << 20);
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let direct = [Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[0]))).await?, Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[1]))).await?];
    let kept = |node: &TestServer, name: &str| node.dir.path().join(format!("{name}--asleep.db")).exists();
    direct[0].admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(events()).await?;
    shop.insert(Insert::into("events").set("id", 1)).await?;

    // Let go and kept; woken where it was, by the router's choice, as
    // the same history, with nothing read from the archive.
    direct[0].admin().detach("shop").await?;
    assert!(kept(&nodes[0], "shop") && !has_files(&nodes[0], "shop"));
    let asleep = catalog.read("shop").unwrap().unwrap();
    assert_eq!(asleep.last, at(&nodes[0]));
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(ids(&shop).await?, BTreeSet::from([1]));
    let awake = catalog.read("shop").unwrap().unwrap();
    assert_eq!((awake.node.as_str(), awake.history.as_str()), (at(&nodes[0]).as_str(), asleep.history.as_str()), "it carries on where it was, as what it was");
    assert!(!kept(&nodes[0], "shop") && has_files(&nodes[0], "shop"));
    shop.insert(Insert::into("events").set("id", 2)).await?;
    // And again, and it is in its archive whole each time.
    for id in 3..=6 {
        direct[0].admin().detach("shop").await?;
        Client::connect_url(&url(&router, "shop")).await?.insert(Insert::into("events").set("id", id)).await?;
    }
    direct[0].admin().check().await?;
    assert!(direct[0].admin().archive("shop", false).await?.contains("whole"));

    // Let go, and taken up by the other server, which has no file of it
    // and reads the archive: every row is there.
    direct[0].admin().detach("shop").await?;
    direct[1].admin().attach("shop", false).await?;
    assert!(kept(&nodes[0], "shop"), "the first server does not know yet");
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(ids(&shop).await?, (1..=6).collect());
    shop.insert(Insert::into("events").set("id", 7)).await?;
    // Let go there, and asked for at the first again: the file it kept
    // is from before the other server's commit, and is not the database.
    direct[1].admin().detach("shop").await?;
    direct[0].admin().attach("shop", false).await?;
    assert_eq!(ids(&Client::connect_url(&url(&router, "shop")).await?).await?, (1..=7).collect(), "the commit made elsewhere is there");
    assert!(!kept(&nodes[0], "shop"));

    // A kept file does not outlive its database: dropped, and made
    // again under the name, the new one has nothing of the old.
    direct[0].admin().detach("shop").await?;
    assert!(kept(&nodes[0], "shop"));
    direct[1].admin().drop_database("shop").await?;
    direct[1].admin().create_database("shop", PASSWORD).await?;
    direct[1].admin().detach("shop").await?;
    direct[0].admin().attach("shop", false).await?;
    assert!(Client::connect_url(&url(&router, "shop")).await?.describe().await?.is_empty());

    // No more is kept than the server was told to keep: the oldest go.
    let body = "x".repeat(4000);
    for name in ["big-a", "big-b", "big-c"] {
        direct[0].admin().create_database(name, PASSWORD).await?;
        let db = Client::connect_url(&nodes[0].url(name)).await?;
        db.create_table(events()).await?;
        for chunk in 0..25 {
            let mut insert = Insert::into("events").columns(["id", "body"]);
            for n in 0..250 {
                insert = insert.values([Value::Int(chunk * 250 + n), Value::Text(body.clone())]);
            }
            db.insert(insert).await?;
        }
        direct[0].admin().detach(name).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(kept(&nodes[0], "big-c"), "the last let go is kept");
    assert!(!kept(&nodes[0], "big-a"), "about 25 MB each, and 64 kept");
    for name in ["big-a", "big-b", "big-c"] {
        assert_eq!(Client::connect_url(&url(&router, name)).await?.query(Query::table("events").whole().select("n", count())).await?.one()?.get::<i64>("n")?, 6250, "{name}");
    }
    Ok(())
}

/// Whether `password` is answered for `database`, or for its role
/// `role`, by a server of the cluster that has the database or takes it
/// up.
async fn admitted(router: &Router, database: &str, role: &str, password: &str) -> bool {
    let role = if role.is_empty() { String::new() } else { format!("?role={role}") };
    match again(true, || async { Client::connect_url(&format!("database://{database}:{password}@{}{role}", router.addr())).await?.ping().await }).await {
        Ok(()) => true,
        Err(e) => {
            assert_eq!(e.code, ErrorCode::AccessDenied, "{e:?}");
            false
        }
    }
}

// R-O18, R-A4. A password changed as the database is let go, its own, a
// role's, or the one it is restored with: once the change is answered,
// the one from before opens it nowhere, and the new one does.
#[tokio::test(flavor = "multi_thread")]
async fn a_password_changed_as_its_database_is_let_go_is_the_one_that_opens_it() -> DbResult<()> {
    let shared = Shared::new();
    let node = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    let direct = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&node))).await?;
    direct.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.roles().create("reporting", "role-0").await?;
    drop(shop);
    let mut dumped = Vec::new();
    direct.admin().dump(&["shop"], &mut dumped).await?;
    let (mut owner, mut role) = (PASSWORD.to_string(), "role-0".to_string());
    for round in 1..=60 {
        direct.admin().attach("shop", false).await?;
        let (owner_next, role_next) = (format!("owner-{round}"), format!("role-{round}"));
        // Let go of a little later in each round, and so at another
        // point of the change.
        let leaving = tokio::spawn({
            let direct = direct.clone();
            async move {
                tokio::time::sleep(Duration::from_micros(150 * (round % 20))).await;
                direct.admin().detach("shop").await
            }
        });
        let before = match round % 3 {
            0 => {
                direct.admin().set_password("shop", &owner_next).await?;
                (String::new(), std::mem::replace(&mut owner, owner_next))
            }
            1 => {
                // Refused with nothing changed, if the database went first.
                match async { Client::connect_url(&format!("database://shop:{owner}@{}", at(&node))).await?.roles().set_password("reporting", &role_next).await }.await {
                    Ok(()) => ("reporting".to_string(), std::mem::replace(&mut role, role_next)),
                    Err(e) => {
                        assert!(matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection), "{e:?}");
                        leaving.await.unwrap()?;
                        // Whether it was made is not known.
                        again(false, || async { Client::connect_url(&format!("database://shop:{owner}@{}", router.addr())).await?.roles().set_password("reporting", &role_next).await }).await?;
                        role = role_next;
                        continue;
                    }
                }
            }
            _ => {
                // Refused, if the database went first: the cluster has one.
                let restored = direct.admin().restore(&mut dumped.as_slice(), true).await;
                let left = leaving.await.unwrap();
                match restored {
                    Ok(()) => (owner, role) = (PASSWORD.to_string(), "role-0".to_string()),
                    Err(e) => assert_eq!(e.code, ErrorCode::AlreadyExists, "{e:?}"),
                }
                // Or gone with the restore, for as long as it took its place.
                if let Err(e) = left {
                    assert!(matches!(e.code, ErrorCode::NotFound | ErrorCode::Unavailable), "{e:?}");
                }
                assert!(admitted(&router, "shop", "", &owner).await, "round {round}: the password it was restored with");
                assert!(admitted(&router, "shop", "reporting", &role).await, "round {round}: the role as it was restored");
                continue;
            }
        };
        leaving.await.unwrap()?;
        assert!(catalog.read("shop").unwrap().unwrap().node.is_empty());
        assert!(!admitted(&router, "shop", &before.0, &before.1).await, "round {round}: {before:?} opens it still");
        assert!(admitted(&router, "shop", "", &owner).await, "round {round}: its own password");
        assert!(admitted(&router, "shop", "reporting", &role).await, "round {round}: the role's password");
    }
    Ok(())
}

// R-O21, R-A4. A sharded database is given another password as its
// shards are split: every shard there is then has that one, those the
// splits made meanwhile among them.
#[tokio::test(flavor = "multi_thread")]
async fn shards_made_as_a_sharded_database_is_given_another_password_have_that_one() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    for round in 0..4u64 {
        let name = format!("shop{round}");
        administrator.admin().create_sharded_database(&name, PASSWORD, 1).await?;
        let splitting = tokio::spawn({
            let (administrator, name) = (administrator.clone(), name.clone());
            async move { administrator.admin().shard_database(&name, 8, &[]).await }
        });
        tokio::time::sleep(Duration::from_millis(40 * round)).await;
        // Again where a shard went meanwhile; and so is the split, whose
        // database's record was written while it was made.
        again(false, || async { administrator.admin().set_password(&name, "another-password").await }).await?;
        if let Err(e) = splitting.await.unwrap() {
            assert_eq!(e.code, ErrorCode::Unavailable, "{e:?}");
            again(false, || async { administrator.admin().shard_database(&name, 8, &[]).await }).await?;
        }
        assert_eq!(catalog.read(&name).unwrap().unwrap().shards.len(), 8);
        for part in (0..8).map(|n| format!("{name}--{n}")).chain([format!("{name}--order"), name.clone()]) {
            assert!(!admitted(&router, &part, "", PASSWORD).await, "{part} opens with the password from before");
            assert!(admitted(&router, &part, "", "another-password").await, "{part}");
        }
    }
    Ok(())
}

// R-O16: databases go to the server with the fewest, and each is on one.
#[tokio::test(flavor = "multi_thread")]
async fn databases_are_spread_over_the_servers() -> DbResult<()> {
    let shared = Shared::new();
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let names = ["a", "b", "c", "d", "e", "f"];
    for name in names {
        admin(&router).await.admin().create_database(name, PASSWORD).await?;
        // Let go, so that where it wakes is the router's to say.
        let holder = catalog.read(name).unwrap().unwrap().node;
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{holder}")).await?.admin().detach(name).await?;
    }
    for name in names {
        let db = Client::connect_url(&url(&router, name)).await?;
        db.create_table(events()).await?;
    }
    let held: Vec<usize> = nodes.iter().map(|node| names.iter().filter(|name| has_files(node, name)).count()).collect();
    assert_eq!(held, [2, 2, 2]);
    // The same name twice, from two servers at once: one of them makes it.
    let (one, other) = (Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[0]))).await?, Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[1]))).await?);
    for round in 0..10 {
        let name = format!("twice-{round}");
        let (first, second) = (one.admin(), other.admin());
        let (a, b) = tokio::join!(first.create_database(&name, PASSWORD), second.create_database(&name, PASSWORD));
        assert!(a.is_ok() != b.is_ok(), "{a:?} {b:?}");
        assert_eq!(a.err().or(b.err()).map(|e| e.code), Some(ErrorCode::AlreadyExists));
        assert_eq!(nodes.iter().filter(|node| has_files(node, &name)).count(), 1);
    }
    // And a database in the archive, asked for at two servers at once,
    // is restored on one: the other says where it is.
    for round in 0..10 {
        let name = format!("twice-{round}");
        let holder = catalog.read(&name).unwrap().unwrap().node;
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{holder}")).await?.admin().detach(&name).await?;
        let (first, second) = (nodes[0].url(&name), nodes[1].url(&name));
        let (a, b) = tokio::join!(Client::connect_url(&first), Client::connect_url(&second));
        assert!(a.is_ok() != b.is_ok(), "one server has it");
        assert_eq!(a.err().or(b.err()).map(|e| e.code), Some(ErrorCode::Unavailable));
        assert_eq!(nodes.iter().filter(|node| has_files(node, &name)).count(), 1);
    }
    Ok(())
}

// R-O18: a server that stops lets its databases go, and the others take
// them up: clients carry on by themselves, and nothing acknowledged is
// lost on the way.
#[tokio::test(flavor = "multi_thread")]
async fn clients_carry_on_through_a_server_that_stops() -> DbResult<()> {
    let shared = Shared::new();
    let mut nodes = [Some(shared.node(Duration::ZERO).await), Some(shared.node(Duration::ZERO).await)];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_database("shop", PASSWORD).await?;
    Client::connect_url(&url(&router, "shop")).await?.create_table(events()).await?;

    let stop = Arc::new(AtomicBool::new(false));
    let acknowledged = Arc::new(Mutex::new(BTreeSet::new()));
    let unknown = Arc::new(Mutex::new(BTreeSet::new()));
    let refusals = Arc::new(Mutex::new(BTreeSet::new()));
    let mut writers = Vec::new();
    for writer in 0..4i64 {
        let db = Client::connect_url(&url(&router, "shop")).await?;
        let (stop, acknowledged, unknown, refusals) = (stop.clone(), acknowledged.clone(), unknown.clone(), refusals.clone());
        writers.push(tokio::spawn(async move {
            let mut n = 0i64;
            while !stop.load(Ordering::Relaxed) {
                n += 1;
                let id = writer * 1_000_000 + n;
                let outcome = if n % 2 == 0 { db.insert(Insert::into("events").set("id", id)).await.map(|_| ()) } else { db.transaction(|tx| async move { tx.insert(Insert::into("events").set("id", id)).await.map(|_| ()) }).await };
                match outcome {
                    Ok(()) => {
                        acknowledged.lock().unwrap().insert(id);
                    }
                    Err(e) => {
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
    // Twice over: whichever server has it stops, and comes back empty.
    for _ in 0..2 {
        let before = count(&acknowledged);
        while count(&acknowledged) < before + 200 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let holder = catalog.read("shop").unwrap().unwrap().node;
        let which = nodes.iter().position(|node| node.as_ref().is_some_and(|node| at(node) == holder)).expect("a server has it");
        let stopped = nodes[which].take().unwrap();
        let port = stopped.port;
        let dir = stopped.restart_dir().await;
        assert!(!dir.path().join("shop.db").exists(), "a server that stopped has let its databases go");
        let before = count(&acknowledged);
        while count(&acknowledged) < before + 200 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_ne!(catalog.read("shop").unwrap().unwrap().node, holder);
        nodes[which] = Some(shared.node_on(dir, port, Duration::ZERO).await);
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.await.unwrap();
    }
    let (acknowledged, unknown) = (acknowledged.lock().unwrap().clone(), unknown.lock().unwrap().clone());
    let there = ids(&Client::connect_url(&url(&router, "shop")).await?).await?;
    assert!(there.is_superset(&acknowledged), "acknowledged and lost: {:?}", acknowledged.difference(&there).collect::<Vec<_>>());
    assert!(there.difference(&acknowledged).all(|id| unknown.contains(id)), "there and never acknowledged: {:?}", there.difference(&acknowledged).collect::<Vec<_>>());
    let refusals = refusals.lock().unwrap().clone();
    assert!(refusals.iter().all(|code| ["Unavailable", "Connection"].contains(&code.as_str())), "{refusals:?}");
    Ok(())
}

// R-O16: what an administrator does to one server it does in a cluster,
// through the router or on any server, wherever the database is.
#[tokio::test(flavor = "multi_thread")]
async fn a_cluster_is_administered_as_one_server_is() -> DbResult<()> {
    let shared = Shared::new();
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let admin = admin(&router).await;
    admin.admin().create_database("shop", PASSWORD).await?;
    admin.admin().create_database_if_not_exists("shop", "ignored").await?;
    assert_eq!(admin.admin().create_database("shop", PASSWORD).await.unwrap_err().code, ErrorCode::AlreadyExists);
    let direct = [Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[0]))).await?, Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[1]))).await?];
    for server in &direct {
        assert_eq!(server.admin().list_databases().await?, ["shop"]);
        assert_eq!(server.admin().create_database("shop", PASSWORD).await.unwrap_err().code, ErrorCode::AlreadyExists);
    }
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(events()).await?;
    shop.insert(Insert::into("events").set("id", 1)).await?;
    let holder = nodes.iter().position(|node| has_files(node, "shop")).unwrap();

    // A role made, and its password changed, while a server has the
    // database: the server that does not have it knows the role by the
    // cluster's record, and sends it on as it does the database's owner.
    shop.roles().create("reporting", "first-password").await?;
    shop.roles().set_password("reporting", "role-password").await?;
    assert_eq!(catalog.read("shop").unwrap().unwrap().roles.len(), 1);
    let elsewhere = at(&nodes[1 - holder]);
    for (password, role, code) in [(PASSWORD, "", ErrorCode::Unavailable), ("role-password", "?role=reporting", ErrorCode::Unavailable), ("first-password", "?role=reporting", ErrorCode::AccessDenied), ("role-password", "?role=nobody", ErrorCode::AccessDenied)] {
        let refused = Client::connect_url(&format!("database://shop:{password}@{elsewhere}{role}")).await;
        assert_eq!(refused.err().map(|e| e.code), Some(code), "{password:?} {role:?}");
    }
    // Roles made by many at once are all in the record: each change
    // is noted after the others it did not see.
    let makers: Vec<_> = (0..8).map(|n| {
        let url = url(&router, "shop");
        tokio::spawn(async move {
            let db = Client::connect_url(&url).await?;
            for m in 0..3 {
                db.roles().create(&format!("many_{n}_{m}"), "role-password").await?;
            }
            for m in 0..3 {
                db.roles().drop(&format!("many_{n}_{m}")).await?;
            }
            db.roles().create(&format!("left_{n}"), "role-password").await
        })
    }).collect();
    for maker in makers {
        maker.await.unwrap()?;
    }
    let mut noted: Vec<String> = catalog.read("shop").unwrap().unwrap().roles.into_iter().map(|(role, _)| role).collect();
    noted.sort();
    assert_eq!(noted, (0..8).map(|n| format!("left_{n}")).chain(std::iter::once("reporting".to_string())).collect::<Vec<_>>());
    for n in 0..8 {
        shop.roles().drop(&format!("left_{n}")).await?;
    }
    // Nor does a changed password of the database forget them.
    direct[holder].admin().set_password("shop", "between").await?;
    direct[holder].admin().set_password("shop", PASSWORD).await?;
    assert_eq!(catalog.read("shop").unwrap().unwrap().roles.len(), 1);
    shop.roles().drop("reporting").await?;
    assert!(catalog.read("shop").unwrap().unwrap().roles.is_empty());
    let shop = Client::connect_url(&url(&router, "shop")).await?;

    // Let go by hand, and asked for by hand on the other server.
    assert_eq!(direct[1 - holder].admin().detach("shop").await.unwrap_err().code, ErrorCode::NotFound);
    direct[holder].admin().detach("shop").await?;
    assert_eq!(shop.query(Query::table("events").whole()).await.unwrap_err().code, ErrorCode::Connection, "its connections were closed");
    // A password changed while no server has it.
    direct[0].admin().set_password("shop", "another").await?;
    direct[1 - holder].admin().attach("shop", false).await?;
    direct[1 - holder].admin().attach("shop", false).await?;
    assert!(has_files(&nodes[1 - holder], "shop") && !has_files(&nodes[holder], "shop"));
    // The server that does not have it says who does, and takes it only by force.
    assert_eq!(direct[holder].admin().attach("shop", false).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(shop.query(Query::table("events").whole()).await.err().map(|e| e.code), Some(ErrorCode::AccessDenied), "its password was changed");
    let shop = Client::connect_url(&format!("database://shop:another@{}", router.addr())).await?;
    assert_eq!(ids(&shop).await?, BTreeSet::from([1]));
    // And a password changed while one has it stays with it when it goes.
    admin.admin().set_password("shop", PASSWORD).await.or(direct[1 - holder].admin().set_password("shop", PASSWORD).await)?;
    direct[1 - holder].admin().detach("shop").await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(ids(&shop).await?, BTreeSet::from([1]));

    // A dump restored on a server enters its databases in the catalog,
    // and a name the cluster has is not taken twice.
    let standalone = TestServer::start().await;
    let other = standalone.client("blog").await;
    other.create_table(events()).await?;
    other.insert(Insert::into("events").set("id", 7)).await?;
    let mut dump = Vec::new();
    standalone.admin().await.admin().dump(&["blog"], &mut dump).await?;
    direct[0].admin().restore(&mut dump.as_slice(), false).await?;
    assert!(catalog.read("blog").unwrap().is_some_and(|now| now.node == at(&nodes[0]) && now.loaded));
    assert_eq!(ids(&Client::connect_url(&url(&router, "blog")).await?).await?, BTreeSet::from([7]));
    assert_eq!(direct[1].admin().restore(&mut dump.as_slice(), false).await.unwrap_err().code, ErrorCode::AlreadyExists);
    assert!(!has_files(&nodes[1], "blog"));
    // So a database is brought into a cluster from a server on its own.
    standalone.client("wiki").await.create_table(events()).await?;
    move_database(&standalone.admin().await, &direct[1], "wiki").await?;
    assert_eq!(admin.admin().list_databases().await?, ["blog", "shop", "wiki"]);
    Client::connect_url(&url(&router, "wiki")).await?.insert(Insert::into("events").set("id", 1)).await?;

    // Dropped where it is, on a server or in the archive, the name is free.
    let holder = catalog.read("blog").unwrap().unwrap().node;
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{holder}")).await?.admin().detach("blog").await?;
    direct[1].admin().drop_database("blog").await?;
    assert_eq!(direct[1].admin().drop_database("blog").await.unwrap_err().code, ErrorCode::NotFound);
    direct[1].admin().drop_database_if_exists("blog").await?;
    assert_eq!(Client::connect_url(&url(&router, "blog")).await.err().map(|e| e.code), Some(ErrorCode::AccessDenied));
    direct[1].admin().drop_database("wiki").await?;
    assert_eq!(admin.admin().list_databases().await?, ["shop"]);
    admin.admin().create_database("blog", PASSWORD).await?;
    assert!(Client::connect_url(&url(&router, "blog")).await?.describe().await?.is_empty(), "a new database, with nothing of the old");
    Ok(())
}

/// A server of the cluster as a process of its own, to be killed.
struct Process {
    child: Child,
}

impl Process {
    async fn start(shared: &Shared, dir: &Path, port: u16) -> Process {
        Process::serving(shared, dir, port, Command::new(env!("CARGO_BIN_EXE_database"))).await
    }

    /// A server of the cluster with room for 4 GB of pages, held to one
    /// core where `core` says which.
    async fn pinned(shared: &Shared, dir: &Path, port: u16, core: Option<usize>) -> Process {
        let mut command = match core {
            Some(core) => {
                let mut command = Command::new("taskset");
                command.arg("-c").arg(core.to_string()).arg(env!("CARGO_BIN_EXE_database"));
                command
            }
            None => Command::new(env!("CARGO_BIN_EXE_database")),
        };
        command.env("DATABASE_CACHE_MB", "4096");
        Process::serving(shared, dir, port, command).await
    }

    /// A server of the cluster with these settings beside the others.
    async fn with(shared: &Shared, dir: &Path, port: u16, settings: &[(&str, &str)]) -> Process {
        let mut command = Command::new(env!("CARGO_BIN_EXE_database"));
        command.envs(settings.iter().copied());
        Process::serving(shared, dir, port, command).await
    }

    async fn serving(shared: &Shared, dir: &Path, port: u16, mut command: Command) -> Process {
        if let Some(objects) = shared.objects() {
            command.env("DATABASE_OBJECTS_ENDPOINT", objects.endpoint.unwrap_or_default()).env("AWS_REGION", objects.region).env("AWS_ACCESS_KEY_ID", objects.access_key).env("AWS_SECRET_ACCESS_KEY", objects.secret_key);
        }
        let child = command
            .arg("serve")
            .env("DATABASE_DATA", dir)
            .env("DATABASE_LISTEN", format!("127.0.0.1:{port}"))
            .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
            .env("DATABASE_ARCHIVE", shared.archive())
            .env("DATABASE_CLUSTER", shared.cluster())
            .env("DATABASE_NODE", format!("127.0.0.1:{port}"))
            .env("DATABASE_IDLE_SECONDS", "0")
            .env("DATABASE_BALANCE_SECONDS", shared.balance.as_secs().to_string())
            .env_remove("DATABASE_SOCKET")
            .env_remove("DATABASE_TLS_CERT")
            .env_remove("DATABASE_TLS_KEY")
            .stderr(Process::log_of(port))
            .spawn()
            .expect("the server binary starts");
        Process::up(Process { child }, port).await
    }

    /// What the system says of the server's memory, in bytes, where it
    /// says it.
    fn memory(&self, what: &str) -> Option<u64> {
        let status = std::fs::read_to_string(format!("/proc/{}/status", self.child.id())).ok()?;
        status.lines().find_map(|line| line.strip_prefix(what)?.trim().strip_suffix(" kB")?.trim().parse::<u64>().ok()).map(|kilobytes| kilobytes << 10)
    }

    /// The memory the server has now, from which on its `peak` counts.
    fn from_here(&self) -> Option<u64> {
        std::fs::write(format!("/proc/{}/clear_refs", self.child.id()), "5").ok()?;
        self.memory("VmRSS:")
    }

    /// The most memory the server has had since `from_here`.
    fn peak(&self) -> Option<u64> {
        self.memory("VmHWM:")
    }

    /// A server on its own, on `dir`: no cluster and no archive.
    async fn alone(dir: &Path, port: u16) -> Process {
        let child = Command::new(env!("CARGO_BIN_EXE_database"))
            .arg("serve")
            .env("DATABASE_DATA", dir)
            .env("DATABASE_LISTEN", format!("127.0.0.1:{port}"))
            .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
            .env_remove("DATABASE_ARCHIVE")
            .env_remove("DATABASE_CLUSTER")
            .env_remove("DATABASE_SOCKET")
            .env_remove("DATABASE_TLS_CERT")
            .env_remove("DATABASE_TLS_KEY")
            .stderr(Process::log_of(port))
            .spawn()
            .expect("the server binary starts");
        Process::up(Process { child }, port).await
    }

    async fn up(mut process: Process, port: u16) -> Process {
        for _ in 0..400 {
            if Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}?connect_timeout=1")).await.is_ok() {
                return process;
            }
            // Ended: what it said is why.
            if let Ok(Some(status)) = process.child.try_wait() {
                let mut said = String::new();
                if let Some(mut stderr) = process.child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
                }
                panic!("the server did not come up: it ended ({status}), saying: {said}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the server did not come up");
    }

    /// Kills it, and returns what it had logged.
    fn kill(mut self) -> String {
        self.child.kill().unwrap();
        let mut said = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
        }
        self.child.wait().unwrap();
        said
    }

    /// Holds it still (`STOP`), or lets it go on (`CONT`): a server
    /// that is not dead, and for a while does nothing.
    fn signal(&self, signal: &str) {
        Command::new("kill").args([format!("-{signal}"), self.child.id().to_string()]).status().unwrap();
    }

    /// Where what it logs is written, for whoever looks into a test.
    fn log_of(port: u16) -> Stdio {
        match std::env::var_os("CLUSTER_SERVER_LOGS") {
            Some(dir) => Stdio::from(std::fs::OpenOptions::new().create(true).append(true).open(Path::new(&dir).join(format!("{port}.log"))).expect("a log file")),
            None => Stdio::piped(),
        }
    }

    /// Stops it in good order and returns what it logged.
    fn stop(mut self) -> String {
        Command::new("kill").args(["-TERM", &self.child.id().to_string()]).status().unwrap();
        let mut said = String::new();
        if let Some(mut stderr) = self.child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut stderr, &mut said);
        }
        self.child.wait().unwrap();
        said
    }
}

impl Drop for Process {
    /// A test that fails leaves no server behind it.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A server on its own with a database of `megabytes` megabytes, written
/// to all the while by a client that reaches the server itself, is
/// stopped and started again on the same directory as a server of a
/// cluster; with `killed`, it is killed a moment after it starts so,
/// and started again. It is then stopped, and another server of the
/// cluster, which has none of its files, is asked for the database.
/// Returns the longest the writer went without an answer, once every
/// write it was answered for is found on that other server.
async fn joined(megabytes: i64, killed: bool) -> DbResult<Duration> {
    use std::time::Instant;
    let shared = Shared::new();
    let (dir, port) = (TempDir::new(), free_port());
    let alone = Process::alone(dir.path(), port).await;
    let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{port}?connect_timeout=1");
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}")).await?.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&direct("shop")).await?;
    shop.create_table(events()).await?;
    let body = "x".repeat(1000);
    let mut id = 0i64;
    while id < megabytes * 1000 {
        let mut insert = Insert::into("events").columns(["id", "body"]);
        for _ in 0..500.min(megabytes * 1000 - id) {
            id += 1;
            insert = insert.values([Value::Int(id), Value::Text(body.clone())]);
        }
        shop.insert(insert).await?;
    }
    // A writer that knows only the server's address, as an application
    // did before there was a cluster, and when each write was answered.
    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(Mutex::new(vec![(id, Instant::now())]));
    let writing = {
        let (stop, answered, url) = (stop.clone(), answered.clone(), direct("shop"));
        tokio::spawn(async move {
            let shop = Client::connect_url(&url).await.unwrap();
            let mut id = 10_000_000i64;
            while !stop.load(Ordering::Relaxed) {
                id += 1;
                match shop.insert(Insert::into("events").set("id", id)).await {
                    Ok(_) => answered.lock().unwrap().push((id, Instant::now())),
                    // Not answered: it may be there or not.
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let said = alone.stop();
    assert!(!said.contains("panicked"), "{said}");
    let mut joined = Process::start(&shared, dir.path(), port).await;
    if killed {
        // In the middle of handing the archive what it has.
        tokio::time::sleep(Duration::from_millis(100)).await;
        joined.kill();
        joined = Process::start(&shared, dir.path(), port).await;
    }
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    stop.store(true, Ordering::Relaxed);
    writing.await.unwrap();
    let record = shared.catalog().read("shop").unwrap().expect("the cluster's record of the database the server had");
    assert_eq!((record.node.as_str(), record.loaded), (format!("127.0.0.1:{port}").as_str(), true));
    // Stopped, it hands the archive all of it, and another server that
    // has none of its files is given it when it is asked for.
    let said = joined.stop();
    assert!(!said.contains("panicked"), "{said}");
    let (other, other_port) = (TempDir::new(), free_port());
    let _other = Process::start(&shared, other.path(), other_port).await;
    let router = shared.router().await;
    let there = ids(&Client::connect_url(&url(&router, "shop")).await?).await?;
    assert_eq!(shared.catalog().read("shop").unwrap().unwrap().node, format!("127.0.0.1:{other_port}"));
    let answered = answered.lock().unwrap().clone();
    let lost: Vec<i64> = answered.iter().map(|(id, _)| *id).filter(|id| *id > 0 && !there.contains(id)).collect();
    assert!(lost.is_empty(), "answered and not there: {lost:?}");
    assert!((1..=megabytes * 1000).all(|id| there.contains(&id)), "a row loaded before is missing");
    Ok(answered.windows(2).map(|pair| pair[1].1 - pair[0].1).max().unwrap_or_default())
}

// R-O28: a server on its own joins a cluster with its directory as it
// is, also when it is killed as it begins to hand the archive what it
// has: what it answered is there, and the database is one of the
// cluster's, which another server takes up from the archive.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_on_its_own_joins_a_cluster_with_its_directory_as_it_is() -> DbResult<()> {
    for killed in [false, true] {
        let gap = joined(2, killed).await?;
        assert!(gap < Duration::from_secs(10), "the writer went {gap:?} without an answer");
    }
    Ok(())
}

/// Not a test: how long a server on its own that joins a cluster answers
/// no write, by the size of its database. `docs/PERFORMANCE.md`, "A
/// server on its own joins a cluster", has a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_joining_a_cluster_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_joining_a_cluster_costs() -> DbResult<()> {
    let sizes: Vec<i64> = std::env::var("CLUSTER_SIZES_MB").ok().map(|list| list.split(',').filter_map(|n| n.parse().ok()).collect()).unwrap_or_else(|| vec![10, 1000]);
    for megabytes in sizes {
        for killed in [false, true] {
            let mut gaps = Vec::new();
            for _ in 0..3 {
                gaps.push(joined(megabytes, killed).await?);
            }
            gaps.sort();
            println!("{megabytes} MB{}: no write answered for {:?} (of 3: {:?} to {:?})", if killed { ", killed as it begins and started again" } else { "" }, gaps[1], gaps[0], gaps[2]);
        }
    }
    Ok(())
}

// R-O18: a server that stops is not listed afterwards, whatever it was
// saying of itself as it stopped: a router would otherwise give
// databases to a server that is not there, for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_stops_takes_itself_off_the_list() -> DbResult<()> {
    let shared = Shared::new();
    let catalog = shared.catalog();
    // In a store, what a server says of itself takes its time to write.
    #[cfg(feature = "objects")]
    if let Some(faults) = &shared.store.faults {
        faults.slow_nodes.store(200, Ordering::Relaxed);
    }
    for _ in 0..3 {
        let node = shared.node(Duration::ZERO).await;
        assert_eq!(catalog.nodes().unwrap(), [at(&node)]);
        let direct = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&node))).await?;
        direct.admin().create_database_if_not_exists("shop", PASSWORD).await?;
        direct.admin().attach("shop", false).await?;
        // Let go a moment before it stops: the count it then writes is
        // still on its way when it takes itself off.
        direct.admin().detach("shop").await?;
        drop(direct);
        node.stop().await;
        assert_eq!(catalog.nodes().unwrap(), Vec::<String>::new());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(catalog.nodes().unwrap(), Vec::<String>::new(), "nor is it written back afterwards");
    }
    Ok(())
}

// R-O19: a server that is killed keeps its databases, and has them when
// it is back; nothing takes them from it but an administrator who says
// so, and then what it had is set aside whole, not served and not lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_killed_server_keeps_its_databases_until_they_are_taken_by_force() -> DbResult<()> {
    let shared = Shared::new();
    let (dir, port) = (TempDir::new(), free_port());
    let first = Process::start(&shared, dir.path(), port).await;
    let second = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}")).await?.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(events()).await?;
    for id in 1..=10 {
        shop.insert(Insert::into("events").set("id", id)).await?;
    }
    first.kill();
    // Nobody answers for it, and nobody else takes it: its last commits
    // are on that server's disk and nowhere else.
    let refused = shop.query(Query::table("events").whole()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Connection);
    let refused = Client::connect_url(&url(&router, "shop")).await.err().expect("no server answers for it");
    assert!(refused.code == ErrorCode::Unavailable && refused.message.contains("does not answer"), "{refused:?}");
    assert!(!has_files(&second, "shop"));
    assert_eq!(catalog.read("shop").unwrap().unwrap().node, format!("127.0.0.1:{port}"));

    // Back on its directory, it has every commit, and the client carries on.
    let first = Process::start(&shared, dir.path(), port).await;
    assert_eq!(ids(&shop).await?, (1..=10).collect());

    // What the archive has of it, then more, which only the server has.
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}")).await?.admin().checkpoint().await?;
    for id in 11..=15 {
        shop.insert(Insert::into("events").set("id", id)).await?;
    }
    first.kill();
    let other = second.admin().await;
    assert_eq!(other.admin().attach("shop", false).await.unwrap_err().code, ErrorCode::Unavailable);
    other.admin().attach("shop", true).await?;
    // The cluster goes on from what the archive had.
    let taken = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(ids(&taken).await?, (1..=10).collect());
    taken.insert(Insert::into("events").set("id", 100)).await?;

    // The first server, back: its copy is not served, and is not gone.
    let first = Process::start(&shared, dir.path(), port).await;
    assert!(!dir.path().join("shop.db").exists());
    assert_eq!(catalog.read("shop").unwrap().unwrap().node, at(&second));
    assert_eq!(ids(&Client::connect_url(&url(&router, "shop")).await?).await?.len(), 11);
    let logged = first.stop();
    let aside = logged.lines().find(|line| line.contains("is not served")).unwrap_or_else(|| panic!("the server said nothing of the copy it set aside: {logged}"));
    let history = aside.split("in the archive as ").nth(1).and_then(|rest| rest.split(',').next()).expect("the line names the history");
    other.admin().recover(history, Moment::End, "shop_aside", false, PASSWORD).await?;
    assert_eq!(ids(&Client::connect_url(&url(&router, "shop_aside")).await?).await?, (1..=15).collect(), "every commit the killed server had made");
    Ok(())
}

/// Not a test: what the cluster costs, on this machine, with commits
/// synced to disk. `docs/PERFORMANCE.md`, "What a cluster costs", has
/// a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_a_cluster_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_a_cluster_costs() -> DbResult<()> {
    use std::time::Instant;
    fn median(mut samples: Vec<f64>) -> (f64, f64, f64) {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (samples[samples.len() / 2], samples[0], samples[samples.len() - 1])
    }
    let ms = |from: Instant| from.elapsed().as_secs_f64() * 1000.0;
    let show = |what: &str, samples: Vec<f64>| {
        let n = samples.len();
        let (middle, least, most) = median(samples);
        println!("{what}: {middle:.1} ms (of {n}: {least:.1} to {most:.1})");
    };
    let warm: u64 = std::env::var("CLUSTER_WARM_MB").ok().and_then(|mb| mb.parse().ok()).unwrap_or(0);
    println!("servers keep {warm} MB of what they let go");
    // CLUSTER_PAGES_MB: how much of its databases' pages a server keeps
    // on its volume (`DATABASE_PAGES_MB`). Unset: all of them.
    let pages: u64 = std::env::var("CLUSTER_PAGES_MB").ok().and_then(|mb| mb.parse().ok()).unwrap_or(0);
    if pages > 0 {
        println!("servers keep {pages} MB of their databases' pages");
    }
    // CLUSTER_STORE_MS: how long each request of the stand-in store
    // waits before it is answered while databases are let go and woken,
    // and what they hold is read, as one across a network does. Unset:
    // no wait.
    let latency = Duration::from_micros(std::env::var("CLUSTER_STORE_MS").ok().and_then(|ms| ms.parse::<f64>().ok()).map_or(0, |ms| (ms * 1000.0) as u64));
    if !latency.is_zero() {
        println!("each request of the store waits {latency:?} while databases are let go, woken and read");
    }
    let shared = Shared::new();
    let node = |port: u16| {
        let (archive, cluster, objects) = (shared.archive(), shared.cluster(), shared.objects());
        TestServer::start_with(TempDir::new(), move |config| {
            config.objects = objects;
            config.sync = true;
            config.listen = ([127, 0, 0, 1], port).into();
            config.archive = Some(archive);
            config.cluster = Some(ClusterConfig { idle: Duration::ZERO, warm: warm << 20, pages: pages << 20, ..ClusterConfig::new(cluster, &format!("127.0.0.1:{port}")) });
        })
    };
    let nodes = [node(free_port()).await, node(free_port()).await];
    // What a data file takes of its server's volume, where some of its
    // pages are holes: the blocks it has, not its length.
    let taken = |name: &str| -> f64 {
        use std::os::unix::fs::MetadataExt;
        nodes.iter().filter_map(|node| std::fs::metadata(node.dir.path().join(format!("{name}.db"))).ok()).map(|meta| meta.blocks() * 512).max().unwrap_or(0) as f64 / 1_048_576.0
    };
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    let holder_of = |name: &str| catalog.read(name).unwrap().unwrap().node;

    // A database made, and reached: by its first connection, and answered.
    let before = shared.asked();
    let mut made = Vec::new();
    for n in 0..20 {
        let name = format!("made-{n}");
        let from = Instant::now();
        administrator.admin().create_database(&name, PASSWORD).await?;
        Client::connect_url(&url(&router, &name)).await?.ping().await?;
        made.push(ms(from));
    }
    show("a database created, connected to and answered", made);
    if let (Some(before), Some(now)) = (before, shared.asked()) {
        println!("  requests of the store: {:.1} each", (now - before) as f64 / 20.0);
    }

    // A request through the router, and to the server itself.
    administrator.admin().create_database("hop", PASSWORD).await?;
    let through = Client::connect_url(&url(&router, "hop")).await?;
    through.create_table(events()).await?;
    through.insert(Insert::into("events").set("id", 1)).await?;
    let direct = Client::connect_url(&format!("database://hop:{PASSWORD}@{}", holder_of("hop"))).await?;
    for (what, db) in [("to the server", &direct), ("through the router", &through), ("to the server", &direct), ("through the router", &through)] {
        let from = Instant::now();
        for _ in 0..20_000 {
            db.get("events", [1]).await?;
        }
        println!("a row by its key, {what}: {:.1} µs each", from.elapsed().as_secs_f64() * 1e6 / 20_000.0);
    }

    // A database of each size: let go, and woken by a connection that
    // reads one row. Rows of a kilobyte.
    let sizes: Vec<i64> = std::env::var("CLUSTER_SIZES_MB").ok().map(|list| list.split(',').filter_map(|n| n.parse().ok()).collect()).unwrap_or_else(|| vec![1, 10, 100]);
    for megabytes in sizes {
        let name = format!("size-{megabytes}");
        administrator.admin().create_database(&name, PASSWORD).await?;
        let db = Client::connect_url(&url(&router, &name)).await?;
        db.create_table(events()).await?;
        let body = "x".repeat(1000);
        let rows = megabytes * 1000;
        let mut id = 0;
        while id < rows {
            let mut insert = Insert::into("events").columns(["id", "body"]);
            for _ in 0..500.min(rows - id) {
                id += 1;
                insert = insert.values([Value::Int(id), Value::Text(body.clone())]);
            }
            db.insert(insert).await?;
        }
        drop(db);
        shared.slow_store(latency);
        let (mut let_go, mut woken, mut again) = (Vec::new(), Vec::new(), Vec::new());
        let (mut to_let_go, mut to_wake, mut to_connect) = (0, 0, 0);
        for _ in 0..5 {
            let before = shared.asked().unwrap_or(0);
            let holder = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", holder_of(&name))).await?;
            let from = Instant::now();
            holder.admin().detach(&name).await?;
            let_go.push(ms(from));
            let gone = shared.asked().unwrap_or(0);
            if std::env::var_os("DATABASE_TEST_OBJECTS_TRACE").is_some() {
                eprintln!("woken from here");
            }
            let from = Instant::now();
            let db = Client::connect_url(&url(&router, &name)).await?;
            assert!(db.get("events", [rows]).await?.is_some());
            woken.push(ms(from));
            let awake = shared.asked().unwrap_or(0);
            // And once more, awake: what a connection costs by itself.
            let from = Instant::now();
            let db = Client::connect_url(&url(&router, &name)).await?;
            assert!(db.get("events", [rows]).await?.is_some());
            again.push(ms(from));
            to_let_go += gone - before;
            to_wake += awake - gone;
            to_connect += shared.asked().unwrap_or(0) - awake;
        }
        let on_disk = nodes.iter().filter_map(|node| std::fs::metadata(node.dir.path().join(format!("{name}.db"))).ok()).map(|meta| meta.len()).max().unwrap_or(0);
        println!("{megabytes} MB of rows ({:.0} MB data file):", on_disk as f64 / 1_048_576.0);
        show("  let go", let_go);
        show("  asleep: connected to and a row read", woken);
        show("  awake: connected to and a row read", again);
        // Rows all over it, by their keys: the first time each brings
        // its pages from the archive, the second they are here, if the
        // server may keep them.
        let db = Client::connect_url(&url(&router, &name)).await?;
        println!("  on the server's volume after waking: {:.0} MB", taken(&name));
        for what in ["the first time", "again"] {
            let mut seed = 0x9e37_79b9_7f4a_7c15u64;
            let from = Instant::now();
            for _ in 0..2000 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                assert!(db.get("events", [1 + (seed >> 33) as i64 % rows]).await?.is_some());
            }
            println!("  2,000 rows by their keys, all over it, {what}: {:.2} ms each; on the server's volume: {:.0} MB", ms(from) / 2000.0, taken(&name));
        }
        let from = Instant::now();
        let all = column::<i64>(&db.query(Query::table("events").planned().select("n", count())).await?, "n")[0];
        assert_eq!(all, rows);
        println!("  every row counted: {:.1} s; on the server's volume: {:.0} MB", from.elapsed().as_secs_f64(), taken(&name));
        shared.slow_store(Duration::ZERO);
        if shared.asked().is_some() {
            println!("  requests of the store: {} to let go, {} to wake, {} to connect awake", to_let_go / 5, to_wake / 5, to_connect / 5);
        }
    }
    Ok(())
}

/// Takes a dump as a client on a slow line does: nothing after its
/// first bytes, until it is told to go on.
struct SlowLine {
    taken: Vec<u8>,
    begun: Option<tokio::sync::oneshot::Sender<()>>,
    on: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
    going: bool,
}

impl tokio::io::AsyncWrite for SlowLine {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, bytes: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
        if let Some(begun) = self.begun.take() {
            let _ = begun.send(());
        }
        if !self.going {
            std::task::ready!(self.on.as_mut().poll(cx));
            self.going = true;
        }
        self.taken.extend_from_slice(bytes);
        std::task::Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

// R-O11, R-O17, R-O18. An administrator dumps a database that nobody
// else uses, over a slow line. It is not let go of as idle meanwhile.
// Let go of when that is asked for, it goes at once, and its file is not
// kept: it is taken up again and written over, and the dump holds the
// database as it was when the dump began.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_let_go_of_and_written_again_under_a_dump_is_dumped_as_it_was() -> DbResult<()> {
    const ROWS: i64 = 6000;
    let shared = Shared::keeping(256 << 20);
    let idle = Duration::from_millis(200);
    let node = shared.node(idle).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    let direct = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&node))).await?;
    let kept = |name: &str| node.dir.path().join(format!("{name}--asleep.db")).exists();
    direct.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    again(false, || shop.create_table(events())).await?;
    let filled = |first: i64| (first..first + 200).fold(Insert::into("events").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("a".repeat(4000))]));
    for first in (0..ROWS).step_by(200) {
        again(false, || shop.insert(filled(first))).await?;
    }
    // More than the sockets hold on the way, so that the server is still
    // reading when the client has the first of it.
    let (dumping, go_on) = loop {
        direct.admin().attach("shop", false).await?;
        let (begun, has_begun) = tokio::sync::oneshot::channel();
        let (go_on, going_on) = tokio::sync::oneshot::channel::<()>();
        let dumping = tokio::spawn({
            let direct = direct.clone();
            async move {
                let mut line = SlowLine { taken: Vec::new(), begun: Some(begun), on: Box::pin(async { drop(going_on.await) }), going: false };
                direct.admin().dump(&["shop"], &mut line).await.map(|_| line.taken)
            }
        });
        if has_begun.await.is_ok() {
            break (dumping, go_on);
        }
        // Idle since the last request to it, and gone before the dump
        // was asked for.
        assert_eq!(dumping.await.unwrap().unwrap_err().code, ErrorCode::NotFound);
    };

    // Another database, made since, comes and goes for being idle, twice.
    direct.admin().create_database("other", PASSWORD).await?;
    for _ in 0..2 {
        until("a database nobody reads to be let go", || catalog.read("other").unwrap().is_some_and(|now| now.node.is_empty())).await;
        direct.admin().attach("other", false).await?;
    }
    assert!(has_files(&node, "shop"), "the database was let go of as idle, under its dump");

    direct.admin().detach("shop").await?;
    assert!(!dumping.is_finished(), "the dump was waited for");
    assert!(!kept("shop") && !has_files(&node, "shop"));
    assert_eq!(catalog.read("shop").unwrap().unwrap().last, "", "no server is asked first for a file it has not kept");

    // Taken up by the same server, and written over, more than once.
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    for letter in ["b", "c", "d"] {
        again(false, || shop.update(Update::table("events").whole().set("body", letter.repeat(4000)))).await?;
        // Its own alone: `other` may be on its way out just now.
        again(false, || async { shop.admin().checkpoint().await }).await?;
    }
    go_on.send(()).unwrap();
    let dump = dumping.await.unwrap()?;
    let alone = TestServer::start().await;
    let administrator = alone.admin().await;
    administrator.admin().restore(&mut dump.as_slice(), false).await?;
    let restored = Client::connect_url(&alone.url("shop")).await?.query(Query::table("events").whole()).await?;
    assert_eq!(restored.len(), ROWS as usize);
    assert!(column::<String>(&restored, "body").iter().all(|body| body.len() == 4000 && body.bytes().all(|byte| byte == b'a')), "the dump holds what was written after it began");

    // Nobody reads it any more: it goes for being idle, and is kept.
    until("the database to be let go again", || catalog.read("shop").unwrap().is_some_and(|now| now.node.is_empty())).await;
    assert!(kept("shop"));
    Ok(())
}

// R-O27. A server that is asked far more than another gives it
// databases until the two are asked about as much, and none is given
// back: also where the other is slow to say what it answers once it
// has them. Every write that was answered is there afterwards,
// wherever its database was when it was made.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_asked_far_more_than_another_gives_it_databases() -> DbResult<()> {
    // Counted to the database, as fast as the servers answer: alone
    // among the tests that load the machine or are timed by it.
    let _measuring = LOAD.write().await;
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    let first = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    // Four databases, all on the one server there is, and each written
    // to all the while at one pace, about 80 rows a second, wherever it
    // is: a database a server has just taken up from a store answers
    // slower for a while, and so would be asked less, and its server
    // given more.
    let names = ["one", "two", "three", "four"];
    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(Mutex::new(Vec::new()));
    let mut writing = Vec::new();
    for name in names {
        administrator.admin().create_database(name, PASSWORD).await?;
        let db = Client::connect_url(&url(&router, name)).await?;
        db.create_table(events()).await?;
        let (stop, answered) = (stop.clone(), answered.clone());
        writing.push(tokio::spawn(async move {
            let (mut id, mut next) = (0i64, tokio::time::Instant::now());
            while !stop.load(Ordering::Relaxed) {
                id += 1;
                // Not answered, it may be there or not: its number is
                // not used again.
                if db.insert(Insert::into("events").set("id", id)).await.is_ok() {
                    answered.lock().unwrap().push((name, id));
                }
                // What a stall kept from being written is not made up
                // for afterwards: two databases written to faster than
                // their pace are asked enough for one of them to be
                // given away too, and rightly.
                next = next.max(tokio::time::Instant::now()) + Duration::from_millis(12);
                tokio::time::sleep_until(next).await;
            }
        }));
    }
    let held = |node: &TestServer| names.iter().filter(|name| catalog.read(name).unwrap().is_some_and(|record| record.loaded && record.node == at(node))).count();
    // With no server to give them to, it keeps them.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(held(&first), 4);
    // A second server, which looks at what it answers every two
    // seconds where the first does four times a second, is given two
    // of the four, and no more while it has yet to say so.
    shared.balance = Duration::from_secs(2);
    let second = shared.node(Duration::ZERO).await;
    let places = || names.map(|name| catalog.read(name).unwrap().map(|record| (record.node, record.epoch)));
    let mut settled = None;
    for _ in 0..1_500 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(held(&second) <= 2, "the second server was given {} of the four", held(&second));
        if held(&first) == 2 && held(&second) == 2 {
            settled = Some(places());
            break;
        }
    }
    let settled = settled.expect("each server to have two of the databases within fifteen seconds");
    // And there they stay, for as long as the second takes to say what
    // it answers twice over: neither gives one back.
    for _ in 0..500 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(held(&second) <= 2, "the second server was given {} of the four", held(&second));
    }
    assert_eq!(places(), settled);
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    assert!(answered.len() > 400, "{} writes were answered", answered.len());
    for name in names {
        let db = Client::connect_url(&url(&router, name)).await?;
        let there = again(true, || ids(&db)).await?;
        let lost: Vec<i64> = answered.iter().filter(|(of, id)| *of == name && !there.contains(id)).map(|(_, id)| *id).collect();
        assert!(lost.is_empty(), "{name}: answered and not there: {lost:?}");
    }
    drop((first, second));
    Ok(())
}

// R-O18. A server drops only what is its own: one whose database was
// taken from it by force, and which has not heard of it, is told whose
// it is. The database stays as it is on the server that has it; and the
// first server serves its copy no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_is_not_dropped_by_the_server_it_was_taken_from() -> DbResult<()> {
    let shared = Shared::new();
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let direct = [Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[0]))).await?, Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[1]))).await?];
    direct[0].admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&nodes[0].url("shop")).await?;
    shop.create_table(events()).await?;
    shop.insert(Insert::into("events").set("id", 1)).await?;
    shop.close();
    direct[0].admin().checkpoint().await?;
    direct[1].admin().attach("shop", true).await?;
    assert!(has_files(&nodes[0], "shop") && has_files(&nodes[1], "shop"));

    let refused = direct[0].admin().drop_database("shop").await.unwrap_err();
    assert!(refused.code == ErrorCode::Unavailable && refused.message.contains(&at(&nodes[1])), "{refused:?}");
    let record = catalog.read("shop").unwrap().expect("another server's database is dropped in the catalog");
    assert!(record.node == at(&nodes[1]) && record.loaded, "{record:?}");
    until("the first server to be rid of its copy", || !has_files(&nodes[0], "shop")).await;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(ids(&shop).await?, BTreeSet::from([1]));
    shop.insert(Insert::into("events").set("id", 2)).await?;

    // Dropped by the server that has it, it is gone, and its name free.
    direct[1].admin().drop_database("shop").await?;
    assert_eq!(catalog.read("shop").unwrap(), None);
    direct[0].admin().create_database("shop", PASSWORD).await?;
    assert!(Client::connect_url(&nodes[0].url("shop")).await?.describe().await?.is_empty());
    Ok(())
}

// R-O23. A database let go by one server is taken up by another without
// being copied: it answers from the pages it is asked for, and what the
// first server may still do is nothing to it. Taken back by force, as
// the archive has it, it is all there too.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_is_taken_up_by_another_server_without_being_copied() -> DbResult<()> {
    let shared = Shared::new();
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_database("big", PASSWORD).await?;
    let db = Client::connect_url(&url(&router, "big")).await?;
    db.create_table(events()).await?;
    let body = "x".repeat(1000);
    for from in (0..4000i64).step_by(500) {
        let rows = (from..from + 500).fold(Insert::into("events").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text(body.clone())]));
        db.insert(rows).await?;
    }
    let catalog = shared.catalog();
    let holder = catalog.read("big").unwrap().unwrap().node;
    let at = |n: usize| format!("127.0.0.1:{}", nodes[n].port);
    let direct = [nodes[0].admin().await, nodes[1].admin().await];
    let (first, second) = if at(0) == holder { (0, 1) } else { (1, 0) };
    direct[first].admin().detach("big").await?;
    direct[second].admin().attach("big", false).await?;
    // It is there with a handful of its pages, and answers.
    let pages = |stats: &str| -> Option<u64> { stats.lines().find(|line| line.starts_with("pages of big:"))?.split_whitespace().nth(3)?.parse().ok() };
    let there = Client::connect_url(&format!("database://big:{PASSWORD}@{}", at(second))).await?;
    assert!(there.get("events", [3999]).await?.is_some());
    let here = pages(&direct[second].admin().stats().await?).expect("the server says how many of its pages it has");
    assert!(here < 40, "{here} pages of about 600 were read to answer one row");
    let rows = async |db: &Client| -> DbResult<i64> { Ok(column::<i64>(&db.query(Query::table("events").planned().select("n", count())).await?, "n")[0]) };
    assert_eq!(rows(&there).await?, 4000);
    there.insert(Insert::into("events").set("id", 4000).set("body", "after")).await?;
    // By force, the first server takes it as the archive has it: whole.
    direct[second].admin().checkpoint().await?;
    direct[first].admin().attach("big", true).await?;
    let back = Client::connect_url(&format!("database://big:{PASSWORD}@{}", at(first))).await?;
    assert_eq!(rows(&back).await?, 4001);
    Ok(())
}

// R-O24. The log of each part of a sharded database is kept on three
// servers. One of them is killed: its parts are taken over by servers
// that kept their logs, with nobody acting, within ten seconds, and
// every commit that was answered is there. Back again, the killed
// server serves none of what was taken from it, and keeps logs for the
// others; and when another is killed, the same happens again.
#[tokio::test(flavor = "multi_thread")]
async fn the_parts_of_a_killed_server_are_taken_over_with_every_answered_commit() -> DbResult<()> {
    let took = takeovers(1, 0, 2).await?;
    assert!(took.iter().all(|back| *back < Duration::from_secs(10)), "{took:?}");
    Ok(())
}

// R-O24. A server that was not dead, only silent for a while, finds a
// part of a sharded database taken over when it goes on. It answers
// nobody from the copy it has, which is what the part was when it was
// taken: not a connection it had, not a new one, not another server.
// It hands the copy to the archive and has it no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_was_only_silent_serves_nothing_of_what_was_taken_over() -> DbResult<()> {
    silent_for_a_while(false).await
}

// R-O24. The same of a server that went silent in the middle of a
// commit, which waited for the servers that keep the part's log. The
// commit is not made, and its client is told so. The copy is one that
// stopped, which the server hands over when it next starts: until
// then it has the copy, and answers nobody from it.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_silent_in_the_middle_of_a_commit_serves_nothing_of_what_was_taken_over() -> DbResult<()> {
    silent_for_a_while(true).await
}

async fn silent_for_a_while(committing: bool) -> DbResult<()> {
    use std::time::Instant;
    // Bounded by seconds for what a silent server still answers: not
    // beside a test that loads the machine all it can.
    let _measuring = LOAD.read().await;
    let shared = Shared::new();
    let dirs = [TempDir::new(), TempDir::new(), TempDir::new()];
    let ports = [free_port(), free_port(), free_port()];
    let mut servers = Vec::new();
    for n in 0..3 {
        servers.push(Some(Process::start(&shared, dirs[n].path(), ports[n]).await));
    }
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?connect_timeout=2", url(&router, "shop"))).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let id = customer_in(0, 2);
    shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    let before = catalog.read("shop--0").unwrap().unwrap();
    let silent = ports.iter().position(|port| before.node == format!("127.0.0.1:{port}")).expect("one of the three has it");
    // A connection to the part itself, on the server that has it.
    let direct = format!("database://shop--0:{PASSWORD}@127.0.0.1:{}?connect_timeout=2", ports[silent]);
    let held = Client::connect_url(&direct).await?;
    assert_eq!(balance(&held, id).await?, 100);

    // A commit that waits for the others, which are gone: killed, as
    // one that was only silent would be sent the commit when it goes
    // on, and would keep it.
    let others = (0..3).filter(|n| *n != silent);
    let mut committing = match committing {
        true => {
            others.clone().for_each(|n| drop(servers[n].take().unwrap().kill()));
            let writer = Client::connect_url(&direct).await?;
            let commit = tokio::spawn(async move { writer.update(Update::table("accounts").key([id]).set("balance", 55)).await });
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!commit.is_finished(), "a commit was made that no other server keeps");
            Some(commit)
        }
        false => None,
    };
    let silent_one = servers[silent].take().unwrap();
    silent_one.signal("STOP");
    for n in others {
        if servers[n].is_none() {
            servers[n] = Some(Process::start(&shared, dirs[n].path(), ports[n]).await);
        }
    }
    let stopped = Instant::now();
    until("the part to be taken over", || catalog.read("shop--0").unwrap().is_some_and(|now| now.node != before.node && !now.node.is_empty())).await;
    // Written to where it is now: asked of the part itself, which the
    // router sends to the server its record names. (The database is
    // answered for by any server, and one that is silent without being
    // dead still takes connections.)
    loop {
        let written = match Client::connect_url(&format!("{}?connect_timeout=2", url(&router, "shop--0"))).await {
            Ok(part) => part.update(Update::table("accounts").key([id]).set("balance", 7)).await.map(|_| ()),
            Err(e) => Err(e),
        };
        match written {
            Ok(()) => break,
            Err(e) if stopped.elapsed() > Duration::from_secs(30) => panic!("the part takes no write half a minute after its server went silent: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    silent_one.signal("CONT");

    // It learns of it when it next reaches a server that keeps the
    // part's log: until then it answers what it has, a read of an
    // earlier moment. The connection it had is told then.
    let learned = Instant::now();
    while let Ok(answered) = balance(&held, id).await {
        assert!(learned.elapsed() < Duration::from_secs(10), "the server that was silent still answers for the part ten seconds on: {answered}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let stops = committing.is_some();
    if let Some(commit) = committing.take() {
        let made = tokio::time::timeout(Duration::from_secs(10), commit).await.expect("the commit is answered").unwrap();
        assert!(made.is_err(), "a commit that no other server kept was answered as made");
    }
    // From here on it says to nobody what it has: it answers that the
    // part is not here, or what the part holds now, once it has been
    // given it again or sends on to who has it.
    let seen = async |client: DbResult<Client>| match client {
        Ok(client) => balance(&client, id).await,
        Err(e) => Err(e),
    };
    let handed = Instant::now();
    let mut silent_one = Some(silent_one);
    loop {
        for answer in [balance(&held, id).await, seen(Client::connect_url(&direct).await).await, seen(Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}/shop--0?connect_timeout=2", ports[silent])).await).await] {
            assert!(!matches!(answer, Ok(100 | 55)), "what the server that was silent has of the part: {answer:?}");
        }
        // Its copy goes to the archive, and the files are here no more:
        // but for one that stopped, which is here until the server
        // starts again, and is looked at for a while.
        let here = dirs[silent].path().join("shop--0.db").exists();
        match (here, stops) {
            (false, false) => break,
            (false, true) => panic!("a copy that stopped in the middle of a commit was handed over as it was"),
            // Still here a quarter of a minute on. That is as it
            // should be only if the server found the copy stopped: a
            // commit of its own making, or a checkpoint, was on its
            // way to the log when it went silent, which nothing here
            // can keep from happening. It says so; anything else it
            // says is a copy it failed to hand over.
            (true, false) if handed.elapsed() > Duration::from_secs(15) => {
                let said = silent_one.take().unwrap().stop();
                assert!(said.contains("it had stopped when it was taken over") || said.contains("in the middle of a commit"), "the copy that was taken over is still on the server that had it, which said:\n{said}");
                break;
            }
            (true, true) if handed.elapsed() > Duration::from_secs(3) => break,
            (true, _) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    if stops {
        // Nor does the server have the part again by being told to,
        // with the copy it has, which would then be the part.
        let told = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}?connect_timeout=2", ports[silent])).await?.admin().attach("shop--0", false).await;
        assert_eq!(told.err().map(|e| e.code), Some(ErrorCode::Unavailable), "a copy that was taken over was attached as the part");
    }
    // And the database is what was written to it since: a connection
    // that went through the server while it was silent is made anew.
    let now = loop {
        match balance(&shop, id).await {
            Ok(now) => break now,
            Err(e) if e.code == ErrorCode::Connection || e.code == ErrorCode::Unavailable => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => return Err(e),
        }
    };
    assert_eq!(now, 7);
    Ok(())
}

// How long a part of a sharded database takes no writes after its
// server is killed, while eight clients write rows of a kilobyte to
// it: `PERFORMANCE.md`, "A log on three servers".
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_a_takeover_costs() -> DbResult<()> {
    let mut took = takeovers(8, 1000, 8).await?;
    took.sort();
    println!("writes again after {:?} at the least, {:?} in the middle, {:?} at the most, of {} servers killed", took[0], took[took.len() / 2], took[took.len() - 1], took.len());
    Ok(())
}

/// Writes to a database all the while until `stop`, about `pace(n)`
/// apart after its `n`th row, and makes up for no stall.
fn writing_at(db: Client, table: &'static str, ids: impl Fn(i64) -> i64 + Send + 'static, pace: impl Fn(i64) -> Duration + Send + 'static, stop: &Arc<AtomicBool>) -> tokio::task::JoinHandle<()> {
    let stop = stop.clone();
    tokio::spawn(async move {
        let mut n = 0;
        while !stop.load(Ordering::Relaxed) {
            n += 1;
            // Refused while the database changes servers.
            let _ = db.insert(Insert::into(table).set("id", ids(n))).await;
            tokio::time::sleep(pace(n)).await;
        }
    })
}

// R-O27. Two shards that are asked the same, and are all there is to do
// in a cluster of four servers, go to a server each: each is asked twice
// what the servers are on average.
#[tokio::test(flavor = "multi_thread")]
async fn two_busy_shards_among_four_servers_go_to_a_server_each() -> DbResult<()> {
    // Beside other tests, for the minute it takes: it writes little, and
    // what it checks is no matter of how fast that is.
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    shared.worth_balancing = 20;
    shared.sync = false;
    let first = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(events(), ["id"]).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let writing: Vec<_> = (0..2)
        .map(|shard| {
            let ids: Vec<i64> = (1..1_000_000i64).filter(|id| hoie_database::shard_of(&[Value::Int(*id)], 2) == shard).take(100_000).collect();
            writing_at(shop.clone(), "events", move |n| ids[n as usize], |_| Duration::from_millis(25), &stop)
        })
        .collect();
    let places = || [0, 1].map(|n| catalog.read(&format!("shop--{n}")).unwrap().filter(|record| record.loaded).map(|record| record.node));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(places(), [Some(at(&first)), Some(at(&first))]);
    let _others = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    // The first server was given the shards as they were made, and keeps
    // what it was given for a minute.
    let began = std::time::Instant::now();
    let spread = loop {
        if let [Some(one), Some(two)] = places() {
            if one != two {
                break places();
            }
        }
        assert!(began.elapsed() < Duration::from_secs(120), "two minutes after three servers were added, the shards are at {:?}, and the servers say they answer {:?}", places(), catalog.rates().unwrap());
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // And stay there: nothing is better than one each.
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(places(), spread);
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    Ok(())
}

// R-O27. Six databases among four servers, each written to faster and
// slower by turns: they are spread, two or fewer to a server, and then
// stay, but for what the change of one second to the next still moves.
// None goes on from a server it was given to within a minute, however
// slow the machine. Later than that one may, and back to where it was:
// a look is of twenty requests or so here, and a machine that stalls in
// one makes far more of a difference than a tenth. Over half an hour of
// loads that vary, that they do not go back and forth is simulated
// (`databases_whose_load_varies_do_not_go_back_and_forth`).
#[tokio::test(flavor = "multi_thread")]
async fn databases_asked_more_and_less_by_turns_are_spread_and_stay() -> DbResult<()> {
    let _measuring = LOAD.write().await;
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(500);
    shared.worth_balancing = 20;
    let first = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    let names = ["one", "two", "three", "four", "five", "six"];
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let mut writing = Vec::new();
    for (turn, name) in names.into_iter().enumerate() {
        administrator.admin().create_database(name, PASSWORD).await?;
        let db = Client::connect_url(&url(&router, name)).await?;
        db.create_table(events()).await?;
        // Some 40 rows a second, and a tenth more or less by turns of a
        // second or so, which no two databases take together.
        let pace = move |n: i64| Duration::from_millis(if (n / 40 + turn as i64) % 3 == 0 { 22 } else { 27 });
        writing.push(writing_at(db, "events", |n| n, pace, &stop));
    }
    let others = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let nodes: Vec<String> = std::iter::once(&first).chain(&others).map(at).collect();
    let places = || names.map(|name| catalog.read(name).unwrap().filter(|record| record.loaded).map(|record| record.node));
    let spread = || {
        let places = places();
        let have: Vec<usize> = nodes.iter().map(|node| places.iter().filter(|place| place.as_ref() == Some(node)).count()).collect();
        (have.iter().sum::<usize>() == names.len() && have.iter().all(|have| (1..=2).contains(have)), have)
    };
    // Every server a database has been on, in order, as the catalog is
    // seen to say it.
    let mut been: Vec<Vec<String>> = names.iter().map(|_| vec![at(&first)]).collect();
    // When each was last seen not to be where it is now, which was before
    // it came: it has been there no longer than since then, however long
    // this test was kept from looking.
    let mut before: Vec<Option<std::time::Instant>> = vec![None; names.len()];
    let mut looked = std::time::Instant::now();
    // How long each stayed that left a server it was given to.
    let mut stayed: Vec<(&str, Duration)> = Vec::new();
    // How many the server they were made on has given, and those that
    // left another.
    let mut look = || {
        let now = std::time::Instant::now();
        for (n, place) in places().into_iter().enumerate() {
            if let Some(place) = place.filter(|place| been[n].last() != Some(place)) {
                if let Some(before) = before[n] {
                    stayed.push((names[n], before.elapsed()));
                }
                before[n] = Some(looked);
                been[n].push(place);
            }
        }
        looked = now;
        (been.iter().filter(|been| been.len() > 1).count(), stayed.clone())
    };
    // Some seconds. But a server that was given too many, for what a
    // stall made of a look, keeps them for a minute, and one that gave
    // may wait a minute for the other to say what it answers since.
    let began = std::time::Instant::now();
    while !spread().0 {
        assert!(began.elapsed() < Duration::from_secs(240), "four minutes after three servers were added, they have {:?} of the six, and say they answer {:?}", spread().1, catalog.rates().unwrap());
        look();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (to_spread, _) = look();
    // Ten seconds by the clock, and not so many looks: each reads six
    // records, which in a slow store take longer than the pause between.
    let began = std::time::Instant::now();
    while began.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        look();
    }
    let (given, stayed) = look();
    let since = given - to_spread;
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    println!("{to_spread} given to spread six databases, and {since} in the ten seconds after, by {been:?}; given on after {stayed:?}");
    // It has two at the most, and does not give the last: but for one
    // that was given another in its place, after that one's minute.
    assert!(since <= 1 + stayed.len(), "{since} databases were given by the server they were made on in the ten seconds after they were spread: {been:?}");
    assert!(stayed.iter().all(|(_, stayed)| *stayed >= Duration::from_secs(60)), "a database was given on by a server that had been given it less than a minute before: {stayed:?}, by {been:?}");
    Ok(())
}

// R-O27. A database is given to the server that answers the fewest
// requests, whatever the number of databases it has: one that has more
// of them, none asked anything, before one that has fewer and is asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_is_given_to_the_server_that_answers_the_fewest() -> DbResult<()> {
    let _measuring = LOAD.read().await;
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    let servers = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let [busy, quiet, steady] = [&servers[0], &servers[1], &servers[2]];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let made_on = |server: &TestServer, name: &'static str| {
        let (port, through) = (server.port, url(&router, name));
        async move {
            Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}")).await?.admin().create_database(name, PASSWORD).await?;
            let db = Client::connect_url(&through).await?;
            db.create_table(events()).await?;
            Ok::<_, DbError>(db)
        }
    };
    // Three that nobody asks anything, and one asked now and then.
    for name in ["quiet-0", "quiet-1", "quiet-2"] {
        made_on(quiet, name).await?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(Mutex::new(Vec::new()));
    let write = |db: Client, name: &'static str, pause: Duration| {
        let (stop, answered) = (stop.clone(), answered.clone());
        tokio::spawn(async move {
            let mut id = 0i64;
            while !stop.load(Ordering::Relaxed) {
                id += 1;
                if db.insert(Insert::into("events").set("id", id)).await.is_ok() {
                    answered.lock().unwrap().push((name, id));
                }
                tokio::time::sleep(pause).await;
            }
        })
    };
    let mut writing = vec![write(made_on(steady, "steady").await?, "steady", Duration::from_millis(10))];
    until("the server asked now and then to say so", || catalog.rates().unwrap().iter().any(|(node, rate)| *node == at(steady) && *rate > 0)).await;
    // And two that are asked all the while, on the third server.
    for name in ["one", "two"] {
        writing.push(write(made_on(busy, name).await?, name, Duration::from_millis(1)));
    }
    // Which server the record gives each to, whether or not that one
    // has finished taking it up, which in a slow store takes a while.
    let node_of = |name: &str| catalog.read(name).unwrap().map(|record| record.node).unwrap_or_default();
    // Once each server has said what it answers, a look or two: within
    // fifteen seconds, on a machine that runs other tests besides.
    let away = || ["one", "two"].iter().any(|name| !node_of(name).is_empty() && node_of(name) != at(busy));
    for _ in 0..1_500 {
        if away() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(away(), "neither of the two was given away in fifteen seconds: {:?}; servers {:?}, {:?}, {:?}; {:?}", ["one", "two"].map(|name| catalog.read(name).unwrap().map(|record| (record.node, record.loaded, record.last, record.epoch))), at(busy), at(quiet), at(steady), catalog.rates().unwrap());
    let given: Vec<String> = ["one", "two"].iter().map(|name| node_of(name)).filter(|node| *node != at(busy)).collect();
    assert_eq!(given, [at(quiet)], "given to the server that answers the fewest, which has the most databases");
    assert_eq!(node_of("steady"), at(steady));
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    for name in ["one", "two", "steady"] {
        // Asked again for as long as a slow store keeps it on its way.
        let mut there = None;
        for _ in 0..60 {
            if let Ok(Ok(rows)) = tokio::time::timeout(Duration::from_secs(5), async { ids(&Client::connect_url(&url(&router, name)).await?).await }).await {
                there = Some(rows);
                break;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let there = there.unwrap_or_else(|| panic!("{name} could not be read for a minute"));
        let lost: Vec<i64> = answered.iter().filter(|(of, id)| *of == name && !there.contains(id)).map(|(_, id)| *id).collect();
        assert!(lost.is_empty(), "{name}: answered and not there: {lost:?}");
    }
    Ok(())
}

/// Not a test: what a server added to a cluster at work is given, how
/// soon, and how long a shard that is given to it takes no writes.
/// `docs/PERFORMANCE.md`, "A server added under load", has a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_a_server_added_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_a_server_added_costs() -> DbResult<()> {
    use std::time::Instant;
    const SHARDS: u32 = 8;
    let mut shared = Shared::new();
    // As a server is set unless it is told otherwise.
    shared.balance = Duration::from_secs(5);
    let dirs: Vec<TempDir> = (0..4).map(|_| TempDir::new()).collect();
    let ports: Vec<u16> = (0..4).map(|_| free_port()).collect();
    let mut servers = Vec::new();
    for n in 0..3 {
        servers.push(Process::start(&shared, dirs[n].path(), ports[n]).await);
    }
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, SHARDS).await?;
    let shop = Client::connect_url(&format!("{}?connect_timeout=2&pool={}", url(&router, "shop"), SHARDS + 2)).await?;
    shop.create_sharded_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), ["id"]).await?;
    // One writer to each shard, all the while, and when each of its
    // rows was answered.
    let began = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let answered: Vec<Arc<Mutex<Vec<(i64, Duration)>>>> = (0..SHARDS).map(|_| Arc::default()).collect();
    let mut writing = Vec::new();
    for shard in 0..SHARDS {
        let (shop, stop, answered) = (shop.clone(), stop.clone(), answered[shard as usize].clone());
        let body = "x".repeat(100);
        writing.push(tokio::spawn(async move {
            let mut id = 0i64;
            while !stop.load(Ordering::Relaxed) {
                id = (id + 1..).find(|id| hoie_database::shard_of(&[Value::Int(*id)], SHARDS) == shard).unwrap();
                match shop.insert(Insert::into("notes").set("id", id).set("body", body.as_str())).await {
                    Ok(_) => answered.lock().unwrap().push((id, began.elapsed())),
                    // Not answered: it may be there or not.
                    Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
                }
            }
        }));
    }
    let node_of = |shard: u32| catalog.read(&format!("shop--{shard}")).unwrap().filter(|record| record.loaded).map(|record| record.node).unwrap_or_default();
    let at = |n: usize| format!("127.0.0.1:{}", ports[n]);
    // Rows answered in the last second: in all, and in the shards a
    // server has now.
    let lately = |node: &str| {
        let since = began.elapsed().saturating_sub(Duration::from_secs(1));
        let (mut all, mut its) = (0usize, 0usize);
        for shard in 0..SHARDS {
            let rows = answered[shard as usize].lock().unwrap().iter().rev().take_while(|(_, at)| *at > since).count();
            all += rows;
            if node_of(shard) == node {
                its += rows;
            }
        }
        (all, its)
    };
    // Until the three have what they keep: the shards are where they
    // were first asked for, which may be most of them on one server,
    // and that one gives until no shard has changed servers for four
    // looks.
    let places = || (0..SHARDS).map(node_of).collect::<Vec<String>>();
    let count = |places: &[String]| (0..4).map(|n| places.iter().filter(|node| **node == at(n)).count()).collect::<Vec<_>>();
    println!("as they were first asked for, the servers have {:?} of the {SHARDS} shards", &count(&places())[..3]);
    let (mut before, mut since) = (places(), Instant::now());
    while since.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let now = places();
        if now != before {
            (before, since) = (now, Instant::now());
        }
        assert!(began.elapsed() < Duration::from_secs(300), "the shards are still changing servers after five minutes: {:?}", count(&before));
    }
    println!("after {:.0} s they have {:?}, and answer {} rows a second between them", began.elapsed().as_secs_f64(), &count(&before)[..3], lately("").0);
    // The fourth.
    let (added, added_at) = (Instant::now(), began.elapsed());
    servers.push(Process::start(&shared, dirs[3].path(), ports[3]).await);
    println!("a fourth server answers {:?} after it was started", added.elapsed());
    let (mut given, mut shared_at) = (None, None);
    // Each time a shard is seen on another server than at the last look.
    let (mut moves, mut last) = (0usize, before.clone());
    for tick in 0..600 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let now = places();
        moves += now.iter().zip(&last).filter(|(now, then)| now != then && !now.is_empty()).count();
        if now.iter().all(|node| !node.is_empty()) {
            last = now;
        }
        let (all, its) = lately(&at(3));
        let has = (0..SHARDS).filter(|shard| node_of(*shard) == at(3)).count();
        if given.is_none() && has > 0 {
            given = Some(added.elapsed());
        }
        // Its share is a quarter: four fifths of that.
        if shared_at.is_none() && its * 5 >= all {
            shared_at = Some(added.elapsed());
        }
        if tick % 50 == 49 {
            println!("  {:>2} s after: it has {has} shards, and {its} of the {all} rows answered in the last second are in them", (tick + 1) / 10);
        }
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    println!("it is given its first shard after {given:?}, and has a fifth of the rows answered after {shared_at:?}");
    let after = places();
    println!("the four servers have {:?} of the shards, which changed servers {moves} times", count(&after));
    // The longest a shard went with no row answered, from when the
    // server was added: of those that were given to another server,
    // and of those that were not.
    let mut longest = [Vec::new(), Vec::new()];
    for shard in 0..SHARDS as usize {
        let times: Vec<Duration> = answered[shard].lock().unwrap().iter().map(|(_, at)| *at).filter(|at| *at >= added_at).collect();
        let gap = times.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or_default();
        longest[usize::from(before[shard] == after[shard])].push(gap);
    }
    for (what, gaps) in ["given to another server", "left where they were"].iter().zip(&mut longest) {
        gaps.sort();
        println!("shards {what}: {}; the longest each took no write: {gaps:?}", gaps.len());
    }
    // Every row that was answered is there.
    let there: BTreeSet<i64> = column::<i64>(&again(true, || shop.query(Query::table("notes").whole().select("id", col("id")))).await?, "id").into_iter().collect();
    let all: Vec<i64> = answered.iter().flat_map(|rows| rows.lock().unwrap().iter().map(|(id, _)| *id).collect::<Vec<_>>()).collect();
    let lost = all.iter().filter(|id| !there.contains(id)).count();
    println!("{} rows were answered, and {lost} of them are not there", all.len());
    assert_eq!(lost, 0);
    drop(servers);
    Ok(())
}

/// Three servers and a sharded database of two shards, to which
/// `writers` clients write rows with `payload` bytes each all the
/// while. `rounds` times, the server that has a shard is killed, and
/// started again once the shard takes writes on another. Returns how
/// long each shard took no writes, having checked that every row that
/// was answered is there.
async fn takeovers(writers: usize, payload: usize, rounds: usize) -> DbResult<Vec<Duration>> {
    use std::time::Instant;
    let shared = Shared::new();
    let dirs = [TempDir::new(), TempDir::new(), TempDir::new()];
    let ports = [free_port(), free_port(), free_port()];
    let mut servers = Vec::new();
    for n in 0..3 {
        servers.push(Some(Process::start(&shared, dirs[n].path(), ports[n]).await));
    }
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?connect_timeout=2&pool={}", url(&router, "shop"), writers + 2)).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    shop.create_sharded_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), ["id"]).await?;
    for id in 0..40i64 {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let parts = ["shop--0", "shop--1", "shop--order"];
    let record = |part: &str| catalog.read(part).unwrap().unwrap();
    for part in parts {
        let record = record(part);
        assert_eq!((record.copies, record.followers.len()), (3, 2), "{part} has its log on two other servers: {record:?}");
        assert!(!record.followers.contains(&record.node));
    }
    // Rows are written all the while, and those answered are counted.
    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(Mutex::new(Vec::new()));
    let mut writing = Vec::new();
    for writer in 0..writers as i64 {
        let (shop, stop, answered) = (shop.clone(), stop.clone(), answered.clone());
        let body = "x".repeat(payload);
        writing.push(tokio::spawn(async move {
            let mut id = 1000 + writer;
            while !stop.load(Ordering::Relaxed) {
                id += writers as i64;
                match shop.insert(Insert::into("notes").set("id", id).set("body", body.as_str())).await {
                    Ok(_) => answered.lock().unwrap().push(id),
                    // Not answered: it may be there or not.
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        }));
    }
    let in_shard = |shard: u32, from: i64| (from..).find(|id| hoie_database::shard_of(&[Value::Int(*id)], 2) == shard).unwrap();
    // What each server logged, to when it was killed.
    let mut said = Vec::new();
    let mut took = Vec::new();
    for round in 0..rounds {
        let part = ["shop--0", "shop--1"][round % 2];
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = record(part);
        let victim = ports.iter().position(|port| before.node == format!("127.0.0.1:{port}")).expect("one of the three has it");
        let killed = Instant::now();
        said.push(servers[victim].take().unwrap().kill());
        // A row of that part is written again once another server has it.
        let key = in_shard(round as u32 % 2, 5000 + 100 * round as i64);
        let back = loop {
            match shop.insert(Insert::into("accounts").set("id", key).set("balance", 7)).await {
                Ok(_) => break killed.elapsed(),
                Err(e) if e.code == ErrorCode::UniqueViolation => break killed.elapsed(),
                Err(e) if killed.elapsed() > Duration::from_secs(30) => panic!("{part} takes no write half a minute after its server was killed: {e}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        };
        println!("{part} took writes again {back:?} after its server was killed");
        took.push(back);
        let after = record(part);
        assert!(after.node != before.node && after.term > before.term && after.history != before.history, "{before:?} then {after:?}");
        // The killed server is back: it has what the catalog gives it,
        // which is none of what was taken over, and the cluster has
        // three servers to keep its logs on again.
        servers[victim] = Some(Process::start(&shared, dirs[victim].path(), ports[victim]).await);
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    // Every row that was answered is there, once.
    let answered = answered.lock().unwrap().clone();
    assert!(answered.len() > 50, "{} rows were answered while servers were killed", answered.len());
    // Read once every shard is somewhere again, which after the last
    // kill takes what a takeover takes: rows that could not be read
    // are not rows that are lost, and are not said to be.
    let (mut held, mut first, mut unread) = (BTreeSet::new(), BTreeSet::new(), None);
    for _ in 0..600 {
        match (shop.query(Query::table("notes").planned().columns(["id"])).await, shop.query(Query::table("accounts").planned().columns(["id"])).await) {
            (Ok(notes), Ok(accounts)) => {
                held = column::<i64>(&notes, "id").into_iter().collect();
                first = column::<i64>(&accounts, "id").into_iter().collect();
                unread = None;
                break;
            }
            (notes, accounts) => {
                unread = notes.err().or(accounts.err());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert!(unread.is_none(), "the database could not be read half a minute after its servers were back: {unread:?}");
    let lost: Vec<&i64> = answered.iter().filter(|id| !held.contains(id)).collect();
    assert!(lost.is_empty(), "rows that were answered are not there: {lost:?}");
    assert!((0..40).all(|id| first.contains(&id)));
    said.extend(servers.into_iter().flatten().map(Process::kill));
    // A server that is given a part takes it up and has it. None found
    // the part given to another meanwhile: that is a server that took
    // it up for nothing, and had until then a copy of it that nobody
    // may be answered from.
    let for_nothing: Vec<&str> = said.iter().flat_map(|log| log.lines()).filter(|line| line.contains("was given to another server meanwhile")).collect();
    assert!(for_nothing.is_empty(), "{for_nothing:?}");
    Ok(took)
}

// R-O21. A sharded database (docs/SCALING.md, section 1): its shards and its
// order are databases of the cluster under names no client can give, and
// it is made, listed and dropped as one.
#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_database_is_made_of_shards_that_are_databases() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let admin = admin(&router).await;
    for refused in [0, 3, 2048] {
        assert_eq!(admin.admin().create_sharded_database("shop", PASSWORD, refused).await.unwrap_err().code, ErrorCode::InvalidRequest, "{refused} shards");
    }
    admin.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    admin.admin().create_sharded_database_if_not_exists("shop", PASSWORD, 4).await?;
    assert_eq!(admin.admin().create_sharded_database("shop", PASSWORD, 4).await.unwrap_err().code, ErrorCode::AlreadyExists);
    assert_eq!(admin.admin().create_database("shop", PASSWORD).await.unwrap_err().code, ErrorCode::AlreadyExists);
    let record = catalog.read("shop").unwrap().expect("its record");
    assert_eq!((record.shards.as_slice(), record.map), (&[2u8, 2, 2, 2][..], 1), "four shards of two bits each, map version 1");
    assert_eq!(admin.admin().list_databases().await?, ["shop"], "listed once, its shards not");

    // Each shard, and the order, is a database with the database's
    // password, reached through the router as any is. A shard's tables
    // are the database's, and are not changed on one shard alone.
    for part in ["shop--0", "shop--1", "shop--2", "shop--3", "shop--order"] {
        assert!(catalog.read(part).unwrap().is_some(), "{part} has a record");
        let db = Client::connect_url(&url(&router, part)).await?;
        db.ping().await?;
        if part != "shop--order" {
            let refused = db.create_table(events()).await.unwrap_err();
            assert_eq!(refused.code, ErrorCode::InvalidRequest, "{part}");
            assert!(refused.message.contains("through the database"), "{}", refused.message);
            assert_eq!(db.roles().create("reader", "p").await.unwrap_err().code, ErrorCode::InvalidRequest, "{part}");
            assert!(db.describe().await?.is_empty());
        }
        let wrong = Client::connect_url(&format!("database://{part}:wrong@{}", router.addr())).await;
        assert_eq!(wrong.err().map(|e| e.code), Some(ErrorCode::AccessDenied), "{part} with the wrong password");
    }
    // Its own name is answered by whichever server the connection
    // reaches, to whoever has its password.
    Client::connect_url(&url(&router, "shop")).await?.ping().await?;
    let wrong = Client::connect_url(&format!("database://shop:wrong@{}", router.addr())).await;
    assert_eq!(wrong.err().map(|e| e.code), Some(ErrorCode::AccessDenied));
    // The parts are spread over the servers, not kept by the one that
    // made them: each of the two has some of the five.
    for node in &_nodes {
        let has = ["shop--0", "shop--1", "shop--2", "shop--3", "shop--order"].iter().filter(|part| catalog.read(part).unwrap().unwrap().node == at(node)).count();
        assert!((2..=3).contains(&has), "a server has {has} of the five parts");
    }
    // Its password is every part's, and is changed on all of them.
    admin.admin().set_password("shop", "another-password").await?;
    for part in ["shop", "shop--0", "shop--3", "shop--order"] {
        let old = Client::connect_url(&url(&router, part)).await;
        assert_eq!(old.err().map(|e| e.code), Some(ErrorCode::AccessDenied), "{part} with the password it had");
        Client::connect_url(&format!("database://{part}:another-password@{}", router.addr())).await?.ping().await?;
    }
    // No client makes a database of a shard's name.
    assert_eq!(admin.admin().create_database("other--0", PASSWORD).await.unwrap_err().code, ErrorCode::InvalidRequest);

    // Dropped, all of it goes; made again, it is new.
    admin.admin().drop_database("shop").await?;
    for name in ["shop", "shop--0", "shop--3", "shop--order"] {
        assert!(catalog.read(name).unwrap().is_none(), "{name} is dropped");
    }
    assert!(admin.admin().list_databases().await?.is_empty());
    admin.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    assert!(catalog.read("shop--2").unwrap().is_none(), "two shards now");
    let shard = Client::connect_url(&url(&router, "shop--1")).await?;
    assert!(shard.describe().await?.is_empty(), "a shard made again holds nothing of before");
    Ok(())
}

// R-O17, R-O21. A sharded database whose making takes longer than its
// servers leave a database that nobody asks for: each part is let go of
// by whoever makes it, and not by the watch for idle databases as well.
// The watch looks a millisecond after a part is the cluster's, which is
// while the parts after it are still being noted. The servers keep the
// files of what the watch lets go of, and a part let go of by its maker
// is kept by none, so that the parts are spread over the servers.
#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_database_that_takes_longer_to_make_than_one_may_sit_idle_is_made() -> DbResult<()> {
    const SHARDS: u32 = 16;
    let shared = Shared::keeping(64 << 20);
    let _node = shared.node(Duration::from_millis(1)).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, SHARDS).await?;
    for part in (0..SHARDS).map(|n| format!("shop--{n}")).chain(["shop--order".to_string()]) {
        let record = catalog.read(&part).unwrap().unwrap_or_else(|| panic!("{part} has no record"));
        assert!(!record.loaded && !record.history.is_empty(), "{part} is in the archive");
        assert_eq!((record.node.as_str(), record.last.as_str()), ("", ""), "{part} is no server's, and no server has its file");
    }
    Ok(())
}

fn orders() -> TableDef {
    TableDef::new("orders")
        .column(ColumnDef::new("customer", Type::Int))
        .column(ColumnDef::new("n", Type::Int))
        .column(ColumnDef::new("item", Type::Int))
        .column(ColumnDef::new("quantity", Type::Int).default(1))
        .primary_key(["customer", "n"])
}

fn items() -> TableDef {
    TableDef::new("items").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("price", Type::Int)).column(ColumnDef::new("stock", Type::Int).default(100)).primary_key(["id"])
}

/// What a writer of `accounts` was answered: the rows it wrote, those of
/// them it removed, and those it asked to remove and was not answered
/// for, which may be there or not.
#[derive(Default)]
struct Written {
    inserted: Vec<i64>,
    removed: Vec<i64>,
    unsure: Vec<i64>,
}

impl Written {
    /// The rows that must be there: written and not asked to be removed.
    fn kept(&self) -> Vec<i64> {
        self.inserted.iter().filter(|id| !self.removed.contains(id) && !self.unsure.contains(id)).copied().collect()
    }
}

/// Writes rows of `accounts` to `shop` through the router all the while,
/// from id `from` on, until `stop`, and notes what was answered. After
/// each, the row before it is changed, or every third time removed: a
/// shard being split is given changes and removals of rows as well.
fn writing_accounts(router: &Router, from: i64, stop: Arc<AtomicBool>, written: Arc<Mutex<Written>>) -> tokio::task::JoinHandle<()> {
    let address = url(router, "shop");
    tokio::spawn(async move {
        let shop = Client::connect_url(&address).await.unwrap();
        let (mut id, mut answered) = (from, false);
        while !stop.load(Ordering::Relaxed) {
            id += 1;
            let before = std::mem::replace(&mut answered, false);
            match shop.insert(Insert::into("accounts").set("id", id).set("balance", 1)).await {
                Ok(_) => written.lock().unwrap().inserted.push(id),
                // Not answered: it may be there or not.
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    continue;
                }
            }
            answered = true;
            if !before {
                continue;
            }
            let before = id - 1;
            if id % 3 == 0 {
                match shop.delete(Delete::from("accounts").key([before])).await {
                    Ok(_) => written.lock().unwrap().removed.push(before),
                    Err(_) => written.lock().unwrap().unsure.push(before),
                }
            } else {
                let _ = shop.update(Update::table("accounts").key([before]).set("balance", 2)).await;
            }
        }
    })
}

/// The ids of `accounts` each shard of `shop` holds.
async fn accounts_by_shard(router: &Router, shards: u32) -> DbResult<Vec<BTreeSet<i64>>> {
    let mut held = Vec::new();
    for n in 0..shards {
        let shard = Client::connect_url(&url(router, &format!("shop--{n}"))).await?;
        held.push(column::<i64>(&again(true, || shard.query(Query::table("accounts").planned())).await?, "id").into_iter().collect());
    }
    Ok(held)
}

// R-O29. A database of the cluster that is not sharded is made sharded
// where it is, while it is written to: of one shard, then split until it
// has four, while rows are written, changed and removed. Every row whose
// write was answered is there, once, in the shard its key says, and none
// whose removal was; the reference table is whole in every shard. A
// table that is not named, is split by columns that are not the first
// of its primary key, or is unique on what is not its key, is refused
// by name, and the database stays as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_is_made_sharded_where_it_is() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    administrator.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(accounts()).await?;
    shop.create_table(items()).await?;
    for from in (0..2_000i64).step_by(500) {
        shop.insert((from..from + 500).fold(Insert::into("accounts").columns(["id", "balance"]), |insert, id| insert.values([Value::Int(id), Value::Int(1)]))).await?;
    }
    shop.insert(Insert::into("items").set("id", 1).set("price", 5)).await?;
    // Refused by name, with nothing changed.
    let refused = administrator.admin().shard_database("shop", 4, &[("accounts", &["id"])]).await.unwrap_err();
    assert!(refused.message.contains("\"items\""), "{refused}");
    let refused = administrator.admin().shard_database("shop", 4, &[("accounts", &["balance"]), ("items", &[])]).await.unwrap_err();
    assert!(refused.message.contains("\"accounts\"") && refused.message.contains("first columns of its primary key"), "{refused}");
    // A table that may not be one of a sharded database, by a rule of
    // its own: unique on a column that is not its shard key.
    shop.create_table(TableDef::new("codes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("code", Type::Text)).primary_key(["id"]).index(IndexDef::new("codes_code").on(["code"]).unique())).await?;
    let refused = administrator.admin().shard_database("shop", 4, &[("accounts", &["id"]), ("items", &[]), ("codes", &["id"])]).await.unwrap_err();
    assert!(refused.message.contains("\"codes\"") && refused.message.contains("unique index"), "{refused}");
    shop.drop_table("codes").await?;
    assert!(!catalog.read("shop").unwrap().unwrap().sharded());
    assert_eq!(ids_of(&shop, "accounts").await?.len(), 2_000);
    // Made sharded while it is written to.
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(Mutex::new(Written::default()));
    let writers: Vec<_> = (1..=3).map(|n| writing_accounts(&router, n * 1_000_000, stop.clone(), written.clone())).collect();
    tokio::time::sleep(Duration::from_millis(300)).await;
    administrator.admin().shard_database("shop", 4, &[("accounts", &["id"]), ("items", &[])]).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.await.unwrap();
    }
    let record = catalog.read("shop").unwrap().unwrap();
    assert_eq!(record.shards, [2, 2, 2, 2]);
    assert!(record.split.is_empty());
    // Every row once, in the shard its key says.
    let held = accounts_by_shard(&router, 4).await?;
    let written = written.lock().unwrap();
    assert!(written.inserted.len() > 20 && !written.removed.is_empty(), "{} writes and {} removals were answered", written.inserted.len(), written.removed.len());
    for (n, ids) in held.iter().enumerate() {
        assert!(ids.iter().all(|id| hoie_database::shard_of(&[Value::Int(*id)], 4) == n as u32), "shard {n} holds a row of another");
    }
    let all: BTreeSet<i64> = held.iter().flatten().copied().collect();
    assert_eq!(all.len(), held.iter().map(BTreeSet::len).sum::<usize>(), "a row is in two shards");
    assert!((0..2_000).all(|id| all.contains(&id)), "a row there before is missing");
    let lost: Vec<i64> = written.kept().into_iter().filter(|id| !all.contains(id)).collect();
    assert!(lost.is_empty(), "answered and not there: {lost:?}");
    let back: Vec<i64> = written.removed.iter().filter(|id| all.contains(id)).copied().collect();
    assert!(back.is_empty(), "removed, answered, and there: {back:?}");
    drop(written);
    // One database to whoever connects to it, with its reference table
    // whole on every shard.
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(again(true, || ids_of(&shop, "accounts")).await?, all);
    for n in 0..4 {
        let shard = Client::connect_url(&url(&router, &format!("shop--{n}"))).await?;
        assert_eq!(ids_of(&shard, "items").await?, BTreeSet::from([1]));
    }
    // Asked again, it is as it is.
    administrator.admin().shard_database("shop", 4, &[]).await?;
    assert_eq!(catalog.read("shop").unwrap().unwrap().shards, [2, 2, 2, 2]);
    Ok(())
}

// R-O29. A client that read the shard map before a split sends what it
// asks by that map: a shard that no longer holds the rows a statement
// names by their key refuses it, and the client reads the map again.
// A row read by its key is found, and one changed or removed by its key
// is changed or removed, where a shard that took the statement for its
// own would have found no such row and said so.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_whose_map_is_from_before_a_split_reaches_the_rows_it_names() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(accounts()).await?;
    shop.create_table(items()).await?;
    shop.insert((0..64i64).fold(Insert::into("accounts").columns(["id", "balance"]), |insert, id| insert.values([Value::Int(id), Value::Int(1)]))).await?;
    administrator.admin().shard_database("shop", 1, &[("accounts", &["id"]), ("items", &[])]).await?;
    // Seven clients that know the map of one shard, by which every row
    // is shard 0's.
    let mut early = Vec::new();
    for _ in 0..7 {
        let client = Client::connect_url(&url(&router, "shop")).await?;
        assert_eq!(client.query(Query::table("accounts").key([0])).await?.len(), 1);
        early.push(client);
    }
    administrator.admin().shard_database("shop", 4, &[]).await?;
    // Each lets go of its connections, which the split closed, and
    // keeps its map. A key that is shard 0's by either map is read on
    // the shard 0 that is now.
    let zero = (0..64i64).find(|id| hoie_database::shard_of(&[Value::Int(*id)], 4) == 0).unwrap();
    for client in &early {
        client.close();
        assert_eq!(again(true, || client.query(Query::table("accounts").key([zero]))).await?.len(), 1);
    }
    // Rows that are another shard's than 0 now.
    let moved: Vec<i64> = (1..64).filter(|id| hoie_database::shard_of(&[Value::Int(*id)], 4) != 0).take(4).collect();
    assert_eq!(early[0].query(Query::table("accounts").key([moved[0]])).await?.len(), 1, "read by its key");
    assert_eq!(early[1].update(Update::table("accounts").key([moved[1]]).set("balance", 5)).await?.affected(), 1, "changed by its key");
    assert_eq!(early[2].delete(Delete::from("accounts").key([moved[2]])).await?.affected(), 1, "removed by its key");
    let counted = early[3].query(Query::table("accounts").key([moved[3]]).select("n", count())).await?;
    assert_eq!(counted.one()?.get::<i64>("n")?, 1, "counted by its key");
    // And named by a filter that gives the shard key one value.
    let named: Vec<i64> = (1..64).filter(|id| hoie_database::shard_of(&[Value::Int(*id)], 4) != 0 && !moved.contains(id)).take(3).collect();
    let by = |id: i64| col("id").eq(id);
    assert_eq!(early[4].query(Query::table("accounts").planned().filter(by(named[0]))).await?.len(), 1, "read by its filter");
    assert_eq!(early[5].update(Update::table("accounts").planned().filter(by(named[1])).set("balance", 6)).await?.affected(), 1, "changed by its filter");
    assert_eq!(early[6].delete(Delete::from("accounts").planned().filter(by(named[2]))).await?.affected(), 1, "removed by its filter");
    let fresh = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(column::<i64>(&fresh.query(Query::table("accounts").key([moved[1]])).await?, "balance"), [5]);
    assert!(fresh.query(Query::table("accounts").key([moved[2]])).await?.is_empty());
    assert_eq!(column::<i64>(&fresh.query(Query::table("accounts").key([named[1]])).await?, "balance"), [6]);
    assert!(fresh.query(Query::table("accounts").key([named[2]])).await?.is_empty());
    assert_eq!(again(true, || ids_of(&fresh, "accounts")).await?.len(), 62);
    Ok(())
}

/// Held for reading by the tests of how databases are given for the load
/// on the servers, and of how soon a silent server stops answering,
/// which depend on how fast the machine answers (for writing by the one
/// that counts what is given to the database), and for
/// writing by a test that loads the machine all it can: the two do not
/// run at once.
static LOAD: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// How long a writer of `noting` waits for one insert's answer before
/// it notes the row as never answered and goes on: far longer than any
/// step of a split, a merge or a move makes a write wait.
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);

/// The rows a writer was answered for, each with when.
type Answered = Arc<Mutex<Vec<(i64, std::time::Instant)>>>;

/// The rows whose insert `noting` was not answered within
/// `ANSWERED_WITHIN`.
static UNANSWERED: Mutex<Vec<i64>> = Mutex::new(Vec::new());

/// Writes rows to the table `notes` of `shop` all the while, from
/// `writers` clients, each its own run of ids: each answered one is
/// noted with when it was answered, and one not answered within
/// `ANSWERED_WITHIN` in `UNANSWERED`.
fn noting(shop: &Client, writers: usize, from: i64, stop: &Arc<AtomicBool>, answered: &Answered, pause: Duration) -> Vec<tokio::task::JoinHandle<()>> {
    (0..writers as i64)
        .map(|writer| {
            let (shop, stop, answered) = (shop.clone(), stop.clone(), answered.clone());
            tokio::spawn(async move {
                let mut id = from + writer * 10_000_000;
                while !stop.load(Ordering::Relaxed) {
                    id += 1;
                    match tokio::time::timeout(ANSWERED_WITHIN, shop.insert(Insert::into("notes").set("id", id).set("body", "x"))).await {
                        Ok(Ok(_)) => answered.lock().unwrap().push((id, std::time::Instant::now())),
                        // Not answered: it may be there or not.
                        Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(2)).await,
                        Err(_) => UNANSWERED.lock().unwrap().push(id),
                    }
                    if !pause.is_zero() {
                        tokio::time::sleep(pause).await;
                    }
                }
            })
        })
        .collect()
}

/// Stops the writers of a test that fails, so that its servers are let
/// go of with nothing waiting on them.
struct Stopping(Arc<AtomicBool>);

impl Drop for Stopping {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Has sharded database `name`, of `from` shards, split until it has
/// `to`, one split to a request: however long all of them take, each is
/// answered in the time a client waits for one.
async fn split_one_by_one(administrator: &Client, name: &str, from: u32, to: u32) -> DbResult<()> {
    for shards in from + 1..=to {
        administrator.admin().shard_database(name, shards, &[]).await?;
    }
    Ok(())
}

fn notes() -> TableDef {
    TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"])
}

/// Checks that every insert of rows of `ids` was answered, whatever it
/// answered, and says where each shard of `shop` is where one was not.
fn none_unanswered(catalog: &Catalog, ids: std::ops::Range<i64>) {
    let stuck: Vec<i64> = UNANSWERED.lock().unwrap().iter().copied().filter(|id| ids.contains(id)).collect();
    if stuck.is_empty() {
        return;
    }
    let bits = catalog.read("shop").unwrap().map(|record| record.shards).unwrap_or_default();
    let shards: Vec<String> = stuck.iter().map(|id| format!("{id} in shop--{}", database_protocol_shard_of(&bits, *id))).collect();
    let records: Vec<String> = (0..bits.len() as u32).map(|n| catalog.read(&format!("shop--{n}")).unwrap().map_or("none".into(), |record| format!("{n}: {} loaded {} copies {} followers {:?}", record.node, record.loaded, record.copies, record.followers))).collect();
    panic!("{} inserts were not answered within {ANSWERED_WITHIN:?}: {shards:?}; the map {bits:?}, the shards {records:?}", stuck.len());
}

/// Checks that every row that was answered is in `notes`.
async fn every_answered_row(shop: &Client, answered: &Answered) -> DbResult<usize> {
    let read = again(true, || shop.query(Query::table("notes").whole().select("id", col("id"))));
    let there: BTreeSet<i64> = column::<i64>(&tokio::time::timeout(Duration::from_secs(60), read).await.expect("the rows read within a minute")?, "id").into_iter().collect();
    let answered: Vec<i64> = answered.lock().unwrap().iter().map(|(id, _)| *id).collect();
    let lost: Vec<i64> = answered.iter().copied().filter(|id| !there.contains(id)).collect();
    if !lost.is_empty() {
        // Whether they are lost, or the read missed them: each read again
        // by its key, and all of them by a second read of every row.
        let mut by_key = Vec::new();
        for id in lost.iter().take(10) {
            let found = again(true, || shop.query(Query::table("notes").key([*id]))).await.map(|rows| rows.len());
            by_key.push((*id, found.map_err(|e| e.message)));
        }
        let again_read = again(true, || shop.query(Query::table("notes").whole().select("id", col("id")))).await.map(|rows| column::<i64>(&rows, "id").into_iter().collect::<BTreeSet<i64>>());
        let still = again_read.as_ref().map(|there| lost.iter().filter(|id| !there.contains(id)).count());
        panic!("{} of the {} rows answered are not there: {:?}; read again by their keys, the first ten find {by_key:?}; read whole again, {still:?} are still not there", lost.len(), answered.len(), &lost[..lost.len().min(10)]);
    }
    Ok(answered.len())
}

// R-O34. A sharded database made with one shard, under a load that
// grows, is split by its server: its shards' commits are what split
// them, with nobody asking. Servers added afterwards are each given
// shards, and answer a share of the writes, with every answered row kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_of_one_shard_under_a_growing_load_is_split_and_spread_over_the_servers_added() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    // Eight writers and four servers: not beside a test of placement's
    // timing, which they would slow.
    let _alone = LOAD.write().await;
    // The load is the test's own, paced: a shard that commits 20
    // transactions a second is split, two under 5 merged, and a server
    // that answers 10 requests a second gives shards away. What is
    // checked is what the policy does with that load, which any machine
    // that writes a hundred rows a second makes, not how fast it is: the
    // shards it splits to stay far above what merges them.
    shared.split = (0, 20);
    shared.worth_balancing = 10;
    shared.sync = false;
    let mut servers = vec![shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 1).await?;
    let shop = Client::connect_url(&format!("{}?pool=24", url(&router, "shop"))).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    let shards = || catalog.read("shop").unwrap().map_or(0, |record| record.shards.len());
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let answered: Answered = Arc::default();
    // A writer at no more than 5 commits a second splits nothing.
    let mut writing = noting(&shop, 1, 1_000_000_000, &stop, &answered, Duration::from_millis(200));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(shards(), 1, "split under a load below what splits a shard");
    // Then more writers, one at a time, each at no more than about 100
    // commits a second, until the database has four shards or more; and
    // then the rest of eight, so that each shard, wherever it goes, stays
    // above what merges it.
    for more in 1..=8 {
        writing.extend(noting(&shop, 1, 1_000_000_000 + i64::from(more) * 100_000_000, &stop, &answered, Duration::from_millis(10)));
        let began = std::time::Instant::now();
        while shards() < 4 && began.elapsed() < Duration::from_secs(15) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let split = shards();
    assert!(split >= 4, "the database has {split} shards under the load of nine writers");
    none_unanswered(&catalog, 1_000_000_000..2_000_000_000);
    // Every number below the count is a shard.
    let record = catalog.read("shop").unwrap().unwrap();
    assert!((0..record.shards.len() as u32).all(|n| u64::from(n) < 1u64 << record.shards[n as usize]), "{:?}", record.shards);
    // Three servers added: each is given shards, and answers a share.
    for _ in 0..3 {
        servers.push(shared.node(Duration::ZERO).await);
    }
    let node_of = |name: &str| catalog.read(name).unwrap().filter(|record| record.loaded).map(|record| record.node).unwrap_or_default();
    let began = std::time::Instant::now();
    let shared_out = loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let bits = catalog.read("shop").unwrap().unwrap().shards;
        let places: Vec<String> = (0..bits.len() as u32).map(|n| node_of(&format!("shop--{n}"))).collect();
        if servers.iter().all(|server| places.contains(&at(server))) {
            break places;
        }
        if began.elapsed() > Duration::from_secs(60) {
            let records: Vec<String> = (0..bits.len() as u32).map(|n| catalog.read(&format!("shop--{n}")).unwrap().map_or("none".into(), |record| format!("{n}: {} loaded {} last {}", record.node, record.loaded, record.last))).collect();
            panic!("a minute after three servers were added, the shards are at {records:?}, and the servers say they answer {:?}", catalog.rates().unwrap());
        }
    };
    // And the writes are spread over them: in the last two seconds, each
    // server answered some of them, within a minute of their being added.
    let sharing = std::time::Instant::now();
    let by_server = loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let since = std::time::Instant::now() - Duration::from_secs(2);
        let lately: Vec<i64> = answered.lock().unwrap().iter().filter(|(_, at)| *at > since).map(|(id, _)| *id).collect();
        let map = catalog.read("shop").unwrap().unwrap().shards;
        let mut by_server: Vec<usize> = vec![0; servers.len()];
        for id in &lately {
            let node = node_of(&format!("shop--{}", database_protocol_shard_of(&map, *id)));
            if let Some(n) = servers.iter().position(|server| at(server) == node) {
                by_server[n] += 1;
            }
        }
        if by_server.iter().all(|rows| *rows > 0) || sharing.elapsed() > Duration::from_secs(60) {
            break by_server;
        }
    };
    // The sooner the servers have got here, the fewer rows were written
    // on the way: the rest, for the check of them all below, are waited
    // for.
    let began = std::time::Instant::now();
    while answered.lock().unwrap().len() <= 1_000 {
        assert!(began.elapsed() < Duration::from_secs(60), "nine writers were answered {} rows, a minute after the shards were spread", answered.lock().unwrap().len());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    none_unanswered(&catalog, 1_000_000_000..2_000_000_000);
    assert!(by_server.iter().all(|rows| *rows > 0), "the rows answered in the last two seconds, by server: {by_server:?}, with the shards at {shared_out:?}");
    let rows = every_answered_row(&shop, &answered).await?;
    assert!(rows > 1_000, "{rows} rows were answered");
    // A server dropped stops after the test that held it, and these
    // checkpoint what eight writers gave them meanwhile: not beside a
    // test of placement's timing, which waits for the load lock. (Not
    // `stop`, which lets each shard go: with all of its servers
    // stopping at once, a shard waits for followers that are gone.)
    drop(servers);
    tokio::time::sleep(Duration::from_secs(5)).await;
    Ok(())
}

/// The shard of a sharded database whose shards hold `bits` that holds
/// the row of id `id`.
fn database_protocol_shard_of(bits: &[u8], id: i64) -> u32 {
    // The low 31 bits of its key's hash: as many as a shard holds.
    let hash = hoie_database::shard_of(&[Value::Int(id)], 1 << 31);
    (0..bits.len() as u32).find(|n| hash & ((1u32 << bits[*n as usize]) - 1) == *n & ((1u32 << bits[*n as usize]) - 1)).unwrap()
}

// R-O34. Shards split many times in a row: a statement for all of them,
// alone or in a batch, is sent again by the map as it then is as often as
// it changes under it, and answered of every row. Many ask at once, as a
// second split has to fall within one try for one try more to be too few.
// (`Unavailable`, while a shard is taken up, is asked again by the client.)
#[tokio::test(flavor = "multi_thread")]
async fn statements_for_every_shard_are_answered_while_shards_are_split_many_times_in_a_row() -> DbResult<()> {
    // Asked and written to without a pause: not beside a test of
    // placement's timing.
    let _alone = LOAD.write().await;
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?pool=24", url(&router, "shop"))).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    shop.insert((1..=400i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("before".into())]))).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let every = || Query::table("notes").whole().select("id", col("id"));
    let asking: Vec<_> = (0..12)
        .map(|n| {
            let (shop, stop) = (shop.clone(), stop.clone());
            tokio::spawn(async move {
                let mut refused = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let answered = match n % 4 {
                        0 => again(true, || shop.batch(Batch::new().add(every()).add(every()))).await.map(|answers| answers.iter().map(|rows| rows.len()).collect::<Vec<_>>()),
                        _ => again(true, || shop.query(every())).await.map(|rows| vec![rows.len()]),
                    };
                    match answered {
                        Ok(rows) => assert!(rows.iter().all(|rows| *rows == 400), "{rows:?} rows of 400"),
                        Err(e) => refused.push(format!("{:?}: {}", e.code, e.message)),
                    }
                }
                refused
            })
        })
        .collect();
    let split = split_one_by_one(&admin(&router).await, "shop", 2, 16).await;
    stop.store(true, Ordering::Relaxed);
    split?;
    let mut refused = Vec::new();
    for asked in asking {
        refused.extend(asked.await.unwrap());
    }
    assert!(refused.is_empty(), "{} were refused: {:?}", refused.len(), &refused[..refused.len().min(5)]);
    Ok(())
}

// R-O29. Shards are split while writes for several of them run: each half
// is given the votes and the outcomes of the transactions that were under
// way, so no split fails for them, every write is there whole or not at
// all, and no half goes on waiting for an outcome it was already given,
// which would hold the rows of that transaction for ever.
#[tokio::test(flavor = "multi_thread")]
async fn shards_are_split_while_writes_for_several_of_them_run() -> DbResult<()> {
    // Asked and written to without a pause: not beside a test of
    // placement's timing.
    let _alone = LOAD.write().await;
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?pool=24", url(&router, "shop"))).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    let insert = |ids: std::ops::Range<i64>| ids.fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("before".into())]));
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    // Sixteen rows a write, on several shards: the first id of each that
    // was answered, and of each whose connection broke under it, of
    // which it is not said whether it is there.
    let writing: Vec<_> = (1..=4i64)
        .map(|n| {
            let (shop, stop) = (shop.clone(), stop.clone());
            tokio::spawn(async move {
                let (mut there, mut unknown) = (Vec::new(), Vec::new());
                let mut next = 1_000_000 * n;
                while !stop.load(Ordering::Relaxed) {
                    match again(false, || shop.insert(insert(next..next + 16))).await {
                        Ok(_) => there.push(next),
                        // The map changed twice under it, or a shard was
                        // not to be had: nothing of it took effect, and the
                        // same rows are written again.
                        Err(e) if matches!(e.code, ErrorCode::WrongShard | ErrorCode::Unavailable) => continue,
                        Err(e) if e.code == ErrorCode::Connection => unknown.push(next),
                        Err(e) => return Err(e),
                    }
                    next += 16;
                }
                Ok((there, unknown))
            })
        })
        .collect();
    let split = split_one_by_one(&admin(&router).await, "shop", 2, 16).await;
    stop.store(true, Ordering::Relaxed);
    let mut wrote = Vec::new();
    for written in writing {
        wrote.push(written.await.unwrap());
    }
    none_waited_for(&router, shared.catalog().read("shop").unwrap().unwrap().shards.len()).await?;
    split?;
    let (mut there, mut unknown) = (Vec::new(), Vec::new());
    for wrote in wrote {
        let (yes, maybe) = wrote?;
        there.extend(yes);
        unknown.extend(maybe);
    }
    assert!(!there.is_empty(), "no write was answered");
    each_there_once(&shop, 0, &there, &unknown).await
}

/// Checks that no shard of `shop`, of `shards`, keeps a vote on a
/// transaction that has ended: with no write under way, it has none.
async fn none_waited_for(router: &Router, shards: usize) -> DbResult<()> {
    for n in 0..shards {
        let began = std::time::Instant::now();
        loop {
            // Asked anew each time: a shard just split or merged may be on
            // its way to be taken up, and says to connect again.
            let asked = async { waiting_on(&Client::connect_url(&url(router, &format!("shop--{n}"))).await?).await };
            let waiting = match asked.await {
                Ok(0) => break,
                Err(e) if !matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection) => return Err(e),
                waiting => waiting.map_err(|e| e.message),
            };
            assert!(began.elapsed() < Duration::from_secs(30), "shard {n} waits for the outcome of a transaction that ended half a minute ago: {waiting:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    Ok(())
}

/// Checks that `notes` holds, beside `others` rows, the sixteen rows from
/// each id of `there`, all or none of those from each of `unknown`, and
/// none twice; and that every row of it can be written.
async fn each_there_once(shop: &Client, others: usize, there: &[i64], unknown: &[i64]) -> DbResult<()> {
    let ids = column::<i64>(&again(true, || shop.query(Query::table("notes").whole().select("id", col("id")))).await?, "id");
    let found: BTreeSet<i64> = ids.iter().copied().collect();
    assert_eq!(found.len(), ids.len(), "a row is there twice");
    let whole = |start: &i64| (*start..*start + 16).filter(|id| found.contains(id)).count();
    assert!(there.iter().all(|start| whole(start) == 16), "an answered write is not there whole");
    assert!(unknown.iter().all(|start| matches!(whole(start), 0 | 16)), "a write is there in part");
    assert_eq!(ids.len(), others + there.len() * 16 + unknown.iter().map(whole).sum::<usize>());
    let changed = again(false, || shop.update(Update::table("notes").whole().set("body", "after"))).await?;
    assert_eq!(changed.affected() as usize, ids.len());
    Ok(())
}

// R-O34. Two shards are merged while transactions run on both: ones that
// write rows of both, ones that write none, and ones that are refused.
// The merged shard is given the votes and the outcomes of each, so the
// merge is done, every answered write is there once, and the shard waits
// for no transaction that has ended.
#[tokio::test(flavor = "multi_thread")]
async fn two_shards_are_merged_while_writes_for_both_of_them_run() -> DbResult<()> {
    let _alone = LOAD.write().await;
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    // Merged under 16 MB and 2,500 commits a second each.
    shared.split = (64 << 20, 10_000);
    let _node = shared.node(Duration::from_secs(600)).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    let insert = |ids: std::ops::Range<i64>| ids.fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("before".into())]));
    shop.insert(insert(0..16)).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    // In bursts, with moments between them when none is under way: a merge
    // waits for one. And mostly ones that write nothing, whose votes and
    // outcomes are all that a shard's log has of them.
    let from = std::time::Instant::now();
    let writing: Vec<_> = (1..=6i64)
        .map(|n| {
            let (shop, stop) = (shop.clone(), stop.clone());
            tokio::spawn(async move {
                let (mut there, mut unknown) = (Vec::new(), Vec::new());
                let mut next = 1_000_000 * n;
                while !stop.load(Ordering::Relaxed) {
                    if from.elapsed().as_millis() % 500 > 350 {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        continue;
                    }
                    next += 16;
                    // The first id of sixteen rows, for a write of them.
                    let (rows, wrote) = match next / 16 % 16 {
                        0 => (Some(next), again(false, || shop.insert(insert(next..next + 16))).await),
                        // On both shards, and of a row of neither.
                        1..=13 => (None, again(false, || shop.update(Update::table("notes").whole().filter(col("body").eq("no row's")).set("body", "x"))).await),
                        // Of rows that are there, on both.
                        _ => match again(false, || shop.insert(insert(0..16))).await {
                            Err(e) if e.code == ErrorCode::UniqueViolation => continue,
                            Ok(_) => panic!("rows that were there were inserted"),
                            refused => (None, refused),
                        },
                    };
                    match wrote {
                        Ok(_) => there.extend(rows),
                        // The map changed under it, or a shard was not to be
                        // had: nothing took effect, as the count at the end
                        // is to show.
                        Err(e) if matches!(e.code, ErrorCode::WrongShard | ErrorCode::Unavailable) => {}
                        Err(e) if e.code == ErrorCode::Connection => unknown.extend(rows),
                        Err(e) => return Err(e),
                    }
                }
                Ok((there, unknown))
            })
        })
        .collect();
    let began = std::time::Instant::now();
    while catalog.read("shop").unwrap().unwrap().shards.len() > 1 {
        assert!(began.elapsed() < Duration::from_secs(150), "the two shards are not merged after two and a half minutes");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.store(true, Ordering::Relaxed);
    let (mut there, mut unknown) = (Vec::new(), Vec::new());
    for wrote in writing {
        let (yes, maybe) = wrote.await.unwrap()?;
        there.extend(yes);
        unknown.extend(maybe);
    }
    none_waited_for(&router, 1).await?;
    assert!(!there.is_empty(), "no write was answered");
    each_there_once(&shop, 16, &there, &unknown).await
}

// R-O34. Two shards that hold and commit little are merged into one by
// themselves, the one on another server given to the server of the
// other first, while rows are written to both: every answered row is
// there, a client whose map is from before the merge carries on, and
// the shard that is gone answers that it is no shard of the map.
#[tokio::test(flavor = "multi_thread")]
async fn two_shards_that_hold_and_commit_little_are_merged_with_every_answered_row() -> DbResult<()> {
    // Waited for before there are shards to merge: they are merged a
    // minute after they are made, and those that load the machine can
    // take longer than that, one after the other.
    let loading = LOAD.write().await;
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    // Merged under 16 MB and 2,500 commits a second each.
    shared.split = (64 << 20, 10_000);
    let servers = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    // Each shard on a server of its own: the last is given to the other
    // shard's server to be merged there.
    let direct = |server: &TestServer| {
        let url = format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}", server.port);
        async move { Client::connect_url(&url).await }
    };
    for (n, server) in servers.iter().enumerate() {
        let name = format!("shop--{n}");
        let holder = catalog.read(&name).unwrap().filter(|record| record.loaded).map(|record| record.node);
        if holder.as_deref() != Some(at(server).as_str()) {
            if let Some(holder) = servers.iter().find(|other| Some(at(other)) == holder) {
                direct(holder).await?.admin().detach(&name).await?;
            }
            direct(server).await?.admin().attach(&name, false).await?;
        }
        assert_eq!(catalog.read(&name).unwrap().unwrap().node, at(server));
    }
    // Rows in both, by a client that knows the map of two shards, and
    // more written all the while, from before anything that takes long
    // on a slow machine: the shards are written to when they are merged.
    shop.insert((1..=400i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("before".into())]))).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let answered: Answered = Arc::new(Mutex::new((1..=400).map(|id| (id, std::time::Instant::now())).collect()));
    let writing = noting(&shop, 2, 1_000, &stop, &answered, Duration::from_millis(5));
    // And a table that is scanned, read by columns on both servers when
    // they are merged (R-O36).
    shop.create_sharded_table(TableDef::new("readings").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("kind", Type::Int)).column(ColumnDef::new("filler", Type::Text)).primary_key(["id"]), ["id"]).await?;
    for start in (0..6_000i64).step_by(500) {
        shop.insert((start..start + 500).fold(Insert::into("readings").columns(["id", "kind", "filler"]), |insert, id| insert.values([Value::Int(id), Value::Int(id % 7), Value::Text("r".repeat(300))]))).await?;
    }
    let by_kind = || Query::table("readings").planned().group_by([col("kind")]).select("kind", col("kind")).select("n", count()).select("ids", sum(col("id"))).order_by(col("kind"));
    let readings = format!("{:?}", shop.query(by_kind()).await?);
    let kept = std::time::Instant::now();
    while rows_kept_as_columns(&at(&servers[0]), "shop").await? + rows_kept_as_columns(&at(&servers[1]), "shop").await? < 6_000 {
        assert!(kept.elapsed() < Duration::from_secs(30), "columns are not kept of both shards");
        assert_eq!(format!("{:?}", shop.query(by_kind()).await?), readings);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(loading);
    let began = std::time::Instant::now();
    while catalog.read("shop").unwrap().unwrap().shards.len() > 1 {
        // A minute after each server first saw the map, and a few looks.
        assert!(began.elapsed() < Duration::from_secs(150), "the two shards are not merged after two and a half minutes: {:?}", catalog.read("shop").unwrap().unwrap().shards);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let while_two = answered.lock().unwrap().len();
    let merged = catalog.read("shop").unwrap().unwrap();
    assert_eq!(merged.shards, [0]);
    // The record that says the shard merged in is gone is written just
    // after the database's.
    until("the shard merged in to have no live record", || catalog.read("shop--1").unwrap().is_none()).await;
    // Writes go on after it, by the client whose map had two shards.
    // Within a second where the archive is files, with which a merge has
    // been seen to hold writes up for 50 ms. Over a store it waits for
    // the store's answers, 0.6 s of them and 2 s beside a test that loads
    // the store: there, within ten.
    let within = Duration::from_secs(if std::env::var_os("DATABASE_TEST_OBJECTS_ENDPOINT").is_some() { 10 } else { 1 });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = answered.lock().unwrap().len();
    let began = std::time::Instant::now();
    while answered.lock().unwrap().len() == after && began.elapsed() < within {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let mut times: Vec<std::time::Instant> = answered.lock().unwrap().iter().skip(400).map(|(_, at)| *at).collect();
    times.sort();
    let pause = times.windows(2).map(|two| two[1] - two[0]).max().unwrap_or_default();
    println!("{} writes answered, the longest pause between two {pause:?}, and none for {:?} until now", times.len(), times.last().map(|last| last.elapsed()));
    assert!(answered.lock().unwrap().len() > after, "no write was answered in the {within:?} from a second after the merge");
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    none_unanswered(&catalog, 1_000..100_000_000);
    every_answered_row(&shop, &answered).await?;
    // Two hundred in the minute before they are merged, of the many
    // thousands there is time for.
    assert!(while_two > 600, "the shards were hardly written to before they were merged: {while_two} rows were answered by then");
    for _ in 0..4 {
        assert_eq!(format!("{:?}", shop.query(by_kind()).await?), readings);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // A connection to the shard that is gone is refused each statement as
    // a row that is not its own is, which has a client read its map again.
    let gone = Client::connect_url(&url(&router, "shop--1")).await?;
    let refused = gone.query(Query::table("notes").whole()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::WrongShard, "{refused:?}");
    // And with the wrong password, it is refused as any database is.
    let wrong = Client::connect_url(&format!("database://shop--1:wrong@{}", router.addr())).await;
    assert_eq!(wrong.err().map(|e| e.code), Some(ErrorCode::AccessDenied));
    // Merged, it is under what splits one, and stays one shard.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(catalog.read("shop").unwrap().unwrap().shards, [0]);
    drop(servers);
    Ok(())
}

/// Not a test: a sharded database made with one shard on one server,
/// written to by `CLUSTER_WRITERS` clients (8) with no pause, at the
/// servers' own settings (a look every five seconds, a shard split at
/// 5,000 commits a second); once it has not been split for twenty
/// seconds, three servers are added. Says when each split came, when
/// each server added was given its first shard and when the four
/// answered about as much, and the longest a writer waited. Every
/// answered row is checked to be there. `docs/PERFORMANCE.md`, "Shards
/// split and merged by themselves", has a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_growing_by_itself_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_growing_by_itself_costs() -> DbResult<()> {
    use std::time::Instant;
    let writers: usize = std::env::var("CLUSTER_WRITERS").ok().and_then(|n| n.parse().ok()).unwrap_or(8);
    let mut shared = Shared::new();
    let defaults = ClusterConfig::new("", "");
    (shared.balance, shared.split) = (defaults.balance, (defaults.split_bytes, defaults.split_commits));
    let mut servers = vec![shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 1).await?;
    let shop = Client::connect_url(&format!("{}?pool={}", url(&router, "shop"), writers * 3)).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let answered: Arc<Mutex<Vec<(i64, Instant)>>> = Arc::default();
    let began = Instant::now();
    let writing: Vec<_> = (0..writers).flat_map(|n| noting(&shop, 1, n as i64 * 100_000_000, &stop, &answered, Duration::ZERO)).collect();
    let shards = || catalog.read("shop").unwrap().map_or(0, |record| record.shards.len());
    let rate = |answered: &Arc<Mutex<Vec<(i64, Instant)>>>| answered.lock().unwrap().iter().rev().take_while(|(_, at)| at.elapsed() < Duration::from_secs(1)).count();
    let (mut count, mut since) = (1, Instant::now());
    while since.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if shards() != count {
            count = shards();
            since = Instant::now();
            println!("{:>6.1} s: {count} shards, {} rows answered in the last second", began.elapsed().as_secs_f64(), rate(&answered));
        }
        assert!(began.elapsed() < Duration::from_secs(600), "still splitting after ten minutes");
    }
    println!("{:>6.1} s: {count} shards for twenty seconds, {} rows a second; three servers added", began.elapsed().as_secs_f64(), rate(&answered));
    let added = Instant::now();
    for _ in 0..3 {
        servers.push(shared.node(Duration::ZERO).await);
    }
    let node_of = |name: &str| catalog.read(name).unwrap().filter(|record| record.loaded).map(|record| record.node).unwrap_or_default();
    let mut first: Vec<Option<Duration>> = vec![None; 3];
    let mut even = None;
    while added.elapsed() < Duration::from_secs(90) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let bits = catalog.read("shop").unwrap().unwrap().shards;
        let places: Vec<String> = (0..bits.len() as u32).map(|n| node_of(&format!("shop--{n}"))).collect();
        for (n, server) in servers[1..].iter().enumerate() {
            if first[n].is_none() && places.contains(&at(server)) {
                first[n] = Some(added.elapsed());
            }
        }
        // Each of the four answers a fifth of the rows of the last second.
        let since = Instant::now() - Duration::from_secs(1);
        let lately: Vec<i64> = answered.lock().unwrap().iter().rev().take_while(|(_, at)| *at > since).map(|(id, _)| *id).collect();
        let mut by_server = vec![0usize; servers.len()];
        for id in &lately {
            let node = &places[database_protocol_shard_of(&bits, *id) as usize];
            if let Some(n) = servers.iter().position(|server| at(server) == *node) {
                by_server[n] += 1;
            }
        }
        if even.is_none() && !lately.is_empty() && by_server.iter().all(|rows| rows * 5 >= lately.len()) {
            even = Some((added.elapsed(), by_server.clone(), bits.len()));
        }
    }
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    println!("the servers added were given their first shard after {first:?}; each of the four answered a fifth of the rows after {even:?}");
    // Each writer waits for one row at a time: the longest between two
    // of its rows answered is the longest it waited.
    let mut longest: Vec<Duration> = (0..writers as i64)
        .map(|n| {
            let times: Vec<Instant> = answered.lock().unwrap().iter().filter(|(id, _)| id / 100_000_000 == n).map(|(_, at)| *at).collect();
            times.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or_default()
        })
        .collect();
    longest.sort();
    println!("the longest each writer waited for a row: {longest:?}");
    let rows = every_answered_row(&shop, &answered).await?;
    println!("{rows} rows were answered, and every one is there; the database has {} shards", shards());
    drop(servers);
    Ok(())
}

/// A sharded database of two shards on one server of three, each shard
/// written to by two clients (paced, in a test), the cluster's archive and
/// catalog in the stand-in store, which answers each request `latency`
/// late: the server gives one shard to another for its load. With
/// `copies` 3, by the shard's log (`cluster::hand_over`); with 1,
/// through the archive. With `fourth`, a fourth server is started once
/// the shards are on the first, under an address before the others', so
/// that it is the one given a shard, and keeps none of its log yet.
/// Returns the longest the shard that moved went without an answered
/// write, from a second before it moved, and whether it went by its log;
/// every answered row is checked to be there.
#[cfg(feature = "objects")]
async fn moved(copies: u8, latency: u64, fourth: bool, paced: bool, based: bool) -> DbResult<(Duration, bool)> {
    use std::time::Instant;
    let mut shared = Shared::new();
    (shared.balance, shared.copies) = (Duration::from_millis(250), copies);
    // Paced, as a test is: each writer at no more than about 200 commits a
    // second, and a server that answers 20 requests a second gives a shard
    // away, which any machine clears. Else, as the measurement is: each
    // as fast as it is answered, and a server gives at the 200 it does by
    // default.
    let pause = if paced {
        (shared.worth_balancing, shared.sync) = (20, false);
        Duration::from_millis(5)
    } else {
        Duration::ZERO
    };
    let mut servers = vec![shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?pool=8", url(&router, "shop"))).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    // Both on the first server, which then gives neither away for a
    // minute: a database is not given away by the server it was given
    // to a moment ago.
    let direct = |server: &TestServer| {
        let url = format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}", server.port);
        async move { Client::connect_url(&url).await }
    };
    for name in ["shop--0", "shop--1"] {
        if let Some(holder) = servers.iter().find(|server| catalog.read(name).unwrap().is_some_and(|record| record.loaded && record.node == at(server))) {
            if holder.port == servers[0].port {
                continue;
            }
            direct(holder).await?.admin().detach(name).await?;
        }
        let taking = direct(&servers[0]).await?;
        again(false, || {
            let taking = taking.clone();
            async move { taking.admin().attach(name, false).await }
        })
        .await?;
    }
    if based {
        quiet_base(&direct(&servers[0]).await?, &["shop--0", "shop--1"]).await?;
    }
    if fourth {
        // The others' ports are from 20,000: one under that is first.
        let port = (10_000..20_000).find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok()).expect("a free port");
        servers.push(shared.node_on(TempDir::new(), port, Duration::ZERO).await);
    }
    if let Some(faults) = &shared.store.faults {
        faults.latency.store(latency * 1000, Ordering::Relaxed);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let answered: Vec<Answered> = (0..2).map(|_| Arc::default()).collect();
    let mut writing = Vec::new();
    for shard in 0..2u32 {
        for writer in 0..2i64 {
            let (shop, stop, answered) = (shop.clone(), stop.clone(), answered[shard as usize].clone());
            writing.push(tokio::spawn(async move {
                let mut id = 3_000_000_000 + writer * 100_000_000;
                while !stop.load(Ordering::Relaxed) {
                    id = (id + 1..).find(|id| hoie_database::shard_of(&[Value::Int(*id)], 2) == shard).unwrap();
                    match tokio::time::timeout(ANSWERED_WITHIN, shop.insert(Insert::into("notes").set("id", id).set("body", "x"))).await {
                        Ok(Ok(_)) => answered.lock().unwrap().push((id, Instant::now())),
                        Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(2)).await,
                        Err(_) => UNANSWERED.lock().unwrap().push(id),
                    }
                    if !pause.is_zero() {
                        tokio::time::sleep(pause).await;
                    }
                }
            }));
        }
    }
    let first = at(&servers[0]);
    let began = Instant::now();
    let (shard, moved_at) = loop {
        tokio::time::sleep(Duration::from_millis(5)).await;
        if let Some(shard) = (0..2usize).find(|n| catalog.read(&format!("shop--{n}")).unwrap().is_some_and(|record| record.node != first)) {
            break (shard, Instant::now());
        }
        assert!(began.elapsed() < Duration::from_secs(120), "no shard was given away in two minutes");
    };
    let record = catalog.read(&format!("shop--{shard}")).unwrap().unwrap();
    // Handed by its log, the record that gives it away names the first
    // server as a follower; through the archive, as no server's to keep.
    let by_log = record.followers.contains(&first);
    if fourth {
        assert_eq!(record.node, at(&servers[3]), "the shard was given to a server that kept its log already");
    }
    tokio::time::sleep(Duration::from_secs(3)).await;
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    none_unanswered(&catalog, 3_000_000_000..4_000_000_000);
    if let Some(faults) = &shared.store.faults {
        faults.latency.store(0, Ordering::Relaxed);
    }
    let all: Arc<Mutex<Vec<(i64, Instant)>>> = Arc::new(Mutex::new(answered.iter().flat_map(|rows| rows.lock().unwrap().clone()).collect()));
    every_answered_row(&shop, &all).await?;
    // From a second before the record changed, which the hold comes
    // before.
    let times: Vec<Instant> = answered[shard].lock().unwrap().iter().map(|(_, at)| *at).filter(|at| *at + Duration::from_secs(1) >= moved_at).collect();
    let mut sorted = times;
    sorted.sort();
    drop(servers);
    Ok((sorted.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or_default(), by_log))
}

/// Has the server write a base of each of `names` with no commit since
/// its last checkpoint: a few made while nobody writes come before it.
async fn quiet_base(server: &Client, names: &[&str]) -> DbResult<()> {
    for _ in 0..3 {
        server.admin().checkpoint().await?;
    }
    server.admin().base(names).await?;
    Ok(())
}

// R-O23. A shard whose newest base was written with no commit since its
// checkpoint is split, and its halves are taken up by one server after
// another, with every row.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_whose_base_was_written_while_it_was_quiet_is_split_and_taken_up_again_and_again() -> DbResult<()> {
    let shared = Shared::new();
    let servers = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 1).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    shop.insert((1..=400i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("before".into())]))).await?;
    let answered: Answered = Arc::new(Mutex::new((1..=400).map(|id| (id, std::time::Instant::now())).collect()));
    let mut direct = Vec::new();
    for server in &servers {
        direct.push(Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}", server.port)).await?);
    }
    let holder = |name: &str| {
        let record = catalog.read(name).unwrap().unwrap();
        servers.iter().position(|server| record.loaded && record.node == at(server))
    };
    quiet_base(&direct[holder("shop--0").expect("a server has the shard")], &["shop--0"]).await?;
    administrator.admin().shard_database("shop", 2, &[]).await?;
    every_answered_row(&shop, &answered).await?;
    // Each half to the other server and back, a base written of it
    // first, and then none: the third after it is where it once ended.
    for name in ["shop--0", "shop--1"] {
        for turn in 0..5 {
            if holder(name).is_none() {
                direct[0].admin().attach(name, false).await?;
            }
            let has = holder(name).expect("a server has the half");
            if turn == 0 {
                quiet_base(&direct[has], &[name]).await?;
            }
            direct[has].admin().detach(name).await?;
            // By a client's request, perhaps, to whichever server.
            again(false, || async { direct[1 - has].admin().attach(name, false).await.or_else(|e| if holder(name).is_some() { Ok(()) } else { Err(e) }) }).await?;
        }
    }
    assert_eq!(every_answered_row(&shop, &answered).await?, 400);
    Ok(())
}

// R-O35. A shard whose log other servers keep is given to another server
// by its log: every answered write is there afterwards.
#[cfg(feature = "objects")]
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_is_moved_by_its_log_with_every_answered_write() -> DbResult<()> {
    let _alone = LOAD.write().await;
    let (_, by_log) = moved(3, 0, false, true, false).await?;
    assert!(by_log, "the shard went through the archive");
    Ok(())
}

// R-O35, R-O23. So is one whose newest base was written with no commit
// since its checkpoint.
#[cfg(feature = "objects")]
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_whose_base_was_written_while_it_was_quiet_is_moved_by_its_log() -> DbResult<()> {
    let _alone = LOAD.write().await;
    let (_, by_log) = moved(3, 0, false, true, true).await?;
    assert!(by_log, "the shard went through the archive");
    Ok(())
}

// R-O35. Given to a server that keeps none of its log, the shard has its
// log kept there first, and then moves by it.
#[cfg(feature = "objects")]
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_is_moved_by_its_log_to_a_server_that_kept_none_of_it() -> DbResult<()> {
    let _alone = LOAD.write().await;
    let (_, by_log) = moved(3, 0, true, true, false).await?;
    assert!(by_log, "the shard went through the archive");
    Ok(())
}

/// Not a test: how long a shard refuses writes while it moves to
/// another server, by its log and through the archive, with the archive
/// in the stand-in store `CLUSTER_LATENCY_MS` (20) from the servers.
/// `docs/PERFORMANCE.md`, "A move by the log", has a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster,objects --test cluster what_a_move_costs -- --ignored --nocapture
/// ```
#[cfg(feature = "objects")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_a_move_costs() -> DbResult<()> {
    let latency: u64 = std::env::var("CLUSTER_LATENCY_MS").ok().and_then(|ms| ms.parse().ok()).unwrap_or(20);
    for (copies, fourth, what) in [(3, false, "by its log, to a server that kept it"), (3, true, "by its log, to a server that kept none of it"), (1, false, "through the archive")] {
        let mut runs = Vec::new();
        for _ in 0..5 {
            let (waited, by_log) = moved(copies, latency, fourth, false, false).await?;
            assert_eq!(by_log, copies == 3);
            runs.push(waited);
        }
        runs.sort();
        println!("a shard moved {what}, the store {latency} ms away: no write answered for at most {runs:?}");
    }
    Ok(())
}

/// Two shards of `megabytes` between them, on one server, merged by
/// themselves while one client writes to them all the while. Returns
/// how long the merge took, from when both were on that server to the
/// map's change, which is twelve looks and the merge, and the longest
/// that writes waited meanwhile, having checked that every answered
/// row is there.
async fn merged_by_themselves(megabytes: i64) -> DbResult<(Duration, Duration)> {
    use std::time::Instant;
    // Loaded on a server that does not look, and then both shards taken
    // up by one that does: under a quarter of both whatever their size,
    // merged once quiet for twelve looks.
    let mut shared = Shared::new();
    let loading = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    let body = "x".repeat(1000);
    let mut id = 0i64;
    while id < megabytes * 1000 {
        let mut insert = Insert::into("notes").columns(["id", "body"]);
        for _ in 0..500.min(megabytes * 1000 - id) {
            id += 1;
            insert = insert.values([Value::Int(id), Value::Text(body.clone())]);
        }
        shop.insert(insert).await?;
    }
    (shared.balance, shared.split) = (Duration::from_millis(250), (u64::MAX / 2, 1_000_000));
    let merging = shared.node(Duration::ZERO).await;
    let direct = |server: &TestServer| {
        let url = format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}", server.port);
        async move { Client::connect_url(&url).await }
    };
    for name in ["shop--0", "shop--1"] {
        if catalog.read(name).unwrap().is_some_and(|record| record.node == at(&loading)) {
            direct(&loading).await?.admin().detach(name).await?;
        }
        let taking = direct(&merging).await?;
        again(false, || {
            let taking = taking.clone();
            async move { taking.admin().attach(name, false).await }
        })
        .await?;
    }
    let moved = Instant::now();
    let stop = Arc::new(AtomicBool::new(false));
    let answered: Arc<Mutex<Vec<(i64, Instant)>>> = Arc::default();
    let writing = noting(&shop, 1, 100_000_000, &stop, &answered, Duration::ZERO);
    while catalog.read("shop").unwrap().unwrap().shards.len() > 1 {
        assert!(moved.elapsed() < Duration::from_secs(600), "not merged after ten minutes");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let took = moved.elapsed();
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    every_answered_row(&shop, &answered).await?;
    let there = again(true, || ids_of(&shop, "notes")).await?;
    assert_eq!((1..=megabytes * 1000).filter(|id| !there.contains(id)).count(), 0, "rows loaded before are missing");
    // Once both shards were on the server that merges them.
    let times: Vec<Instant> = answered.lock().unwrap().iter().map(|(_, at)| *at).filter(|at| *at >= moved).collect();
    assert!(times.len() > 100, "{} writes were answered while the shards were merged", times.len());
    drop((loading, merging));
    Ok((took, times.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or_default()))
}

/// Not a test: how long writes wait while two shards are merged, by the
/// size of the two. `docs/PERFORMANCE.md`, "Shards split and merged by
/// themselves", has a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_a_merge_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_a_merge_costs() -> DbResult<()> {
    let sizes: Vec<i64> = std::env::var("CLUSTER_SIZES_MB").ok().map(|list| list.split(',').filter_map(|n| n.parse().ok()).collect()).unwrap_or_else(|| vec![10, 1000]);
    for megabytes in sizes {
        let mut runs = Vec::new();
        for _ in 0..5 {
            runs.push(merged_by_themselves(megabytes).await?);
        }
        let mut waits: Vec<Duration> = runs.iter().map(|(_, waited)| *waited).collect();
        waits.sort();
        println!("{megabytes} MB in two shards: merged {:?} after both were on the server that merges them (twelve looks of a quarter second first); writes waited at most {waits:?}", runs.iter().map(|(took, _)| *took).collect::<Vec<_>>());
    }
    Ok(())
}

// R-O34. A server that answers for a sharded database with a map from
// before a split reads and writes every shard as the map is now: a
// statement for every shard is not run on half of its rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_statement_for_every_shard_by_a_map_from_before_a_split_reaches_every_row() -> DbResult<()> {
    let shared = Shared::new();
    let servers = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 1).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    shop.insert((1..=200i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("a".into())]))).await?;
    // Each server answers for the database with the map of one shard,
    // and keeps it.
    let through: Vec<Client> = {
        let mut through = Vec::new();
        for server in &servers {
            let client = Client::connect_url(&format!("database://shop:{PASSWORD}@127.0.0.1:{}", server.port)).await?;
            assert_eq!(client.query(Query::table("notes").whole().select("n", count())).await?.one()?.get::<i64>("n")?, 200);
            through.push(client);
        }
        through
    };
    administrator.admin().shard_database("shop", 4, &[]).await?;
    // Every row changed by one server, and counted by the other, each by
    // the map it kept.
    let changed = again(false, || through[0].update(Update::table("notes").whole().set("body", "b"))).await?;
    assert_eq!(changed.affected(), 200, "changed by a map from before the split");
    let counted = again(true, || through[1].query(Query::table("notes").whole().select("n", count()))).await?;
    assert_eq!(counted.one()?.get::<i64>("n")?, 200, "counted by a map from before the split");
    let bodies = column::<String>(&again(true, || through[1].query(Query::table("notes").whole())).await?, "body");
    assert_eq!((bodies.len(), bodies.iter().filter(|body| *body == "b").count()), (200, 200));
    drop(servers);
    Ok(())
}

// R-O29. A database made sharded where it is under the name of a
// sharded database that was dropped has shards under the names the
// dropped one's records still hold: each is given a record after those,
// and is reached with its rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_made_sharded_under_the_name_of_one_dropped_has_every_shard() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    administrator.admin().drop_database("shop").await?;
    administrator.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(accounts()).await?;
    shop.insert((0..64i64).fold(Insert::into("accounts").columns(["id", "balance"]), |insert, id| insert.values([Value::Int(id), Value::Int(1)]))).await?;
    administrator.admin().shard_database("shop", 2, &[("accounts", &["id"])]).await?;
    let held = accounts_by_shard(&router, 2).await?;
    for (n, ids) in held.iter().enumerate() {
        assert!(ids.iter().all(|id| hoie_database::shard_of(&[Value::Int(*id)], 2) == n as u32), "shard {n} holds a row of another");
    }
    assert_eq!(held.iter().flatten().copied().collect::<BTreeSet<i64>>(), (0..64).collect());
    Ok(())
}

// R-O29. A split whose server stopped after the database's record named
// the halves, and before it gave a half a record of its own, is
// finished by whichever server is asked for the half, and by the
// database's being asked to be sharded again: the half is reached,
// with what it holds. Staged here in the catalog as such a split leaves
// it: a half in the archive, whose name has no record but one that says
// it was dropped, as a name used before has.
#[tokio::test(flavor = "multi_thread")]
async fn a_half_that_a_stopped_split_left_without_a_record_is_reached() -> DbResult<()> {
    let shared = Shared::new();
    // Databases let go a second after their last request. One taken up
    // or let go meanwhile is `Unavailable` for a moment, which is said
    // before anything is run.
    let _nodes = [shared.node(Duration::from_secs(1)).await, shared.node(Duration::from_secs(1)).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    again(false, || shop.create_sharded_table(accounts(), ["id"])).await?;
    let ids = [customer_in(0, 2), customer_in(1, 2)];
    for (n, id) in ids.iter().enumerate() {
        again(false, || shop.insert(Insert::into("accounts").set("id", *id).set("balance", 7 + n as i64))).await?;
    }
    shop.close();
    let unwritten = |n: u32| {
        let half = catalog.read(&format!("shop--{n}")).unwrap().unwrap();
        assert!(catalog.swap(&format!("shop--{n}"), half.epoch, &Record { epoch: half.epoch + 1, dropped: true, ..half.clone() }).unwrap());
        let record = catalog.read("shop").unwrap().unwrap();
        assert!(catalog.swap("shop", record.epoch, &Record { epoch: record.epoch + 1, split: vec![(n, half.history.clone())], ..record.clone() }).unwrap());
        half.history
    };
    // Asked for by a client.
    until("shop--1 let go", || catalog.read("shop--1").unwrap().is_some_and(|record| !record.loaded && record.node.is_empty())).await;
    unwritten(1);
    let read = again(true, || async { Client::connect_url(&url(&router, "shop--1")).await?.query(Query::table("accounts").key([ids[1]])).await }).await?;
    assert_eq!(column::<i64>(&read, "balance"), [8]);
    assert!(catalog.read("shop").unwrap().unwrap().split.is_empty());
    // Or the database asked to be sharded again.
    until("shop--0 let go", || catalog.read("shop--0").unwrap().is_some_and(|record| !record.loaded && record.node.is_empty())).await;
    let history = unwritten(0);
    again(false, || async { admin(&router).await.admin().shard_database("shop", 2, &[]).await }).await?;
    assert!(catalog.read("shop").unwrap().unwrap().split.is_empty());
    assert_eq!(catalog.read("shop--0").unwrap().unwrap().history, history);
    let fresh = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(column::<i64>(&again(true, || fresh.query(Query::table("accounts").key([ids[0]]))).await?, "balance"), [7]);
    Ok(())
}

// R-O29. The server that has a database being made sharded where it is,
// or a shard of it being split, is killed in the middle of it, and
// started again: asked again, the database is made sharded, every row
// whose write was answered is there once, in the shard its key says,
// and none whose removal was.
#[tokio::test(flavor = "multi_thread")]
async fn a_database_made_sharded_where_it_is_loses_nothing_when_its_server_is_killed() -> DbResult<()> {
    for after in [5, 30, 60, 120, 300].map(Duration::from_millis) {
        sharded_with_a_kill(after).await?;
    }
    Ok(())
}

/// See `a_database_made_sharded_where_it_is_loses_nothing_when_its_server_is_killed`:
/// the server that has the database is killed `after` it is asked.
async fn sharded_with_a_kill(after: Duration) -> DbResult<()> {
    let shared = Shared::new();
    let dirs = [TempDir::new(), TempDir::new(), TempDir::new()];
    let ports = [free_port(), free_port(), free_port()];
    let mut servers = Vec::new();
    for n in 0..3 {
        servers.push(Some(Process::start(&shared, dirs[n].path(), ports[n]).await));
    }
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    administrator.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(accounts()).await?;
    shop.create_table(items()).await?;
    for from in (0..4_000i64).step_by(500) {
        shop.insert((from..from + 500).fold(Insert::into("accounts").columns(["id", "balance"]), |insert, id| insert.values([Value::Int(id), Value::Int(1)]))).await?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(Mutex::new(Written::default()));
    let writer = writing_accounts(&router, 1_000_000, stop.clone(), written.clone());
    let tables: &[(&str, &[&str])] = &[("accounts", &["id"]), ("items", &[])];
    let holder = catalog.read("shop").unwrap().unwrap().node;
    let victim = ports.iter().position(|port| holder == format!("127.0.0.1:{port}")).expect("one of the three has it");
    let asking = {
        let administrator = admin(&router).await;
        tokio::spawn(async move { administrator.admin().shard_database("shop", 4, &[("accounts", &["id"]), ("items", &[])]).await })
    };
    tokio::time::sleep(after).await;
    servers[victim].take().unwrap().kill();
    let first = asking.await.unwrap();
    eprintln!("{after:?}: asked first: {first:?}, then the database is {:?}; servers {ports:?}, {victim} killed", catalog.read("shop").unwrap().unwrap().shards);
    servers[victim] = Some(Process::start(&shared, dirs[victim].path(), ports[victim]).await);
    // Asked again until it is done: once, or for what was left.
    let began = std::time::Instant::now();
    loop {
        match admin(&router).await.admin().shard_database("shop", 4, if catalog.read("shop").unwrap().unwrap().sharded() { &[] } else { tables }).await {
            Ok(()) => break,
            Err(e) if began.elapsed() < Duration::from_secs(60) && matches!(e.code, ErrorCode::Unavailable | ErrorCode::Connection | ErrorCode::LockTimeout) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(e) => panic!("{after:?}: not made sharded a minute after its server was killed: {e}"),
        }
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    stop.store(true, Ordering::Relaxed);
    writer.await.unwrap();
    assert_eq!(catalog.read("shop").unwrap().unwrap().shards, [2, 2, 2, 2]);
    // Every shard, a split's half too, keeps its log on three servers.
    for n in 0..4 {
        assert_eq!(catalog.read(&format!("shop--{n}")).unwrap().unwrap().copies, 3, "{after:?}: the log of shard {n} is kept on fewer than three servers");
    }
    let held = accounts_by_shard(&router, 4).await?;
    for (n, ids) in held.iter().enumerate() {
        assert!(ids.iter().all(|id| hoie_database::shard_of(&[Value::Int(*id)], 4) == n as u32), "{after:?}: shard {n} holds a row of another");
    }
    let all: BTreeSet<i64> = held.iter().flatten().copied().collect();
    assert_eq!(all.len(), held.iter().map(BTreeSet::len).sum::<usize>(), "{after:?}: a row is in two shards");
    assert!((0..4_000).all(|id| all.contains(&id)), "{after:?}: a row there before is missing");
    let written = written.lock().unwrap();
    let lost: Vec<i64> = written.kept().into_iter().filter(|id| !all.contains(id)).collect();
    assert!(lost.is_empty(), "{after:?}: answered and not there: {lost:?}");
    let back: Vec<i64> = written.removed.iter().filter(|id| all.contains(id)).copied().collect();
    assert!(back.is_empty(), "{after:?}: removed, answered, and there: {back:?}");
    Ok(())
}

/// How long a writer of a database of `megabytes` of rows went without
/// an answer while the database was made sharded where it is, of four
/// shards, and how long making it so took.
async fn sharded_in_place(megabytes: i64) -> DbResult<(Duration, Duration)> {
    use std::time::Instant;
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_table(events()).await?;
    let body = "x".repeat(1000);
    let mut id = 0i64;
    while id < megabytes * 1000 {
        let mut insert = Insert::into("events").columns(["id", "body"]);
        for _ in 0..500.min(megabytes * 1000 - id) {
            id += 1;
            insert = insert.values([Value::Int(id), Value::Text(body.clone())]);
        }
        shop.insert(insert).await?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let answered = Arc::new(Mutex::new(Vec::new()));
    let writing = {
        let (stop, answered, address) = (stop.clone(), answered.clone(), url(&router, "shop"));
        tokio::spawn(async move {
            let shop = Client::connect_url(&address).await.unwrap();
            let mut id = 10_000_000i64;
            while !stop.load(Ordering::Relaxed) {
                id += 1;
                match shop.insert(Insert::into("events").set("id", id)).await {
                    Ok(_) => answered.lock().unwrap().push((id, Instant::now())),
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    let began = Instant::now();
    answered.lock().unwrap().push((0, began));
    administrator.admin().shard_database("shop", 4, &[("events", &["id"])]).await?;
    let took = began.elapsed();
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::Relaxed);
    writing.await.unwrap();
    assert_eq!(shared.catalog().read("shop").unwrap().unwrap().shards, [2, 2, 2, 2]);
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    let there = again(true, || ids_of(&shop, "events")).await?;
    let answered = answered.lock().unwrap().clone();
    let lost: Vec<i64> = answered.iter().map(|(id, _)| *id).filter(|id| *id != 0 && !there.contains(id)).collect();
    let gone = (1..=megabytes * 1000).filter(|id| !there.contains(id)).count();
    if !lost.is_empty() || gone > 0 {
        let mut by_shard = Vec::new();
        for n in 0..4 {
            let shard = Client::connect_url(&url(&router, &format!("shop--{n}"))).await?;
            let ids = ids_of(&shard, "events").await?;
            by_shard.push((ids.len(), lost.iter().filter(|id| ids.contains(id)).count(), lost.iter().filter(|id| hoie_database::shard_of(&[Value::Int(**id)], 4) == n).count()));
        }
        panic!("{} answered writes are missing ({:?}...), and {gone} rows loaded before, of {} there; by shard (rows, lost there, lost of its keys): {by_shard:?}; answered {} writes from {:?}", lost.len(), &lost[..lost.len().min(10)], there.len(), answered.len(), answered.iter().map(|(id, _)| *id).filter(|id| *id > 0).min());
    }
    let after: Vec<Instant> = answered.iter().map(|(_, at)| *at).filter(|at| *at >= began).collect();
    Ok((took, after.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or_default()))
}

/// Not a test: how long writes wait while a database is made sharded
/// where it is, of four shards, by the size of the database.
/// `docs/PERFORMANCE.md`, "A database made sharded where it is", has a
/// run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_sharding_in_place_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_sharding_in_place_costs() -> DbResult<()> {
    let sizes: Vec<i64> = std::env::var("CLUSTER_SIZES_MB").ok().map(|list| list.split(',').filter_map(|n| n.parse().ok()).collect()).unwrap_or_else(|| vec![10, 1000]);
    for megabytes in sizes {
        let mut runs = Vec::new();
        for _ in 0..3 {
            runs.push(sharded_in_place(megabytes).await?);
        }
        runs.sort_by_key(|(_, gap)| *gap);
        let took: Vec<Duration> = runs.iter().map(|(took, _)| *took).collect();
        println!("{megabytes} MB: no write answered for {:?} (of 3: {:?} to {:?}); made of four shards in {took:?}", runs[1].1, runs[0].1, runs[2].1);
    }
    Ok(())
}

async fn ids_of(db: &Client, table: &str) -> DbResult<BTreeSet<i64>> {
    Ok(column::<i64>(&db.query(Query::table(table).planned().select("id", col("id"))).await?, "id").into_iter().collect())
}

/// The rows of `orders` each shard holds, by the customers they are of.
async fn customers_by_shard(router: &Router, shards: u32) -> DbResult<Vec<BTreeSet<i64>>> {
    let mut held = Vec::new();
    for n in 0..shards {
        let shard = Client::connect_url(&url(router, &format!("shop--{n}"))).await?;
        held.push(column::<i64>(&shard.query(Query::table("orders").planned()).await?, "customer").into_iter().collect());
    }
    Ok(held)
}

// R-O21. A sharded database answers as one database does: its tables are made
// on every shard, a row is in the shard its key says, a statement that
// names a key runs there, one that names none runs on every shard, and
// a write over several shards is made on all of them or on none.
#[tokio::test(flavor = "multi_thread")]
async fn a_sharded_database_is_one_database_to_whoever_connects_to_it() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;

    // A table says how it is split, or it is not made.
    let refused = shop.create_table(orders()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(refused.message.contains("how it is split"), "{}", refused.message);
    shop.create_sharded_table(orders(), ["customer"]).await?;
    shop.create_reference_table(items()).await?;
    assert_eq!(shop.create_sharded_table(orders(), ["customer"]).await.unwrap_err().code, ErrorCode::AlreadyExists);
    assert_eq!(shop.create_sharded_table(orders(), ["n"]).await.unwrap_err().code, ErrorCode::InvalidRequest, "a key that is not the primary key's first columns");
    let mut tables: Vec<String> = shop.describe().await?.into_iter().map(|table| table.name).collect();
    tables.sort();
    assert_eq!(tables, ["items", "orders"]);
    for n in 0..4 {
        let shard = Client::connect_url(&url(&router, &format!("shop--{n}"))).await?;
        assert_eq!(shard.describe().await?.len(), 2, "shard {n} has both tables");
    }

    // A reference table's rows are on every shard.
    shop.insert(Insert::into("items").columns(["id", "price"]).values([1, 5]).values([2, 7])).await?;
    for n in 0..4 {
        let shard = Client::connect_url(&url(&router, &format!("shop--{n}"))).await?;
        assert_eq!(column::<i64>(&shard.query(Query::table("items").planned()).await?, "price"), [5, 7], "shard {n}");
    }
    // Rows of a table that is split: one at a time, and forty at once,
    // which fall on every shard. Each is where its key says, and once.
    for customer in 1..=20i64 {
        assert_eq!(shop.insert(Insert::into("orders").set("customer", customer).set("n", 1).set("item", 1)).await?.affected(), 1);
    }
    let many = (1..=40i64).fold(Insert::into("orders").columns(["customer", "n", "item"]), |insert, customer| insert.values([customer, 2, 2]));
    assert_eq!(shop.insert(many).await?.affected(), 40);
    let held = customers_by_shard(&router, 4).await?;
    assert!(held.iter().all(|customers| customers.len() > 3), "the rows are spread: {held:?}");
    assert_eq!(held.iter().map(BTreeSet::len).sum::<usize>(), 40, "each customer is in one shard");
    assert_eq!(held.iter().flatten().copied().collect::<BTreeSet<i64>>(), (1..=40).collect());

    // By the key: one shard answers. By nothing: every shard does.
    let seven = shop.query(Query::table("orders").range(KeyRange::eq([7])).columns(["n", "item"])).await?;
    assert_eq!((column::<i64>(&seven, "n"), column::<i64>(&seven, "item")), (vec![1, 2], vec![1, 2]));
    assert_eq!(shop.query(Query::table("orders").planned()).await?.len(), 60);
    let first = shop.query(Query::table("orders").planned().filter(col("n").eq(2)).order_by(col("customer").desc()).offset(1).limit(3).columns(["customer"])).await?;
    assert_eq!(column::<i64>(&first, "customer"), [39, 38, 37], "ordered over every shard, then cut");
    let read = shop.query(Query::table("items").key([2]).columns(["price"])).await?;
    assert_eq!(column::<i64>(&read, "price"), [7]);
    // Over every shard a query may join a reference table, or a table
    // split by the same key on that key: each shard has what it needs.
    let priced = shop.query(Query::table("orders").planned().join(Query::table("items").alias("i").key([col("item")])).select("customer", col("customer")).select("price", Expr::Column(Some("i".into()), "price".into())).order_by(col("customer").desc()).order_by(col("n")).limit(3)).await?;
    assert_eq!((column::<i64>(&priced, "customer"), column::<i64>(&priced, "price")), (vec![40, 39, 38], vec![7, 7, 7]));
    let first = |column: &str| Expr::Column(Some("a".into()), column.into());
    let twice = shop.query(Query::table("orders").alias("a").planned().filter(first("n").eq(1)).join(Query::table("orders").alias("o").key([first("customer"), val(2)])).select("customer", first("customer"))).await?;
    assert_eq!(twice.len(), 20, "each first order beside the same customer's second");
    // Queries in one batch read every shard at one place in the order:
    // each is ordered and cut over all the shards, as when sent alone.
    let read = shop.batch(Batch::new().add(Query::table("orders").planned().filter(col("n").eq(2)).order_by(col("customer").desc()).offset(1).limit(3).columns(["customer"])).add(Query::table("orders").planned().filter(col("n").eq(1)).columns(["customer"])).add(Query::table("items").planned().order_by(col("id")))).await?;
    assert_eq!(column::<i64>(&read[0], "customer"), [39, 38, 37]);
    assert_eq!((read[0].columns().len(), read[1].len(), column::<i64>(&read[2], "price")), (1, 20, vec![5, 7]));
    // And one that counts is counted over all of them.
    let counted = shop.batch(Batch::new().add(Query::table("orders").planned().select("n", count())).add(Query::table("orders").key([7, 1]))).await?;
    assert_eq!((column::<i64>(&counted[0], "n"), counted[1].len()), (vec![60], 1));
    let others = scalar(Query::table("orders").key([7, 1]).columns(["item"]));
    // A query's own inner query is answered first; a write's is not.
    let item = column::<i64>(&shop.query(Query::table("orders").key([7, 1])).await?, "item")[0];
    let same = shop.query(Query::table("orders").planned().filter(col("item").eq(item))).await?.len();
    assert_eq!(shop.query(Query::table("orders").planned().filter(col("item").eq(others.clone()))).await?.len(), same);
    let refused = shop.update(Update::table("orders").planned().filter(col("n").eq(1)).set("item", others)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(refused.message.contains("another shard"), "{refused}");

    // A write that names no key is made on every shard, at once.
    let dearer = shop.update(Update::table("orders").planned().filter(col("n").eq(2)).set("quantity", col("quantity") + 1)).await?;
    assert_eq!(dearer.affected(), 40);
    assert_eq!(shop.delete(Delete::from("orders").planned().filter(col("customer").gt(30))).await?.affected(), 10);
    assert_eq!(shop.query(Query::table("orders").planned()).await?.len(), 50);
    // A write to a reference table is the same write on every shard.
    assert_eq!(shop.update(Update::table("items").key([1]).set("price", 6)).await?.affected(), 1);
    for n in 0..4 {
        let shard = Client::connect_url(&url(&router, &format!("shop--{n}"))).await?;
        assert_eq!(column::<i64>(&shard.query(Query::table("items").key([1])).await?, "price"), [6], "shard {n}");
    }

    // A batch over several shards takes effect on all of them, or on
    // none: here its last statement finds no row where it must find one.
    let moved = Batch::new()
        .add(Update::table("orders").key([1, 1]).set("quantity", col("quantity") - 1))
        .expect(1)
        .add(Update::table("orders").key([2, 1]).set("quantity", col("quantity") + 1))
        .expect(1)
        .add(Query::table("items").key([1]).columns(["price"]));
    let answers = shop.batch(moved.clone()).await?;
    assert_eq!((answers[0].affected(), answers[1].affected(), column::<i64>(&answers[2], "price")), (1, 1, vec![6]));
    let quantity = async |customer: i64| -> DbResult<i64> { Ok(column::<i64>(&shop.query(Query::table("orders").key([customer, 1])).await?, "quantity")[0]) };
    assert_eq!((quantity(1).await?, quantity(2).await?), (0, 2));
    let unmet = moved.add(Update::table("orders").key([999, 1]).set("quantity", 0)).expect(1);
    let refused = shop.batch(unmet).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unmet, "{refused}");
    assert_eq!((quantity(1).await?, quantity(2).await?), (0, 2), "nothing of it took effect");
    // What had to be affected over every shard is counted over them.
    let all = Batch::new().add(Update::table("orders").planned().filter(col("n").eq(1)).set("quantity", 9)).expect(20);
    assert_eq!(shop.batch(all).await?[0].affected(), 20);
    let short = Batch::new().add(Update::table("orders").planned().filter(col("n").eq(1)).set("quantity", 8)).expect(21);
    assert_eq!(shop.batch(short).await.unwrap_err().code, ErrorCode::Unmet);
    assert_eq!(quantity(1).await?, 9);

    // Connections to the database itself are spread over the servers,
    // any of which answers for it: of nine, each of the three servers
    // answers some.
    let answered = async || -> DbResult<Vec<u64>> {
        let mut counts = Vec::new();
        for node in &_nodes {
            let stats = node.admin().await.admin().stats().await?;
            let line = stats.lines().find_map(|line| line.strip_prefix("requests: ")).unwrap_or_else(|| panic!("{stats}"));
            counts.push(line.parse().unwrap());
        }
        Ok(counts)
    };
    let before = answered().await?;
    let mut others = Vec::new();
    for _ in 0..9 {
        let another = Client::connect_url(&url(&router, "shop")).await?;
        another.describe().await?;
        others.push(another);
    }
    // A server that was sent none has answered its administrator, just
    // now, and nobody else.
    let more: Vec<u64> = answered().await?.iter().zip(&before).map(|(after, before)| after - before).collect();
    assert!(more.iter().all(|more| *more >= 3), "each server answered for the database: {more:?}");
    drop(others);

    // A row that is another shard's is refused by a shard asked to take it.
    let wrong = (0..4u32).find(|n| !held[*n as usize].contains(&3)).unwrap();
    let shard = Client::connect_url(&url(&router, &format!("shop--{wrong}"))).await?;
    assert_eq!(shard.insert(Insert::into("orders").set("customer", 3).set("n", 9).set("item", 1)).await.unwrap_err().code, ErrorCode::WrongShard);
    // The order holds nothing once every transaction has its outcome.
    let order = Client::connect_url(&url(&router, "shop--order")).await?;
    assert!(order.query(Query::table("entries").planned()).await?.is_empty() && order.query(Query::table("ran").planned()).await?.is_empty());
    Ok(())
}

/// A customer whose orders are in shard `n` of `shards`.
fn customer_in(n: u32, shards: u32) -> i64 {
    use hoie_database::Value;
    (1..).find(|customer| hoie_database::shard_of(&[Value::Int(*customer)], shards) == n).unwrap()
}

/// How many transactions across shards hold rows of a shard now, as
/// the shard's own report says.
// R-O25. A query that counts or groups reads every shard it must and
// answers as one database that held all the rows would: counts and
// sums added, the least and the greatest taken, averages worked out
// over all the rows, and the query's own `having`, order and cut
// applied to the groups of all the shards together. The same queries
// are asked of a sharded database and of a database of the cluster
// with the same rows, and the answers compared.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_that_counts_or_groups_answers_over_every_shard_as_over_one_database() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    administrator.admin().create_database("one", PASSWORD).await?;
    let (shop, one) = (Client::connect_url(&url(&router, "shop")).await?, Client::connect_url(&url(&router, "one")).await?);
    let sales = || {
        TableDef::new("sales")
            .column(ColumnDef::new("customer", Type::Int))
            .column(ColumnDef::new("n", Type::Int))
            .column(ColumnDef::new("amount", Type::Int))
            .column(ColumnDef::new("price", Type::Float).nullable())
            .column(ColumnDef::new("paid", Type::Bool))
            .column(ColumnDef::new("note", Type::Text).nullable())
            .primary_key(["customer", "n"])
    };
    shop.create_sharded_table(sales(), ["customer"]).await?;
    one.create_table(sales()).await?;
    // 37 customers, of whom some have no price and some no note, so
    // that every shard has groups the others lack and values that are
    // NULL.
    for db in [&shop, &one] {
        for start in (0..300i64).step_by(50) {
            let mut insert = Insert::into("sales").columns(["customer", "n", "amount", "price", "paid", "note"]);
            for row in start..start + 50 {
                let (customer, n) = (row % 37, row / 37);
                let price = if row % 5 == 0 { Value::Null } else { Value::Float((row % 11) as f64 * 1.5) };
                let note = if row % 7 == 0 { Value::Null } else { Value::Text(format!("note {}", row % 4)) };
                insert = insert.values([Value::Int(customer), Value::Int(n), Value::Int(row * 3 % 101 - 20), price, Value::Bool(row % 3 == 0), note]);
            }
            db.insert(insert).await?;
        }
    }
    let total = || sum(col("amount"));
    let agg = |func: AggFunc, arg: Expr| Expr::Agg { func, arg: Some(Box::new(arg)), filter: None, distinct: false };
    let count_of = |arg: Expr| agg(AggFunc::Count, arg);
    // What a query answered: its rows as they came, and how many there
    // were before it was cut.
    let answer = |rows: &Rows| (rows.columns().to_vec(), rows.iter().map(|row| row.values().to_vec()).collect::<Vec<_>>(), rows.total());
    let queries: Vec<(&str, Query)> = vec![
        ("the rows counted", Query::table("sales").planned().select("rows", count())),
        ("each aggregate, of all", Query::table("sales").planned().select("rows", count()).select("priced", count_of(col("price"))).select("total", total()).select("cheapest", min(col("price"))).select("dearest", max(col("price"))).select("mean", avg(col("amount"))).select("mean price", avg(col("price")))),
        ("of no row", Query::table("sales").planned().filter(col("amount").gt(10_000)).select("rows", count()).select("total", total()).select("mean", avg(col("amount"))).select("least", min(col("amount")))),
        ("by customer", Query::table("sales").planned().group_by([col("customer")]).select("customer", col("customer")).select("rows", count()).select("total", total()).select("mean", avg(col("price"))).order_by(col("customer").asc())),
        ("by an expression of the key", Query::table("sales").planned().group_by([col("customer") % 5]).select("fifth", col("customer") % 5).select("total", total()).select("dearest", max(col("price"))).order_by((col("customer") % 5).asc())),
        ("by a column that is no key", Query::table("sales").planned().group_by([col("note")]).select("note", col("note")).select("rows", count()).select("mean", avg(col("amount"))).order_by(col("note").asc())),
        ("by two", Query::table("sales").planned().group_by([col("paid"), col("note")]).select("paid", col("paid")).select("note", col("note")).select("total", total()).order_by(col("paid").asc()).order_by(col("note").asc())),
        ("the groups that have much, the greatest first, and cut", Query::table("sales").planned().group_by([col("customer")]).select("customer", col("customer")).select("total", total()).having(total().gt(200)).order_by(total().desc()).order_by(col("customer").asc()).offset(2).limit(5)),
        ("ordered by a selected item's name, with how many there were", Query::table("sales").planned().group_by([col("customer")]).select("customer", col("customer")).select("rows", count()).order_by(col("rows").desc()).order_by(col("customer").desc()).limit(4).with_total()),
        ("an aggregate over some of the rows", Query::table("sales").planned().group_by([col("paid")]).select("paid", col("paid")).select("noted", count().filter(col("note").is_not_null())).select("mean of the dear", avg(col("amount")).filter(col("price").gt(6.0))).order_by(col("paid").asc())),
        ("what is worked out of aggregates", Query::table("sales").planned().group_by([col("customer")]).select("customer", col("customer")).select("share", total() * 100 / count()).select("spread", max(col("amount")) - min(col("amount"))).order_by(col("customer").asc())),
        ("whether any, and whether all", Query::table("sales").planned().group_by([col("customer") % 3]).select("third", col("customer") % 3).select("any", agg(AggFunc::BoolOr, col("paid"))).select("all", agg(AggFunc::BoolAnd, col("amount").gt(-21))).order_by((col("customer") % 3).asc())),
        ("what holds no aggregate, of rows that one shard has", Query::table("sales").planned().filter(col("customer").eq(5)).select("customer", col("customer")).select("doubled", col("customer") * 2).select("rows", count())),
        ("a filter and a range of the key", Query::table("sales").planned().filter(col("customer").ge(10).and(col("customer").lt(20))).group_by([col("paid")]).select("paid", col("paid")).select("total", total()).order_by(col("paid").asc())),
    ];
    for (what, query) in &queries {
        let (sharded, plain) = (shop.query(query.clone()).await?, one.query(query.clone()).await?);
        assert_eq!(answer(&sharded), answer(&plain), "{what}");
        assert!(!plain.is_empty(), "{what}: the plain database answers something");
    }
    // The values of a group as a list: every shard's, in whatever order.
    let listed = Query::table("sales").planned().group_by([col("paid")]).select("paid", col("paid")).select("amounts", collect(col("amount"))).order_by(col("paid").asc());
    let lists = |rows: &Rows| -> Vec<Vec<i64>> {
        let sorted = |row: &Row| {
            let mut items: Vec<i64> = row.get("amounts").expect("a list of numbers");
            items.sort();
            items
        };
        rows.iter().map(sorted).collect()
    };
    assert_eq!(lists(&shop.query(listed.clone()).await?), lists(&one.query(listed).await?));
    // With values given each time, and in a batch with other queries.
    let above = Prepared::new(Query::table("sales").planned().filter(col("amount").gt(param(0))).select("rows", count()).select("total", total() + param(1)));
    for floor in [-100i64, 0, 50, 500] {
        assert_eq!(answer(&shop.execute(&above, [floor, 7]).await?), answer(&one.execute(&above, [floor, 7]).await?), "above {floor}");
    }
    let both = |db: &Client| {
        let db = db.clone();
        async move { db.batch(Batch::new().add(queries_of_a_batch().0).add(queries_of_a_batch().1)).await }
    };
    let (sharded, plain) = (both(&shop).await?, both(&one).await?);
    assert_eq!((answer(&sharded[0]), answer(&sharded[1])), (answer(&plain[0]), answer(&plain[1])));
    // Each value counted once is the one thing shards cannot each say.
    let once = shop.query(Query::table("sales").planned().select("notes", count_of(col("note")).distinct())).await.unwrap_err();
    assert_eq!(once.code, ErrorCode::InvalidRequest);
    assert!(once.message.contains("distinct"), "{once}");
    // By its key a customer is on one shard, which answers as it always did.
    let seven = Query::table("sales").range(KeyRange::eq([7])).select("notes", count_of(col("note")).distinct()).select("total", total());
    assert_eq!(answer(&shop.query(seven.clone()).await?), answer(&one.query(seven).await?));
    Ok(())
}

// R-O37. A query whose inner queries read rows of every shard answers as over
// one database: an inner query that stands alone, one that finds its
// rows by a key its table is not split by, a query over the rows of
// another, and these inside one another. The same queries are asked of
// a sharded database and of a database with the same rows, and the
// answers compared.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_with_queries_of_every_shard_inside_it_answers_as_over_one_database() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    administrator.admin().create_database("one", PASSWORD).await?;
    let (shop, one) = (Client::connect_url(&url(&router, "shop")).await?, Client::connect_url(&url(&router, "one")).await?);
    // People and goods on every shard; sales split by their own number,
    // so that a person's, and an item's, are on all of them.
    let people = || TableDef::new("people").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("name", Type::Text)).column(ColumnDef::new("friend", Type::Int).nullable()).column(ColumnDef::new("limit", Type::Float)).primary_key(["id"]);
    let goods = || TableDef::new("goods").column(ColumnDef::new("code", Type::Text)).column(ColumnDef::new("kind", Type::Int)).primary_key(["code"]);
    let sales = || {
        TableDef::new("sales")
            .column(ColumnDef::new("sale", Type::Int))
            .column(ColumnDef::new("person", Type::Int).nullable())
            .column(ColumnDef::new("code", Type::Text))
            .column(ColumnDef::new("amount", Type::Int))
            .column(ColumnDef::new("day", Type::Date))
            .primary_key(["sale"])
            .index(IndexDef::new("sales_by_person").on(["person", "day"]))
            .index(IndexDef::new("sales_totals").on(["person"]).summary(["person"], [("kind", count())]))
    };
    shop.create_reference_table(people()).await?;
    shop.create_reference_table(goods()).await?;
    shop.create_sharded_table(sales(), ["sale"]).await?;
    for def in [people(), goods(), sales()] {
        one.create_table(def).await?;
    }
    let mut rows = Insert::into("people").columns(["id", "name", "friend", "limit"]);
    for id in 0..40i64 {
        let friend = if id % 6 == 0 { Value::Null } else { Value::Int((id * 7) % 45) };
        rows = rows.values([Value::Int(id), Value::Text(format!("person {id}")), friend, Value::Float((id % 9) as f64 * 40.5)]);
    }
    let kinds = (0..12i64).fold(Insert::into("goods").columns(["code", "kind"]), |insert, n| insert.values([Value::Text(format!("g{n}")), Value::Int(n % 4)]));
    // Some of nobody, some of people there are none of, and nobody's
    // from 30 on but one.
    let sold = (0..400i64).fold(Insert::into("sales").columns(["sale", "person", "code", "amount", "day"]), |insert, n| {
        let person = match n {
            7 => Value::Int(35),
            _ if n % 13 == 0 => Value::Null,
            _ if n % 29 == 0 => Value::Int(77),
            _ => Value::Int(n * n % 30),
        };
        insert.values([Value::Int(n), person, Value::Text(format!("g{}", n * 5 % 14)), Value::Int(n * 37 % 101 - 10), Value::Date((n % 50) as i32)])
    });
    for db in [&shop, &one] {
        for insert in [rows.clone(), kinds.clone(), sold.clone()] {
            db.insert(insert).await?;
        }
    }
    let every = || Query::table("people").alias("p").planned();
    let theirs = || Query::table("sales").alias("s").planned().filter(col("s.person").eq(col("p.id")));
    let how_many = || scalar(theirs().select("n", count()));
    let average = || scalar(Query::table("sales").alias("x").planned().filter(col("x.code").eq(col("s.code"))).select("mean", avg(col("x.amount"))));
    let by_code = || Query::table("sales").planned().group_by([col("code")]).select("total", sum(col("amount")));
    let named = |q: Query| q.select("id", col("p.id")).order_by(col("id"));
    let of_sales = |q: Query| q.select("sale", col("s.sale")).order_by(col("sale"));
    let queries: Vec<(&str, Query)> = vec![
        ("an average of the row's kind, of the table itself", of_sales(Query::table("sales").alias("s").planned().filter(col("s.amount").gt(average())))),
        ("the same, counted and joined", Query::table("sales").alias("s").planned().join(Query::table("goods").alias("g").key([col("s.code")])).filter(col("g.kind").eq(1).and(col("s.amount").lt(average()))).group_by([col("g.code")]).select("code", col("g.code")).select("n", count()).select("total", sum(col("s.amount"))).order_by(col("code"))),
        ("who has some", named(every().filter(exists(theirs())))),
        ("who has none", named(every().filter(exists(theirs()).not()))),
        ("who has one of a kind", named(every().filter(exists(theirs().join(Query::table("goods").alias("g").key([col("s.code")]).filter(col("g.kind").eq(2))).filter(col("s.amount").gt(60)))))),
        ("how many each has, those with none too", named(every().select("n", how_many()))),
        ("how many have how many", every().group_by([how_many()]).select("n", how_many()).select("people", count()).order_by(col("people").desc()).order_by(col("n").desc())),
        ("ordered and cut by it", every().select("id", col("p.id")).order_by(how_many().desc()).order_by(col("id")).limit(7).offset(2)),
        ("what holds an aggregate of no row", named(every().select("n", scalar(theirs().select("t", coalesce([sum(col("s.amount")), val(-1)]) + count() * 2))))),
        ("by a run of an index", named(every().select("last", scalar(Query::table("sales").alias("s").index("sales_by_person", KeyRange::eq([col("p.id")])).select("last", max(col("s.day"))))))),
        ("by a run of an index within bounds", named(every().select("n", scalar(Query::table("sales").alias("s").index("sales_by_person", KeyRange::within([col("p.id")], Bound::included([Value::Date(5)]), Bound::excluded([Value::Date(31)]))).filter(col("s.amount").gt(0)).select("n", count()))))),
        ("by a run of an index and a condition", named(every().filter(exists(Query::table("sales").alias("s").index("sales_by_person", KeyRange::eq([col("p.id")])).filter(col("s.sale").eq(col("p.friend"))))))),
        ("by a key that may be NULL", named(every().select("n", scalar(Query::table("sales").alias("s").planned().filter(col("s.person").eq(col("p.friend"))).select("n", count()))))),
        ("by two keys, one worked out", named(every().select("n", scalar(theirs().filter((col("s.amount") % 5).eq(col("p.id") % 5)).select("n", count()))))),
        ("by a key of another type", named(every().select("n", scalar(Query::table("sales").alias("s").planned().filter(col("s.amount").eq(col("p.limit"))).select("n", count()))))),
        ("in a joined table's condition", Query::table("goods").alias("g").planned().join(Query::table("people").alias("p").planned().filter(exists(theirs().filter(col("s.code").eq(col("g.code"))))).filter(col("p.id").lt(9))).select("code", col("g.code")).select("id", col("p.id")).order_by(col("code")).order_by(col("id"))),
        ("of a row joined or of none", named(every().left_join(Query::table("people").alias("f").key([col("p.friend")])).filter(exists(Query::table("sales").alias("s").planned().filter(col("s.person").eq(coalesce([col("f.id"), val(35)]))))))),
        ("either of two", named(every().filter(col("p.id").lt(3).or(exists(theirs().filter(col("s.amount").gt(80))))))),
        ("one of a list of every shard's", named(every().filter(col("p.id").in_list(list_of(Query::table("sales").planned().filter(col("amount").gt(85)).select("person", col("person"))))))),
        ("none of a list that holds a NULL", named(every().filter(col("p.id").not_in_list(list_of(Query::table("sales").planned().filter(col("amount").gt(85)).select("person", col("person"))))))),
        ("a list inside a list's condition", Query::table("goods").planned().filter(col("code").in_list(list_of(Query::table("sales").alias("s").planned().filter(col("s.person").in_list(list_of(every().filter(how_many().gt(15)).select("id", col("p.id"))))).select("code", col("s.code"))))).select("code", col("code")).order_by(col("code"))),
        ("the greatest of a grouping's rows", Query::row().each("total", list_of(by_code())).select("most", max(col("total"))).select("least", min(col("total")))),
        ("the groups that are it", by_code().select("code", col("code")).having(sum(col("amount")).eq(scalar(Query::row().each("total", list_of(by_code())).select("most", max(col("total")))))).order_by(col("code"))),
        ("a grouping of a grouping's rows, with their keys", Query::row().each("row", list_of(Query::table("sales").planned().group_by([col("person")]).select("row", call(Func::JsonArray, [col("person"), count()])))).group_by([col("row").json([1])]).select("n", col("row").json([1]).cast(Type::Int)).select("people", count()).order_by(col("n"))),
        ("of one shard's rows, a query of every shard's", Query::table("sales").alias("s").key([11]).filter(col("s.amount").lt(scalar(Query::table("sales").planned().select("most", max(col("amount")))))).select("sale", col("s.sale"))),
        ("with a condition after it that fails on the rows it leaves out", named(every().filter(exists(theirs())).filter((val(100) / (col("p.id") - 33)).lt(1000)))),
        ("where no row asks for it", named(every().filter(col("p.id").gt(1000).and(exists(theirs()))))),
    ];
    let answer = |rows: &Rows| (rows.columns().to_vec(), rows.iter().map(|row| row.values().to_vec()).collect::<Vec<_>>());
    for (what, query) in &queries {
        let plain = one.query(query.clone()).await.map_err(|e| DbError::new(e.code, format!("{what}, of one database: {}", e.message)))?;
        let sharded = shop.query(query.clone()).await.map_err(|e| DbError::new(e.code, format!("{what}: {}", e.message)))?;
        assert_eq!(answer(&sharded), answer(&plain), "{what}");
        assert!(!plain.is_empty() || *what == "where no row asks for it" || what.contains("NULL"), "{what}: the plain database answers something");
    }
    // With values given each time.
    let above = Prepared::new(named(every().filter(col("p.id").lt(param(1)).and(exists(theirs().filter(col("s.amount").gt(param(0))))))));
    for (floor, below) in [(-100i64, 40i64), (60, 20), (90, 40), (1000, 40)] {
        assert_eq!(answer(&shop.execute(&above, [floor, below]).await?), answer(&one.execute(&above, [floor, below]).await?), "above {floor}");
    }
    // What would need the rows themselves moved, or cannot be asked for
    // every key at once, is refused, and so is a write.
    let other = Query::table("sales").alias("s").planned().join(Query::table("sales").alias("t").index("sales_by_person", KeyRange::eq([col("s.person")]))).select("n", count());
    let compared = named(every().filter(exists(Query::table("sales").alias("s").planned().filter(col("s.person").gt(col("p.id"))))));
    let listed = named(every().filter(val(5).in_list(list_of(theirs().select("amount", col("s.amount"))))));
    // Left out of a left join, a condition would change which rows are
    // joined to none, and so which keys are asked for.
    let joined = named(every().left_join(Query::table("people").alias("f").key([col("p.friend")]).filter(exists(Query::table("sales").alias("s").planned().filter(col("s.person").eq(col("f.id")))))));
    // `kind` is the index's own total, and not the goods' column.
    let of_groups = Query::table("goods").planned().filter(exists(Query::table("sales").index("sales_totals", KeyRange::all()).filter(col("person").eq(col("kind"))))).select("code", col("code"));
    for refused in [other, compared, listed, joined, of_groups] {
        let refused = shop.query(refused.clone()).await.expect_err("a query that needs rows moved");
        assert_eq!(refused.code, ErrorCode::InvalidRequest, "{refused}");
        assert!(refused.message.contains("another shard"), "{refused}");
    }
    // In a batch of queries, with one that needs no steps; and not in
    // one that writes.
    let have_some = one.query(named(every().filter(exists(theirs())))).await?.len() as u64;
    let both = || Batch::new().add(named(every().filter(exists(theirs())))).expect(have_some).add(Query::table("sales").planned().select("n", count()));
    let (sharded, plain) = (shop.batch(both()).await?, one.batch(both()).await?);
    assert_eq!((answer(&sharded[0]), answer(&sharded[1])), (answer(&plain[0]), answer(&plain[1])));
    assert_eq!(shop.batch(both().add(named(every().filter(exists(theirs())))).expect(have_some + 1)).await.unwrap_err().code, ErrorCode::Unmet);
    assert_eq!(shop.batch(both().add(Insert::into("sales").columns(["sale", "person", "code", "amount", "day"]).values([Value::Int(1000), Value::Int(1), Value::Text("g1".into()), Value::Int(1), Value::Date(1)]))).await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(shop.delete(Delete::from("people").planned().filter(col("id").in_list(list_of(Query::table("sales").planned().select("person", col("person")))))).await.unwrap_err().code, ErrorCode::InvalidRequest);
    // A role is held to its rights on the tables inside, as it is there.
    for (db, name) in [(&shop, "shop"), (&one, "one")] {
        db.roles().create("clerk", "clerk-password").await?;
        db.roles().grant("clerk", Rights::READ, "people").await?;
        let clerk = Client::connect_url(&format!("database://{name}:clerk-password@{}?role=clerk", router.addr())).await?;
        let refused = clerk.query(named(every().filter(exists(theirs())))).await.expect_err("sales are not the clerk's to read");
        assert_eq!(refused.code, ErrorCode::AccessDenied, "{name}: {refused}");
        db.roles().grant("clerk", Rights::READ, "sales").await?;
        assert_eq!(answer(&clerk.query(named(every().filter(exists(theirs())))).await?), answer(&one.query(named(every().filter(exists(theirs())))).await?), "{name}");
    }
    Ok(())
}

// R-O37. The steps of one query find each shard at one version, whatever is
// written between them; and a query answered in steps by a server that
// kept nothing of where the shards are, or has the map from before a
// split, is answered from the shards as they are.
#[tokio::test(flavor = "multi_thread")]
async fn the_steps_of_a_query_find_each_shard_at_one_version_wherever_it_is() -> DbResult<()> {
    // Written to without a pause: not beside a test of placement's timing.
    let _alone = LOAD.write().await;
    let shared = Shared::new();
    let idle = Duration::from_secs(600);
    let nodes = [shared.node(idle).await, shared.node(idle).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    // Both connections to one server, which answers for the database.
    let shop = Client::connect_url(&format!("database://shop:{PASSWORD}@{}", at(&nodes[0]))).await?;
    again(false, || shop.create_sharded_table(orders(), ["customer"])).await?;
    let mut load = Insert::into("orders").columns(["customer", "n", "item"]);
    for customer in 0..200i64 {
        load = load.values([customer, 1, customer % 7]);
    }
    again(false, || shop.insert(load.clone())).await?;
    // The items sold the most, and the customers of an item that has
    // the greatest of its orders: of one version, there always are some.
    let sold = || Query::table("orders").planned().group_by([col("item")]).select("n", count());
    let most = || sold().having(count().eq(scalar(Query::row().each("n", list_of(sold())).select("most", max(col("n")))))).select("item", col("item"));
    let newest = || Query::table("orders").alias("o").planned().filter(col("o.n").eq(scalar(Query::table("orders").alias("x").planned().filter(col("x.item").eq(col("o.item"))).select("most", max(col("x.n")))))).group_by([col("o.item")]).select("item", col("o.item")).order_by(col("item"));

    // While rows come and go.
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (shop, stop) = (Client::connect_url(&url(&router, "shop")).await?, stop.clone());
        tokio::spawn(async move {
            let mut n = 2i64;
            while !stop.load(Ordering::Relaxed) {
                for customer in 0..14i64 {
                    shop.insert(Insert::into("orders").set("customer", customer).set("n", n).set("item", (customer + n) % 7)).await?;
                }
                n += 1;
            }
            Ok::<_, DbError>(n)
        })
    };
    for _ in 0..40 {
        assert!(!shop.query(most()).await?.is_empty(), "the most of the groups is one of them");
        assert_eq!(column::<i64>(&shop.query(newest()).await?, "item"), (0..7).collect::<Vec<_>>(), "each item has a newest order");
    }
    stop.store(true, Ordering::Relaxed);
    assert!(writer.await.expect("it ran")? > 2, "it wrote");

    // Every shard let go: each step finds it, or has it taken up.
    let before = shop.query(newest()).await?.len();
    for n in 0..2 {
        let name = format!("shop--{n}");
        let record = catalog.read(&name).unwrap().expect("a shard has a record");
        let holder = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", record.node)).await?;
        let holder = holder.admin();
        again(false, || holder.detach(&name)).await?;
    }
    assert_eq!(sleeping(&catalog, "shop", 2).len(), 2, "every shard sleeps");
    assert_eq!(shop.query(newest()).await?.len(), before);

    // Split through the other server: this one has the map of two.
    let count_of = || Query::table("orders").alias("o").planned().filter(exists(Query::table("orders").alias("x").planned().filter(col("x.item").eq(col("o.item"))))).select("n", count());
    let all = column::<i64>(&shop.query(count_of()).await?, "n");
    let other = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(&nodes[1]))).await?;
    other.admin().shard_database("shop", 8, &[]).await?;
    assert_eq!(column::<i64>(&shop.query(count_of()).await?, "n"), all, "of all eight shards");
    Ok(())
}

// R-O37. A batch of queries finds every shard at one moment through every step
// of each of them: what is moved from shard to shard meanwhile is in
// one place or the other to the inner query and to the outer, and to
// the query after them.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_queries_answered_in_steps_finds_every_shard_at_one_moment() -> DbResult<()> {
    // Written to without a pause: not beside a test of placement's timing.
    let _alone = LOAD.write().await;
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("bank", PASSWORD, 4).await?;
    let bank = Client::connect_url(&url(&router, "bank")).await?;
    bank.create_sharded_table(accounts(), ["id"]).await?;
    bank.insert((0..32i64).fold(Insert::into("accounts").columns(["id", "balance"]), |insert, id| insert.values([id, 100]))).await?;
    let stop = Arc::new(AtomicBool::new(false));
    let mover = {
        let (bank, stop) = (Client::connect_url(&url(&router, "bank")).await?, stop.clone());
        tokio::spawn(async move {
            let mut moved = 0i64;
            while !stop.load(Ordering::Relaxed) {
                let (from, to) = (moved % 32, (moved * 7 + 3) % 32);
                if from != to {
                    bank.batch(Batch::new().add(Update::table("accounts").key([from]).set("balance", col("balance") - 1)).add(Update::table("accounts").key([to]).set("balance", col("balance") + 1))).await?;
                }
                moved += 1;
            }
            Ok::<_, DbError>(moved)
        })
    };
    let all = || Query::table("accounts").planned().select("all", sum(col("balance")));
    let twice = || all().select("inside", scalar(all()));
    for _ in 0..40 {
        // The mover's writes may pass a place each time it is given:
        // that is told as a conflict, and asked again.
        let answered = loop {
            match bank.batch(Batch::new().add(twice()).add(all())).await {
                Err(e) if e.code == ErrorCode::Conflict => continue,
                other => break other?,
            }
        };
        assert_eq!((column::<i64>(&answered[0], "all"), column::<i64>(&answered[0], "inside"), column::<i64>(&answered[1], "all")), (vec![3200], vec![3200], vec![3200]));
    }
    stop.store(true, Ordering::Relaxed);
    assert!(mover.await.expect("it ran")? > 0, "it moved some");
    Ok(())
}

/// Asks queries answered in steps, alone and in a batch, over and over
/// until `done`, and holds each to what it was at first: the rows do
/// not change, whatever becomes of the shards they are in.
async fn steps_answer_the_same_until(shop: &Client, what: &str, done: impl Fn() -> bool) -> DbResult<()> {
    let of_an_item = || Query::table("orders").alias("o").planned().filter(exists(Query::table("orders").alias("x").planned().filter(col("x.item").eq(col("o.item")).and(col("x.customer").lt(50))))).select("n", count());
    let most = || Query::table("orders").planned().group_by([col("item")]).select("n", count());
    let greatest = || Query::row().each("n", list_of(most())).select("most", max(col("n")));
    let began = std::time::Instant::now();
    let mut asked = 0;
    // Once more after it is done, by the map as it is then.
    let mut last = false;
    while !last {
        last = done();
        assert!(began.elapsed() < Duration::from_secs(150), "{what}: not done after two and a half minutes");
        assert_eq!(column::<i64>(&shop.query(of_an_item()).await?, "n"), [500], "{what}: alone, asked {asked} times before");
        let batch = loop {
            match shop.batch(Batch::new().add(of_an_item()).add(greatest())).await {
                Err(e) if e.code == ErrorCode::Conflict => continue,
                other => break other?,
            }
        };
        assert_eq!((column::<i64>(&batch[0], "n"), column::<i64>(&batch[1], "most")), (vec![500], vec![10]), "{what}: in a batch, asked {asked} times before");
        asked += 1;
        // Two shards are merged when no entry of the order touches them.
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Ok(())
}

/// A sharded database of `shards` shards with 500 orders, ten of each
/// of fifty items, asked through its router.
async fn five_hundred_orders(router: &Router, shards: u32) -> DbResult<Client> {
    admin(router).await.admin().create_sharded_database("shop", PASSWORD, shards).await?;
    let shop = Client::connect_url(&url(router, "shop")).await?;
    shop.create_sharded_table(orders(), ["customer"]).await?;
    shop.insert((0..500i64).fold(Insert::into("orders").columns(["customer", "n", "item"]), |insert, customer| insert.values([customer, 1, customer % 50]))).await?;
    Ok(shop)
}

// R-O37. A query answered in steps, and a batch of them, answers the same while
// the shards it reads are split, one after another, between its steps.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_in_steps_answers_the_same_while_its_shards_are_split() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    let shop = five_hundred_orders(&router, 2).await?;
    let splitting = tokio::spawn({
        let administrator = admin(&router).await;
        async move { split_one_by_one(&administrator, "shop", 2, 16).await }
    });
    steps_answer_the_same_until(&shop, "split", || splitting.is_finished()).await?;
    splitting.await.expect("it ran")?;
    assert_eq!(shared.catalog().read("shop").unwrap().unwrap().shards.len(), 16);
    Ok(())
}

// R-O37. And while the two of them are merged into one, by themselves: about
// a minute after they were made.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_in_steps_answers_the_same_while_its_shards_are_merged() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.balance = Duration::from_millis(250);
    shared.split = (64 << 20, 10_000);
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    let shop = five_hundred_orders(&router, 2).await?;
    let catalog = shared.catalog();
    steps_answer_the_same_until(&shop, "merged", || catalog.read("shop").unwrap().unwrap().shards.len() == 1).await
}

// R-O37. A query whose inner queries come to more than the server may hold for
// one query is refused, and says why; the server answers on, and the
// same query for fewer rows is answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_query_whose_steps_would_hold_too_much_is_refused() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.steps = 64 << 10;
    let _nodes = [shared.node(Duration::from_secs(600)).await, shared.node(Duration::from_secs(600)).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(orders(), ["customer"]).await?;
    for start in (0..4000i64).step_by(1000) {
        shop.insert((start..start + 1000).fold(Insert::into("orders").columns(["customer", "n", "item"]), |insert, customer| insert.values([customer, 1, customer]))).await?;
    }
    let ordered = |below: i64| Query::table("orders").alias("o").planned().filter(col("o.customer").lt(below).and(exists(Query::table("orders").alias("x").planned().filter(col("x.item").eq(col("o.item")))))).select("n", count());
    let listed = |below: i64| Query::table("orders").planned().filter(col("item").in_list(list_of(Query::table("orders").planned().filter(col("customer").lt(below)).select("item", col("item"))))).select("n", count());
    for query in [ordered(4000), listed(4000)] {
        let refused = shop.query(query).await.expect_err("four thousand keys are more than 64 KiB");
        assert_eq!(refused.code, ErrorCode::InvalidRequest);
        assert!(refused.message.contains("DATABASE_STEPS_MB"), "{refused}");
    }
    for query in [ordered(100), listed(100)] {
        assert_eq!(column::<i64>(&shop.query(query).await?, "n"), [100]);
    }
    // What the whole query answers is not held to it.
    let rows = Query::table("orders").planned().filter(col("item").not_in_list(list_of(Query::table("orders").planned().filter(col("customer").lt(10)).select("item", col("item")))));
    assert_eq!(shop.query(rows).await?.len(), 3990);
    Ok(())
}

/// Two queries for one batch: a grouping one and a plain one.
fn queries_of_a_batch() -> (Query, Query) {
    (Query::table("sales").planned().group_by([col("paid")]).select("paid", col("paid")).select("total", sum(col("amount"))).order_by(col("paid").asc()), Query::table("sales").planned().filter(col("customer").eq(3)).order_by(col("n").asc()).columns(["n", "amount"]))
}

async fn waiting_on(shard: &Client) -> DbResult<u64> {
    let stats = shard.admin().stats().await?;
    let said = stats.lines().find(|line| line.starts_with("shard ")).unwrap_or_else(|| panic!("a shard says where it is in the order: {stats}"));
    let before = said.split(" transactions across shards waiting").next().unwrap();
    Ok(before.rsplit(' ').next().unwrap().parse().unwrap_or_else(|_| panic!("{said}")))
}

// R-O22. While a transaction across shards waits for a shard's vote, the rows
// it touched on the shards that have voted are set aside: a write of
// such a shard's own to one of them waits for the outcome and is made
// after it, and a write to any other row is made at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_waits_for_the_row_a_transaction_across_shards_has_set_aside_and_for_no_other() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(orders(), ["customer"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for (customer, n) in [(here, 1), (here, 2), (there, 1)] {
        shop.insert(Insert::into("orders").set("customer", customer).set("n", n).set("item", 1)).await?;
    }
    let shards = [Client::connect_url(&url(&router, "shop--0")).await?, Client::connect_url(&url(&router, "shop--1")).await?];
    let quantity = async |customer: i64, n: i64| -> DbResult<i64> { Ok(column::<i64>(&shop.query(Query::table("orders").key([customer, n])).await?, "quantity")[0]) };

    // Shard 1 gives its turn to nobody: a transaction across both
    // shards gets shard 0's vote, and waits for shard 1's.
    let held = shards[1].begin().await?;
    held.update(Update::table("orders").key([there, 1]).set("item", 2)).await?;
    let across = {
        let shop = shop.clone();
        tokio::spawn(async move {
            let both = Batch::new().add(Update::table("orders").key([here, 1]).set("quantity", col("quantity") + 1)).expect(1).add(Update::table("orders").key([there, 1]).set("quantity", col("quantity") + 1)).expect(1);
            shop.batch(both).await.map(|_| ())
        })
    };
    for _ in 0..1000 {
        if waiting_on(&shards[0]).await? == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(waiting_on(&shards[0]).await?, 1, "shard 0 has voted");
    // Shard 0 goes on: a row the transaction did not touch is written,
    // the row it did touch is read as it was, and a write to it waits.
    shop.update(Update::table("orders").key([here, 2]).set("quantity", 50)).await?;
    assert_eq!((quantity(here, 2).await?, quantity(here, 1).await?), (50, 1));
    let write = {
        let shop = shop.clone();
        tokio::spawn(async move { shop.update(Update::table("orders").key([here, 1]).set("quantity", 100)).await.map(|rows| rows.affected()) })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!write.is_finished() && !across.is_finished(), "the write waits for the outcome, which waits for shard 1");
    // Shard 1 gets its turn: the transaction commits on both shards,
    // and then the write is made, on top of it.
    held.commit().await?;
    across.await.unwrap()?;
    assert_eq!(write.await.unwrap()?, 1);
    assert_eq!((quantity(here, 1).await?, quantity(there, 1).await?), (100, 2));
    assert_eq!((waiting_on(&shards[0]).await?, waiting_on(&shards[1]).await?), (0, 0));
    Ok(())
}

// R-O22. A transaction of one shard waits as a lone write does: an optimistic
// one that would write a row set aside is run again after the outcome,
// and one that takes the shard for itself begins once no transaction
// across shards holds rows of it. Neither is told to try again.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_of_one_shard_waits_for_the_transactions_across_shards_that_hold_its_rows() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(orders(), ["customer"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for (customer, n) in [(here, 1), (here, 2), (there, 1)] {
        shop.insert(Insert::into("orders").set("customer", customer).set("n", n).set("item", 1)).await?;
    }
    let shards = [Client::connect_url(&url(&router, "shop--0")).await?, Client::connect_url(&url(&router, "shop--1")).await?];
    let held = shards[1].begin().await?;
    held.update(Update::table("orders").key([there, 1]).set("item", 2)).await?;
    let across = {
        let shop = shop.clone();
        tokio::spawn(async move {
            let both = Batch::new().add(Update::table("orders").key([here, 1]).set("quantity", col("quantity") + 1)).expect(1).add(Update::table("orders").key([there, 1]).set("quantity", col("quantity") + 1)).expect(1);
            shop.batch(both).await.map(|_| ())
        })
    };
    for _ in 0..1000 {
        if waiting_on(&shards[0]).await? == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(waiting_on(&shards[0]).await?, 1, "shard 0 has voted");

    // An optimistic transaction of shard 0 that writes another row
    // commits at once.
    let beside = shards[0].begin_optimistic().await?;
    beside.update(Update::table("orders").key([here, 2]).set("quantity", 50)).await?;
    beside.commit().await?;
    // One that writes the row set aside is held at its commit, and one
    // that takes the shard for itself at its beginning.
    let optimistic = {
        let shard = shards[0].clone();
        tokio::spawn(async move {
            let tx = shard.begin_optimistic().await?;
            let changed = tx.update(Update::table("orders").key([here, 1]).set("quantity", col("quantity") + 10)).await?.affected();
            tx.commit().await.map(|()| changed)
        })
    };
    let exclusive = {
        let shard = shards[0].clone();
        tokio::spawn(async move {
            let tx = shard.begin().await?;
            let changed = tx.update(Update::table("orders").key([here, 1]).set("item", 9)).await?.affected();
            tx.commit().await.map(|()| changed)
        })
    };
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!optimistic.is_finished() && !exclusive.is_finished() && !across.is_finished(), "both wait for the outcome, which waits for shard 1");
    held.commit().await?;
    across.await.unwrap()?;
    assert_eq!((optimistic.await.unwrap()?, exclusive.await.unwrap()?), (1, 1));
    let row = shop.query(Query::table("orders").key([here, 1])).await?;
    assert_eq!((column::<i64>(&row, "quantity")[0], column::<i64>(&row, "item")[0]), (12, 9), "each was made on top of the transaction across shards");
    assert_eq!(column::<i64>(&shop.query(Query::table("orders").key([here, 2])).await?, "quantity")[0], 50);
    assert_eq!((waiting_on(&shards[0]).await?, waiting_on(&shards[1]).await?), (0, 0));
    Ok(())
}

/// Told when something has come, and what is waited for before it goes
/// any further.
type Come = (tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>);

/// Stands between the servers of a cluster and one of them, which
/// names this as its address: carries what they send each other, and
/// can be told to lose one answer, with its connection, once the
/// server has given it; or to hold it first until told to lose it; or
/// to hold one request before the server has it.
struct Between {
    port: u16,
    /// The database whose connection is to be broken, and what the
    /// request holds whose answer is lost.
    lose: Arc<Mutex<Option<(String, String)>>>,
    /// For an answer that is held: told when it has come, and waited
    /// for before it is lost.
    hold: Arc<Mutex<Option<Come>>>,
    /// The database a request is to that is kept from the server, and
    /// what it holds.
    keep: Arc<Mutex<Option<(String, String, Come)>>>,
    /// The database that no request reaches that holds this: each is
    /// lost with its connection.
    refuse: Arc<Mutex<Option<(String, String)>>>,
}

impl Between {
    /// A server of the cluster that every server, itself too, reaches
    /// through what stands between, and the port it listens on itself.
    async fn before_a_server(shared: &Shared) -> (Between, TestServer, u16) {
        let listen = free_port();
        let between = Between::start(listen).await;
        let (archive, cluster, objects, settle_after) = (shared.archive(), shared.cluster(), shared.objects(), shared.settle_after);
        let node = TestServer::start_with(TempDir::new(), |config| {
            config.objects = objects;
            config.listen = ([127, 0, 0, 1], listen).into();
            config.archive = Some(archive);
            config.cluster = Some(ClusterConfig { idle: Duration::ZERO, settle_after, ..ClusterConfig::new(cluster, &format!("127.0.0.1:{}", between.port)) });
        })
        .await;
        (between, node, listen)
    }

    async fn start(server: u16) -> Between {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let lose: Arc<Mutex<Option<(String, String)>>> = Arc::default();
        let hold: Arc<Mutex<Option<Come>>> = Arc::default();
        let keep: Arc<Mutex<Option<(String, String, Come)>>> = Arc::default();
        let refuse: Arc<Mutex<Option<(String, String)>>> = Arc::default();
        let (losing, holding, keeping, refusing) = (lose.clone(), hold.clone(), keep.clone(), refuse.clone());
        tokio::spawn(async move {
            while let Ok((mut near, _)) = listener.accept().await {
                let (lose, hold, keep, refuse) = (losing.clone(), holding.clone(), keeping.clone(), refusing.clone());
                tokio::spawn(async move {
                    let Ok(mut far) = tokio::net::TcpStream::connect(("127.0.0.1", server)).await else { return };
                    let holds = |all: &[u8], part: &str| all.windows(part.len()).any(|window| window == part.as_bytes());
                    let (mut asked, mut lost) = (Vec::new(), false);
                    let (mut out, mut back) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
                    loop {
                        tokio::select! {
                            read = near.read(&mut out) => {
                                let Ok(n @ 1..) = read else { return };
                                asked.extend_from_slice(&out[..n]);
                                {
                                    let mut lose = lose.lock().unwrap();
                                    // In what has just come: a connection
                                    // may have carried its like before.
                                    let new = |mark: &str| asked.len().saturating_sub(n + mark.len() - 1);
                                    if refuse.lock().unwrap().as_ref().is_some_and(|(database, mark)| holds(&asked, database) && holds(&asked[new(mark)..], mark)) {
                                        return;
                                    }
                                    if lose.as_ref().is_some_and(|(database, mark)| holds(&asked, database) && holds(&asked[new(mark)..], mark)) {
                                        (*lose, lost) = (None, true);
                                    }
                                }
                                let kept = {
                                    let mut keep = keep.lock().unwrap();
                                    if keep.as_ref().is_some_and(|(database, mark, ..)| holds(&asked, database) && holds(&asked, mark)) { keep.take() } else { None }
                                };
                                if let Some((_, _, (came, go_on))) = kept {
                                    let _ = came.send(());
                                    if go_on.await.is_err() {
                                        return;
                                    }
                                }
                                if far.write_all(&out[..n]).await.is_err() {
                                    return;
                                }
                            }
                            read = far.read(&mut back) => {
                                let Ok(n @ 1..) = read else { return };
                                // Answered, so run: and the answer goes
                                // no further, nor the connection.
                                if lost {
                                    let held = hold.lock().unwrap().take();
                                    if let Some((came, lose)) = held {
                                        let _ = came.send(());
                                        let _ = lose.await;
                                    }
                                    return;
                                }
                                if near.write_all(&back[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        Between { port, lose, hold, keep, refuse }
    }

    fn lose(&self, database: &str, mark: &str) {
        *self.lose.lock().unwrap() = Some((database.to_string(), mark.to_string()));
    }

    /// As `lose`, but the answer is first held: what is returned is
    /// told when it has come, and the answer is lost when what is
    /// returned with it is sent or dropped.
    fn hold(&self, database: &str, mark: &str) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let ((came, come), (lose, losing)) = (tokio::sync::oneshot::channel(), tokio::sync::oneshot::channel());
        *self.hold.lock().unwrap() = Some((came, losing));
        self.lose(database, mark);
        (come, lose)
    }

    /// Keeps the next request to `database` that holds `mark` from the
    /// server: what is returned is told when it has come, and the
    /// request goes on when what is returned with it is sent, or is
    /// lost with its connection when that is dropped. Another request
    /// goes by on a connection of its own, and so does the same one
    /// sent by somebody else.
    fn keep(&self, database: &str, mark: &str) -> (tokio::sync::oneshot::Receiver<()>, tokio::sync::oneshot::Sender<()>) {
        let ((came, come), (go_on, going_on)) = (tokio::sync::oneshot::channel(), tokio::sync::oneshot::channel());
        *self.keep.lock().unwrap() = Some((database.to_string(), mark.to_string(), (came, going_on)));
        (come, go_on)
    }

    /// Keeps every request to `database` that holds `mark` from the
    /// server, until told otherwise with none.
    fn refuse(&self, request: Option<(&str, &str)>) {
        *self.refuse.lock().unwrap() = request.map(|(database, mark)| (database.to_string(), mark.to_string()));
    }

    fn lost(&self) -> bool {
        self.lose.lock().unwrap().is_none()
    }
}

// R-O21, R-O22. A write that one server sends on to another is run
// once: when the connection between them breaks after the write was
// run and before its answer came back, it is not sent again, and
// whoever asked is told that its outcome is not known, as a client is
// whose own connection breaks. So is a transaction across shards whose
// place in the order was taken and not heard of: it has one place, and
// is finished from there. What only reads is sent again, and answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_sent_on_to_another_server_is_run_once_though_its_answer_is_lost() -> DbResult<()> {
    use database_protocol::message::Request;
    let mut shared = Shared::new();
    shared.settle_after = SETTLE_AFTER;
    // One server, which is told to be reached through what stands
    // between: every server reaches a shard at the address its server
    // gave, itself too.
    let (between, _node, listen) = Between::before_a_server(&shared).await;
    let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{listen}");
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{listen}")).await?.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&direct("shop")).await?;
    let tallies = TableDef::new("tallies").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("n", Type::Int)).column(ColumnDef::new("note", Type::Text).default("")).primary_key(["id"]);
    shop.create_sharded_table(tallies, ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("tallies").set("id", id).set("n", 0)).await?;
    }
    let counted = async |id: i64| -> DbResult<i64> { Ok(column::<i64>(&shop.query(Query::table("tallies").key([id])).await?, "n")[0]) };
    let count = |id: i64, note: &str| Update::table("tallies").key([id]).set("n", col("n") + 1).set("note", note);
    // As a client that leaves the shards to the server it asks.
    let mut conn = shop.keep().await?;

    // A read is asked again of the shard, and answered.
    between.lose("shop--0", "read me twice");
    let read = conn.ask(Request::Query(Query::table("tallies").key([here]).filter(col("note").ne("read me twice"))), 1).await;
    assert!(between.lost(), "the answer to the read was lost on the way");
    assert!(read.is_ok(), "{read:?}");

    // A write on one shard: run there, and its answer lost.
    between.lose("shop--0", "counted once");
    let unknown = conn.ask(Request::Update(count(here, "counted once")), 1).await.unwrap_err();
    assert!(between.lost(), "the answer to the write was lost on the way");
    assert_eq!(unknown.code, ErrorCode::Connection, "{unknown}");
    assert_eq!(counted(here).await?, 1, "the write was run, and once");

    // A write on both: its place in the order is taken, and the answer
    // that says which is lost. It is finished from the order, once.
    between.lose("shop--order", "counted across");
    let both = Batch::new().add(count(here, "counted across")).expect(1).add(count(there, "counted across")).expect(1);
    let unknown = shop.batch(both).await.unwrap_err();
    assert!(between.lost(), "the answer of the order was lost on the way");
    assert_eq!(unknown.code, ErrorCode::Connection, "{unknown}");
    let order = Client::connect_url(&direct("shop--order")).await?;
    for _ in 0..1000 {
        if order.query(Query::table("entries").planned()).await?.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(order.query(Query::table("entries").planned()).await?.is_empty(), "the order holds what nobody finishes");
    assert_eq!((counted(here).await?, counted(there).await?), (2, 1), "the write across shards was run, and once");
    Ok(())
}

// R-O22. A write across shards whose outcome another server records
// before its author has heard a shard's vote is answered as any write
// that commits is: with what its statements answered. The shard keeps
// that with the outcome, and gives it to the author when it asks again.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_across_shards_that_another_server_settles_first_is_answered_what_it_did() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.settle_after = SETTLE_AFTER;
    // One server, reached through what stands between: so is each shard
    // by the server itself.
    let (between, _node, listen) = Between::before_a_server(&shared).await;
    let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{listen}");
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{listen}")).await?.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&direct("shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let order = Client::connect_url(&direct("shop--order")).await?;

    // Shard 1 votes yes, and its answer is held on the way to the
    // server that carries the entry.
    // Held by what only this transfer's statements hold.
    let (came, lose) = between.hold("shop--1", "balance after the transfer");
    let transfer = Batch::new().add(Update::table("accounts").key([here]).filter(col("balance").ge(30)).set("balance", col("balance") - 30).returning_expr("balance after the transfer", col("balance"))).expect(1).add(Update::table("accounts").key([there]).set("balance", col("balance") + 30).returning_expr("balance after the transfer", col("balance"))).expect(1);
    let moving = tokio::spawn({
        let shop = shop.clone();
        async move { shop.batch(transfer).await }
    });
    tokio::time::timeout(Duration::from_secs(60), came).await.expect("shard 1 answers").expect("shard 1 answers");
    // Meanwhile the server that has the order finds the entry left there
    // and settles it: it commits on both shards, and leaves the order.
    for _ in 0..6000 {
        if order.query(Query::table("entries").planned()).await?.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(order.query(Query::table("entries").planned()).await?.is_empty(), "another server settled the entry");
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (70, 130), "it committed");
    assert!(!moving.is_finished(), "its author has not heard shard 1");
    // The answer is lost, and the author asks shard 1 again: it is told
    // what the shard's statement answered, as its client is.
    drop(lose);
    let answers = moving.await.unwrap()?;
    assert_eq!(answers.iter().map(|rows| rows.affected()).collect::<Vec<_>>(), [1, 1]);
    assert_eq!(answers.iter().map(|rows| column::<i64>(rows, "balance after the transfer")).collect::<Vec<_>>(), [vec![70], vec![130]]);
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (70, 130), "and once");
    Ok(())
}

// R-O22. A write across shards that a server is late to bring to a shard is
// settled by whoever brings a later one there. However many come after
// it, its own server is told what it did when it asks at last, and so is
// its client: that it committed, with what its statements answered, or
// why it did not.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_across_shards_brought_late_to_a_shard_is_answered_what_it_did() -> DbResult<()> {
    let mut shared = Shared::new();
    // The later write settles it, and not the server that has the order.
    shared.settle_after = Duration::from_secs(120);
    let (between, _node, listen) = Between::before_a_server(&shared).await;
    let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{listen}");
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{listen}")).await?.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&direct("shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    // Two accounts in each shard: those of the late transfer, and those
    // of the ones that come after it, which wait for none of its rows.
    let in_shard = |shard: u32| (1..).filter(move |id| hoie_database::shard_of(&[hoie_database::Value::Int(*id)], 2) == shard);
    let (here, there): (Vec<i64>, Vec<i64>) = (in_shard(0).take(2).collect(), in_shard(1).take(2).collect());
    for id in here.iter().chain(&there) {
        shop.insert(Insert::into("accounts").set("id", *id).set("balance", 100)).await?;
    }
    let transfer = |from: i64, to: i64, amount: i64, answer: &str| {
        Batch::new()
            .add(Update::table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount).returning_expr(answer, col("balance")))
            .expect(1)
            .add(Update::table("accounts").key([to]).set("balance", col("balance") + amount).returning_expr(answer, col("balance")))
            .expect(1)
    };
    let order = Client::connect_url(&direct("shop--order")).await?;

    // One that commits, and one for more than the account holds.
    for (amount, after) in [(30, (70, 130)), (300, (70, 130))] {
        // Its place in the order is taken, and its part for shard 1 is
        // on the way there.
        let (came, go_on) = between.keep("shop--1", "balance after the late transfer");
        let late = tokio::spawn({
            let (shop, transfer) = (shop.clone(), transfer(here[0], there[0], amount, "balance after the late transfer"));
            async move { shop.batch(transfer).await }
        });
        tokio::time::timeout(Duration::from_secs(60), came).await.expect("it is brought to shard 1").expect("it is brought to shard 1");
        // The next finds that shard 1 has not run it, and settles it. The
        // one after is given its place when both are settled.
        for _ in 0..2 {
            shop.batch(transfer(here[1], there[1], 1, "balance")).await?;
        }
        assert_eq!((balance(&shop, here[0]).await?, balance(&shop, there[0]).await?), after, "it has its outcome on both shards");
        assert!(!late.is_finished(), "its server has not asked shard 1");
        go_on.send(()).expect("its part is on the way still");
        let answers = late.await.unwrap();
        if amount == 30 {
            let answers = answers?;
            assert_eq!(answers.iter().map(|rows| rows.affected()).collect::<Vec<_>>(), [1, 1]);
            assert_eq!(answers.iter().map(|rows| column::<i64>(rows, "balance after the late transfer")).collect::<Vec<_>>(), [vec![70], vec![130]]);
        } else {
            let refused = answers.unwrap_err();
            assert_eq!(refused.code, ErrorCode::Unmet, "{refused}");
        }
        assert_eq!((balance(&shop, here[0]).await?, balance(&shop, there[0]).await?), after, "and once");
        assert!(order.query(Query::table("entries").planned()).await?.is_empty() && order.query(Query::table("ran").planned()).await?.is_empty(), "its server took it out of the order");
    }
    Ok(())
}

// R-O22. A write across shards that has its outcome on every shard is
// answered it, whether it committed or was refused, though its server
// cannot take it out of the order. The server that has the order takes
// it out later.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_across_shards_is_answered_what_it_did_though_it_cannot_leave_the_order() -> DbResult<()> {
    let shared = Shared::new();
    let (between, _node, listen) = Between::before_a_server(&shared).await;
    let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{listen}");
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{listen}")).await?.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&direct("shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let transfer = |amount: i64| Batch::new().add(Update::table("accounts").key([here]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount).returning(["balance"])).expect(1).add(Update::table("accounts").key([there]).set("balance", col("balance") + amount).returning(["balance"])).expect(1);
    let order = Client::connect_url(&direct("shop--order")).await?;

    // A delete from the table `entries`, as it is written.
    between.refuse(Some(("shop--order", "\u{c}\u{7}entries")));
    let answers = shop.batch(transfer(30)).await?;
    assert_eq!(answers.iter().map(|rows| column::<i64>(rows, "balance")).collect::<Vec<_>>(), [[70], [130]]);
    let refused = shop.batch(transfer(300)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::Unmet, "{refused}");
    assert_eq!(order.query(Query::table("entries").planned()).await?.len(), 2, "both are in the order still");
    between.refuse(None);
    for _ in 0..6000 {
        if order.query(Query::table("entries").planned()).await?.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(order.query(Query::table("entries").planned()).await?.is_empty() && order.query(Query::table("ran").planned()).await?.is_empty(), "the order holds what is finished");
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (70, 130), "and once");
    Ok(())
}

// R-O22. A write across shards whose server is gone before it asks a shard, and
// that whoever brought a later one there settled, does not stay in the
// order: the server that has the order takes it out.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_across_shards_settled_by_a_later_one_leaves_the_order_though_its_server_is_gone() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.settle_after = Duration::from_secs(3);
    let (between, _node, listen) = Between::before_a_server(&shared).await;
    let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{listen}");
    Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{listen}")).await?.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&direct("shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let add = |amount: i64, answer: &str| [here, there].into_iter().fold(Batch::new(), |batch, id| batch.add(Update::table("accounts").key([id]).set("balance", col("balance") + amount).returning_expr(answer, col("balance"))));
    let order = Client::connect_url(&direct("shop--order")).await?;
    // The other server, which has no part of the database, is asked for
    // a write, and dies with its part for shard 1 on the way there.
    let (dir, port) = (TempDir::new(), free_port());
    let other = Process::start(&shared, dir.path(), port).await;
    let (came, go_on) = between.keep("shop--1", "balance by the other server");
    let began = std::time::Instant::now();
    let asked = tokio::spawn({
        let (asking, add) = (Client::connect_url(&format!("database://shop:{PASSWORD}@127.0.0.1:{port}")).await?, add(10, "balance by the other server"));
        async move { asking.batch(add).await }
    });
    tokio::time::timeout(Duration::from_secs(60), came).await.expect("it is brought to shard 1").expect("it is brought to shard 1");
    other.kill();
    drop(go_on);
    assert_eq!(asked.await.unwrap().unwrap_err().code, ErrorCode::Connection, "its client's server is gone");
    // A later write settles it, and leaves it to the server that has the
    // order, which takes it out once its time is over.
    shop.batch(add(1, "balance")).await?;
    let left = order.query(Query::table("entries").planned()).await?.len();
    assert!(left == 1 || began.elapsed() > shared.settle_after, "it stays while its server may still ask");
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (111, 111), "both were made, on both shards");
    for _ in 0..6000 {
        if order.query(Query::table("entries").planned()).await?.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(order.query(Query::table("entries").planned()).await?.is_empty() && order.query(Query::table("ran").planned()).await?.is_empty(), "the order holds what nobody asks for any more");
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (111, 111), "and once");
    Ok(())
}

/// A sharded database of two shards on one server, where a write across
/// them is left unfinished by a second server that is killed in the
/// middle of it. The one left finishes nothing of itself for two
/// minutes, far longer than one that waits for a row waits.
struct LeftUnfinished {
    shared: Shared,
    between: Between,
    _node: TestServer,
    shop: Client,
    order: Client,
    /// Accounts of the shards 0 and 1: those the write left unfinished is
    /// to, and two that it does not touch.
    held: [i64; 2],
    free: [i64; 2],
}

/// `amount` added to the balance of each, answered as `answer`.
fn added(accounts: [i64; 2], amount: i64, answer: &str) -> Batch {
    accounts.into_iter().fold(Batch::new(), |batch, id| batch.add(Update::table("accounts").key([id]).set("balance", col("balance") + amount).returning_expr(answer, col("balance"))))
}

impl LeftUnfinished {
    async fn new() -> DbResult<LeftUnfinished> {
        let mut shared = Shared::new();
        shared.settle_after = Duration::from_secs(120);
        let (between, node, listen) = Between::before_a_server(&shared).await;
        let direct = |database: &str| format!("database://{database}:{PASSWORD}@127.0.0.1:{listen}");
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{listen}")).await?.admin().create_sharded_database("shop", PASSWORD, 2).await?;
        let shop = Client::connect_url(&direct("shop")).await?;
        shop.create_sharded_table(accounts(), ["id"]).await?;
        let in_shard = |shard: u32| (1..).filter(move |id| hoie_database::shard_of(&[hoie_database::Value::Int(*id)], 2) == shard);
        let (mut here, mut there) = (in_shard(0), in_shard(1));
        let (held, free) = ([here.next().unwrap(), there.next().unwrap()], [here.next().unwrap(), there.next().unwrap()]);
        for id in held.into_iter().chain(free) {
            shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
        }
        let order = Client::connect_url(&direct("shop--order")).await?;
        Ok(LeftUnfinished { shared, between, _node: node, shop, order, held, free })
    }

    /// Has a second server, which has no part of the database, add 10 to
    /// both, and kills it: once both shards have voted, or once shard 0
    /// has and before shard 1 is asked.
    async fn leave(&self, voted: bool) -> DbResult<()> {
        let (dir, port) = (TempDir::new(), free_port());
        let other = Process::start(&self.shared, dir.path(), port).await;
        let asking = Client::connect_url(&format!("database://shop:{PASSWORD}@127.0.0.1:{port}")).await?;
        // Not told by what another such server wrote, which may still be
        // on its way to a shard with who finishes it.
        let mark = format!("balance by the server at {port}");
        let (came, lost) = if voted { self.between.hold("shop--1", &mark) } else { self.between.keep("shop--1", &mark) };
        let batch = added(self.held, 10, &mark);
        let asked = tokio::spawn(async move { asking.batch(batch).await });
        tokio::time::timeout(Duration::from_secs(60), came).await.expect("it comes to shard 1").expect("it comes to shard 1");
        // Shard 0 is asked at the same time, and may be later.
        let shard = Client::connect_url(&format!("database://shop--0:{PASSWORD}@127.0.0.1:{}", self.between.port)).await?;
        for _ in 0..6000 {
            if waiting_on(&shard).await? == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(waiting_on(&shard).await?, 1, "shard 0 has voted");
        other.kill();
        drop(lost);
        assert_eq!(asked.await.unwrap().unwrap_err().code, ErrorCode::Connection, "its client's server is gone");
        Ok(())
    }

    async fn balances(&self) -> DbResult<(i64, i64)> {
        Ok((balance(&self.shop, self.held[0]).await?, balance(&self.shop, self.held[1]).await?))
    }

    /// Waits until the balances are these. Both shards are told an
    /// outcome at once: one that waited on one of them goes on when that
    /// one has it, and the other may be later.
    async fn come_to(&self, balances: (i64, i64)) -> DbResult<()> {
        for _ in 0..6000 {
            if self.balances().await? == balances {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.balances().await?, balances, "every write was made once, and the ones left unfinished on both shards");
        Ok(())
    }
}

// R-O22. A write across shards whose server is killed before it asks one of
// them is finished once another write has waited a while for one of its
// rows, by the server of the shard that one waits on.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_goes_on_soon_after_a_server_is_killed_before_it_asked_every_shard() -> DbResult<()> {
    let left = LeftUnfinished::new().await?;
    left.leave(false).await?;
    left.shop.update(Update::table("accounts").key([left.held[0]]).set("balance", col("balance") + 1)).await?;
    left.come_to((111, 110)).await?;
    Ok(())
}

// R-O22. So is one whose server is killed once every shard has voted, which
// no later write across the shards finishes on its way.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_goes_on_soon_after_a_server_is_killed_when_every_shard_had_voted() -> DbResult<()> {
    let left = LeftUnfinished::new().await?;
    left.leave(true).await?;
    left.shop.batch(added(left.free, 1, "balance")).await?;
    assert_eq!(left.balances().await?, (100, 100), "nothing has finished it");
    left.shop.update(Update::table("accounts").key([left.held[1]]).set("balance", col("balance") + 1)).await?;
    left.come_to((110, 111)).await?;
    Ok(())
}

// R-O22. Whatever waits for a write left unfinished has it finished: a
// transaction of one shard at its commit, one that takes the shard for
// itself as it begins, a later write across the shards, a change of the
// tables, and queries that read every shard at one moment.
#[tokio::test(flavor = "multi_thread")]
async fn whatever_waits_for_a_write_left_unfinished_has_it_finished() -> DbResult<()> {
    let left = LeftUnfinished::new().await?;
    let (shop, [here, there]) = (&left.shop, left.held);
    let shard = Client::connect_url(&format!("database://shop--0:{PASSWORD}@127.0.0.1:{}", left.between.port)).await?;
    let add = || Update::table("accounts").key([here]).set("balance", col("balance") + 1);

    left.leave(true).await?;
    let beside = shard.begin_optimistic().await?;
    beside.update(add()).await?;
    beside.commit().await?;
    left.come_to((111, 110)).await?;

    left.leave(true).await?;
    let alone = shard.begin().await?;
    alone.update(add()).await?;
    alone.commit().await?;
    left.come_to((122, 120)).await?;

    left.leave(true).await?;
    shop.batch(added([here, there], 1, "balance")).await?;
    left.come_to((133, 131)).await?;

    left.leave(true).await?;
    shop.create_sharded_table(events(), ["id"]).await?;
    left.come_to((143, 141)).await?;

    left.leave(true).await?;
    let read = [here, there].into_iter().fold(Batch::new(), |batch, id| batch.add(Query::table("accounts").key([id])));
    let read = shop.batch(read).await?;
    assert_eq!(read.iter().map(|rows| column::<i64>(rows, "balance")).collect::<Vec<_>>(), [[153], [151]], "every write before the moment");
    Ok(())
}

// R-O22. Many later writes across the shards that wait for one left
// unfinished hold every connection their server keeps to a shard, and it
// is finished all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_left_unfinished_is_finished_though_those_who_wait_hold_every_connection() -> DbResult<()> {
    let left = LeftUnfinished::new().await?;
    // Twice as many as a server keeps to a database of its cluster.
    const WRITERS: i64 = 16;
    let shop = Client::connect_url(&format!("database://shop:{PASSWORD}@127.0.0.1:{}?pool={WRITERS}", left.between.port)).await?;
    left.leave(true).await?;
    let writers: Vec<_> = (0..WRITERS)
        .map(|_| {
            let (shop, batch) = (shop.clone(), added(left.held, 1, "balance"));
            tokio::spawn(async move { shop.batch(batch).await })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap()?;
    }
    left.come_to((110 + WRITERS, 110 + WRITERS)).await?;
    Ok(())
}

// R-O22. A write that waits for a row has the write across shards that holds
// it finished though that one's server is up and only slow. It stays in
// the order, so that its server is told what it did when it asks at
// last, and takes it out.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_across_shards_finished_for_one_that_waits_is_answered_what_it_did() -> DbResult<()> {
    let left = LeftUnfinished::new().await?;
    let (came, lose) = left.between.hold("shop--1", "balance by the slow server");
    let slow = tokio::spawn({
        let (shop, batch) = (left.shop.clone(), added(left.held, 10, "balance by the slow server"));
        async move { shop.batch(batch).await }
    });
    tokio::time::timeout(Duration::from_secs(60), came).await.expect("shard 1 answers").expect("shard 1 answers");
    left.shop.update(Update::table("accounts").key([left.held[1]]).set("balance", col("balance") + 1)).await?;
    // The outcome is told to every shard at once: the other may be later.
    left.shop.update(Update::table("accounts").key([left.held[0]]).set("balance", col("balance") + 1)).await?;
    left.come_to((111, 111)).await?;
    // Later ones have the shards let go of what has left the order.
    for _ in 0..2 {
        left.shop.batch(added(left.free, 1, "balance")).await?;
    }
    assert!(!slow.is_finished(), "its server has not heard shard 1");
    assert_eq!(left.order.query(Query::table("entries").planned()).await?.len(), 1, "it stays while its server may still ask");
    drop(lose);
    let answers = slow.await.unwrap()?;
    assert_eq!(answers.iter().map(|rows| column::<i64>(rows, "balance by the slow server")).collect::<Vec<_>>(), [[110], [110]]);
    left.come_to((111, 111)).await?;
    assert!(left.order.query(Query::table("entries").planned()).await?.is_empty(), "its server took it out of the order");
    Ok(())
}

// R-O22. A transaction across shards that the server which began it could not
// see to its end stays in the order, and the server that has the order
// finishes it: on every shard, or on none.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_across_shards_left_in_the_order_is_finished_by_the_server_that_has_the_order() -> DbResult<()> {
    let mut shared = Shared::new();
    // A writer waits this long for its turn, and a server as long for a
    // shard's vote.
    shared.lock_wait = Some(Duration::from_millis(300));
    shared.settle_after = SETTLE_AFTER;
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(orders(), ["customer"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for customer in [here, there] {
        shop.insert(Insert::into("orders").set("customer", customer).set("n", 1).set("item", 1)).await?;
    }
    let shards = [Client::connect_url(&url(&router, "shop--0")).await?, Client::connect_url(&url(&router, "shop--1")).await?];
    let order = Client::connect_url(&url(&router, "shop--order")).await?;
    let quantity = async |customer: i64| -> DbResult<i64> { Ok(column::<i64>(&shop.query(Query::table("orders").key([customer, 1])).await?, "quantity")[0]) };

    // Shard 1 gives its turn to nobody for longer than a server waits:
    // whoever asked is told that the outcome is not known, which is so.
    let held = shards[1].begin().await?;
    held.update(Update::table("orders").key([there, 1]).set("item", 2)).await?;
    let both = Batch::new().add(Update::table("orders").key([here, 1]).set("quantity", col("quantity") + 1)).expect(1).add(Update::table("orders").key([there, 1]).set("quantity", col("quantity") + 1)).expect(1);
    let unknown = shop.batch(both).await.unwrap_err();
    assert_eq!(unknown.code, ErrorCode::Connection, "{unknown}");
    assert!(unknown.message.contains("not known here"), "{unknown}");
    assert_eq!(order.query(Query::table("entries").planned()).await?.len(), 1, "it is in the order");
    assert_eq!(waiting_on(&shards[0]).await?, 1, "and shard 0 has voted on it");
    // Shard 1 is free again: with nobody asking, the transaction is
    // carried to it, and commits on both shards.
    held.commit().await?;
    for _ in 0..1000 {
        if order.query(Query::table("entries").planned()).await?.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(order.query(Query::table("entries").planned()).await?.is_empty() && order.query(Query::table("ran").planned()).await?.is_empty(), "the order holds nothing that is finished");
    assert_eq!((quantity(here).await?, quantity(there).await?), (2, 2));
    assert_eq!((waiting_on(&shards[0]).await?, waiting_on(&shards[1]).await?), (0, 0));
    Ok(())
}

/// A sharded database `shop` of two shards with a role `reporting`,
/// every part of it on `node`.
async fn shop_with_a_role_on(node: &TestServer) -> DbResult<Client> {
    let administrator = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", at(node))).await?;
    administrator.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    for part in ["shop--0", "shop--1", "shop--order"] {
        administrator.admin().attach(part, false).await?;
    }
    let shop = Client::connect_url(&node.url("shop")).await?;
    shop.roles().create("reporting", "first").await?;
    Ok(shop)
}

/// Whether the record of `shop` has the role `reporting` with `password`.
fn role_opens(catalog: &Catalog, password: &str) -> bool {
    let record = catalog.read("shop").unwrap().unwrap();
    record.roles.iter().any(|(role, secret)| role == "reporting" && hoie_database::sha256(&[&secret[..16], password.as_bytes()].concat())[..] == secret[16..])
}

// R-O17, R-O18. A checkpoint of a whole server passes over a database
// that is let go of as it is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_checkpoint_of_every_database_passes_over_one_that_is_let_go_meanwhile() -> DbResult<()> {
    let shared = Shared::new();
    let node = shared.node(Duration::ZERO).await;
    let administrator = node.admin().await;
    a_checkpoint_of_all_while_one_goes(&node, || async { administrator.admin().detach("c").await }).await
}

// R-O21, R-A4. Two servers change one role of a sharded database, and
// the one whose change is first in the order hears last that it is
// done: what opens the database is what the second change made of the
// role, as on the shards.
#[tokio::test(flavor = "multi_thread")]
async fn of_two_changes_of_a_role_from_two_servers_the_later_in_the_order_stands() -> DbResult<()> {
    let shared = Shared::new();
    let listen = free_port();
    let between = Between::start(listen).await;
    let second = shared.node_behind(listen, &between).await;
    let shop = shop_with_a_role_on(&second).await?;
    let first = shared.node(Duration::ZERO).await;
    let router = shared.router().await;
    let at_first = Client::connect_url(&first.url("shop")).await?;
    // The last a server asks for a change is that its entry leaves the
    // order: a delete from the table `entries`, as it is written.
    let done = "\u{c}\u{7}entries";

    let (came, lose) = between.hold("shop--order", done);
    let earlier = tokio::spawn({
        let shop = at_first.clone();
        async move { shop.roles().set_password("reporting", "earlier").await }
    });
    tokio::time::timeout(Duration::from_secs(60), came).await.expect("the first is made").expect("the first is made");
    shop.roles().set_password("reporting", "later").await?;
    assert!(!earlier.is_finished(), "the first change was answered before the second was made");
    drop(lose);
    earlier.await.unwrap()?;
    assert!(!admitted(&router, "shop", "reporting", "earlier").await, "the password from before opens it");
    assert!(admitted(&router, "shop", "reporting", "later").await, "the password it was given last does not");

    // Dropped, and made again by the other.
    let (came, lose) = between.hold("shop--order", done);
    let dropped = tokio::spawn(async move { at_first.roles().drop("reporting").await });
    tokio::time::timeout(Duration::from_secs(60), came).await.expect("the first is made").expect("the first is made");
    shop.roles().create("reporting", "again").await?;
    assert!(!dropped.is_finished(), "the role was dropped before it was made again");
    drop(lose);
    dropped.await.unwrap()?;
    assert!(admitted(&router, "shop", "reporting", "again").await, "the role is on the shards, and opens nothing");
    assert!(!admitted(&router, "shop", "reporting", "later").await);
    shop.roles().drop("reporting").await?;
    assert!(!admitted(&router, "shop", "reporting", "again").await, "a dropped role opens it");
    Ok(())
}

// R-O21, R-O22, R-A4. A change of a role whose server is not heard of
// again is finished from the order, and is then what opens the database.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_a_role_left_in_the_order_is_in_the_record_once_it_is_finished() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.settle_after = SETTLE_AFTER;
    let listen = free_port();
    let between = Between::start(listen).await;
    let second = shared.node_behind(listen, &between).await;
    let _shop = shop_with_a_role_on(&second).await?;
    let first = shared.node(Duration::ZERO).await;
    let catalog = shared.catalog();
    // It never hears that shard 1 has voted.
    let (came, _lose) = between.hold("shop--1", "reporting");
    let at_first = Client::connect_url(&first.url("shop")).await?;
    let asked = tokio::spawn(async move { at_first.roles().set_password("reporting", "second").await });
    tokio::time::timeout(Duration::from_secs(60), came).await.expect("shard 1 votes").expect("shard 1 votes");
    until("the change to be in the record", || role_opens(&catalog, "second")).await;
    assert!(!asked.is_finished() && !role_opens(&catalog, "first"));
    Ok(())
}

// R-O21, R-A4. A change of a role whose record could not be written is
// not answered as made, and is in the record once it can be.
#[cfg(not(feature = "objects"))]
#[tokio::test(flavor = "multi_thread")]
async fn a_change_of_a_role_that_could_not_be_noted_is_noted_when_it_can_be() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.settle_after = SETTLE_AFTER;
    let node = shared.node(Duration::ZERO).await;
    let shop = shop_with_a_role_on(&node).await?;
    // The database's records cannot be read.
    let (records, away) = (shared.cluster().join("db/shop"), shared.cluster().join("away"));
    std::fs::rename(&records, &away).unwrap();
    std::fs::write(&records, "").unwrap();
    let unknown = shop.roles().set_password("reporting", "second").await.unwrap_err();
    assert_eq!(unknown.code, ErrorCode::Connection, "{unknown}");
    std::fs::remove_file(&records).unwrap();
    std::fs::rename(&away, &records).unwrap();
    let catalog = shared.catalog();
    until("the change to be in the record", || role_opens(&catalog, "second")).await;
    assert!(!role_opens(&catalog, "first"));
    Ok(())
}

fn accounts() -> TableDef {
    TableDef::new("accounts").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::Int)).primary_key(["id"])
}

// R-O22. Money moved between accounts in different shards, by many at once, is
// neither lost nor made: every transfer takes effect on both shards or
// on neither, whatever else is in flight on them.
#[tokio::test(flavor = "multi_thread")]
async fn money_moved_between_shards_by_many_at_once_is_neither_lost_nor_made() -> DbResult<()> {
    // Not a test of a transaction that another server finishes, which
    // the tests with `SETTLE_AFTER` are: on a machine that runs this
    // file's tests all at once, a transfer can take longer than the ten
    // seconds after which another server finishes it, and its client is
    // then told that its outcome is not known.
    let mut shared = Shared::new();
    shared.settle_after = Duration::from_secs(60);
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    const ACCOUNTS: i64 = 24;
    for id in 0..ACCOUNTS {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let mut movers = Vec::new();
    for mover in 0..8u64 {
        let shop = shop.clone();
        movers.push(tokio::spawn(async move {
            let (mut moved, mut refused) = (0, 0);
            let mut seed = mover * 7919 + 1;
            let mut next = |below: i64| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((seed >> 33) as i64).rem_euclid(below)
            };
            for _ in 0..40 {
                let (from, to, amount) = (next(ACCOUNTS), next(ACCOUNTS), 1 + next(60));
                if from == to {
                    continue;
                }
                // Only from an account that holds as much: or nothing.
                let transfer = Batch::new().add(Update::table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount)).expect(1).add(Update::table("accounts").key([to]).set("balance", col("balance") + amount)).expect(1);
                match shop.batch(transfer).await {
                    Ok(_) => moved += 1,
                    Err(e) if e.code == ErrorCode::Unmet => refused += 1,
                    Err(e) => return Err(e),
                }
            }
            Ok((moved, refused))
        }));
    }
    let (mut moved, mut refused) = (0, 0);
    for mover in movers {
        let (m, r) = mover.await.unwrap()?;
        moved += m;
        refused += r;
    }
    assert!(moved > 50 && refused > 0, "{moved} transfers were made and {refused} refused: both happen");
    let balances = column::<i64>(&shop.query(Query::table("accounts").planned()).await?, "balance");
    assert_eq!(balances.len() as i64, ACCOUNTS);
    assert_eq!(balances.iter().sum::<i64>(), ACCOUNTS * 100, "{balances:?}");
    assert!(balances.iter().all(|balance| *balance >= 0), "{balances:?}");
    let order = Client::connect_url(&url(&router, "shop--order")).await?;
    assert!(order.query(Query::table("entries").planned()).await?.is_empty());
    Ok(())
}

async fn balance(db: &impl Db, id: i64) -> DbResult<i64> {
    Ok(column::<i64>(&db.query(Query::table("accounts").key([id])).await?, "balance")[0])
}

// R-A2, R-O21. A role of a sharded database is told nothing of a table
// it holds no right on: not its name, in the shard map that a server
// or a shard gives it, and nothing of a statement on it that it would
// not be told of a table that is not there. Whatever the statement, on
// its own, in a batch or in a transaction, it is refused in the same
// words for the one and for the other, and they are the words a
// database on one server has for it. The owner is told that a table
// is not there, as by any database.
#[tokio::test(flavor = "multi_thread")]
async fn a_role_of_a_sharded_database_is_not_told_of_a_table_it_has_no_right_on() -> DbResult<()> {
    use database_protocol::message::{BatchItem, Request, Response, Shard, TxnKind};
    let shared = Shared::new();
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    shop.create_sharded_table(TableDef::new("secrets").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::Int)).primary_key(["id"]), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for table in ["accounts", "secrets"] {
        for id in [here, there] {
            shop.insert(Insert::into(table).set("id", id).set("balance", 100)).await?;
        }
    }
    shop.roles().create("reader", "role-password").await?;
    shop.roles().grant("reader", Rights::READ, "accounts").await?;
    let as_reader = |database: &str| format!("database://{database}:role-password@{}?role=reader", router.addr());

    // The tables the map names: to the owner both, to the role its own,
    // from a server that answers for the database and from a shard.
    let tables = |mut answer: Vec<Response>| match answer.pop() {
        Some(Response::Text(map)) => map.lines().filter_map(|line| line.strip_prefix("table ")).map(|table| table.split_once(' ').unwrap().1.to_string()).collect::<Vec<_>>(),
        other => panic!("{other:?}"),
    };
    let hex = |name: &str| name.bytes().map(|byte| format!("{byte:02x}")).collect::<String>();
    let mut owner = shop.keep().await?;
    assert_eq!(tables(owner.ask(Request::Shard(Shard::Map), 1).await?), [hex("accounts"), hex("secrets")]);
    // Each server has given the owner the map, and keeps it: what it
    // then gives the role is not that one.
    for node in &nodes {
        let mut owner = Client::connect_url(&format!("database://shop:{PASSWORD}@{}", at(node))).await?.keep().await?;
        assert_eq!(tables(owner.ask(Request::Shard(Shard::Map), 1).await?), [hex("accounts"), hex("secrets")]);
    }
    let mut reader = Client::connect_url(&as_reader("shop")).await?.keep().await?;
    assert_eq!(tables(reader.ask(Request::Shard(Shard::Map), 1).await?), [hex("accounts")]);
    for shard in ["shop--0", "shop--1"] {
        let mut reader = Client::connect_url(&as_reader(shard)).await?.keep().await?;
        assert_eq!(tables(reader.ask(Request::Shard(Shard::Map), 1).await?), [hex("accounts")], "{shard}");
        // And for a role the shard has not, as a server may ask for a
        // connection whose role was dropped since: none.
        let mut server = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}/{shard}", router.addr())).await?.keep().await?;
        let for_a_role = |role: &str| Request::Shard(Shard::As { role: role.into(), request: Box::new(Request::Shard(Shard::Map)) });
        assert_eq!(tables(server.ask(for_a_role("reader"), 1).await?), [hex("accounts")], "{shard}");
        assert!(tables(server.ask(for_a_role("nobody"), 1).await?).is_empty(), "{shard}");
    }

    // Statements of every kind a server takes apart itself, on a table
    // by name.
    type Statement = Box<dyn Fn(&str) -> Request>;
    let batch = |statements: Vec<Request>| Request::Batch(statements.into_iter().map(|statement| BatchItem { statement, expect: None }).collect());
    let statements: Vec<(&str, Statement)> = vec![
        ("every row", Box::new(|table| Request::Query(Query::table(table).planned()))),
        ("every row in order", Box::new(|table| Request::Query(Query::table(table).planned().order_by(col("id"))))),
        ("a row by its key", Box::new(move |table| Request::Query(Query::table(table).key([here])))),
        ("a count", Box::new(|table| Request::Query(Query::table(table).planned().select("n", count())))),
        ("its own rows, where the other has one", Box::new(|table| Request::Query(Query::table("accounts").planned().filter(exists(Query::table(table).planned()))))),
        ("a row inserted", Box::new(move |table| Request::Insert(Insert::into(table).set("id", here + 1000).set("balance", 1)))),
        ("rows inserted for two shards", Box::new(move |table| Request::Insert(Insert::into(table).columns(["id", "balance"]).values([here + 1000, 1]).values([there + 1000, 1])))),
        ("a row inserted without what would be its shard key", Box::new(|table| Request::Insert(Insert::into(table).set("balance", 1)))),
        ("a row updated by its key", Box::new(move |table| Request::Update(Update::table(table).key([here]).set("balance", 1)))),
        ("rows updated wherever they are", Box::new(|table| Request::Update(Update::table(table).planned().filter(col("balance").gt(0)).set("balance", 1)))),
        ("a row deleted by its key", Box::new(move |table| Request::Delete(Delete::from(table).key([there])))),
        ("a batch that comes to it after a read of its own", Box::new(move |table| batch(vec![Request::Query(Query::table("accounts").key([here])), Request::Insert(Insert::into(table).set("id", here + 1000).set("balance", 1))]))),
        ("a batch across shards", Box::new(move |table| batch(vec![Request::Update(Update::table(table).key([here]).set("balance", 1)), Request::Update(Update::table(table).key([there]).set("balance", 1))]))),
    ];
    let said = |answer: DbResult<Vec<Response>>, table: &str| {
        let refused = answer.expect_err("refused");
        (refused.code, refused.message.replace(table, "<the table>"))
    };
    for (what, statement) in &statements {
        let answers = match statement("secrets") {
            Request::Batch(items) => items.len(),
            _ => 1,
        };
        let (on_one_it_may_not, on_none) = (said(reader.ask(statement("secrets"), answers).await, "secrets"), said(reader.ask(statement("nothing"), answers).await, "nothing"));
        assert_eq!(on_one_it_may_not, on_none, "{what}");
        assert_eq!(on_none.0, ErrorCode::AccessDenied, "{what}: {}", on_none.1);
        // And inside a transaction.
        let mut inside = Vec::new();
        for table in ["secrets", "nothing"] {
            if answers > 1 {
                continue;
            }
            reader.ask(Request::Begin { kind: TxnKind::Optimistic, lock_wait_ms: 0 }, 1).await?;
            inside.push(said(reader.ask(statement(table), 1).await, table));
            reader.ask(Request::Rollback, 1).await?;
        }
        assert!(inside.len() < 2 || inside[0] == inside[1], "{what}, in a transaction: {inside:?}");
        // The owner is told what there is.
        let to_owner = said(owner.ask(statement("nothing"), answers).await, "nothing");
        assert_eq!(to_owner.0, ErrorCode::NotFound, "{what}: {}", to_owner.1);
    }
    // Nothing of it was done.
    for table in ["accounts", "secrets"] {
        assert_eq!(column::<i64>(&shop.query(Query::table(table).planned().order_by(col("id"))).await?, "balance"), [100, 100], "{table}");
    }
    // What it may read it reads, and it is granted a table and told of it.
    let read = match reader.ask(Request::Query(Query::table("accounts").planned().order_by(col("id"))), 1).await?.pop() {
        Some(Response::Rows { set, .. }) => set.rows,
        other => panic!("{other:?}"),
    };
    assert_eq!(read.len(), 2);
    shop.roles().grant("reader", Rights::READ, "secrets").await?;
    assert!(reader.ask(Request::Query(Query::table("secrets").planned().order_by(col("id"))), 1).await.is_ok());
    assert_eq!(tables(reader.ask(Request::Shard(Shard::Map), 1).await?), [hex("accounts"), hex("secrets")]);
    Ok(())
}

// R-A2, R-O22. A transaction sealed on a shard is run again there as
// who sealed it, and for nobody else: the ticket that names it is
// given by whoever commits, who may give any. One sealed by the
// database's owner is nothing to a role that commits it, and a
// database that is no shard seals nothing to be carried to one.
#[tokio::test(flavor = "multi_thread")]
async fn a_sealed_transaction_is_committed_only_by_who_sealed_it_on_the_shard_it_ran_on() -> DbResult<()> {
    use database_protocol::message::{Request, Response, Shard};
    use hoie_database::Rights;
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let administrator = admin(&router).await;
    administrator.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    administrator.admin().create_database("other", PASSWORD).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let other = Client::connect_url(&url(&router, "other")).await?;
    other.create_table(accounts()).await?;
    for id in 0..8 {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
        other.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    shop.roles().create("reader", "role-password").await?;
    shop.roles().grant("reader", Rights::READ, "accounts").await?;
    let reader = Client::connect_url(&format!("database://shop:role-password@{}?role=reader", router.addr())).await?;
    let balances = async || Ok::<_, DbError>(column::<i64>(&shop.query(Query::table("accounts").planned()).await?, "balance"));
    let emptied = |id: i64| Request::Update(Update::table("accounts").key([id]).set("balance", 0));

    // What the owner of another database did there, sealed, would be
    // run again on a shard as its owner: it is not sealed.
    let mut plain = other.keep().await?;
    plain.ask(Request::Shard(Shard::Begin { at: None }), 1).await?;
    plain.ask(emptied(0), 1).await?;
    let refused = plain.ask(Request::Shard(Shard::Seal), 1).await.unwrap_err();
    assert!(refused.code == ErrorCode::InvalidRequest && refused.message.starts_with("only a shard"), "{refused:?}");
    drop(plain);

    // What the database's owner sealed on its shards, a role that may
    // only read commits to no effect: the shards hold nothing of that
    // role's under those tickets, and vote no.
    let mut tickets = Vec::new();
    for shard in 0..2u32 {
        let mut conn = Client::connect_url(&url(&router, &format!("shop--{shard}"))).await?.keep().await?;
        conn.ask(Request::Shard(Shard::Begin { at: None }), 1).await?;
        for id in (0..8).filter(|id| hoie_database::shard_of(&[hoie_database::Value::Int(*id)], 2) == shard) {
            conn.ask(emptied(id), 1).await?;
        }
        let Some(Response::Chunk(ticket)) = conn.ask(Request::Shard(Shard::Seal), 1).await?.pop() else { panic!("a sealed transaction is answered with its ticket") };
        conn.settled();
        tickets.push((shard, ticket));
    }
    let commit = || Request::Shard(Shard::Commit { parts: tickets.clone() });
    assert_eq!(reader.answers(commit(), 1).await.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(balances().await?, [100; 8]);
    // Nor is one shard's transaction another's, whoever names it so.
    let swapped = Request::Shard(Shard::Commit { parts: vec![(0, tickets[1].1.clone()), (1, tickets[0].1.clone())] });
    assert_eq!(shop.answers(swapped, 1).await.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(balances().await?, [100; 8]);
    // And is still the owner's to commit.
    shop.answers(commit(), 1).await?;
    assert_eq!(balances().await?, [0; 8]);
    Ok(())
}

// R-O22. A shard's begin goes with the transaction's first statement
// there, in one round trip, and gives the transaction the ticket its part
// will be sealed under: answered with the time, the ticket, then the
// statement's answer. A shard reached later begins at that time. The
// seals can then go with the commit: a shard brought the commit before
// its seal waits for the seal while the transaction is open there, and
// votes no once it has ended unsealed, by a closed connection or a seal
// that failed. One whose first statement failed, or was refused, holds a
// transaction all the same, which can only be ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_begins_a_transaction_with_its_first_statement_and_its_ticket() -> DbResult<()> {
    use database_protocol::message::{Request, Response, Shard};
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let set = |id: i64, to: i64| Some(Box::new(Request::Update(Update::table("accounts").key([id]).set("balance", to))));
    let shard = async |n: u32| Client::connect_url(&url(&router, &format!("shop--{n}"))).await?.keep().await;
    let balances = async || Ok::<_, DbError>(column::<i64>(&shop.query(Query::table("accounts").planned()).await?, "balance"));
    let commit = |parts: Vec<(u32, Vec<u8>)>| {
        let shop = shop.clone();
        tokio::spawn(async move { shop.answers(Request::Shard(Shard::Commit { parts }), 1).await })
    };

    // The time, the ticket, the statement's answer; the later shard at
    // the first one's time.
    let (mut first, mut second) = (shard(0).await?, shard(1).await?);
    let answer = first.ask(Request::Shard(Shard::BeginWith { at: None, statement: set(here, 0) }), 3).await?;
    let [Response::Time(time), Response::Chunk(ticket), Response::Rows { set: rows, .. }] = &answer[..] else { panic!("the time, the ticket, then the statement's answer: {answer:?}") };
    assert_eq!((ticket.len(), rows.affected), (16, 1));
    let (time, here_ticket) = (*time, ticket.clone());
    let answer = second.ask(Request::Shard(Shard::BeginWith { at: Some(time), statement: set(there, 0) }), 3).await?;
    let [Response::Time(at), Response::Chunk(there_ticket), _] = &answer[..] else { panic!("{answer:?}") };
    assert_eq!(*at, time);
    let there_ticket = there_ticket.clone();
    // The commit asks before either is sealed: it waits for the seals.
    let committing = commit(vec![(0, here_ticket.clone()), (1, there_ticket.clone())]);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!committing.is_finished());
    for (conn, ticket) in [(&mut first, &here_ticket), (&mut second, &there_ticket)] {
        // Sealed under the ticket it was given.
        let sealed = conn.ask(Request::Shard(Shard::Seal), 1).await?;
        assert!(matches!(&sealed[..], [Response::Chunk(sealed)] if sealed == ticket), "{sealed:?}");
    }
    first.settled();
    second.settled();
    committing.await.unwrap()?;
    assert_eq!(balances().await?, [0, 0]);

    // A connection that closes before its seal: the commit is refused at
    // once, not after a wait, and nothing of it takes effect.
    let (mut first, mut second) = (shard(0).await?, shard(1).await?);
    let begun = async |conn: &mut hoie_database::Kept, at: Option<i64>, statement| -> DbResult<(i64, Vec<u8>)> {
        let answer = conn.ask(Request::Shard(Shard::BeginWith { at, statement }), if at.is_none() { 3 } else { 2 }).await?;
        match &answer[..] {
            [Response::Time(time), Response::Chunk(ticket), ..] => Ok((*time, ticket.clone())),
            other => panic!("{other:?}"),
        }
    };
    let (time, here_ticket) = begun(&mut first, None, set(here, 5)).await?;
    // Begun with no statement, the statement after.
    let (_, there_ticket) = begun(&mut second, Some(time), None).await?;
    second.ask(*set(there, 5).unwrap(), 1).await?;
    let committing = commit(vec![(0, here_ticket), (1, there_ticket)]);
    first.ask(Request::Shard(Shard::Seal), 1).await?;
    first.settled();
    let started = std::time::Instant::now();
    drop(second);
    assert_eq!(committing.await.unwrap().unwrap_err().code, ErrorCode::Conflict);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(balances().await?, [0, 0]);

    // A seal that fails ends the transaction there unsealed: the commit
    // that names its ticket is refused.
    let (mut first, mut second) = (shard(0).await?, shard(1).await?);
    let (time, here_ticket) = begun(&mut first, None, set(here, 7)).await?;
    let (_, there_ticket) = begun(&mut second, Some(time), None).await?;
    let duplicate = Request::Insert(Insert::into("accounts").set("id", there).set("balance", 1));
    second.ask(duplicate, 1).await.unwrap_err();
    let committing = commit(vec![(0, here_ticket), (1, there_ticket)]);
    first.ask(Request::Shard(Shard::Seal), 1).await?;
    first.settled();
    assert_eq!(second.ask(Request::Shard(Shard::Seal), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    second.settled();
    assert_eq!(committing.await.unwrap().unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(balances().await?, [0, 0]);

    // A first statement that fails leaves a transaction that is only ended.
    let mut conn = shard(0).await?;
    let duplicate = Box::new(Request::Insert(Insert::into("accounts").set("id", here).set("balance", 1)));
    conn.ask(Request::Shard(Shard::BeginWith { at: None, statement: Some(duplicate) }), 3).await.unwrap_err();
    assert_eq!(conn.ask(Request::Shard(Shard::Seal), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    // One refused before it ran does the same.
    let mut conn = shard(0).await?;
    let refused = conn.ask(Request::Shard(Shard::BeginWith { at: None, statement: Some(Box::new(Request::Commit)) }), 3).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(conn.ask(Request::Shard(Shard::Begin { at: None }), 1).await.is_err());
    conn.ask(Request::Rollback, 1).await?;
    conn.ask(Request::Shard(Shard::Begin { at: None }), 1).await?;
    conn.ask(Request::Rollback, 1).await?;
    conn.settled();
    Ok(())
}

// R-X1, R-O22. A transaction across shards one of whose statements
// failed can only be rolled back, as on one database: whether the
// statement failed on a shard, or was refused before any shard was
// sent it, which no shard knows. Its commit is refused, nothing of it
// takes effect, and no shard is left holding its rows.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_across_shards_with_a_statement_that_failed_commits_nothing() -> DbResult<()> {
    use database_protocol::message::{Request, TxnKind};
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let both = async || Ok::<_, DbError>((balance(&shop, here).await?, balance(&shop, there).await?));
    let add = |id: i64, by: i64| Update::table("accounts").key([id]).set("balance", col("balance") + by);
    // A key that is taken: refused by the shard that has it. And an
    // update that names no shard key: refused before any shard hears
    // of it.
    let taken = || Insert::into("accounts").set("id", there).set("balance", 1);
    let nowhere = || Update::table("accounts").planned().filter(col("balance").gt(0)).set("balance", 7);

    // Through a server, for a client that does not know the shards.
    let mut conn = shop.keep().await?;
    for failing in [Request::Insert(taken()), Request::Update(nowhere())] {
        conn.ask(Request::Begin { kind: TxnKind::Optimistic, lock_wait_ms: 0 }, 1).await?;
        conn.ask(Request::Update(add(here, -10)), 1).await?;
        conn.ask(Request::Update(add(there, 10)), 1).await?;
        conn.ask(Request::Savepoint("before".into()), 1).await?;
        conn.ask(failing.clone(), 1).await.expect_err("a statement that fails");
        // Only a rollback is left: not a statement, not a savepoint.
        assert_eq!(conn.ask(Request::Update(add(here, -1)), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
        assert_eq!(conn.ask(Request::Savepoint("after".into()), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
        assert_eq!(conn.ask(Request::Commit, 1).await.unwrap_err().code, ErrorCode::TransactionAborted, "{failing:?}");
        assert_eq!(both().await?, (100, 100), "{failing:?}");
    }
    // Back at a savepoint made before the failure, it goes on, and
    // commits what it did before and after.
    conn.ask(Request::Begin { kind: TxnKind::Optimistic, lock_wait_ms: 0 }, 1).await?;
    conn.ask(Request::Update(add(here, -10)), 1).await?;
    conn.ask(Request::Savepoint("before".into()), 1).await?;
    conn.ask(Request::Update(add(there, 99)), 1).await?;
    conn.ask(Request::Update(nowhere()), 1).await.expect_err("a statement that fails");
    conn.ask(Request::RollbackTo("before".into()), 1).await?;
    conn.ask(Request::Update(add(there, 10)), 1).await?;
    conn.ask(Request::Commit, 1).await?;
    assert_eq!(both().await?, (90, 110));
    conn.settled();

    // And by the client that knows them, which holds a connection to
    // each shard.
    for failing in [0, 1] {
        let tx = shop.begin_optimistic().await?;
        tx.update(add(here, -10)).await?;
        tx.update(add(there, 10)).await?;
        match failing {
            0 => tx.insert(taken()).await.map(|_| ()).expect_err("a key that is taken"),
            _ => tx.update(nowhere()).await.map(|_| ()).expect_err("an update of no shard"),
        };
        assert_eq!(tx.update(add(here, -1)).await.unwrap_err().code, ErrorCode::TransactionAborted);
        assert_eq!(tx.commit().await.unwrap_err().code, ErrorCode::TransactionAborted, "{failing}");
        assert_eq!(both().await?, (90, 110), "{failing}");
    }
    // One that only reads has nothing to commit: a statement of it
    // that is refused leaves it reading, as on one database.
    let tx = shop.begin_read().await?;
    assert_eq!(balance(&tx, here).await?, 90);
    tx.update(add(here, -1)).await.expect_err("a write in a transaction that reads");
    assert_eq!(balance(&tx, there).await?, 110);
    tx.commit().await?;
    // A shard seals no transaction that can only be rolled back, for a
    // client that speaks to it itself and goes on regardless.
    let mut shard = Client::connect_url(&url(&router, "shop--1")).await?.keep().await?;
    shard.ask(Request::Shard(database_protocol::message::Shard::Begin { at: None }), 1).await?;
    shard.ask(Request::Insert(taken()), 1).await.expect_err("a key that is taken");
    assert_eq!(shard.ask(Request::Shard(database_protocol::message::Shard::Seal), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    drop(shard);
    // No shard was left with the rows set aside: the next transaction
    // on them commits at once.
    tokio::time::timeout(Duration::from_secs(5), shop.transaction(async |tx| {
        tx.update(add(here, -10)).await?;
        tx.update(add(there, 10)).await?;
        Ok::<_, DbError>(())
    }))
    .await
    .expect("the shards hold nothing of the transactions that failed")?;
    assert_eq!(both().await?, (80, 120));
    Ok(())
}

// R-O22. An optimistic transaction of a sharded database begins on each shard
// its statements come to, reads one clock on all of them, and commits
// on all of them or on none: what it read on any shard must still be so
// at the one place in the order where it commits.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_that_spans_shards_commits_on_all_of_them_or_on_none() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    shop.create_reference_table(items()).await?;
    shop.insert(Insert::into("items").set("id", 1).set("price", 5)).await?;
    let (here, there, elsewhere) = (customer_in(0, 4), customer_in(1, 4), customer_in(2, 4));
    for id in [here, there, elsewhere] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }

    // Read on two shards, written on two shards, committed on both.
    let moved: i64 = shop
        .transaction(async |tx| {
            let (from, to) = (balance(&tx, here).await?, balance(&tx, there).await?);
            let price = column::<i64>(&tx.query(Query::table("items").key([1])).await?, "price")[0];
            tx.update(Update::table("accounts").key([here]).set("balance", from - price)).await?;
            tx.update(Update::table("accounts").key([there]).set("balance", to + price)).await?;
            // It reads its own writes on each shard, and one clock on both.
            assert_eq!((balance(&tx, here).await?, balance(&tx, there).await?), (95, 105));
            let clock = async |id: i64| -> DbResult<Vec<Timestamp>> { Ok(column::<Timestamp>(&tx.query(Query::table("accounts").key([id]).select("at", now())).await?, "at")) };
            assert_eq!(clock(here).await?, clock(there).await?);
            Ok::<_, DbError>(price)
        })
        .await?;
    assert_eq!((moved, balance(&shop, here).await?, balance(&shop, there).await?), (5, 95, 105));

    // What it read on one shard is changed by another's commit before
    // it commits: it conflicts as a whole, and its write on the other
    // shard is not made.
    let tx = shop.begin_optimistic().await?;
    let seen = balance(&tx, there).await?;
    tx.update(Update::table("accounts").key([here]).set("balance", seen + 1000)).await?;
    shop.update(Update::table("accounts").key([there]).set("balance", 0)).await?;
    let conflict = tx.commit().await.unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict, "{conflict}");
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (95, 0));
    // Rolled back, it leaves nothing on any shard.
    let tx = shop.begin_optimistic().await?;
    tx.update(Update::table("accounts").key([here]).set("balance", 1)).await?;
    tx.update(Update::table("accounts").key([there]).set("balance", 1)).await?;
    tx.rollback().await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (95, 0));
    // A savepoint stands on every shard it comes to, before and after.
    let tx = shop.begin_optimistic().await?;
    tx.update(Update::table("accounts").key([here]).set("balance", 96)).await?;
    tx.savepoint("s").await?;
    tx.update(Update::table("accounts").key([here]).set("balance", 1)).await?;
    tx.update(Update::table("accounts").key([there]).set("balance", 1)).await?;
    tx.rollback_to("s").await?;
    tx.update(Update::table("accounts").key([there]).set("balance", 2)).await?;
    tx.commit().await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (96, 2));
    shop.batch(Batch::new().add(Update::table("accounts").key([here]).set("balance", 95)).add(Update::table("accounts").key([there]).set("balance", 0))).await?;

    // On one shard it is that shard's transaction, of any kind.
    shop.transaction(async |tx| tx.update(Update::table("accounts").key([elsewhere]).set("balance", col("balance") + 1)).await).await?;
    shop.exclusive(async |tx| tx.update(Update::table("accounts").key([elsewhere]).set("balance", col("balance") + 1)).await).await?;
    assert_eq!(balance(&shop, elsewhere).await?, 102);
    // The only writer of one shard is not the only writer of two; and a
    // statement inside a transaction says which shard it is for.
    let exclusive = shop.begin().await?;
    exclusive.update(Update::table("accounts").key([here]).set("balance", 7)).await?;
    let refused = exclusive.update(Update::table("accounts").key([there]).set("balance", 7)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::SeveralShards);
    assert!(refused.message.contains("one shard"), "{refused}");
    // Committed regardless, nothing of it takes effect.
    assert_eq!(exclusive.commit().await.unwrap_err().code, ErrorCode::TransactionAborted);
    assert_eq!(balance(&shop, here).await?, 95);
    let tx = shop.begin_optimistic().await?;
    let refused = tx.update(Update::table("accounts").planned().filter(col("balance").gt(0)).set("balance", 0)).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidRequest);
    assert!(refused.message.contains("names the shard key"), "{refused}");
    tx.rollback().await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?, balance(&shop, elsewhere).await?), (95, 0, 102));
    let order = Client::connect_url(&url(&router, "shop--order")).await?;
    assert!(order.query(Query::table("entries").planned()).await?.is_empty());
    Ok(())
}

// R-O22. A shard let go by its server between two transactions (as a
// move lets it go) closes the connections a client keeps to it: the
// client's next transaction on that shard begins again on a new
// connection, which finds the shard where it is now, and commits.
#[tokio::test(flavor = "multi_thread")]
async fn a_transaction_on_a_shard_let_go_since_the_last_begins_there_again() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let both = async |by: i64| {
        shop.transaction(async |tx| {
            tx.update(Update::table("accounts").key([here]).set("balance", col("balance") - by)).await?;
            tx.update(Update::table("accounts").key([there]).set("balance", col("balance") + by)).await?;
            Ok::<_, DbError>(())
        })
        .await
    };
    // The client keeps a connection to each shard after this one.
    both(10).await?;
    // Let go by the server that has each: a server lets go only of what
    // it has.
    let catalog = shared.catalog();
    for shard in ["shop--0", "shop--1"] {
        let holder = catalog.read(shard).unwrap().unwrap().node;
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{holder}")).await?.admin().detach(shard).await?;
    }
    both(5).await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (85, 115));
    Ok(())
}

// R-O21, R-O22. A client that knows nothing of shards has transactions on a sharded
// database all the same: the server it is connected to begins them on
// each shard its statements come to, and commits them on all or none.
// Asked here as such a client asks, a request at a time on one
// connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_does_not_know_the_shards_has_its_transactions_through_any_server() -> DbResult<()> {
    use database_protocol::message::{Request, Response, TxnKind};
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let (here, there) = (customer_in(0, 2), customer_in(1, 2));
    for id in [here, there] {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let add = |id: i64, by: i64| Request::Update(Update::table("accounts").key([id]).set("balance", col("balance") + by));
    let read = |id: i64| Request::Query(Query::table("accounts").key([id]));
    let seen = |mut answers: Vec<Response>| match answers.pop() {
        Some(Response::Rows { set, .. }) => set.rows[0][1].clone(),
        other => panic!("{other:?}"),
    };
    let begin = |kind| Request::Begin { kind, lock_wait_ms: 0 };
    let mut conn = shop.keep().await?;

    // Written on two shards and read back inside it; seen by nobody
    // else until it commits, and then on both.
    conn.ask(begin(TxnKind::Optimistic), 1).await?;
    conn.ask(add(here, -10), 1).await?;
    conn.ask(add(there, 10), 1).await?;
    assert_eq!((seen(conn.ask(read(here), 1).await?), seen(conn.ask(read(there), 1).await?)), (Value::Int(90), Value::Int(110)));
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (100, 100));
    conn.ask(Request::Commit, 1).await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (90, 110));

    // Rolled back, it leaves nothing; and back to a savepoint, what
    // came after it on every shard.
    conn.ask(begin(TxnKind::Optimistic), 1).await?;
    conn.ask(add(here, -50), 1).await?;
    conn.ask(add(there, 50), 1).await?;
    conn.ask(Request::Rollback, 1).await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (90, 110));
    conn.ask(begin(TxnKind::Optimistic), 1).await?;
    conn.ask(add(here, -1), 1).await?;
    conn.ask(Request::Savepoint("s".into()), 1).await?;
    conn.ask(add(here, -5), 1).await?;
    conn.ask(add(there, 5), 1).await?;
    conn.ask(Request::RollbackTo("s".into()), 1).await?;
    conn.ask(add(there, 1), 1).await?;
    conn.ask(Request::Commit, 1).await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (89, 111));

    // What it read on one shard is changed before it commits: it
    // conflicts as a whole, and its write on the other is not made.
    conn.ask(begin(TxnKind::Optimistic), 1).await?;
    assert_eq!(seen(conn.ask(read(there), 1).await?), Value::Int(111));
    conn.ask(add(here, 1000), 1).await?;
    shop.update(Update::table("accounts").key([there]).set("balance", 0)).await?;
    let conflict = conn.ask(Request::Commit, 1).await.unwrap_err();
    assert_eq!(conflict.code, ErrorCode::Conflict, "{conflict}");
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (89, 0));

    // On one shard it is that shard's transaction, of any kind; the
    // only writer of one shard is not the only writer of two.
    for kind in [TxnKind::Optimistic, TxnKind::Exclusive] {
        conn.ask(begin(kind), 1).await?;
        conn.ask(add(here, 1), 1).await?;
        conn.ask(Request::Commit, 1).await?;
    }
    assert_eq!(balance(&shop, here).await?, 91);
    // Its clock is read on the shard it is on, whichever that is.
    for id in [here, there] {
        conn.ask(begin(TxnKind::Exclusive), 1).await?;
        conn.ask(add(id, 0), 1).await?;
        assert!(matches!(conn.ask(Request::Now, 1).await?.pop(), Some(Response::Time(_))));
        conn.ask(Request::Rollback, 1).await?;
    }
    conn.ask(begin(TxnKind::Exclusive), 1).await?;
    conn.ask(add(here, 1), 1).await?;
    let refused = conn.ask(add(there, 1), 1).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::SeveralShards);
    assert!(refused.message.contains("one shard"), "{refused}");
    // Refused so, it can only be ended, and what it did on the first
    // shard is undone even by a commit.
    assert_eq!(conn.ask(add(here, 1), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    assert_eq!(conn.ask(Request::Commit, 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    assert_eq!(balance(&shop, here).await?, 91);
    // A reading transaction reads each shard as it was when it came to it.
    conn.ask(begin(TxnKind::Read), 1).await?;
    assert_eq!(seen(conn.ask(read(here), 1).await?), Value::Int(91));
    shop.update(Update::table("accounts").key([here]).set("balance", 5)).await?;
    assert_eq!(seen(conn.ask(read(here), 1).await?), Value::Int(91));
    let refused = conn.ask(add(here, 1), 1).await.unwrap_err();
    assert_ne!(refused.code, ErrorCode::Internal, "{refused}");
    conn.ask(Request::Commit, 1).await?;

    // Begun with a statement that is refused, it can only be ended; and
    // nothing is open after that.
    let whole = Request::Update(Update::table("accounts").planned().filter(col("balance").gt(0)).set("balance", 0));
    let refused = conn.ask(Request::BeginWith { kind: TxnKind::Optimistic, lock_wait_ms: 0, statement: Box::new(whole) }, 1).await.unwrap_err();
    assert!(refused.message.contains("names the shard key"), "{refused}");
    assert_eq!(conn.ask(add(here, 1), 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    conn.ask(Request::Rollback, 1).await?;
    assert_eq!(conn.ask(Request::Commit, 1).await.unwrap_err().code, ErrorCode::TransactionAborted);
    conn.ask(Request::BeginWith { kind: TxnKind::Optimistic, lock_wait_ms: 0, statement: Box::new(add(there, 7)) }, 1).await?;
    conn.ask(add(here, 1), 1).await?;
    conn.ask(Request::Commit, 1).await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (6, 7));

    // A connection that ends inside one leaves nothing on any shard.
    conn.ask(begin(TxnKind::Optimistic), 1).await?;
    conn.ask(add(here, 100), 1).await?;
    conn.ask(add(there, 100), 1).await?;
    drop(conn);
    shop.update(Update::table("accounts").key([here]).set("balance", col("balance") + 1)).await?;
    assert_eq!((balance(&shop, here).await?, balance(&shop, there).await?), (7, 7));
    let order = Client::connect_url(&url(&router, "shop--order")).await?;
    assert!(order.query(Query::table("entries").planned()).await?.is_empty());
    Ok(())
}

// R-O22. Many clients each read two accounts in different shards and write
// both by what they read: every such transaction that commits saw both
// as they were at its commit, so no money is lost or made.
#[tokio::test(flavor = "multi_thread")]
async fn transactions_that_read_and_write_across_shards_are_serializable() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    const ACCOUNTS: i64 = 12;
    for id in 0..ACCOUNTS {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let mut movers = Vec::new();
    for mover in 0..6u64 {
        let shop = shop.clone();
        movers.push(tokio::spawn(async move {
            let (mut moved, mut conflicted) = (0, 0);
            let mut seed = mover * 104729 + 7;
            let mut next = |below: i64| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((seed >> 33) as i64).rem_euclid(below)
            };
            for _ in 0..30 {
                let (from, to, amount) = (next(ACCOUNTS), next(ACCOUNTS), 1 + next(40));
                if from == to {
                    continue;
                }
                let done = shop
                    .transaction(async |tx| {
                        let (had, has) = (balance(&tx, from).await?, balance(&tx, to).await?);
                        if had < amount {
                            return Ok::<_, DbError>(false);
                        }
                        tx.update(Update::table("accounts").key([from]).set("balance", had - amount)).await?;
                        tx.update(Update::table("accounts").key([to]).set("balance", has + amount)).await?;
                        Ok(true)
                    })
                    .await;
                match done {
                    Ok(true) => moved += 1,
                    Ok(false) => {}
                    // It conflicted every time it was run: nothing of it took effect.
                    Err(e) if e.code == ErrorCode::Conflict => conflicted += 1,
                    Err(e) => return Err(e),
                }
            }
            Ok((moved, conflicted))
        }));
    }
    let mut moved = 0;
    for mover in movers {
        moved += mover.await.unwrap()?.0;
    }
    assert!(moved > 40, "{moved} transfers were made");
    let balances = column::<i64>(&shop.query(Query::table("accounts").planned()).await?, "balance");
    assert_eq!(balances.iter().sum::<i64>(), ACCOUNTS * 100, "{balances:?}");
    assert!(balances.iter().all(|balance| *balance >= 0), "{balances:?}");
    Ok(())
}


// R-O21. A statement that names the rows of several shards by their
// keys finds each of them: every shard is asked for its own keys, and
// refuses another's. A query whose filter gives the shard key one value
// runs on that key's shard alone, as one that names it by its key does:
// it can be explained, as a statement for one shard only can.
#[tokio::test(flavor = "multi_thread")]
async fn rows_named_by_keys_or_by_a_filter_are_found_on_the_shards_that_hold_them() -> DbResult<()> {
    let shared = Shared::new();
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(orders(), ["customer"]).await?;
    let (a, b) = (customer_in(0, 4), customer_in(1, 4));
    shop.insert(Insert::into("orders").columns(["customer", "n", "item"]).values([a, 1, 1]).values([a, 2, 2]).values([b, 1, 3])).await?;
    let both = shop.query(Query::table("orders").keys([[b, 1], [a, 1], [a, 2]]).columns(["item"])).await?;
    assert_eq!(column::<i64>(&both, "item").into_iter().collect::<BTreeSet<i64>>(), BTreeSet::from([1, 2, 3]));
    let prepared = Prepared::new(Query::table("orders").keys([[param(0), param(1)], [param(2), param(3)]]).select("n", count()));
    assert_eq!(shop.execute(&prepared, [b, 1, a, 2]).await?.one()?.get::<i64>("n")?, 2);
    assert_eq!(shop.update(Update::table("orders").keys([[b, 1], [a, 1]]).set("item", 4)).await?.affected(), 2);
    assert_eq!(shop.delete(Delete::from("orders").keys([[a, 2], [b, 1]])).await?.affected(), 2);
    let left = shop.query(Query::table("orders").planned().columns(["customer", "item"])).await?;
    assert_eq!((column::<i64>(&left, "customer"), column::<i64>(&left, "item")), (vec![a], vec![4]));

    // By the filter: one shard, which says how it reads the row.
    shop.insert(Insert::into("orders").columns(["customer", "n", "item"]).values([b, 1, 5]).values([b, 2, 6])).await?;
    let filtered = Query::table("orders").planned().filter(col("customer").eq(b).and(col("item").gt(5)));
    assert_eq!(column::<i64>(&shop.query(filtered.clone()).await?, "n"), [2]);
    shop.explain(filtered).await?;
    let refused = shop.explain(Query::table("orders").planned().filter(col("customer").ge(b))).await.unwrap_err();
    assert!(refused.message.contains("only a statement that runs on one shard"), "{}", refused.message);
    assert_eq!(shop.update(Update::table("orders").planned().filter(col("customer").eq(b)).set("item", 7)).await?.affected(), 2);
    assert_eq!(shop.delete(Delete::from("orders").planned().filter(col("customer").eq(a))).await?.affected(), 1);
    let left = shop.query(Query::table("orders").planned().columns(["customer", "item"])).await?;
    assert_eq!((column::<i64>(&left, "customer"), column::<i64>(&left, "item")), (vec![b, b], vec![7, 7]));
    Ok(())
}

/// TPC-H's `lineitem` as far as its first and sixth queries read it,
/// drawn as `engine/tests/scan.rs` draws it, and split by its order.
fn lineitem() -> (TableDef, [&'static str; 16]) {
    let names = ["l_orderkey", "l_partkey", "l_suppkey", "l_linenumber", "l_quantity", "l_extendedprice", "l_discount", "l_tax", "l_returnflag", "l_linestatus", "l_shipdate", "l_commitdate", "l_receiptdate", "l_shipinstruct", "l_shipmode", "l_comment"];
    let types = [Type::Int, Type::Int, Type::Int, Type::Int, Type::Float, Type::Float, Type::Float, Type::Float, Type::Text, Type::Text, Type::Date, Type::Date, Type::Date, Type::Text, Type::Text, Type::Text];
    let def = names.iter().zip(types).fold(TableDef::new("lineitem"), |def, (name, ty)| def.column(ColumnDef::new(name, ty)));
    (def.primary_key(["l_orderkey", "l_linenumber"]), names)
}

/// The rows of `lineitem`, in the order of their orders: 1 to 7 lines
/// an order, as the benchmark draws them.
struct Lines {
    state: u64,
    order: i64,
    line: i64,
    lines: i64,
    ordered: i64,
}

impl Lines {
    fn below(&mut self, n: u64) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state % n
    }

    fn next(&mut self) -> Vec<Value> {
        if self.line == self.lines {
            self.order += 1 + i64::from(self.order % 8 == 7) * 24;
            (self.line, self.lines, self.ordered) = (0, 1 + self.below(7) as i64, 8_035 + self.below(2_406) as i64);
        }
        self.line += 1;
        let quantity = 1 + self.below(50) as i64;
        let shipped = self.ordered + 1 + self.below(121) as i64;
        let received = shipped + 1 + self.below(30) as i64;
        vec![
            Value::Int(self.order),
            Value::Int(1 + self.below(200_000) as i64),
            Value::Int(1 + self.below(10_000) as i64),
            Value::Int(self.line),
            Value::Float(quantity as f64),
            Value::Float(((90_000 + self.below(110_000) as i64) * quantity) as f64 / 100.0),
            Value::Float(self.below(11) as f64 / 100.0),
            Value::Float(self.below(9) as f64 / 100.0),
            Value::Text(if received <= 9_298 { ["R", "A"][self.below(2) as usize] } else { "N" }.into()),
            Value::Text(if shipped > 9_298 { "O" } else { "F" }.into()),
            Value::Date(shipped as i32),
            Value::Date((self.ordered + 30 + self.below(61) as i64) as i32),
            Value::Date(received as i32),
            Value::Text(["DELIVER IN PERSON", "COLLECT COD", "NONE", "TAKE BACK RETURN"][self.below(4) as usize].into()),
            Value::Text(["REG AIR", "AIR", "RAIL", "SHIP", "TRUCK", "MAIL", "FOB"][self.below(7) as usize].into()),
            Value::Text("carefully final deposits haggle furiously"[..10 + self.below(32) as usize].into()),
        ]
    }
}

/// TPC-H's first query, as `engine/tests/scan.rs` asks it.
fn pricing_summary() -> Query {
    let discounted = || col("l_extendedprice").mul(val(1).sub(col("l_discount")));
    Query::table("lineitem")
        .planned()
        .filter(col("l_shipdate").le(Value::Date(10_471)))
        .group_by([col("l_returnflag"), col("l_linestatus")])
        .select("l_returnflag", col("l_returnflag"))
        .select("l_linestatus", col("l_linestatus"))
        .select("sum_qty", sum(col("l_quantity")))
        .select("sum_base_price", sum(col("l_extendedprice")))
        .select("sum_disc_price", sum(discounted()))
        .select("sum_charge", sum(discounted().mul(val(1).add(col("l_tax")))))
        .select("avg_qty", avg(col("l_quantity")))
        .select("avg_price", avg(col("l_extendedprice")))
        .select("avg_disc", avg(col("l_discount")))
        .select("count_order", count())
        .order_by(col("l_returnflag"))
        .order_by(col("l_linestatus"))
}

/// Its sixth.
fn forecast_revenue() -> Query {
    let year = col("l_shipdate").ge(Value::Date(8_766)).and(col("l_shipdate").lt(Value::Date(9_131)));
    Query::table("lineitem").planned().filter(year.and(col("l_discount").ge(0.05)).and(col("l_discount").le(0.07)).and(col("l_quantity").lt(24))).select("revenue", sum(col("l_extendedprice").mul(col("l_discount"))))
}

/// How many rows of a sharded database the server at `at` keeps the
/// columns of, by what it says of itself (`database stats`).
async fn rows_kept_as_columns(at: &str, database: &str) -> DbResult<i64> {
    let stats = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{at}")).await?.admin().stats().await?;
    let of = format!("columns of {database}--");
    Ok(stats.lines().filter_map(|line| line.strip_prefix(&of)?.split_once(": of ")?.1.split(' ').next()?.parse::<i64>().ok()).sum())
}

// R-O36: the servers of a sharded database keep the columns its queries
// read of its tables once they have been asked twice, with nobody asking
// for that, and a server given a shard has them of it from its first
// query on.
#[tokio::test(flavor = "multi_thread")]
async fn a_shard_that_is_scanned_is_read_by_columns_also_on_the_server_it_moves_to() -> DbResult<()> {
    // Not beside a test that the machine's speed decides.
    let _loading = LOAD.write().await;
    let mut shared = Shared::new();
    shared.balance = Duration::from_secs(3600);
    let nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("h", PASSWORD, 2).await?;
    let h = Client::connect_url(&url(&router, "h")).await?;
    let (def, names) = lineitem();
    h.create_sharded_table(def, ["l_orderkey"]).await?;
    const ROWS: i64 = 12_000;
    let mut lines = Lines { state: 7, order: 0, line: 0, lines: 0, ordered: 0 };
    for _ in 0..ROWS / 1_000 {
        h.insert((0..1_000).fold(Insert::into("lineitem").columns(names), |insert, _| insert.values(lines.next()))).await?;
    }
    let first = format!("{:?}", h.query(pricing_summary()).await?);
    let ats = nodes.each_ref().map(at);
    let kept = || async {
        let mut kept = 0;
        for at in &ats {
            kept += rows_kept_as_columns(at, "h").await?;
        }
        DbResult::Ok(kept)
    };
    assert_eq!(kept().await?, 0, "one query is no reason to keep any");
    let until = std::time::Instant::now() + Duration::from_secs(60);
    while kept().await? < ROWS {
        assert!(std::time::Instant::now() < until, "columns are kept of {} rows", kept().await?);
        assert_eq!(format!("{:?}", h.query(pricing_summary()).await?), first);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Each shard to the other server, which has its columns when it is
    // first asked, and answers as before.
    let catalog = shared.catalog();
    for shard in ["h--0", "h--1"] {
        let from = catalog.read(shard).unwrap().unwrap().node;
        let to = ats.iter().find(|at| **at != from).unwrap();
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{from}")).await?.admin().detach(shard).await?;
        Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{to}")).await?.admin().attach(shard, false).await?;
    }
    let h = Client::connect_url(&url(&router, "h")).await?;
    assert_eq!(kept().await?, 0, "taking a shard up reads nothing of its columns");
    assert_eq!(format!("{:?}", h.query(pricing_summary()).await?), first);
    assert_eq!(kept().await?, ROWS);

    // Split, each half is read by its own rows, and then by columns
    // made of them. (Their trees are other trees, and add up the same
    // floats in another order.)
    let answer = |rows: hoie_database::Rows| vec![rows.iter().map(|row| row.values().to_vec()).collect::<Vec<Vec<Value>>>()];
    let whole = answer(h.query(pricing_summary()).await?);
    admin(&router).await.admin().shard_database("h", 4, &[]).await?;
    let h = Client::connect_url(&url(&router, "h")).await?;
    let until = std::time::Instant::now() + Duration::from_secs(60);
    loop {
        assert!(same_but_for_rounding(&answer(h.query(pricing_summary()).await?), &whole));
        // Shards of few leaves are left as they are.
        if kept().await? > ROWS / 4 {
            break;
        }
        assert!(std::time::Instant::now() < until, "columns are kept of {} rows of the halves", kept().await?);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// TPC-H's first and sixth queries over a database of `rows` lines in
/// four shards, on `servers` servers, each a process held to a core of
/// its own (`taskset`, cores 0 to `servers - 1`) with room for all its
/// pages, or with `pinned` false on every core. Asked of the database,
/// which asks each shard for its groups. Gives the rows a second each
/// is answered at, the best of five runs after one that reads the
/// pages in, how many shards each server has, and both answers.
async fn analysis_over(servers: usize, pinned: bool, rows: i64) -> DbResult<([f64; 2], Vec<usize>, Vec<Vec<Vec<Value>>>)> {
    use std::time::Instant;
    const SHARDS: u32 = 4;
    let mut shared = Shared::new();
    // Nothing moves while it is measured.
    shared.balance = Duration::from_secs(3600);
    let dirs: Vec<TempDir> = (0..servers).map(|_| TempDir::new()).collect();
    let ports: Vec<u16> = (0..servers).map(|_| free_port()).collect();
    let mut running = Vec::new();
    for n in 0..servers {
        running.push(Process::pinned(&shared, dirs[n].path(), ports[n], pinned.then_some(n)).await);
    }
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("h", PASSWORD, SHARDS).await?;
    let h = Client::connect_url(&format!("{}?pool={}", url(&router, "h"), SHARDS * 4)).await?;
    let (def, names) = lineitem();
    h.create_sharded_table(def, ["l_orderkey"]).await?;
    // Shard n on server n, as many over as there are servers: let go
    // where it was made, and had where it is to be.
    let catalog = shared.catalog();
    for shard in 0..SHARDS {
        let (name, to) = (format!("h--{shard}"), format!("127.0.0.1:{}", ports[shard as usize % servers]));
        let at = catalog.read(&name).unwrap().map(|record| record.node).unwrap_or_default();
        if at != to {
            if !at.is_empty() {
                Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{at}")).await?.admin().detach(&name).await?;
            }
            Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{to}")).await?.admin().attach(&name, false).await?;
        }
    }
    // Each shard's rows in inserts of their own, which go straight to
    // it, eight at a time.
    let began = Instant::now();
    let mut lines = Lines { state: 7, order: 0, line: 0, lines: 0, ordered: 0 };
    let mut each: Vec<Vec<Vec<Value>>> = vec![Vec::new(); SHARDS as usize];
    let mut sending = tokio::task::JoinSet::new();
    for written in 0..rows {
        let row = lines.next();
        let shard = hoie_database::shard_of(&row[..1], SHARDS) as usize;
        each[shard].push(row);
        if each[shard].len() == 2_000 || written == rows - 1 {
            for pending in each.iter_mut() {
                if pending.len() < 2_000 && written < rows - 1 {
                    continue;
                }
                let insert = std::mem::take(pending).into_iter().fold(Insert::into("lineitem").columns(names), |insert, row| insert.values(row));
                let h = h.clone();
                sending.spawn(async move { h.insert(insert).await.map(|_| ()) });
                while sending.len() >= 8 {
                    sending.join_next().await.expect("one is sent").expect("it ran")?;
                }
            }
        }
    }
    while let Some(sent) = sending.join_next().await {
        sent.expect("it ran")?;
    }
    // The rows are on disk and in the archive before anything is
    // measured: else what a checkpoint of them packs for the archive
    // takes a part of the core the query runs on.
    h.admin().checkpoint().await?;
    // As data at rest is, too, once it has been scanned: the columns the
    // queries read are kept of all of it, unless the servers are told
    // not to (`DATABASE_COLUMNS=off`, for a comparison).
    if std::env::var("DATABASE_COLUMNS").as_deref() != Ok("off") {
        for q in [pricing_summary(), forecast_revenue(), pricing_summary(), forecast_revenue()] {
            h.query(q).await?;
        }
        let until = Instant::now() + Duration::from_secs(120);
        loop {
            let mut kept = 0;
            for port in &ports {
                kept += rows_kept_as_columns(&format!("127.0.0.1:{port}"), "h").await?;
            }
            if kept * 50 >= rows * 49 {
                break;
            }
            assert!(Instant::now() < until, "columns were made of {kept} of {rows} rows");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
    println!("{servers} servers{}: {rows} rows written in {:.1} s", if pinned { ", a core each" } else { "" }, began.elapsed().as_secs_f64());
    let held = ports.iter().map(|port| (0..SHARDS).filter(|shard| catalog.read(&format!("h--{shard}")).unwrap().is_some_and(|record| record.node == format!("127.0.0.1:{port}"))).count()).collect();
    let mut rates = [0.0; 2];
    let mut answers = Vec::new();
    for (n, q) in [pricing_summary(), forecast_revenue()].into_iter().enumerate() {
        let first = h.query(q.clone()).await?;
        let mut least = f64::MAX;
        for _ in 0..5 {
            let began = Instant::now();
            let answer = h.query(q.clone()).await?;
            least = least.min(began.elapsed().as_secs_f64());
            // Floats are written as the least digits that read back as
            // the same bits: the same text is the same answer.
            assert_eq!(format!("{answer:?}"), format!("{first:?}"), "the same answer each time");
        }
        rates[n] = rows as f64 / least;
        answers.push(first.iter().map(|row| row.values().to_vec()).collect());
    }
    Ok((rates, held, answers))
}

/// Whether two answers are one but for the rounding of their sums: the
/// order each shard's rows were written in shapes its tree, and the
/// order the scan adds them in (R-O26).
fn same_but_for_rounding(a: &[Vec<Vec<Value>>], b: &[Vec<Vec<Value>>]) -> bool {
    let value = |x: &Value, y: &Value| match (x, y) {
        (Value::Float(x), Value::Float(y)) => (x - y).abs() <= 1e-9 * x.abs().max(y.abs()),
        (x, y) => x == y,
    };
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| value(x, y))))
}

/// How fast TPC-H's first and sixth queries are answered over the
/// servers of a sharded database, as far as one machine can say: four
/// shards of `ANALYSIS_ROWS` lines (six million, scale factor 1) on one
/// server, two and four, each server a process held to a core of its
/// own, and on one server with every core. Every server shares the
/// machine's memory and its bus, which servers of their own would not.
/// The figures of `docs/PERFORMANCE.md`, "A query over the servers of a
/// sharded database".
///
/// `cargo test --release -p hoie-database --features cluster --test cluster what_an_analysis_over_servers_costs -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, not a check: it writes six million rows four times over"]
async fn what_an_analysis_over_servers_costs() -> DbResult<()> {
    let rows: i64 = std::env::var("ANALYSIS_ROWS").ok().and_then(|s| s.parse().ok()).unwrap_or(6_000_000);
    let (one, _, answers) = analysis_over(1, true, rows).await?;
    println!("| Servers | Shards each | Q1 | per server | of linear | Q6 | per server | of linear |\n|---|---|---:|---:|---:|---:|---:|---:|");
    let line = |servers: &str, held: &[usize], rates: [f64; 2], n: f64| {
        let shown: Vec<String> = rates.iter().zip(one).map(|(rate, alone)| format!("{:.1}M | {:.1}M | {:.2}", rate / 1e6, rate / n / 1e6, rate / n / alone)).collect();
        println!("| {servers} | {held:?} | {} | {} |", shown[0], shown[1]);
    };
    line("1, a core", &[4], one, 1.0);
    for servers in [2, 4] {
        let (rates, held, theirs) = analysis_over(servers, true, rows).await?;
        assert!(same_but_for_rounding(&theirs, &answers), "the same answers over {servers} servers");
        line(&format!("{servers}, a core each"), &held, rates, servers as f64);
    }
    let (rates, held, theirs) = analysis_over(1, false, rows).await?;
    assert!(same_but_for_rounding(&theirs, &answers), "the same answers on every core");
    println!("| 1, every core | {held:?} | {:.1}M | | | {:.1}M | | |", rates[0] / 1e6, rates[1] / 1e6);
    Ok(())
}

// ------------------------------------------------- TPC-H, every table

/// TPC-H's tables as `bench/tpch_tables.py` writes them: each with its
/// columns, its primary key and its shard key. `orders` and `lineitem`
/// are split by the order's key, and the rest are reference tables,
/// copied to every shard (`docs/SCALING.md`, section 1).
fn tpch_tables() -> Vec<(TableDef, Vec<&'static str>)> {
    use Type::*;
    // A table's name, its columns, its primary key and its shard key.
    type Shape = (&'static str, &'static [(&'static str, Type)], &'static [&'static str], &'static [&'static str]);
    let tables: [Shape; 8] = [
        ("region", &[("r_regionkey", Int), ("r_name", Text), ("r_comment", Text)], &["r_regionkey"], &[]),
        ("nation", &[("n_nationkey", Int), ("n_name", Text), ("n_regionkey", Int), ("n_comment", Text)], &["n_nationkey"], &[]),
        ("supplier", &[("s_suppkey", Int), ("s_name", Text), ("s_address", Text), ("s_nationkey", Int), ("s_phone", Text), ("s_acctbal", Float), ("s_comment", Text)], &["s_suppkey"], &[]),
        ("part", &[("p_partkey", Int), ("p_name", Text), ("p_mfgr", Text), ("p_brand", Text), ("p_type", Text), ("p_size", Int), ("p_container", Text), ("p_retailprice", Float), ("p_comment", Text)], &["p_partkey"], &[]),
        ("partsupp", &[("ps_partkey", Int), ("ps_suppkey", Int), ("ps_availqty", Int), ("ps_supplycost", Float), ("ps_comment", Text)], &["ps_partkey", "ps_suppkey"], &[]),
        ("customer", &[("c_custkey", Int), ("c_name", Text), ("c_address", Text), ("c_nationkey", Int), ("c_phone", Text), ("c_acctbal", Float), ("c_mktsegment", Text), ("c_comment", Text)], &["c_custkey"], &[]),
        ("orders", &[("o_orderkey", Int), ("o_custkey", Int), ("o_orderstatus", Text), ("o_totalprice", Float), ("o_orderdate", Date), ("o_orderpriority", Text), ("o_clerk", Text), ("o_shippriority", Int), ("o_comment", Text)], &["o_orderkey"], &["o_orderkey"]),
        (
            "lineitem",
            &[
                ("l_orderkey", Int),
                ("l_partkey", Int),
                ("l_suppkey", Int),
                ("l_linenumber", Int),
                ("l_quantity", Float),
                ("l_extendedprice", Float),
                ("l_discount", Float),
                ("l_tax", Float),
                ("l_returnflag", Text),
                ("l_linestatus", Text),
                ("l_shipdate", Date),
                ("l_commitdate", Date),
                ("l_receiptdate", Date),
                ("l_shipinstruct", Text),
                ("l_shipmode", Text),
                ("l_comment", Text),
            ],
            &["l_orderkey", "l_linenumber"],
            &["l_orderkey"],
        ),
    ];
    tables
        .into_iter()
        .map(|(name, columns, key, shard)| (columns.iter().fold(TableDef::new(name), |def, (column, ty)| def.column(ColumnDef::new(column, ty.clone()))).primary_key(key.iter().copied()), shard.to_vec()))
        .collect()
}

/// A day as the engine keeps it: days since 1970, from `yyyy-mm-dd`.
fn day(text: &str) -> i32 {
    let mut parts = text.split('-').map(|part| part.parse::<i64>().expect("a date's numbers"));
    let (y, m, d) = (parts.next().unwrap(), parts.next().unwrap(), parts.next().unwrap());
    // Days from civil, counting years from March.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let of_era = y - era * 400;
    let of_year = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    (era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468) as i32
}

fn date(text: &str) -> Value {
    Value::Date(day(text))
}

/// `date_part('year', e)`.
fn year(e: Expr) -> Expr {
    call(Func::DatePart, [val("year"), e])
}

/// What a line came to after its discount.
fn revenue() -> Expr {
    col("l_extendedprice").mul(val(1).sub(col("l_discount")))
}

/// A table, joined by its key from columns read so far.
fn by_key(table: &str, key: &[&str]) -> Query {
    Query::table(table).key(key.iter().map(|column| col(column)))
}

/// A nation and its region, from a column of nation keys, the region
/// named: the joins of Q2, Q5 and Q8.
fn in_region(q: Query, nation: &str, of: &str, region: &str) -> Query {
    let alias = format!("{of}_region");
    q.join(Query::table("nation").alias(of).key([col(nation)])).join(Query::table("region").alias(&alias).key([col(&format!("{of}.n_regionkey"))]).filter(col(&format!("{alias}.r_name")).eq(region)))
}

/// What German suppliers hold of each part: Q11's rows.
fn german_parts() -> Query {
    Query::table("partsupp").alias("ps").planned().join(Query::table("supplier").alias("s").key([col("ps.ps_suppkey")])).join(Query::table("nation").alias("n").key([col("s.s_nationkey")]).filter(col("n.n_name").eq("GERMANY")))
}

fn stock_value() -> Expr {
    col("ps.ps_supplycost").mul(col("ps.ps_availqty"))
}

/// How many orders a customer `c` has that say nothing of a special
/// request: Q13's.
fn orders_of_customer() -> Expr {
    scalar(Query::table("orders").planned().filter(col("o_custkey").eq(col("c.c_custkey")).and(col("o_comment").not_like("%special%requests%"))).select("orders", count()))
}

/// Q15's view: a quarter's lines by their supplier.
fn revenue_of_suppliers() -> Query {
    Query::table("lineitem")
        .planned()
        .filter(col("l_shipdate").ge(date("1996-01-01")).and(col("l_shipdate").lt(date("1996-04-01"))))
        .join(by_key("supplier", &["l_suppkey"]))
        .group_by([col("s_suppkey"), col("s_name"), col("s_address"), col("s_phone")])
}

/// The suppliers whose revenue is `most`: Q15's rows.
fn best_suppliers(most: Expr) -> Query {
    revenue_of_suppliers()
        .having(sum(revenue()).eq(most))
        .select("s_suppkey", col("s_suppkey"))
        .select("s_name", col("s_name"))
        .select("s_address", col("s_address"))
        .select("s_phone", col("s_phone"))
        .select("total_revenue", sum(revenue()))
        .order_by(col("s_suppkey"))
}

/// Whether a customer's telephone is in one of Q22's countries.
fn in_countries(of: &str) -> Expr {
    col(&format!("{of}.c_phone")).substr(1, 2).in_list(list(["13", "31", "23", "29", "30", "18", "17"].map(val)))
}

/// TPC-H's queries with the substitution parameters of its validation
/// run, as `bench/tpch_tables.py` asks DuckDB them: each
/// with the same columns in the same order.
/// Where the benchmark orders by keys that two rows may share, a last
/// key is added to both, so that the order is one.
///
/// Five of them no shard can answer, and are answered in steps
/// (`docs/SCALING.md`, section 6). Q13 groups the customers by how many
/// orders each has, a query over what a query gave; and Q15's greatest
/// revenue is of the rows of the query that adds up each supplier's.
///
/// Q11 is given what its subquery comes to, `german_stock`: the
/// executor works a subquery out again for each group it tests, though
/// it reads nothing of the group, and so it took longer than a
/// statement may. Its answer is the same.
fn tpch_queries(german_stock: f64) -> Vec<(u32, Query)> {
    let lines_of = |order: &str| Query::table("lineitem").range(KeyRange::eq([col(order)]));
    vec![
        (1, pricing_summary()),
        (
            2,
            in_region(
                Query::table("part").alias("p").planned().join(Query::table("partsupp").alias("ps").range(KeyRange::eq([col("p.p_partkey")]))).join(by_key("supplier", &["ps.ps_suppkey"]).alias("s")),
                "s.s_nationkey",
                "n",
                "EUROPE",
            )
            .filter(col("p.p_size").eq(15).and(col("p.p_type").like("%BRASS")).and(col("ps.ps_supplycost").eq(scalar(
                in_region(Query::table("partsupp").alias("x").range(KeyRange::eq([col("p.p_partkey")])).join(by_key("supplier", &["x.ps_suppkey"]).alias("xs")), "xs.s_nationkey", "xn", "EUROPE").select("least", min(col("x.ps_supplycost"))),
            ))))
            .select("s_acctbal", col("s.s_acctbal"))
            .select("s_name", col("s.s_name"))
            .select("n_name", col("n.n_name"))
            .select("p_partkey", col("p.p_partkey"))
            .select("p_mfgr", col("p.p_mfgr"))
            .select("s_address", col("s.s_address"))
            .select("s_phone", col("s.s_phone"))
            .select("s_comment", col("s.s_comment"))
            .order_by(col("s_acctbal").desc())
            .order_by(col("n_name"))
            .order_by(col("s_name"))
            .order_by(col("p_partkey"))
            .limit(100),
        ),
        (
            3,
            Query::table("orders")
                .planned()
                .filter(col("o_orderdate").lt(date("1995-03-15")))
                .join(by_key("customer", &["o_custkey"]).filter(col("c_mktsegment").eq("BUILDING")))
                .join(lines_of("o_orderkey").filter(col("l_shipdate").gt(date("1995-03-15"))))
                .group_by([col("l_orderkey"), col("o_orderdate"), col("o_shippriority")])
                .select("l_orderkey", col("l_orderkey"))
                .select("revenue", sum(revenue()))
                .select("o_orderdate", col("o_orderdate"))
                .select("o_shippriority", col("o_shippriority"))
                .order_by(col("revenue").desc())
                .order_by(col("o_orderdate"))
                .limit(10),
        ),
        (
            4,
            Query::table("orders")
                .planned()
                .filter(col("o_orderdate").ge(date("1993-07-01")).and(col("o_orderdate").lt(date("1993-10-01"))).and(exists(lines_of("o_orderkey").filter(col("l_commitdate").lt(col("l_receiptdate"))))))
                .group_by([col("o_orderpriority")])
                .select("o_orderpriority", col("o_orderpriority"))
                .select("order_count", count())
                .order_by(col("o_orderpriority")),
        ),
        (
            5,
            in_region(
                Query::table("orders")
                    .planned()
                    .filter(col("o_orderdate").ge(date("1994-01-01")).and(col("o_orderdate").lt(date("1995-01-01"))))
                    .join(by_key("customer", &["o_custkey"]))
                    .join(lines_of("o_orderkey"))
                    .join(by_key("supplier", &["l_suppkey"]).filter(col("s_nationkey").eq(col("c_nationkey")))),
                "s_nationkey",
                "n",
                "ASIA",
            )
            .group_by([col("n.n_name")])
            .select("n_name", col("n.n_name"))
            .select("revenue", sum(revenue()))
            .order_by(col("revenue").desc()),
        ),
        (6, forecast_revenue()),
        (
            7,
            Query::table("lineitem")
                .planned()
                .filter(col("l_shipdate").between(date("1995-01-01"), date("1996-12-31")))
                .join(by_key("supplier", &["l_suppkey"]))
                .join(Query::table("nation").alias("n1").key([col("s_nationkey")]).filter(col("n1.n_name").in_list(list([val("FRANCE"), val("GERMANY")]))))
                .join(by_key("orders", &["l_orderkey"]))
                .join(by_key("customer", &["o_custkey"]))
                .join(Query::table("nation").alias("n2").key([col("c_nationkey")]))
                .filter(any([col("n1.n_name").eq("FRANCE").and(col("n2.n_name").eq("GERMANY")), col("n1.n_name").eq("GERMANY").and(col("n2.n_name").eq("FRANCE"))]))
                .group_by([col("n1.n_name"), col("n2.n_name"), year(col("l_shipdate"))])
                .select("supp_nation", col("n1.n_name"))
                .select("cust_nation", col("n2.n_name"))
                .select("l_year", year(col("l_shipdate")))
                .select("revenue", sum(revenue()))
                .order_by(col("supp_nation"))
                .order_by(col("cust_nation"))
                .order_by(col("l_year")),
        ),
        (
            8,
            in_region(
                Query::table("lineitem")
                    .planned()
                    .join(by_key("part", &["l_partkey"]).filter(col("p_type").eq("ECONOMY ANODIZED STEEL")))
                    .join(by_key("orders", &["l_orderkey"]).filter(col("o_orderdate").between(date("1995-01-01"), date("1996-12-31"))))
                    .join(by_key("customer", &["o_custkey"])),
                "c_nationkey",
                "n1",
                "AMERICA",
            )
            .join(by_key("supplier", &["l_suppkey"]))
            .join(Query::table("nation").alias("n2").key([col("s_nationkey")]))
            .group_by([year(col("o_orderdate"))])
            .select("o_year", year(col("o_orderdate")))
            .select("mkt_share", sum(when(col("n2.n_name").eq("BRAZIL"), revenue(), val(0))).div(sum(revenue())))
            .order_by(col("o_year")),
        ),
        (
            9,
            Query::table("lineitem")
                .planned()
                .join(by_key("part", &["l_partkey"]).filter(col("p_name").like("%green%")))
                .join(by_key("supplier", &["l_suppkey"]))
                .join(by_key("partsupp", &["l_partkey", "l_suppkey"]))
                .join(by_key("orders", &["l_orderkey"]))
                .join(by_key("nation", &["s_nationkey"]))
                .group_by([col("n_name"), year(col("o_orderdate"))])
                .select("nation", col("n_name"))
                .select("o_year", year(col("o_orderdate")))
                .select("sum_profit", sum(revenue().sub(col("ps_supplycost").mul(col("l_quantity")))))
                .order_by(col("nation"))
                .order_by(col("o_year").desc()),
        ),
        (
            10,
            Query::table("orders")
                .planned()
                .filter(col("o_orderdate").ge(date("1993-10-01")).and(col("o_orderdate").lt(date("1994-01-01"))))
                .join(by_key("customer", &["o_custkey"]))
                .join(lines_of("o_orderkey").filter(col("l_returnflag").eq("R")))
                .join(by_key("nation", &["c_nationkey"]))
                .group_by([col("c_custkey"), col("c_name"), col("c_acctbal"), col("c_phone"), col("n_name"), col("c_address"), col("c_comment")])
                .select("c_custkey", col("c_custkey"))
                .select("c_name", col("c_name"))
                .select("revenue", sum(revenue()))
                .select("c_acctbal", col("c_acctbal"))
                .select("n_name", col("n_name"))
                .select("c_address", col("c_address"))
                .select("c_phone", col("c_phone"))
                .select("c_comment", col("c_comment"))
                .order_by(col("revenue").desc())
                .order_by(col("c_custkey"))
                .limit(20),
        ),
        (11, german_parts().group_by([col("ps.ps_partkey")]).having(sum(stock_value()).gt(german_stock * 0.0001)).select("ps_partkey", col("ps.ps_partkey")).select("value", sum(stock_value())).order_by(col("value").desc()).order_by(col("ps_partkey"))),
        (
            12,
            Query::table("lineitem")
                .planned()
                .filter(col("l_shipmode").in_list(list([val("MAIL"), val("SHIP")])).and(col("l_commitdate").lt(col("l_receiptdate"))).and(col("l_shipdate").lt(col("l_commitdate"))).and(col("l_receiptdate").ge(date("1994-01-01"))).and(col("l_receiptdate").lt(date("1995-01-01"))))
                .join(by_key("orders", &["l_orderkey"]))
                .group_by([col("l_shipmode")])
                .select("l_shipmode", col("l_shipmode"))
                .select("high_line_count", sum(when(col("o_orderpriority").in_list(list([val("1-URGENT"), val("2-HIGH")])), val(1), val(0))))
                .select("low_line_count", sum(when(col("o_orderpriority").not_in_list(list([val("1-URGENT"), val("2-HIGH")])), val(1), val(0))))
                .order_by(col("l_shipmode")),
        ),
        (
            13,
            Query::table("customer")
                .alias("c")
                .planned()
                .group_by([orders_of_customer()])
                .select("c_count", orders_of_customer())
                .select("custdist", count())
                .order_by(col("custdist").desc())
                .order_by(col("c_count").desc()),
        ),
        (
            14,
            Query::table("lineitem")
                .planned()
                .filter(col("l_shipdate").ge(date("1995-09-01")).and(col("l_shipdate").lt(date("1995-10-01"))))
                .join(by_key("part", &["l_partkey"]))
                .select("promo_revenue", val(100.0).mul(sum(when(col("p_type").like("PROMO%"), revenue(), val(0)))).div(sum(revenue()))),
        ),
        (
            15,
            best_suppliers(scalar(Query::row().each("total", list_of(revenue_of_suppliers().select("total", sum(revenue())))).select("most", max(col("total"))))),
        ),
        (
            16,
            Query::table("partsupp")
                .planned()
                .join(by_key("part", &["ps_partkey"]).filter(col("p_brand").ne("Brand#45").and(col("p_type").not_like("MEDIUM POLISHED%")).and(col("p_size").in_list(list([49, 14, 23, 45, 19, 3, 36, 9].map(val))))))
                // `ps_suppkey not in` the suppliers with complaints: each
                // is a supplier, so the same rows as a join that leaves
                // those out.
                .join(by_key("supplier", &["ps_suppkey"]).filter(col("s_comment").not_like("%Customer%Complaints%")))
                .group_by([col("p_brand"), col("p_type"), col("p_size")])
                .select("p_brand", col("p_brand"))
                .select("p_type", col("p_type"))
                .select("p_size", col("p_size"))
                .select("supplier_cnt", Expr::Agg { func: AggFunc::Count, arg: Some(Box::new(col("ps_suppkey"))), filter: None, distinct: true })
                .order_by(col("supplier_cnt").desc())
                .order_by(col("p_brand"))
                .order_by(col("p_type"))
                .order_by(col("p_size")),
        ),
        (
            17,
            Query::table("lineitem")
                .alias("l")
                .planned()
                .join(by_key("part", &["l.l_partkey"]).filter(col("p_brand").eq("Brand#23").and(col("p_container").eq("MED BOX"))))
                .filter(col("l.l_quantity").lt(scalar(Query::table("lineitem").alias("x").planned().filter(col("x.l_partkey").eq(col("l.l_partkey"))).select("q", val(0.2).mul(avg(col("x.l_quantity")))))))
                .select("avg_yearly", sum(col("l.l_extendedprice")).div(7.0)),
        ),
        (
            18,
            Query::table("orders")
                .planned()
                .join(by_key("customer", &["o_custkey"]))
                .join(lines_of("o_orderkey"))
                .group_by([col("c_name"), col("c_custkey"), col("o_orderkey"), col("o_orderdate"), col("o_totalprice")])
                // `o_orderkey in` the orders whose lines' quantities come
                // to more than 300: a group is one order's lines, so the
                // same orders as this.
                .having(sum(col("l_quantity")).gt(300))
                .select("c_name", col("c_name"))
                .select("c_custkey", col("c_custkey"))
                .select("o_orderkey", col("o_orderkey"))
                .select("o_orderdate", col("o_orderdate"))
                .select("o_totalprice", col("o_totalprice"))
                .select("quantity", sum(col("l_quantity")))
                .order_by(col("o_totalprice").desc())
                .order_by(col("o_orderdate"))
                .order_by(col("o_orderkey"))
                .limit(100),
        ),
        (
            19,
            Query::table("lineitem")
                .planned()
                .filter(col("l_shipmode").in_list(list([val("AIR"), val("AIR REG")])).and(col("l_shipinstruct").eq("DELIVER IN PERSON")))
                .join(by_key("part", &["l_partkey"]))
                .filter(any([("Brand#12", "SM", 1, 5), ("Brand#23", "MED", 10, 10), ("Brand#34", "LG", 20, 15)].map(|(brand, size, least, most)| {
                    let containers = match size {
                        "MED" => ["BAG", "BOX", "PKG", "PACK"],
                        _ => ["CASE", "BOX", "PACK", "PKG"],
                    };
                    col("p_brand")
                        .eq(brand)
                        .and(col("p_container").in_list(list(containers.map(|c| val(format!("{size} {c}"))))))
                        .and(col("l_quantity").ge(least))
                        .and(col("l_quantity").le(least + 10))
                        .and(col("p_size").between(1, most))
                })))
                .select("revenue", sum(revenue())),
        ),
        (
            20,
            Query::table("supplier")
                .planned()
                .join(by_key("nation", &["s_nationkey"]).filter(col("n_name").eq("CANADA")))
                .filter(col("s_suppkey").in_list(list_of(
                    Query::table("partsupp")
                        .alias("ps")
                        .planned()
                        .join(by_key("part", &["ps.ps_partkey"]).filter(col("p_name").like("forest%")))
                        .filter(col("ps.ps_availqty").gt(scalar(
                            Query::table("lineitem")
                                .planned()
                                .filter(col("l_partkey").eq(col("ps.ps_partkey")).and(col("l_suppkey").eq(col("ps.ps_suppkey"))).and(col("l_shipdate").ge(date("1994-01-01"))).and(col("l_shipdate").lt(date("1995-01-01"))))
                                .select("half", val(0.5).mul(sum(col("l_quantity")))),
                        )))
                        .select("ps_suppkey", col("ps.ps_suppkey")),
                )))
                .select("s_name", col("s_name"))
                .select("s_address", col("s_address"))
                .order_by(col("s_name")),
        ),
        (
            21,
            Query::table("lineitem")
                .alias("l1")
                .planned()
                .filter(col("l1.l_receiptdate").gt(col("l1.l_commitdate")))
                .join(by_key("supplier", &["l1.l_suppkey"]))
                .join(by_key("nation", &["s_nationkey"]).filter(col("n_name").eq("SAUDI ARABIA")))
                .join(by_key("orders", &["l1.l_orderkey"]).filter(col("o_orderstatus").eq("F")))
                .filter(
                    exists(Query::table("lineitem").alias("l2").range(KeyRange::eq([col("l1.l_orderkey")])).filter(col("l2.l_suppkey").ne(col("l1.l_suppkey"))))
                        .and(exists(Query::table("lineitem").alias("l3").range(KeyRange::eq([col("l1.l_orderkey")])).filter(col("l3.l_suppkey").ne(col("l1.l_suppkey")).and(col("l3.l_receiptdate").gt(col("l3.l_commitdate"))))).not()),
                )
                .group_by([col("s_name")])
                .select("s_name", col("s_name"))
                .select("numwait", count())
                .order_by(col("numwait").desc())
                .order_by(col("s_name"))
                .limit(100),
        ),
        (
            22,
            Query::table("customer")
                .alias("c")
                .planned()
                .filter(in_countries("c").and(col("c.c_acctbal").gt(scalar(Query::table("customer").alias("x").planned().filter(col("x.c_acctbal").gt(0.0).and(in_countries("x"))).select("mean", avg(col("x.c_acctbal")))))))
                .filter(exists(Query::table("orders").planned().filter(col("o_custkey").eq(col("c.c_custkey")))).not())
                .group_by([col("c.c_phone").substr(1, 2)])
                .select("cntrycode", col("c.c_phone").substr(1, 2))
                .select("numcust", count())
                .select("totacctbal", sum(col("c.c_acctbal")))
                .order_by(col("cntrycode")),
        ),
    ]
}

/// A line of a table `bench/tpch_tables.py` wrote, as a row.
fn tpch_row(line: &str, columns: &[ColumnDef]) -> Vec<Value> {
    line.split('|')
        .zip(columns)
        .map(|(field, column)| match column.ty {
            Type::Int => Value::Int(field.parse().expect("an integer")),
            Type::Float => Value::Float(field.parse().expect("a number")),
            Type::Date => date(field),
            _ => Value::Text(field.to_string()),
        })
        .collect()
}

/// Writes an answer as `bench/tpch_tables.py compare` reads one.
fn write_answer<'a>(path: &Path, columns: &[String], rows: impl Iterator<Item = &'a [Value]>) {
    let text = |value: &Value| match value {
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format!("{f:?}"),
        Value::Date(d) => d.to_string(),
        Value::Text(t) => t.to_string(),
        Value::Null => String::new(),
        other => panic!("no text for {other:?}"),
    };
    let mut out = columns.join("\t") + "\n";
    for row in rows {
        out += &row.iter().map(text).collect::<Vec<_>>().join("\t");
        out.push('\n');
    }
    std::fs::write(path, out).unwrap();
}

/// Not a check that runs by itself: TPC-H's thirteenth and fifteenth
/// queries, each a query over the rows of a grouping, asked in that
/// form (`each` over a `list_of`) of one database that is not sharded.
/// Writes `TPCH_DIR/answers/q13-one.tsv` and `q15-one.tsv`, which
/// `bench/tpch_tables.py compare` compares with DuckDB's too. Run as
/// `tpch_over_servers` is, at scale factor 0.1: each customer's row is
/// compared with every other's.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "reads tables written for a comparison with DuckDB, run by hand"]
async fn tpch_groupings_of_groupings_over_one_database() -> DbResult<()> {
    let dir = std::path::PathBuf::from(std::env::var("TPCH_DIR").expect("TPCH_DIR: where bench/tpch_tables.py wrote the tables"));
    let (data, port) = (TempDir::new(), free_port());
    let _server = Process::alone(data.path(), port).await;
    let administrator = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}")).await?;
    administrator.admin().create_database("h", PASSWORD).await?;
    let h = Client::connect_url(&format!("database://h:{PASSWORD}@127.0.0.1:{port}")).await?;
    for (def, _) in tpch_tables().into_iter().filter(|(def, _)| ["customer", "orders", "supplier", "lineitem"].contains(&def.name.as_str())) {
        let (name, columns) = (def.name.clone(), def.columns.clone());
        h.create_table(if name == "orders" { def.index(IndexDef::new("orders_by_customer").on(["o_custkey"])) } else { def }).await?;
        let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
        let text = std::fs::read_to_string(dir.join(format!("{name}.tbl"))).expect("a table bench/tpch_tables.py wrote");
        let lines: Vec<&str> = text.lines().collect();
        for lines in lines.chunks(2_000) {
            h.insert(lines.iter().fold(Insert::into(&name).columns(&names), |insert, line| insert.values(tpch_row(line, &columns)))).await?;
        }
    }
    let answers = dir.join("answers");
    std::fs::create_dir_all(&answers).unwrap();
    // The customer beside its count, for each customer to be a row of
    // its own: `each` gives equal rows once.
    let theirs = Query::table("orders").index("orders_by_customer", KeyRange::eq([col("c_custkey")])).filter(col("o_comment").not_like("%special%requests%"));
    let counted = Expr::Agg { func: AggFunc::Count, arg: Some(Box::new(col("o_orderkey"))), filter: None, distinct: false };
    let customers = Query::table("customer").planned().left_join(theirs).group_by([col("c_custkey")]).select("row", call(Func::JsonArray, [col("c_custkey"), counted]));
    let orders = || col("row").json([1]).cast(Type::Int);
    let q13 = Query::row().each("row", list_of(customers)).group_by([orders()]).select("c_count", orders()).select("custdist", count()).order_by(col("custdist").desc()).order_by(col("c_count").desc());
    let written = |name: &str, answer: Rows| write_answer(&answers.join(name), answer.columns(), answer.iter().map(|row| row.values()));
    written("q13-one.tsv", h.query(q13).await?);
    // The greatest in a statement of its own, as Q11's subquery is and
    // for the same reason.
    let most = Query::row().each("total", list_of(revenue_of_suppliers().select("total", sum(revenue())))).select("most", max(col("total")));
    let most = column::<f64>(&h.query(most).await?, "most")[0];
    written("q15-one.tsv", h.query(best_suppliers(val(most))).await?);
    Ok(())
}

/// Not a check that runs by itself: TPC-H's queries over its eight
/// tables, as `bench/tpch_tables.py generate` wrote them to `TPCH_DIR`,
/// in a sharded database of four shards on two servers, `orders` and
/// `lineitem` split by the order's key and the rest reference tables.
/// Writes each answer to `TPCH_DIR/answers/qN.tsv`, which `bench/
/// tpch_tables.py compare` compares with DuckDB's (G6 of
/// `docs/SCALING.md`):
///
/// `python3 bench/tpch_tables.py generate /tmp/tpch 0.1`
/// `TPCH_DIR=/tmp/tpch cargo test --release -p hoie-database --features cluster --test cluster tpch_over_servers -- --ignored --nocapture`
/// `python3 bench/tpch_tables.py compare /tmp/tpch`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "reads tables written for a comparison with DuckDB, run by hand"]
async fn tpch_over_servers() -> DbResult<()> {
    use database_protocol::message::{Request, Response};
    use std::time::Instant;
    const SHARDS: u32 = 4;
    let dir = std::path::PathBuf::from(std::env::var("TPCH_DIR").expect("TPCH_DIR: where bench/tpch_tables.py wrote the tables"));
    let shared = Shared::new();
    let dirs: Vec<TempDir> = (0..2).map(|_| TempDir::new()).collect();
    let (mut running, mut ats) = (Vec::new(), Vec::new());
    for dir in &dirs {
        let port = free_port();
        running.push(Process::pinned(&shared, dir.path(), port, None).await);
        ats.push(format!("127.0.0.1:{port}"));
    }
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("h", PASSWORD, SHARDS).await?;
    let h = Client::connect_url(&format!("{}?pool={}", url(&router, "h"), SHARDS * 4)).await?;
    let began = Instant::now();
    for (def, shard) in tpch_tables() {
        let (name, columns) = (def.name.clone(), def.columns.clone());
        if shard.is_empty() {
            h.create_reference_table(def).await?;
        } else {
            h.create_sharded_table(def, shard.iter().copied()).await?;
        }
        let text = std::fs::read_to_string(dir.join(format!("{name}.tbl"))).expect("a table bench/tpch_tables.py wrote");
        let rows = text.lines().map(|line| tpch_row(line, &columns));
        let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
        // A split table's rows in inserts of their own shard, which go
        // straight to it; a reference table's to every shard at once.
        let mut each: Vec<Vec<Vec<Value>>> = vec![Vec::new(); SHARDS as usize];
        let mut sending = tokio::task::JoinSet::new();
        let mut rows = rows.peekable();
        while let Some(row) = rows.next() {
            let at = if shard.is_empty() { 0 } else { hoie_database::shard_of(&row[..1], SHARDS) as usize };
            each[at].push(row);
            let last = rows.peek().is_none();
            for pending in each.iter_mut().filter(|pending| pending.len() == 2_000 || (last && !pending.is_empty())) {
                let insert = std::mem::take(pending).into_iter().fold(Insert::into(&name).columns(&names), |insert, row| insert.values(row));
                let h = h.clone();
                sending.spawn(async move { h.insert(insert).await.map(|_| ()) });
                while sending.len() >= if shard.is_empty() { 1 } else { 8 } {
                    sending.join_next().await.expect("one is sent").expect("it ran")?;
                }
            }
        }
        while let Some(sent) = sending.join_next().await {
            sent.expect("it ran")?;
        }
    }
    h.admin().checkpoint().await?;
    // Asked of a server that has none of the shards: its memory is what
    // answering for the database takes, and the others' what a shard's
    // part of a query does. On one connection to it, since a client of
    // the database would send some of the queries to a shard itself.
    let (asked, port) = (TempDir::new(), free_port());
    running.push(Process::pinned(&shared, asked.path(), port, None).await);
    let mut h = Client::connect_url(&format!("database://h:{PASSWORD}@127.0.0.1:{port}")).await?.keep().await?;
    let mut ask = async |q: Query| match h.ask(Request::Query(q), 1).await?.pop() {
        Some(Response::Rows { set, .. }) => Ok(set),
        other => panic!("a query is answered with rows, not {other:?}"),
    };
    println!("TPC-H's tables written in {:.1} s", began.elapsed().as_secs_f64());
    let answers = dir.join("answers");
    // None left from a run before, for the comparison to take for ours.
    let _ = std::fs::remove_dir_all(&answers);
    std::fs::create_dir_all(&answers).unwrap();
    let german_stock = match ask(german_parts().select("all", sum(stock_value()))).await?.rows.first().map(|row| row[0].clone()) {
        Some(Value::Float(all)) => all,
        other => panic!("Q11's subquery came to {other:?}"),
    };
    // Asked once, and again when the columns that scans read of the split
    // tables are kept (R-O36), as they are of a table asked twice: the
    // answers written are the second ones.
    let mut first = Vec::new();
    for asked in ["first", "again"] {
        if asked == "again" {
            let until = Instant::now() + Duration::from_secs(120);
            let kept = async || {
                let mut kept = 0;
                for at in &ats {
                    kept += rows_kept_as_columns(at, "h").await?;
                }
                DbResult::Ok(kept)
            };
            let (mut before, mut now) = (-1, kept().await?);
            while (now == 0 || now != before) && Instant::now() < until {
                ask(tpch_queries(german_stock).swap_remove(0).1).await?;
                tokio::time::sleep(Duration::from_secs(2)).await;
                (before, now) = (now, kept().await?);
            }
            println!("the columns of {now} rows are kept");
        }
        for (at, (n, q)) in tpch_queries(german_stock).into_iter().enumerate() {
            let before: Vec<Option<u64>> = running.iter().map(Process::from_here).collect();
            let began = Instant::now();
            let answer = ask(q).await.map_err(|e: DbError| DbError::new(e.code, format!("Q{n}, asked {asked}: {}", e.message)))?;
            let took = began.elapsed().as_secs_f64();
            write_answer(&answers.join(format!("q{n}.tsv")), &answer.columns, answer.rows.iter().map(|row| &row[..]));
            let more: Vec<Option<u64>> = running.iter().zip(&before).map(|(server, before)| Some(server.peak()?.saturating_sub((*before)?) >> 20)).collect();
            let memory = match (more.last().copied().flatten(), more[..more.len() - 1].iter().copied().flatten().max()) {
                (Some(asked), Some(shards)) => format!("; at its peak {asked} MB more on the server asked, {shards} MB on one with shards"),
                _ => String::new(),
            };
            println!("Q{n}, asked {asked}: {} rows in {took:.2} s{memory}", answer.rows.len());
            let rows = vec![answer.rows.iter().map(|row| row.to_vec()).collect::<Vec<Vec<Value>>>()];
            match first.get(at) {
                None => first.push(rows),
                Some(before) => assert!(same_but_for_rounding(&rows, before), "Q{n} answers otherwise with columns kept"),
            }
        }
    }
    Ok(())
}

/// The shards of `database` that no server has, by the catalog.
fn sleeping(catalog: &Catalog, database: &str, shards: u32) -> Vec<u32> {
    (0..shards).filter(|n| catalog.read(&format!("{database}--{n}")).unwrap().is_some_and(|record| !record.loaded)).collect()
}

/// Each shard's record, by its number: what the catalog says of it.
fn records(catalog: &Catalog, database: &str, shards: u32) -> Vec<Record> {
    (0..shards).map(|n| catalog.read(&format!("{database}--{n}")).unwrap().unwrap()).collect()
}

// R-O32. A query over shards that no server has reads each where it lies, from
// its pages in the archive: it answers as the shards would, as each
// role may read them, and takes none of them up, so that the record of
// each is as it was. Read again in the time a database stays awake,
// they are taken up.
#[tokio::test(flavor = "multi_thread")]
async fn shards_that_sleep_are_read_where_they_lie() -> DbResult<()> {
    const SHARDS: u32 = 8;
    let shared = Shared::new();
    // Nothing goes to sleep by itself while the test runs, however slow
    // the machine: each shard is sent to the archive below, and a shard
    // read twice within this is taken up.
    let idle = Duration::from_secs(600);
    let nodes = [shared.node(idle).await, shared.node(idle).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, SHARDS).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    again(false, || shop.create_sharded_table(orders(), ["customer"])).await?;
    for start in (1..=200i64).step_by(50) {
        let rows = (start..start + 50).fold(Insert::into("orders").columns(["customer", "n", "item"]), |insert, customer| insert.values([customer, 1, customer % 7]));
        again(false, || shop.insert(rows.clone())).await?;
    }
    shop.roles().create("reporting", "role-password").await?;
    shop.roles().grant("reporting", Rights::READ, "orders").await?;
    drop(shop);
    // Every shard to the archive, by the server that has it.
    for n in 0..SHARDS {
        let name = format!("shop--{n}");
        let Some(record) = catalog.read(&name).unwrap().filter(|record| record.loaded) else { continue };
        let holder = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@{}", record.node)).await?;
        let holder = holder.admin();
        again(false, || holder.detach(&name)).await?;
    }
    assert_eq!(sleeping(&catalog, "shop", SHARDS).len(), SHARDS as usize, "every shard sleeps");
    let before = records(&catalog, "shop", SHARDS);

    // Both connections to one server, which notes what it read.
    let at_first = |user: &str| format!("database://shop:{user}@{}", at(&nodes[0]));
    let counted = || Query::table("orders").whole().select("n", count());
    let reporting = Client::connect_url(&format!("{}?role=reporting", at_first("role-password"))).await?;
    let grouped = reporting.query(Query::table("orders").whole().group_by([col("item")]).select("item", col("item")).select("n", count()).order_by(col("item"))).await?;
    assert_eq!(column::<i64>(&grouped, "n"), (0..7).map(|item| (1..=200).filter(|c| c % 7 == item).count() as i64).collect::<Vec<_>>());
    assert_eq!(records(&catalog, "shop", SHARDS), before, "no shard was taken up, and no record changed");

    // Asked again at once: in use, and taken up. It answers the same.
    let shop = Client::connect_url(&at_first(PASSWORD)).await?;
    assert_eq!(column::<i64>(&shop.query(counted()).await?, "n"), [200]);
    assert!(sleeping(&catalog, "shop", SHARDS).len() < SHARDS as usize, "a shard read twice in a moment is taken up");
    Ok(())
}

/// What a count over a sharded database of many shards that sleep
/// costs: read where they lie, and, the second time in a moment, with
/// each taken up as a query took it up before shards were read where
/// they lie; then awake. Its time, and with `objects` the requests of
/// the store. `docs/PERFORMANCE.md`, "A query over shards that sleep",
/// has a run of it.
///
/// ```sh
/// SLEEPING_SHARDS=256 cargo test --release -p hoie-database --features cluster,objects --test cluster what_reading_sleeping_shards_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_reading_sleeping_shards_costs() -> DbResult<()> {
    use std::time::Instant;
    let shards: u32 = std::env::var("SLEEPING_SHARDS").ok().and_then(|n| n.parse().ok()).unwrap_or(64);
    let rows_each: i64 = std::env::var("SLEEPING_ROWS").ok().and_then(|n| n.parse().ok()).unwrap_or(100);
    let shared = Shared::new();
    let idle = Duration::from_secs(3);
    let _nodes = [shared.node(idle).await, shared.node(idle).await, shared.node(idle).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("tenants", PASSWORD, shards).await?;
    let db = Client::connect_url(&url(&router, "tenants")).await?;
    again(false, || db.create_sharded_table(orders(), ["customer"])).await?;
    // Rows by customer: as many on each shard, about.
    let all = rows_each * i64::from(shards);
    for start in (1..=all).step_by(500) {
        let rows = (start..(start + 500).min(all + 1)).fold(Insert::into("orders").columns(["customer", "n", "item"]), |insert, customer| insert.values([customer, 1, customer % 7]));
        again(false, || db.insert(rows.clone())).await?;
    }
    drop(db);
    let began = Instant::now();
    while sleeping(&catalog, "tenants", shards).len() < shards as usize {
        assert!(began.elapsed() < Duration::from_secs(120), "every shard to sleep");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("{shards} shards of {rows_each} rows each, all asleep");
    let counted = || Query::table("orders").whole().select("n", count());
    let db = Client::connect_url(&url(&router, "tenants")).await?;
    for what in ["where they lie", "taken up, each by the query", "awake"] {
        let (asked, from) = (shared.asked(), Instant::now());
        assert_eq!(column::<i64>(&db.query(counted()).await?, "n"), [all]);
        let took = from.elapsed();
        let awake = shards as usize - sleeping(&catalog, "tenants", shards).len();
        let requests = shared.asked().zip(asked).map_or(String::new(), |(now, before)| format!(", {} requests of the store", now - before));
        println!("  counted, {what}: {:.1} ms{requests}; {awake} of {shards} shards on a server after", took.as_secs_f64() * 1000.0);
    }
    Ok(())
}

// R-O33. A batch of queries reads every shard at one place in the
// database's order: while money moves between accounts on different
// shards, each such read finds all of it, none made and none lost,
// though no shard takes its turn or votes for it. The place is taken out
// of the order once read.
#[tokio::test(flavor = "multi_thread")]
async fn a_batch_of_queries_reads_every_shard_at_one_place_in_the_order() -> DbResult<()> {
    let mut shared = Shared::new();
    shared.settle_after = Duration::from_secs(60);
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    const ACCOUNTS: i64 = 16;
    for id in 0..ACCOUNTS {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 100)).await?;
    }
    let total = || Query::table("accounts").whole().select("total", sum(col("balance"))).select("n", count());
    let stop = Arc::new(AtomicBool::new(false));
    let made = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut movers = Vec::new();
    for mover in 0..6u64 {
        let (shop, stop, made) = (shop.clone(), stop.clone(), made.clone());
        movers.push(tokio::spawn(async move {
            let mut seed = mover * 7919 + 1;
            let mut next = |below: i64| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                ((seed >> 33) as i64).rem_euclid(below)
            };
            let mut moved = 0;
            while !stop.load(Ordering::Relaxed) {
                let (from, to, amount) = (next(ACCOUNTS), next(ACCOUNTS), 1 + next(30));
                if from == to {
                    continue;
                }
                let transfer = Batch::new().add(Update::table("accounts").key([from]).filter(col("balance").ge(amount)).set("balance", col("balance") - amount)).expect(1).add(Update::table("accounts").key([to]).set("balance", col("balance") + amount)).expect(1);
                match shop.batch(transfer).await {
                    Ok(_) => {
                        moved += 1;
                        made.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if e.code == ErrorCode::Unmet => {}
                    Err(e) => return Err(e),
                }
            }
            Ok::<_, DbError>(moved)
        }));
    }
    let (mut reads, mut torn) = (0, 0);
    let began = std::time::Instant::now();
    // Until enough of both have happened, however slow the machine.
    while (reads < 20 || made.load(Ordering::Relaxed) < 30) && began.elapsed() < Duration::from_secs(120) {
        let read = shop.batch(Batch::new().add(total()).add(Query::table("accounts").whole().columns(["id", "balance"]))).await?;
        assert_eq!((column::<i64>(&read[0], "total"), column::<i64>(&read[0], "n")), (vec![ACCOUNTS * 100], vec![ACCOUNTS]), "read {reads}");
        assert_eq!(column::<i64>(&read[1], "balance").iter().sum::<i64>(), ACCOUNTS * 100, "both queries of the batch at the one moment");
        reads += 1;
        // Each shard at its newest commit, as a query on its own reads.
        if column::<i64>(&shop.query(total()).await?, "total") != [ACCOUNTS * 100] {
            torn += 1;
        }
    }
    stop.store(true, Ordering::Relaxed);
    let mut moved = 0;
    for mover in movers {
        moved += mover.await.unwrap()?;
    }
    assert!(reads >= 20 && moved >= 30, "{reads} reads at one moment while {moved} transfers were made");
    println!("{reads} batches of queries read whole; of as many queries on their own, {torn} saw a transfer on one shard and not on the other");
    // What a query must return is checked over every shard.
    let unmet = shop.batch(Batch::new().add(Query::table("accounts").whole()).expect(3)).await.unwrap_err();
    assert_eq!(unmet.code, ErrorCode::Unmet, "{}", unmet.message);
    assert_eq!(shop.batch(Batch::new().add(Query::table("accounts").whole()).expect(ACCOUNTS as u64)).await?[0].len() as i64, ACCOUNTS);
    // A query of a table that is not there is refused as on one database.
    let refused = shop.batch(Batch::new().add(total()).add(Query::table("nothing").whole())).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::NotFound, "{}", refused.message);
    let order = Client::connect_url(&url(&router, "shop--order")).await?;
    until_async("every place to be taken out of the order", || async { order.query(Query::table("entries").planned()).await.is_ok_and(|rows| rows.is_empty()) }).await;
    Ok(())
}

async fn until_async<F: std::future::Future<Output = bool>>(what: &str, mut holds: impl FnMut() -> F) {
    for _ in 0..600 {
        if holds().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("waited six seconds for {what}");
}

/// What a batch of queries over every shard costs, read at one moment,
/// against the same queries each on its own, which read each shard at its
/// newest commit: one reader at a time, with no other load and with
/// transfers between shards. Run on a build from before such a batch was
/// read by snapshots, it gives what it cost as an entry of the order with
/// a vote from each shard. `docs/PERFORMANCE.md`, "Queries at one
/// moment", has a run of it.
///
/// ```sh
/// cargo test --release -p hoie-database --features cluster --test cluster what_one_moment_costs -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, run by hand"]
async fn what_one_moment_costs() -> DbResult<()> {
    use std::time::Instant;
    let shards: u32 = std::env::var("MOMENT_SHARDS").ok().and_then(|n| n.parse().ok()).unwrap_or(4);
    let mut shared = Shared::new();
    shared.settle_after = Duration::from_secs(60);
    let _nodes = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, shards).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    const ACCOUNTS: i64 = 64;
    shop.insert((0..ACCOUNTS).fold(Insert::into("accounts").columns(["id", "balance"]), |insert, id| insert.values([id, 100]))).await?;
    let total = || Query::table("accounts").whole().select("total", sum(col("balance")));
    let reads = || Batch::new().add(total()).add(Query::table("accounts").whole().select("n", count()));
    for load in [false, true] {
        let stop = Arc::new(AtomicBool::new(false));
        let mut movers = Vec::new();
        for mover in 0..(if load { 4u64 } else { 0 }) {
            let (shop, stop) = (shop.clone(), stop.clone());
            movers.push(tokio::spawn(async move {
                let mut seed = mover * 7919 + 1;
                let mut moved = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let (from, to) = ((seed >> 33) as i64 % ACCOUNTS, (seed >> 13) as i64 % ACCOUNTS);
                    if from == to {
                        continue;
                    }
                    let transfer = Batch::new().add(Update::table("accounts").key([from]).set("balance", col("balance") - 1)).add(Update::table("accounts").key([to]).set("balance", col("balance") + 1));
                    shop.batch(transfer).await.unwrap();
                    moved += 1;
                }
                moved
            }));
        }
        println!("{shards} shards on 3 servers, {}:", if load { "with 4 writers moving money between shards" } else { "nothing else running" });
        for what in ["each shard at its newest commit", "a batch, at one moment"] {
            let mut took = Vec::new();
            let from = Instant::now();
            while from.elapsed() < Duration::from_secs(3) {
                let one = Instant::now();
                let read = match what {
                    "each shard at its newest commit" => vec![shop.query(total()).await?, shop.query(Query::table("accounts").whole().select("n", count())).await?],
                    _ => shop.batch(reads()).await?,
                };
                took.push(one.elapsed().as_secs_f64() * 1e3);
                assert_eq!(column::<i64>(&read[1], "n"), [ACCOUNTS]);
            }
            took.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!("  {what}: {} reads, median {:.2} ms, 99th percentile {:.2} ms", took.len(), took[took.len() / 2], took[took.len() * 99 / 100]);
        }
        stop.store(true, Ordering::Relaxed);
        let mut moved = 0;
        for mover in movers {
            moved += mover.await.unwrap();
        }
        if load {
            println!("  transfers made meanwhile: {moved}");
        }
    }
    Ok(())
}

/// Waits up to `most` for `holds`, and returns how long that took.
async fn within(what: &str, most: Duration, mut holds: impl FnMut() -> bool) -> Duration {
    let began = std::time::Instant::now();
    while !holds() {
        assert!(began.elapsed() < most, "waited {most:?} for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    began.elapsed()
}

/// Notes rows into `notes` of `shop` all the while, by `writers` clients,
/// and counts those it was answered for.
fn writing_notes(shop: &Client, writers: i64, stop: &Arc<AtomicBool>, answered: &Arc<Mutex<Vec<i64>>>) -> Vec<tokio::task::JoinHandle<()>> {
    (0..writers)
        .map(|writer| {
            let (shop, stop, answered) = (shop.clone(), stop.clone(), answered.clone());
            tokio::spawn(async move {
                let mut id = 1000 + writer;
                while !stop.load(Ordering::Relaxed) {
                    id += writers;
                    match shop.insert(Insert::into("notes").set("id", id).set("body", "x")).await {
                        Ok(_) => answered.lock().unwrap().push(id),
                        // Not answered: it may be there or not.
                        Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                    }
                }
            })
        })
        .collect()
}

/// The ids in `notes` of `shop`, once every shard can be read: rows
/// that could not be read for a while are not rows that are lost.
async fn notes_of(shop: &Client) -> BTreeSet<i64> {
    let mut unread = None;
    for _ in 0..600 {
        match shop.query(Query::table("notes").planned().columns(["id"])).await {
            Ok(notes) => return column::<i64>(&notes, "id").into_iter().collect(),
            Err(e) => unread = Some(e),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("notes could not be read half a minute after the servers settled: {unread:?}");
}

/// Writes a row of `accounts` whose key is in `shard` of two, until that
/// is answered, and returns how long it took.
async fn written_to(shop: &Client, shard: u32, from: i64, most: Duration) -> Duration {
    let key = (from..).find(|id| hoie_database::shard_of(&[Value::Int(*id)], 2) == shard).unwrap();
    let began = std::time::Instant::now();
    loop {
        match shop.insert(Insert::into("accounts").set("id", key).set("balance", 7)).await {
            Ok(_) => return began.elapsed(),
            Err(e) if e.code == ErrorCode::UniqueViolation => return began.elapsed(),
            Err(e) if began.elapsed() > most => panic!("shard {shard} takes no write after {most:?}: {e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// `servers` servers of a cluster as processes, each with these
/// settings, and a sharded database `shop` of two shards on them with
/// tables `accounts` and `notes`.
async fn cluster_of(shared: &Shared, servers: usize, settings: impl Fn(usize) -> Vec<(&'static str, String)>) -> (Vec<TempDir>, Vec<u16>, Vec<Option<Process>>) {
    let dirs: Vec<TempDir> = (0..servers).map(|_| TempDir::new()).collect();
    let ports: Vec<u16> = (0..servers).map(|_| free_port()).collect();
    let mut processes = Vec::new();
    for n in 0..servers {
        let settings = settings(n);
        let settings: Vec<(&str, &str)> = settings.iter().map(|(name, value)| (*name, value.as_str())).collect();
        processes.push(Some(Process::with(shared, dirs[n].path(), ports[n], &settings).await));
    }
    (dirs, ports, processes)
}

/// Whether every part of `shop` has its log on three servers, none of
/// which `lost` names.
fn three_copies(catalog: &Catalog, parts: &[&str], lost: &[String]) -> bool {
    parts.iter().all(|part| {
        catalog.read(part).ok().flatten().is_some_and(|record| {
            let mut copies: Vec<&String> = std::iter::once(&record.node).chain(&record.followers).collect();
            copies.sort();
            copies.dedup();
            record.loaded && copies.len() == 3 && copies.iter().all(|node| !lost.contains(node))
        })
    })
}

// R-O30. A server that keeps a copy of a part's log is lost for good,
// disk and all, while the database is written to. With nobody acting,
// another server is given the copy, and the part is on three servers
// again; every commit that was answered is there. Lost then too, the
// part's own server leaves a majority of its copies, among them the one
// given in place of the first: the part is taken over by those two, with
// every commit, and is on three servers again.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_lost_for_good_is_kept_on_another_server_and_a_second_loss_leaves_a_majority() -> DbResult<()> {
    let shared = Shared::new();
    let (dirs, ports, mut servers) = cluster_of(&shared, 5, |_| vec![("DATABASE_REPLACE_SECONDS", "2".to_string())]).await;
    let address = |n: usize| format!("127.0.0.1:{}", ports[n]);
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?connect_timeout=2&pool=4", url(&router, "shop"))).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    shop.create_sharded_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), ["id"]).await?;
    let parts = ["shop--0", "shop--1", "shop--order"];
    let record = |part: &str| catalog.read(part).unwrap().unwrap();
    assert!(three_copies(&catalog, &parts, &[]));
    let (stop, answered) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
    let writing = writing_notes(&shop, 2, &stop, &answered);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A follower of shop--0, the one that has the fewest parts.
    let before = record("shop--0");
    let has = |node: &String| parts.iter().filter(|part| record(part).node == *node).count();
    let follower = before.followers.iter().min_by_key(|node| has(node)).unwrap().clone();
    let first = (0..5).find(|n| address(*n) == follower).unwrap();
    drop(servers[first].take().unwrap().kill());
    std::fs::remove_dir_all(dirs[first].path()).unwrap();
    let mut lost = vec![follower.clone()];
    let took = within("every part on three servers again", Duration::from_secs(60), || three_copies(&catalog, &parts, &lost)).await;
    println!("every part was on three servers again {took:?} after one of them was lost");
    let after = record("shop--0");
    assert!(after.followers.iter().any(|node| !before.followers.contains(node) && *node != before.node), "{before:?} then {after:?}");
    // The second: the server that has shop--0, which the follower in
    // place of the lost one and the other take over.
    let second = (0..5).find(|n| address(*n) == after.node).unwrap();
    drop(servers[second].take().unwrap().kill());
    std::fs::remove_dir_all(dirs[second].path()).unwrap();
    lost.push(after.node.clone());
    let back = written_to(&shop, 0, 5000, Duration::from_secs(30)).await;
    println!("shop--0 took writes again {back:?} after its server was lost too");
    assert!(back < Duration::from_secs(10), "{back:?}");
    let taken = record("shop--0");
    assert!(taken.node != after.node && after.followers.contains(&taken.node), "{after:?} then {taken:?}");
    within("every part on three servers again after the second loss", Duration::from_secs(60), || three_copies(&catalog, &parts, &lost)).await;
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    assert!(answered.len() > 50, "{} rows were answered while servers were lost", answered.len());
    let held = notes_of(&shop).await;
    let missing: Vec<&i64> = answered.iter().filter(|id| !held.contains(id)).collect();
    assert!(missing.is_empty(), "rows that were answered are not there: {missing:?}");
    drop(servers);
    Ok(())
}

// R-O30. With servers in three zones, every part's three copies are in
// three: as a part is taken up, and, for a part made while the cluster
// had two zones, once a server of a third is there.
#[tokio::test(flavor = "multi_thread")]
async fn the_copies_of_every_part_are_in_three_zones_where_the_cluster_has_three() -> DbResult<()> {
    let shared = Shared::new();
    let zones = ["east", "east", "west", "west", "north"];
    let (_dirs, ports, mut servers) = cluster_of(&shared, 4, |n| vec![("DATABASE_ZONE", zones[n].to_string())]).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    let zone_of = |node: &String| zones[ports.iter().position(|port| *node == format!("127.0.0.1:{port}")).unwrap()];
    let zones_of = |part: &str| {
        let record = catalog.read(part).unwrap().unwrap();
        let mut held: Vec<&str> = std::iter::once(&record.node).chain(&record.followers).map(zone_of).collect();
        held.sort_unstable();
        held.dedup();
        (record.followers.len(), held.len())
    };
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 4).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    let parts = ["shop--0", "shop--1", "shop--2", "shop--3", "shop--order"];
    // Two zones: three servers, in both.
    for part in parts {
        assert_eq!(zones_of(part), (2, 2), "{part}");
    }
    // A server of a third zone, once the servers have looked at the
    // zones they know of: it is found by the look after that.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let port = free_port();
    let dir = TempDir::new();
    let mut ports = ports;
    ports.push(port);
    servers.push(Some(Process::with(&shared, dir.path(), port, &[("DATABASE_ZONE", "north")]).await));
    let zone_of = |node: &String| zones[ports.iter().position(|port| *node == format!("127.0.0.1:{port}")).unwrap()];
    let spread = |part: &str| {
        let record = catalog.read(part).unwrap().unwrap();
        if !record.loaded {
            return false;
        }
        let mut held: Vec<&str> = std::iter::once(&record.node).chain(&record.followers).map(zone_of).collect();
        held.sort_unstable();
        held.dedup();
        held.len() == 3
    };
    let took = within("every part's copies in three zones", Duration::from_secs(60), || parts.iter().all(|part| spread(part))).await;
    println!("every part's copies were in three zones {took:?} after a server of the third came");
    // And a database made now is in three as it is made.
    admin(&router).await.admin().create_sharded_database("blog", PASSWORD, 2).await?;
    Client::connect_url(&url(&router, "blog")).await?.create_sharded_table(accounts(), ["id"]).await?;
    for part in ["blog--0", "blog--1", "blog--order"] {
        assert!(spread(part), "{part}: {:?}", catalog.read(part).unwrap());
    }
    // It is still the one database, with what was written to it.
    for id in 0..20i64 {
        shop.insert(Insert::into("accounts").set("id", id).set("balance", 1)).await?;
    }
    assert_eq!(column::<i64>(&shop.query(Query::table("accounts").planned()).await?, "id").len(), 20);
    drop(servers);
    Ok(())
}

// R-O30. Both servers that keep a copy of a part's log are lost for
// good, and its own server is not. It holds every commit it answered,
// and replaces the two with nobody acting: the part answers commits
// again once two others have its log, and every one it answered is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_whose_two_followers_are_lost_gives_their_copies_to_others() -> DbResult<()> {
    let shared = Shared::new();
    let (dirs, ports, mut servers) = cluster_of(&shared, 5, |_| vec![("DATABASE_REPLACE_SECONDS", "2".to_string())]).await;
    let address = |n: usize| format!("127.0.0.1:{}", ports[n]);
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 1).await?;
    Client::connect_url(&url(&router, "shop")).await?.create_sharded_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), ["id"]).await?;
    // Written to as the one part it is, which needs no other.
    let part = Client::connect_url(&format!("{}?connect_timeout=2", url(&router, "shop--0"))).await?;
    let (stop, answered) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(Vec::new())));
    let writing = writing_notes(&part, 2, &stop, &answered);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = catalog.read("shop--0").unwrap().unwrap();
    for node in &before.followers {
        let n = (0..5).find(|n| address(*n) == *node).unwrap();
        drop(servers[n].take().unwrap().kill());
        std::fs::remove_dir_all(dirs[n].path()).unwrap();
    }
    let took = within("shop--0 on three servers again", Duration::from_secs(60), || three_copies(&catalog, &["shop--0"], &before.followers)).await;
    println!("shop--0 was on three servers again {took:?} after both its followers were lost");
    let after = catalog.read("shop--0").unwrap().unwrap();
    assert_eq!((after.node.as_str(), after.term), (before.node.as_str(), before.term), "{after:?}");
    let count = answered.lock().unwrap().len();
    within("a commit answered again", Duration::from_secs(30), || answered.lock().unwrap().len() > count + 20).await;
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    let answered = answered.lock().unwrap().clone();
    let held = notes_of(&part).await;
    let missing: Vec<&i64> = answered.iter().filter(|id| !held.contains(id)).collect();
    assert!(missing.is_empty(), "rows that were answered are not there: {missing:?}");
    drop(servers);
    Ok(())
}

// R-O30. The only server of a zone is lost for good, and stays on the
// cluster's list. Its copies go to servers of the zones that are left
// (a part it had is taken over first), and then stay where they are: a copy is not moved again and again for
// a zone whose server takes no connection.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_is_not_moved_for_a_zone_whose_only_server_is_lost() -> DbResult<()> {
    let shared = Shared::new();
    let zones = ["east", "east", "west", "west", "north"];
    let (dirs, ports, mut servers) = cluster_of(&shared, 5, |n| vec![("DATABASE_ZONE", zones[n].to_string()), ("DATABASE_REPLACE_SECONDS", "2".to_string())]).await;
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    Client::connect_url(&url(&router, "shop")).await?.create_sharded_table(accounts(), ["id"]).await?;
    let parts = ["shop--0", "shop--1", "shop--order"];
    // The north server, a follower of each part or the server of one,
    // which is then taken over.
    let north = format!("127.0.0.1:{}", ports[4]);
    assert!(parts.iter().all(|part| { let record = catalog.read(part).unwrap().unwrap(); record.node == north || record.followers.contains(&north) }), "every part has a copy in the third zone");
    drop(servers[4].take().unwrap().kill());
    std::fs::remove_dir_all(dirs[4].path()).unwrap();
    let lost = [north.clone()];
    within("every part on three servers of the two zones left", Duration::from_secs(60), || three_copies(&catalog, &parts, &lost)).await;
    let settled: Vec<u64> = parts.iter().map(|part| catalog.read(part).unwrap().unwrap().epoch).collect();
    // Past the next look at the zones, which every primary makes within
    // thirty seconds.
    tokio::time::sleep(Duration::from_secs(35)).await;
    let now: Vec<u64> = parts.iter().map(|part| catalog.read(part).unwrap().unwrap().epoch).collect();
    assert_eq!(now, settled, "a part's record was written again with no server lost: {:?}", parts.iter().map(|part| catalog.read(part).unwrap().unwrap()).collect::<Vec<_>>());
    drop(servers);
    Ok(())
}

/// `database last-copy`, as an operator runs it.
fn last_copy(shared: &Shared, name: &str, yes: bool) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_database"));
    if let Some(objects) = shared.objects() {
        command.env("DATABASE_OBJECTS_ENDPOINT", objects.endpoint.unwrap_or_default()).env("AWS_REGION", objects.region).env("AWS_ACCESS_KEY_ID", objects.access_key).env("AWS_SECRET_ACCESS_KEY", objects.secret_key);
    }
    command.arg("last-copy").arg(name).env("DATABASE_CLUSTER", shared.cluster());
    if yes {
        command.arg("--yes");
    }
    let done = command.output().unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    String::from_utf8(done.stdout).unwrap()
}

// R-O31. Two of the three servers that keep a part's log are lost for
// good. The part is not taken up from the one copy left on its own,
// however long it waits: that is an operator's to say. Asked, the
// command says what it risks and changes nothing; told to, it has the
// copy taken up, the part takes writes again, and every commit that
// copy had is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_whose_log_is_left_on_one_server_is_taken_up_from_it_only_when_an_operator_says_so() -> DbResult<()> {
    let shared = Shared::new();
    let (dirs, ports, mut servers) = cluster_of(&shared, 5, |_| vec![("DATABASE_REPLACE_SECONDS", "2".to_string())]).await;
    let address = |n: usize| format!("127.0.0.1:{}", ports[n]);
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?connect_timeout=2", url(&router, "shop"))).await?;
    shop.create_sharded_table(accounts(), ["id"]).await?;
    shop.create_sharded_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text)).primary_key(["id"]), ["id"]).await?;
    for id in 0..200i64 {
        shop.insert(Insert::into("notes").set("id", id).set("body", "x")).await?;
    }
    // Every copy has all of it: a primary says it is there more often
    // than this.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = catalog.read("shop--0").unwrap().unwrap();
    let left = before.followers[1].clone();
    for node in [&before.node, &before.followers[0]] {
        let n = (0..5).find(|n| address(*n) == *node).unwrap();
        drop(servers[n].take().unwrap().kill());
        std::fs::remove_dir_all(dirs[n].path()).unwrap();
    }
    // Not taken up on its own: three times as long as a takeover waits.
    tokio::time::sleep(Duration::from_secs(10)).await;
    let waited = catalog.read("shop--0").unwrap().unwrap();
    assert_eq!((waited.node.as_str(), waited.term), (before.node.as_str(), before.term), "{waited:?}");
    let shard = Client::connect_url(&format!("{}?connect_timeout=1&statement_timeout=1", url(&router, "shop--0"))).await;
    if let Ok(shard) = shard {
        assert!(shard.insert(Insert::into("accounts").set("id", 1).set("balance", 1)).await.is_err());
    }
    // Asked, it says what it risks, and changes nothing.
    let said = last_copy(&shared, "shop", false);
    println!("{said}");
    assert!(said.contains(&format!("shop--0: of the servers that keep its log ({}, {}, {}), only {left} takes a connection", before.node, before.followers[0], left)), "{said}");
    assert!(said.contains("loses any that was answered") && said.contains("Nothing was changed"), "{said}");
    assert_eq!(catalog.read("shop--0").unwrap().unwrap().epoch, waited.epoch);
    // Told to, it has the copy taken up.
    let said = last_copy(&shared, "shop", true);
    println!("{said}");
    assert!(said.contains(&format!("shop--0: said: {left} takes it up")), "{said}");
    let back = written_to(&shop, 0, 5000, Duration::from_secs(30)).await;
    println!("shop--0 took writes again {back:?} after it was said");
    let taken = catalog.read("shop--0").unwrap().unwrap();
    assert!(taken.node == left && taken.term > before.term && !taken.alone(), "{taken:?}");
    let lost = [before.node.clone(), before.followers[0].clone()];
    within("every part on three servers again", Duration::from_secs(60), || three_copies(&catalog, &["shop--0", "shop--1", "shop--order"], &lost)).await;
    let held = notes_of(&shop).await;
    assert!((0..200).all(|id| held.contains(&id)), "{} of 200 rows", held.len());
    // Asked again, there is nothing left to do.
    let said = last_copy(&shared, "shop--0", false);
    assert!(said.contains("3 of the servers that keep its log take a connection"), "{said}");
    drop(servers);
    Ok(())
}

/// The rows of `notes` that a query over every shard of `shop` reads.
async fn every_row_read(shop: &Client) -> DbResult<BTreeSet<i64>> {
    let read = again(true, || shop.query(Query::table("notes").whole().select("id", col("id")))).await?;
    Ok(column::<i64>(&read, "id").into_iter().collect())
}

// R-O35, R-O32. A query over every shard while a shard moves by its log, held
// at the moment the record gives the shard to the server it goes to and
// that server has yet to take it up: commits that only the log's copies
// hold, none in the archive, are read all the same. The shard is not
// asleep in that moment, and is not read from the archive's pages.
#[cfg(feature = "objects")]
#[tokio::test(flavor = "multi_thread")]
async fn a_query_over_every_shard_while_a_shard_moves_by_its_log_reads_every_answered_row() -> DbResult<()> {
    let _alone = LOAD.write().await;
    let mut shared = Shared::new();
    (shared.balance, shared.copies, shared.worth_balancing, shared.sync) = (Duration::from_millis(250), 3, 20, false);
    // The moment held open for three seconds, and nothing of the log sent
    // to the archive by time meanwhile.
    (shared.hold_take_up, shared.archive_every) = (Duration::from_secs(3), Some(Duration::from_secs(3600)));
    let servers = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&format!("{}?pool=8", url(&router, "shop"))).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    let direct = |server: &TestServer, database: &str| {
        let url = format!("database://{database}:{ADMIN_PASSWORD}@127.0.0.1:{}", server.port);
        async move { Client::connect_url(&url).await }
    };
    // Both shards on the first server.
    for name in ["shop--0", "shop--1"] {
        if let Some(holder) = servers.iter().find(|server| catalog.read(name).unwrap().is_some_and(|record| record.loaded && record.node == at(server))) {
            if holder.port == servers[0].port {
                continue;
            }
            direct(holder, "").await?.admin().detach(name).await?;
        }
        let taking = direct(&servers[0], "").await?;
        again(false, || {
            let taking = taking.clone();
            async move { taking.admin().attach(name, false).await }
        })
        .await?;
    }
    // Rows whose pages go to the archive, and then rows that only the
    // log and its copies hold.
    shop.insert((1..=200i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("paged".into())]))).await?;
    for name in ["shop--0", "shop--1"] {
        direct(&servers[0], name).await?.admin().checkpoint().await?;
    }
    // From here, what goes to the archive gets there three seconds late:
    // the old server's copy of the shard among it, written there after
    // the record that gives the shard away.
    if let Some(faults) = &shared.store.faults {
        faults.slow_archive.store(3_000, Ordering::Relaxed);
    }
    shop.insert((201..=400i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("logged".into())]))).await?;
    // Paced writers, for the first server to give a shard away.
    let stop = Arc::new(AtomicBool::new(false));
    let _stopping = Stopping(stop.clone());
    let answered: Answered = Arc::new(Mutex::new((1..=400).map(|id| (id, std::time::Instant::now())).collect()));
    let writing = noting(&shop, 4, 3_000_000_000, &stop, &answered, Duration::from_millis(5));
    // The moment: the record names the server the shard goes to, not
    // taken up yet.
    let first = at(&servers[0]);
    let began = std::time::Instant::now();
    let moving = loop {
        if let Some(name) = ["shop--0", "shop--1"].into_iter().find(|name| catalog.read(name).unwrap().is_some_and(|record| record.node != first && !record.loaded)) {
            break name;
        }
        assert!(began.elapsed() < Duration::from_secs(120), "no shard was given away in two minutes");
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let before: Vec<i64> = answered.lock().unwrap().iter().map(|(id, _)| *id).collect();
    let read = every_row_read(&shop).await?;
    let held = catalog.read(moving).unwrap().is_some_and(|record| !record.loaded);
    if let Some(faults) = &shared.store.faults {
        faults.slow_archive.store(0, Ordering::Relaxed);
    }
    let missing: Vec<i64> = before.iter().copied().filter(|id| !read.contains(id)).collect();
    stop.store(true, Ordering::Relaxed);
    for writer in writing {
        writer.await.unwrap();
    }
    assert!(missing.is_empty(), "read while {moving:?} moved by its log (the moment held open: {held}), {} of the {} rows answered before were not read: {:?}", missing.len(), before.len(), &missing[..missing.len().min(10)]);
    assert!(catalog.read(moving).unwrap().unwrap().followers.contains(&first), "{moving:?} moved by its log");
    every_answered_row(&shop, &answered).await?;
    Ok(())
}

// R-O24, R-O32. A query over every shard while a shard's server is lost and a server
// that kept its log takes it over, held at the moment the record names
// that server and it has yet to take the shard up: commits that only
// the log's copies hold are read all the same, as in a move by the log.
#[cfg(feature = "objects")]
#[tokio::test(flavor = "multi_thread")]
async fn a_query_over_every_shard_while_a_lost_shard_is_taken_over_reads_every_answered_row() -> DbResult<()> {
    let _alone = LOAD.write().await;
    let mut shared = Shared::new();
    shared.copies = 3;
    (shared.hold_take_up, shared.archive_every) = (Duration::from_secs(3), Some(Duration::from_secs(3600)));
    // The server that is lost runs in a process of its own, killed; the
    // two that keep the shard's log are here, and hold the moment open.
    let (dir, port) = (TempDir::new(), free_port());
    let lost = Process::start(&shared, dir.path(), port).await;
    let _servers = [shared.node(Duration::ZERO).await, shared.node(Duration::ZERO).await];
    let holder = format!("127.0.0.1:{port}");
    let router = shared.router().await;
    let catalog = shared.catalog();
    admin(&router).await.admin().create_sharded_database("shop", PASSWORD, 2).await?;
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    shop.create_sharded_table(notes(), ["id"]).await?;
    // Its first shard on the server that is lost, its log kept on the
    // other two.
    let direct = |node: String, database: &'static str| async move { Client::connect_url(&format!("database://{database}:{ADMIN_PASSWORD}@{node}")).await };
    let now = catalog.read("shop--0").unwrap().filter(|record| record.loaded).map(|record| record.node).expect("shop--0 is on a server");
    if now != holder {
        direct(now, "").await?.admin().detach("shop--0").await?;
        let taking = direct(holder.clone(), "").await?;
        again(false, || {
            let taking = taking.clone();
            async move { taking.admin().attach("shop--0", false).await }
        })
        .await?;
    }
    shop.insert((1..=200i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("paged".into())]))).await?;
    direct(holder.clone(), "shop--0").await?.admin().checkpoint().await?;
    assert_eq!(catalog.read("shop--0").unwrap().unwrap().followers.len(), 2, "shop--0's log is kept on the other two");
    // From here, what goes to the archive gets there ten seconds late.
    if let Some(faults) = &shared.store.faults {
        faults.slow_archive.store(10_000, Ordering::Relaxed);
    }
    shop.insert((201..=400i64).fold(Insert::into("notes").columns(["id", "body"]), |insert, id| insert.values([Value::Int(id), Value::Text("logged".into())]))).await?;
    // Its server lost, with the commits since the checkpoint on it and
    // on the two that keep its log, and none in the archive.
    lost.kill();
    let began = std::time::Instant::now();
    loop {
        if catalog.read("shop--0").unwrap().is_some_and(|record| record.node != holder && !record.loaded) {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(60), "shop--0 was not taken over within a minute");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // The server lost writes nothing more to the archive: the one taking
    // over is not kept waiting by it.
    if let Some(faults) = &shared.store.faults {
        faults.slow_archive.store(0, Ordering::Relaxed);
    }
    let read = every_row_read(&shop).await?;
    let held = catalog.read("shop--0").unwrap().is_some_and(|record| !record.loaded);
    let missing: Vec<i64> = (1..=400).filter(|id| !read.contains(id)).collect();
    assert!(missing.is_empty(), "read while shop--0 was taken over (the moment held open: {held}), {} of the 400 rows answered were not read: {:?}", missing.len(), &missing[..missing.len().min(10)]);
    Ok(())
}

// R-X8: a router takes hundreds that connect at one moment, as a server
// does. It runs on this test's thread, which accepts nobody meanwhile.
#[test]
#[cfg(target_os = "linux")]
fn hundreds_connect_to_a_router_at_once() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let shared = Shared::new();
    let router = runtime.block_on(shared.router());
    hundreds_connect_before_any_is_accepted(router.addr());
    runtime.block_on(router.stop());
}
