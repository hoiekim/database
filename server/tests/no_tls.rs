//! A server and a client built without the `tls` feature: neither does in
//! the clear what it was asked to do under TLS. R-O12, R-O13.
#![cfg(not(feature = "tls"))]

mod common;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::*;
use database_server::TlsConfig;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../protocol/fixtures/tls").join(name)
}

// R-O13: given a certificate it cannot serve, the server does not start,
// and says how it is built to.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_built_without_tls_does_not_start_with_a_certificate() {
    let dir = TempDir::new();
    let mut config = database_server::ServerConfig::new(dir.path(), ADMIN_PASSWORD);
    config.tls = Some(TlsConfig::new(fixture("server.pem"), fixture("server.key")));
    let refused = database_server::Server::start(config.clone()).await.err().expect("it does not start").to_string();
    assert!(refused.contains("built without TLS") && refused.contains("--features tls"), "{refused}");
    // Not even where connections in the clear were to be taken as well.
    config.tls.as_mut().unwrap().plain = true;
    assert!(database_server::Server::start(config).await.is_err());

    // The command, given the same in its environment, likewise: it
    // leaves no server listening.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let output = Command::new(env!("CARGO_BIN_EXE_database"))
        .arg("serve")
        .env("DATABASE_DATA", dir.path())
        .env("DATABASE_LISTEN", format!("127.0.0.1:{port}"))
        .env("DATABASE_ADMIN_PASSWORD", ADMIN_PASSWORD)
        .env("DATABASE_TLS_CERT", fixture("server.pem"))
        .env("DATABASE_TLS_KEY", fixture("server.key"))
        .env_remove("DATABASE_SOCKET")
        .env_remove("DATABASE_TLS")
        .stdout(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(said.contains("built without TLS") && said.contains("--features tls"), "{said}");
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err(), "nothing listens");
}

// R-O12: asked for TLS, a client built without it connects to nothing: it
// does not greet in the clear a server that would have answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_built_without_tls_does_not_connect_in_the_clear_when_asked_for_tls() -> DbResult<()> {
    let (server, plain) = fresh().await;
    plain.ping().await?;
    for url in [format!("{}?tls=on", server.url("test")), format!("{}?tls_ca={}", server.url("test"), fixture("ca.pem").display()), format!("{}?tls_cert={}", server.url("test"), fixture("server.pem").display())] {
        let refused = Client::connect_url(&url).await.err().unwrap_or_else(|| panic!("{url} connected"));
        assert_eq!(refused.code, ErrorCode::Connection, "{url}");
        assert!(refused.message.contains("built without TLS"), "{}", refused.message);
    }
    // The same URL without the setting is the server's to answer.
    Client::connect_url(&server.url("test")).await?.ping().await
}
