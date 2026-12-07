//! A server built without the `objects` feature, which is how one is
//! built unless asked otherwise: a place named as an object store's is
//! refused, and not taken for a directory of that name.
//!
//! `objects.rs` is for a server built with the feature.
#![cfg(not(feature = "objects"))]

mod common;
use std::process::{Command, Stdio};

use common::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_server_built_without_objects_keeps_nothing_in_a_store() {
    let dir = TempDir::new();
    let mut config = hoie_database::ServerConfig::new(dir.path(), ADMIN_PASSWORD);
    config.archive = Some("s3://bucket/archive".into());
    let refused = hoie_database::Server::start(config).await.err().expect("it does not start").to_string();
    assert!(refused.contains("built without `objects`") && refused.contains("--features objects") && refused.contains("DATABASE_ARCHIVE"), "{refused}");

    // The command, given the same in its environment, likewise; from the
    // directory it would otherwise have made the place in.
    let out = Command::new(env!("CARGO_BIN_EXE_database"))
        .arg("serve")
        .current_dir(dir.path())
        .env("DATABASE_DATA", dir.path().join("data"))
        .env("DATABASE_LISTEN", "127.0.0.1:1")
        .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
        .env("DATABASE_ARCHIVE", "s3://bucket/archive")
        .env_remove("DATABASE_CLUSTER")
        .env_remove("DATABASE_SOCKET")
        .env_remove("DATABASE_TLS_CERT")
        .env_remove("DATABASE_TLS_KEY")
        .stdout(Stdio::null())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && said.contains("built without `objects`"), "{said}");
    assert!(!dir.path().join("s3:").exists(), "the place was not taken for a directory");
}

// The same of a cluster's catalog, in a build that has clusters.
#[cfg(feature = "cluster")]
#[tokio::test(flavor = "multi_thread")]
async fn a_catalog_is_not_kept_in_a_store_either() {
    let dir = TempDir::new();
    let archive = TempDir::new();
    let mut config = hoie_database::ServerConfig::new(dir.path(), ADMIN_PASSWORD);
    config.archive = Some(archive.path().to_path_buf());
    config.cluster = Some(hoie_database::ClusterConfig::new("s3://bucket/cluster", "127.0.0.1:1"));
    let refused = hoie_database::Server::start(config).await.err().expect("it does not start").to_string();
    assert!(refused.contains("built without `objects`") && refused.contains("DATABASE_CLUSTER"), "{refused}");
    let refused = hoie_database::route::Router::start(hoie_database::route::RouterConfig::new("s3://bucket/cluster")).await.err().expect("nor a router").to_string();
    assert!(refused.contains("built without `objects`"), "{refused}");
}
