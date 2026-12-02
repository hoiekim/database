//! Shards under TLS: one certificate for all of them, which covers each
//! shard's own name in a cluster and every database's, and by which the
//! shards' own commands know each other. R-O16 with R-O12.
//!
//! For a server built with the `tls` and `cluster` features.
#![cfg(all(feature = "tls", feature = "cluster"))]

mod common;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use database_server::TlsConfig;

/// `cluster.pem` of `protocol/fixtures/tls` is the certificate
/// `docs/OPERATIONS.md` has a cluster's shards share, for a namespace
/// `shards`: for `*.shards.svc.cluster.local`, a database's name there,
/// and `*.database.shards.svc.cluster.local`, a shard's. It is signed by
/// `cluster-ca`.
fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol/fixtures/tls").join(name)
}

async fn shard() -> TestServer {
    TestServer::start_with(TempDir::new(), |config| config.tls = Some(TlsConfig { certificate: fixture("cluster.pem"), key: fixture("cluster.key"), plain: false })).await
}

/// A client that reached `server` by `name`, as one in the cluster
/// would have: the test has no such names to resolve, so it connects to
/// the address and asks for the certificate to be for the name.
async fn by_name(server: &TestServer, name: &str, database: &str) -> DbResult<Client> {
    let (database, password) = if database.is_empty() { ("", ADMIN_PASSWORD) } else { (database, PASSWORD) };
    let mut config = Config::new("127.0.0.1", server.port, database, password);
    config.tls = Some(Tls::authority(fixture("cluster-ca.pem")).name(name));
    Client::connect(config).await
}

#[tokio::test(flavor = "multi_thread")]
async fn one_certificate_serves_every_shard_and_every_database_by_name() -> DbResult<()> {
    let shards = [shard().await, shard().await];
    by_name(&shards[0], "database-0.database.shards.svc.cluster.local", "").await?.admin().create_database("shop", PASSWORD).await?;
    let shop = by_name(&shards[0], "db-shop.shards.svc.cluster.local", "shop").await?;
    shop.create_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await?;
    shop.insert(Insert::into("notes").set("id", 1)).await?;
    // A name of another namespace, a name a level too deep, and the
    // short names a pod could also resolve: none is the certificate's.
    for name in ["db-shop.other.svc.cluster.local", "a.b.shards.svc.cluster.local", "db-shop", "db-shop.shards", "database-0.database"] {
        let refused = by_name(&shards[0], name, "shop").await.err().unwrap_or_else(|| panic!("{name} was taken for the server"));
        assert_eq!(refused.code, ErrorCode::Connection, "{name}");
    }

    // The command, run beside one shard, reaches the other under TLS by
    // the certificate they share, whatever name it is for.
    let out = Command::new(env!("CARGO_BIN_EXE_database"))
        .args(["move", "shop", "--to", &format!("127.0.0.1:{}", shards[1].port)])
        .env("DATABASE_LISTEN", format!("127.0.0.1:{}", shards[0].port))
        .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
        .env("DATABASE_TLS_CERT", fixture("cluster.pem"))
        .env_remove("DATABASE_HOST")
        .env_remove("DATABASE_SOCKET")
        .env_remove("DATABASE_TO_ADMIN_PASSWORD")
        .output()
        .expect("the command runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(shop.query(Query::table("notes")).await.unwrap_err().code, ErrorCode::Unavailable);
    let shop = by_name(&shards[1], "db-shop.shards.svc.cluster.local", "shop").await?;
    assert_eq!(shop.query(Query::table("notes")).await?.len(), 1);
    assert!(by_name(&shards[0], "database-0.database.shards.svc.cluster.local", "").await?.admin().list_databases().await?.is_empty());
    Ok(())
}

/// A server of a cluster, with the certificate the cluster shares.
async fn node(shared: &std::path::Path) -> TestServer {
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let shared = shared.to_path_buf();
    TestServer::start_with(TempDir::new(), move |config| {
        config.listen = ([127, 0, 0, 1], port).into();
        config.tls = Some(TlsConfig { certificate: fixture("cluster.pem"), key: fixture("cluster.key"), plain: false });
        config.archive = Some(shared.join("archive"));
        config.cluster = Some(database_server::ClusterConfig { dir: shared.join("cluster"), node: format!("127.0.0.1:{port}"), idle: std::time::Duration::ZERO, warm: 0 });
    })
    .await
}

// R-O16 with R-O12: under TLS the router knows a connection's database
// by the name the client asks the server to prove, and reads nothing
// else: the client proves the server itself, through the router.
#[tokio::test(flavor = "multi_thread")]
async fn the_router_sends_a_tls_connection_on_by_the_name_it_asks_for() -> DbResult<()> {
    let shared = TempDir::new();
    let nodes = [node(shared.path()).await, node(shared.path()).await];
    let router = database_server::route::Router::start(database_server::route::RouterConfig::new(shared.path().join("cluster"))).await.unwrap();
    let through = |name: &str, database: &str| {
        let (database, password) = if database.is_empty() { ("", ADMIN_PASSWORD) } else { (database, PASSWORD) };
        let mut config = Config::new("127.0.0.1", router.addr().port(), database, password);
        config.tls = Some(Tls::authority(fixture("cluster-ca.pem")).name(name));
        Client::connect(config)
    };
    // An administrator, by a name that is no database's, reaches a server.
    let admin = through("database.shards.svc.cluster.local", "").await?;
    for name in ["shop", "blog"] {
        admin.admin().create_database(name, PASSWORD).await?;
    }
    let catalog = database_server::cluster::Catalog::open(shared.path().join("cluster")).unwrap();
    // Let go, so that the router places them: one on each server.
    for name in ["shop", "blog"] {
        let holder = catalog.read(name).unwrap().unwrap().node;
        let server = nodes.iter().find(|node| format!("127.0.0.1:{}", node.port) == holder).unwrap();
        by_name(server, "database-0.database.shards.svc.cluster.local", "").await?.admin().detach(name).await?;
    }
    for name in ["shop", "blog"] {
        let db = through(&format!("db-{name}.shards.svc.cluster.local"), name).await?;
        db.create_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await?;
        db.insert(Insert::into("notes").set("id", name.len() as i64)).await?;
    }
    let holders: Vec<String> = ["shop", "blog"].iter().map(|name| catalog.read(name).unwrap().unwrap().node).collect();
    assert_ne!(holders[0], holders[1], "each went to the server with the fewest");
    // Asleep again, and woken by a connection under TLS.
    let server = nodes.iter().find(|node| format!("127.0.0.1:{}", node.port) == holders[0]).unwrap();
    by_name(server, "database-0.database.shards.svc.cluster.local", "").await?.admin().detach("shop").await?;
    let shop = through("db-shop.shards.svc.cluster.local", "shop").await?;
    assert_eq!(column::<i64>(&shop.query(Query::table("notes")).await?, "id"), [4]);
    // The name says where the connection goes, and the greeting says
    // what it may do there: a name for one database opens no other.
    assert_eq!(through("db-shop.shards.svc.cluster.local", "blog").await.err().map(|e| e.code), Some(ErrorCode::Unavailable));
    // In the clear, the servers refuse it, through the router as directly.
    let plain = Client::connect_url(&format!("database://shop:{PASSWORD}@{}", router.addr())).await.err().expect("the servers take TLS only");
    assert!(plain.message.contains("only under TLS"), "{}", plain.message);
    Ok(())
}
