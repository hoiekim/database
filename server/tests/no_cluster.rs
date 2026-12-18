//! A server built without the `cluster` feature, which is how one is
//! built unless asked otherwise: it has none of what a cluster needs,
//! says so where it is asked for it, and never starts as half of one.
//!
//! `cluster.rs` is for a server built with the feature.
#![cfg(not(feature = "cluster"))]

mod common;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::*;
use database_protocol::message::{decode_response, encode_request, Admin, Request, Response, PROTOCOL_VERSION};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[tokio::test(flavor = "multi_thread")]
async fn a_server_built_without_cluster_is_not_one_of_several() {
    let dir = TempDir::new();
    let shared = TempDir::new();
    let mut config = hoie_database::ServerConfig::new(dir.path(), ADMIN_PASSWORD);
    config.archive = Some(shared.path().join("archive"));
    config.cluster = Some(hoie_database::ClusterConfig { idle: Duration::ZERO, warm: 0, ..hoie_database::ClusterConfig::new(shared.path().join("cluster"), "127.0.0.1:1") });
    let refused = hoie_database::Server::start(config).await.err().expect("it does not start").to_string();
    assert!(refused.contains("built without `cluster`") && refused.contains("--features cluster"), "{refused}");
    assert!(!shared.path().join("cluster").exists(), "nothing of a cluster was made");

    // The command, given the same in its environment, likewise; and the
    // commands that are a cluster's say where they are to be had.
    let run = |args: &[&str], cluster: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_database"));
        command.args(args).env("DATABASE_DATA", dir.path()).env("DATABASE_LISTEN", "127.0.0.1:1").env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD).env_remove("DATABASE_SOCKET").env_remove("DATABASE_TLS_CERT").env_remove("DATABASE_TLS_KEY");
        if cluster {
            command.env("DATABASE_ARCHIVE", shared.path().join("archive")).env("DATABASE_CLUSTER", shared.path().join("cluster")).env("DATABASE_NODE", "127.0.0.1:1");
        } else {
            command.env_remove("DATABASE_CLUSTER");
        }
        let out = command.stdout(Stdio::null()).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let (ok, said) = run(&["serve"], true);
    assert!(!ok && said.contains("built without `cluster`"), "{said}");
    for command in [&["route"][..], &["move", "shop", "--to", "elsewhere"], &["attach", "shop"], &["detach", "shop"], &["where"]] {
        let (ok, said) = run(command, false);
        assert!(!ok && said.contains("--features cluster"), "{command:?}: {said}");
    }
}

// What a newer client may ask of it, it answers, and does nothing.
#[tokio::test(flavor = "multi_thread")]
async fn the_requests_of_a_cluster_are_refused_by_name() {
    let (server, db) = fresh().await;
    db.create_table(TableDef::new("t").column(ColumnDef::new("id", Type::Int)).primary_key(["id"])).await.unwrap();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", server.port)).await.unwrap();
    let mut ask = async |request: Request| {
        let payload = encode_request(&request, 0);
        stream.write_all(&(payload.len() as u32).to_le_bytes()).await.unwrap();
        stream.write_all(&payload).await.unwrap();
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).await.unwrap();
        let mut frame = vec![0u8; u32::from_le_bytes(len) as usize];
        stream.read_exact(&mut frame).await.unwrap();
        decode_response(&frame).unwrap()
    };
    assert!(matches!(ask(Request::Hello { version: PROTOCOL_VERSION, database: String::new(), password: ADMIN_PASSWORD.into(), client: "raw".into() }).await, Response::Hello { .. }));
    for request in [Admin::Hold { name: "test".into() }, Admin::Attach { name: "test".into(), force: true }, Admin::Detach { name: "test".into() }] {
        match ask(Request::Admin(request)).await {
            Response::Error(e) => assert!(e.code == ErrorCode::InvalidRequest && e.message.contains("built without `cluster`"), "{e:?}"),
            other => panic!("answered {other:?}"),
        }
    }
    // Nothing was held, and nothing went anywhere.
    db.insert(Insert::into("t").set("id", 1)).await.unwrap();
}
