//! A cluster: several servers that share an archive and a catalog, and
//! a router in front of them. A database is on one server at a time or
//! on none, comes to a server when a connection asks for it, and leaves
//! when nobody uses it. R-O16 to R-O19.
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
use database_server::cluster::Catalog;
use database_server::route::{Router, RouterConfig};
use database_server::ClusterConfig;

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// What the servers of one cluster share: the archive and the catalog.
struct Shared(TempDir);

impl Shared {
    fn new() -> Shared {
        let dir = TempDir::new();
        std::fs::create_dir_all(dir.path().join("archive")).unwrap();
        Shared(dir)
    }

    fn archive(&self) -> std::path::PathBuf {
        self.0.path().join("archive")
    }

    fn cluster(&self) -> std::path::PathBuf {
        self.0.path().join("cluster")
    }

    fn catalog(&self) -> Catalog {
        Catalog::open(self.cluster()).unwrap()
    }

    /// A server of the cluster, on a directory of its own.
    async fn node(&self, idle: Duration) -> TestServer {
        self.node_on(TempDir::new(), free_port(), idle).await
    }

    async fn node_on(&self, dir: TempDir, port: u16, idle: Duration) -> TestServer {
        let (archive, cluster) = (self.archive(), self.cluster());
        TestServer::start_with(dir, move |config| {
            config.listen = ([127, 0, 0, 1], port).into();
            config.archive = Some(archive);
            config.cluster = Some(ClusterConfig { dir: cluster, node: format!("127.0.0.1:{port}"), idle });
        })
        .await
    }

    async fn router(&self) -> Router {
        Router::start(RouterConfig::new(self.cluster())).await.unwrap()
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
    Ok(column::<i64>(&db.query(Query::table("events")).await?, "id").into_iter().collect())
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

    // While it is used it stays, however long.
    tokio::time::sleep(idle * 3).await;
    assert_eq!(ids(&shop).await?.len(), 50);
    assert!(has_files(&nodes[first], "shop"));

    // Its last connection closed, it goes: no server has its files, and
    // the catalog says so.
    shop.close();
    drop(shop);
    until("the idle database to be let go", || catalog.read("shop").unwrap().is_some_and(|now| now.node.is_empty())).await;
    assert!(!has_files(&nodes[0], "shop") && !has_files(&nodes[1], "shop"));
    let away = catalog.read("shop").unwrap().unwrap();
    assert!(!away.loaded && !away.history.is_empty() && away.note.len() == 48);
    // It is still a database of the cluster.
    assert_eq!(admin(&router).await.admin().list_databases().await?, ["shop"]);

    // Asked for with the wrong password, it wakes for nobody.
    let wrong = Client::connect_url(&format!("database://shop:not-the-password@{}", router.addr())).await;
    assert_eq!(wrong.err().map(|e| e.code), Some(ErrorCode::AccessDenied));
    assert!(!has_files(&nodes[0], "shop") && !has_files(&nodes[1], "shop"));
    assert_eq!(Client::connect_url(&url(&router, "nothing")).await.err().map(|e| e.code), Some(ErrorCode::AccessDenied));

    // Asked for by its owner, it is back: rows, index, counters, roles.
    let shop = Client::connect_url(&url(&router, "shop")).await?;
    assert_eq!(ids(&shop).await?, (1..=50).collect());
    assert_eq!(column::<i64>(&shop.query(Query::table("events").index("events_body", KeyRange::eq(["b7"]))).await?, "id"), [7]);
    let back = catalog.read("shop").unwrap().unwrap();
    assert!(back.loaded && back.history != away.history, "it carries on as a history of its own");
    assert_eq!(nodes.iter().filter(|node| has_files(node, "shop")).count(), 1);
    let reporting = Client::connect_url(&format!("database://shop:role-password@{}?role=reporting", router.addr())).await?;
    assert_eq!(reporting.query(Query::table("events")).await?.len(), 50);
    assert_eq!(reporting.insert(Insert::into("events").set("id", 99)).await.unwrap_err().code, ErrorCode::AccessDenied);
    shop.insert(Insert::into("events").set("id", 51)).await?;
    // Many times over, it is the same database.
    drop(reporting);
    for round in 0..3 {
        shop.close();
        until("the idle database to be let go", || catalog.read("shop").unwrap().is_some_and(|now| now.node.is_empty())).await;
        shop.insert(Insert::into("events").set("id", 100 + round)).await?;
    }
    assert_eq!(ids(&shop).await?.len(), 54);
    admin(&router).await.admin().check().await?;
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
    let mut nodes = vec![Some(shared.node(Duration::ZERO).await), Some(shared.node(Duration::ZERO).await)];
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

    // Let go by hand, and asked for by hand on the other server.
    assert_eq!(direct[1 - holder].admin().detach("shop").await.unwrap_err().code, ErrorCode::NotFound);
    direct[holder].admin().detach("shop").await?;
    assert_eq!(shop.query(Query::table("events")).await.unwrap_err().code, ErrorCode::Unavailable);
    // A password changed while no server has it.
    direct[0].admin().set_password("shop", "another").await?;
    direct[1 - holder].admin().attach("shop", false).await?;
    direct[1 - holder].admin().attach("shop", false).await?;
    assert!(has_files(&nodes[1 - holder], "shop") && !has_files(&nodes[holder], "shop"));
    // The server that does not have it says who does, and takes it only by force.
    assert_eq!(direct[holder].admin().attach("shop", false).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(shop.query(Query::table("events")).await.err().map(|e| e.code), Some(ErrorCode::AccessDenied), "its password was changed");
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
    port: u16,
}

impl Process {
    async fn start(shared: &Shared, dir: &Path, port: u16) -> Process {
        let child = Command::new(env!("CARGO_BIN_EXE_database"))
            .arg("serve")
            .env("DATABASE_DATA", dir)
            .env("DATABASE_LISTEN", format!("127.0.0.1:{port}"))
            .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
            .env("DATABASE_ARCHIVE", shared.archive())
            .env("DATABASE_CLUSTER", shared.cluster())
            .env("DATABASE_NODE", format!("127.0.0.1:{port}"))
            .env("DATABASE_IDLE_SECONDS", "0")
            .env_remove("DATABASE_SOCKET")
            .env_remove("DATABASE_TLS_CERT")
            .env_remove("DATABASE_TLS_KEY")
            .stderr(Stdio::piped())
            .spawn()
            .expect("the server binary starts");
        let process = Process { child, port };
        for _ in 0..400 {
            if Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{port}?connect_timeout=1")).await.is_ok() {
                return process;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("the server did not come up");
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }

    /// Stops it in good order and returns what it logged.
    fn stop(self) -> String {
        Command::new("kill").args(["-TERM", &self.child.id().to_string()]).status().unwrap();
        let out = self.child.wait_with_output().unwrap();
        String::from_utf8_lossy(&out.stderr).to_string()
    }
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
    let refused = shop.query(Query::table("events")).await.unwrap_err();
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
