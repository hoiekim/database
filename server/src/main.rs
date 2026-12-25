//! The `database` command: the server, and the tools that talk to it.
//!
//! ```text
//! database serve                       run the server
//! database ping                        exit 0 if the server answers
//! database create <name>               create a database; its password from DATABASE_PASSWORD
//! database drop <name>
//! database password <name>             change a database's password
//! database list
//! database role create <database> <role>               make a role; its password from DATABASE_PASSWORD
//! database role password <database> <role>             change a role's password
//! database role drop <database> <role>
//! database role grant <database> <role> <rights> [table]    rights: read,insert,update,delete,schema; write; all
//! database role revoke <database> <role> <rights> [table]   with no table: on every table
//! database role list <database>
//! database dump [name...] > file       every database, or the named ones, to stdout
//! database restore [--replace] < file  load a dump from stdin
//! database check                       verify every database's files
//! database checkpoint
//! database stats
//! database base [name...]              write a base of each database to the archive
//! database archive [name] [--commits]  verify the archive; with --commits, list every commit
//! database recover <name> [--to <moment>] [--as <name>] [--replace]
//!                                      restore a database from the archive as it stood at a moment:
//!                                      a time, a commit's position, or `end`
//! ```
//!
//! In a build with the `cluster` feature, also:
//!
//! ```text
//! database move <name> --to <host[:port]>
//!                                      move a database to another server, which then is the one that has it
//! database route                       run a cluster's router: the address its clients connect to
//! database attach <name> [--force]     have a database of the cluster on this server
//! database detach <name>               let a database go from this server, to the cluster's archive
//! database where                       every database of the cluster, and the server that has it
//! database last-copy <name> [--yes]    have a part whose log is left on one server taken up from that copy alone,
//!                                      losing what only the lost copies held; without --yes, only say what it risks
//! database create --shards <n> <name>  a database split into n shards: shop--0 and on, and shop--order
//! ```
//!
//! `serve` reads its settings from the environment:
//!
//! | Variable | Default | |
//! |---|---|---|
//! | `DATABASE_ADMIN_PASSWORD` | (required) | for every command but `serve` to reach the server |
//! | `DATABASE_DATA` | `./data` | where the files live |
//! | `DATABASE_LISTEN` | `0.0.0.0:5454` | address to listen on |
//! | `DATABASE_SOCKET` | (none) | a Unix domain socket to listen on as well, for clients on the same host |
//! | `DATABASE_TLS_CERT`, `DATABASE_TLS_KEY` | (none) | PEM files: a certificate and its key, to serve TLS with on the TCP port |
//! | `DATABASE_TLS` | `required` | with a certificate: `required` refuses TCP connections in the clear, `optional` serves them too |
//! | `DATABASE_CACHE_MB` | `32` | memory for cached pages |
//! | `DATABASE_SLOW_MS` | (none) | log statements that take this many milliseconds or more, with what they read |
//! | `DATABASE_ARCHIVE` | (none) | a directory to keep the log in beyond its checkpoints, for restoring to a moment |
//! | `DATABASE_ARCHIVE_SECONDS` | `60` | with an archive: the longest a commit waits before its log file is copied there |
//! | `DATABASE_ARCHIVE_DAYS` | `7` | with an archive: how far back it restores to; what is older is removed from it. `0` keeps everything |
//! | `DATABASE_PLAN` | `on` | `off` reads the whole table for every query that names no way in, instead of choosing one |
//! | `DATABASE_CLUSTER` | (none) | a directory the servers of a cluster share, or `s3://<bucket>/<prefix>`: makes this server one of them (the `cluster` feature) |
//! | `DATABASE_OBJECTS_ENDPOINT` | (Amazon's) | with `DATABASE_ARCHIVE` or `DATABASE_CLUSTER` as `s3://<bucket>/<prefix>` (the `objects` feature): the store, if not Amazon's S3. The key and the region are `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION` |
//! | `DATABASE_OBJECTS_CA` | (the system's) | the certificate authorities to trust for an `https` store |
//! | `DATABASE_NODE` | (none) | with a cluster: this server's address as the others reach it, `host:port` |
//! | `DATABASE_IDLE_SECONDS` | `300` | with a cluster: how long a database may have no request before it is let go to the archive; `0` never |
//! | `DATABASE_WARM_MB` | `1024` | with a cluster: how much of the databases it has let go a server keeps the files of, to have them back at once |
//! | `DATABASE_PAGES_MB` | `0` | with a cluster: how much of its databases' pages a server keeps on its disk, of those the archive holds too; the rest are read from the archive when asked for. `0`: all of them |
//! | `DATABASE_COLUMNS` | `on` | with a cluster: the columns that queries over a whole table read are kept a second time, apart from its rows, on the server's disk and in the archive; `off`: no |
//! | `DATABASE_COPIES` | `3` | with a cluster: on how many servers the log of each part of a sharded database made by this server is kept, where the cluster has three; `1`: on its own only |
//! | `DATABASE_STEPS_MB` | `64` | with a cluster: the memory one query answered in steps may hold on the server it is asked of; one that would hold more is refused |
//! | `DATABASE_ZONE` | (none) | with a cluster: the zone this server is in (a building, a rack, a cloud's zone): the three copies of a part's log go to three zones where the cluster has three |
//! | `DATABASE_REPLACE_SECONDS` | `30` | with a cluster: how long a server that keeps a copy of the log of a part this server has goes without answering before another server is given the copy |
//! | `DATABASE_BALANCE_SECONDS` | `5` | with a cluster: how often a server looks at how many requests a second it answers, says so to the cluster, and gives some of its databases to the server that answers the fewest where it answers far more than the others; `0` never |
//! | `DATABASE_SPLIT_MB` | `1024` | with a cluster: a shard of a sharded database that holds this much is split, at the server's looks; two that hold a quarter of it and commit a quarter of `DATABASE_SPLIT_COMMITS` are merged. `0`: no shard is split for its size |
//! | `DATABASE_SPLIT_COMMITS` | `5000` | with a cluster: a shard that commits this many transactions a second is split, as for `DATABASE_SPLIT_MB`. `0`: no shard is split for its commits. Both `0`: no shard is split or merged by itself |
//!
//! The other commands connect to `DATABASE_HOST` (default `127.0.0.1`) on
//! the port of `DATABASE_LISTEN`, or through `DATABASE_SOCKET` if that is
//! set, with `DATABASE_ADMIN_PASSWORD`: run inside the server's container,
//! they need nothing else. Where `DATABASE_TLS_CERT` is set and no socket
//! is, they connect under TLS and take for the server whoever presents
//! exactly that certificate.
//!
//! `move` reaches the server it moves a database to in the same way,
//! with `DATABASE_TO_ADMIN_PASSWORD` if that server's administrator's
//! password is another, and never through the socket.

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::process::ExitCode;

use database_client::{Client, Config, DbError, Moment, Rights, Tls, DEFAULT_PORT};
use hoie_database::{Server, ServerConfig, TlsConfig};

/// Blocks the size of a page from a pool of their own (`hoie_database::memory`).
#[global_allocator]
static ALLOCATOR: hoie_database::memory::Allocator = hoie_database::memory::Allocator;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn listen_address() -> Result<SocketAddr, String> {
    let text = env("DATABASE_LISTEN").unwrap_or_else(|| format!("0.0.0.0:{DEFAULT_PORT}"));
    text.parse().map_err(|_| format!("DATABASE_LISTEN is not an address: {text}"))
}

fn admin_password() -> Result<String, String> {
    env("DATABASE_ADMIN_PASSWORD").ok_or_else(|| "DATABASE_ADMIN_PASSWORD is not set".to_string())
}

async fn admin() -> Result<Client, String> {
    admin_on("").await
}

/// A connection with the administrator's password to one database, or
/// with an empty name to none.
async fn admin_on(database: &str) -> Result<Client, String> {
    Client::connect(admin_config(database)?).await.map_err(|e| e.to_string())
}

/// The server a database is moved to, as `move --to` names it: a host,
/// and a port if it is not this server's. It is reached as this server
/// is, but never through the socket: with `DATABASE_TO_ADMIN_PASSWORD`,
/// or this server's administrator's password if that is not set, and
/// under TLS if this server has a certificate, taking for the other
/// server whoever shows that same certificate. Servers that hand each
/// other databases share one.
#[cfg(feature = "cluster")]
async fn admin_at(to: &str) -> Result<Client, String> {
    let port = listen_address()?.port();
    let (host, port) = match to.rsplit_once(':') {
        // An IPv6 address holds colons of its own, and takes brackets
        // to be given a port.
        Some((host, port)) if !host.is_empty() && (!host.contains(':') || host.ends_with(']')) => (host, port.parse().map_err(|_| format!("{to:?} is not a host and a port"))?),
        _ => (to, port),
    };
    let password = match env("DATABASE_TO_ADMIN_PASSWORD") {
        Some(password) => password,
        None => admin_password()?,
    };
    let mut config = Config::new(host.trim_start_matches('[').trim_end_matches(']'), port, "", &password);
    config.tls = env("DATABASE_TLS_CERT").map(Tls::certificate);
    config.name = "database-cli".to_string();
    config.statement_timeout = std::time::Duration::ZERO;
    Client::connect(config).await.map_err(|e| format!("the server at {to}: {e}"))
}

fn admin_config(database: &str) -> Result<Config, String> {
    let host = env("DATABASE_HOST").unwrap_or_else(|| "127.0.0.1".to_string());
    let mut config = Config::new(&host, listen_address()?.port(), database, &admin_password()?);
    config.socket = env("DATABASE_SOCKET").map(Into::into);
    // The server beside this command shows the certificate of this file,
    // whatever name it is for: the file itself is how it is known.
    if config.socket.is_none() {
        config.tls = env("DATABASE_TLS_CERT").map(Tls::certificate);
    }
    config.name = "database-cli".to_string();
    config.pool_size = 1;
    // A dump or a restore of everything takes as long as it takes.
    config.statement_timeout = std::time::Duration::ZERO;
    Ok(config)
}

fn text(e: DbError) -> String {
    e.to_string()
}

/// The certificate to serve TLS with, from the environment. A setting
/// that asks for TLS without the means for it stops the start: a server
/// that came up in the clear instead would not be the one asked for.
fn tls() -> Result<Option<TlsConfig>, String> {
    let plain = match env("DATABASE_TLS").as_deref() {
        None | Some("required") => false,
        Some("optional") => true,
        Some(other) => return Err(format!("DATABASE_TLS is required or optional, not {other}")),
    };
    match (env("DATABASE_TLS_CERT"), env("DATABASE_TLS_KEY")) {
        (Some(certificate), Some(key)) => Ok(Some(TlsConfig { certificate: certificate.into(), key: key.into(), plain })),
        (None, None) if env("DATABASE_TLS").is_none() => Ok(None),
        (None, None) => Err("DATABASE_TLS is set, but there is no certificate: set DATABASE_TLS_CERT and DATABASE_TLS_KEY".to_string()),
        _ => Err("DATABASE_TLS_CERT and DATABASE_TLS_KEY go together: one is set without the other".to_string()),
    }
}

async fn serve() -> Result<(), String> {
    let mut config = ServerConfig::new(env("DATABASE_DATA").unwrap_or_else(|| "./data".to_string()), &admin_password()?);
    config.listen = listen_address()?;
    config.socket = env("DATABASE_SOCKET").map(Into::into);
    config.tls = tls()?;
    if let Some(mb) = env("DATABASE_CACHE_MB") {
        config.cache_bytes = mb.parse::<usize>().map_err(|_| "DATABASE_CACHE_MB is not a number".to_string())? * 1024 * 1024;
    }
    if let Some(plan) = env("DATABASE_PLAN") {
        config.plan = match plan.as_str() {
            "on" => true,
            "off" => false,
            _ => return Err("DATABASE_PLAN is not on or off".to_string()),
        };
    }
    if let Some(ms) = env("DATABASE_SLOW_MS") {
        config.slow_statement = Some(std::time::Duration::from_millis(ms.parse().map_err(|_| "DATABASE_SLOW_MS is not a number of milliseconds".to_string())?));
    }
    config.archive = env("DATABASE_ARCHIVE").map(Into::into);
    if let Some(seconds) = env("DATABASE_ARCHIVE_SECONDS") {
        config.archive_every = std::time::Duration::from_secs(seconds.parse().map_err(|_| "DATABASE_ARCHIVE_SECONDS is not a number of seconds".to_string())?);
    }
    if let Some(days) = env("DATABASE_ARCHIVE_DAYS") {
        let days = days.parse::<u64>().ok().filter(|days| *days <= 36_500).ok_or_else(|| "DATABASE_ARCHIVE_DAYS is not a number of days up to 36500; 0 keeps everything".to_string())?;
        config.archive_keep = std::time::Duration::from_secs(days * 24 * 3600);
    }
    if let Some(dir) = env("DATABASE_CLUSTER") {
        let node = env("DATABASE_NODE").ok_or_else(|| "DATABASE_CLUSTER is set, and DATABASE_NODE is not: give this server's address as the cluster's other servers reach it, host:port".to_string())?;
        let idle = match env("DATABASE_IDLE_SECONDS") {
            Some(seconds) => seconds.parse().map_err(|_| "DATABASE_IDLE_SECONDS is not a number of seconds".to_string())?,
            None => 300,
        };
        let warm = match env("DATABASE_WARM_MB") {
            Some(megabytes) => megabytes.parse::<u64>().map_err(|_| "DATABASE_WARM_MB is not a number of megabytes".to_string())?,
            None => 1024,
        };
        #[allow(unused_mut)]
        let mut cluster = hoie_database::ClusterConfig { idle: std::time::Duration::from_secs(idle), warm: warm << 20, ..hoie_database::ClusterConfig::new(dir, &node) };
        // What only a server that is one of a cluster is told: a build
        // without the feature does not start as one, and reads no more.
        #[cfg(feature = "cluster")]
        {
            if let Some(megabytes) = env("DATABASE_PAGES_MB") {
                cluster.pages = megabytes.parse::<u64>().map_err(|_| "DATABASE_PAGES_MB is not a number of megabytes".to_string())? << 20;
            }
            cluster.columns = match env("DATABASE_COLUMNS").as_deref() {
                None | Some("on") => true,
                Some("off") => false,
                Some(_) => return Err("DATABASE_COLUMNS is not on or off".to_string()),
            };
            cluster.copies = match env("DATABASE_COPIES").as_deref() {
                None | Some("3") => 3,
                Some("1") => 1,
                Some(_) => return Err("DATABASE_COPIES is 3, or 1: the log of a sharded database's part is kept on three servers, or on its own only".to_string()),
            };
            if let Some(zone) = env("DATABASE_ZONE") {
                if zone.chars().any(char::is_control) {
                    return Err("DATABASE_ZONE is a name on one line".to_string());
                }
                cluster.zone = zone;
            }
            if let Some(seconds) = env("DATABASE_REPLACE_SECONDS") {
                let seconds = seconds.parse::<u64>().ok().filter(|seconds| (1..=86_400).contains(seconds)).ok_or_else(|| "DATABASE_REPLACE_SECONDS is a number of seconds from 1 to 86400".to_string())?;
                cluster.replace_after = std::time::Duration::from_secs(seconds);
            }
            if let Some(megabytes) = env("DATABASE_STEPS_MB") {
                cluster.steps = megabytes.parse::<u64>().ok().filter(|megabytes| (1..=1 << 20).contains(megabytes)).ok_or_else(|| "DATABASE_STEPS_MB is a number of megabytes, 1 or more".to_string())? << 20;
            }
            if let Some(seconds) = env("DATABASE_BALANCE_SECONDS") {
                cluster.balance = std::time::Duration::from_secs(seconds.parse().map_err(|_| "DATABASE_BALANCE_SECONDS is not a number of seconds; 0 gives no database to another server for what it is asked".to_string())?);
            }
            if let Some(megabytes) = env("DATABASE_SPLIT_MB") {
                cluster.split_bytes = megabytes.parse::<u64>().ok().and_then(|megabytes| megabytes.checked_mul(1 << 20)).ok_or_else(|| "DATABASE_SPLIT_MB is not a number of megabytes; 0 splits no shard for its size".to_string())?;
            }
            if let Some(commits) = env("DATABASE_SPLIT_COMMITS") {
                cluster.split_commits = commits.parse().map_err(|_| "DATABASE_SPLIT_COMMITS is not a number of commits a second; 0 splits no shard for its commits".to_string())?;
            }
        }
        config.cluster = Some(cluster);
    }
    let (data_dir, tls) = (config.data_dir.clone(), config.tls.clone());
    let server = Server::start(config).await.map_err(|e| format!("cannot start: {e}"))?;
    #[cfg(all(target_os = "linux", feature = "cluster"))]
    hoie_database::memory::settle();
    let over = match &tls {
        Some(tls) if tls.plain => " (TLS, and in the clear)",
        Some(_) => " (TLS only)",
        None => "",
    };
    match server.socket() {
        Some(socket) => eprintln!("database: serving {} on {}{over} and {}", data_dir.display(), server.addr(), socket.display()),
        None => eprintln!("database: serving {} on {}{over}", data_dir.display(), server.addr()),
    }
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e| e.to_string())?;
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    eprintln!("database: stopping");
    server.stop().await;
    eprintln!("database: stopped");
    Ok(())
}

/// The value after `flag` in the arguments, removing both.
fn take_option(args: &mut Vec<String>, flag: &str) -> Option<String> {
    let at = args.iter().position(|a| a == flag)?;
    if at + 1 >= args.len() {
        return None;
    }
    args.remove(at);
    Some(args.remove(at))
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    match args.iter().position(|a| a == flag) {
        Some(at) => {
            args.remove(at);
            true
        }
        None => false,
    }
}

/// A moment as `recover --to` is given it: `end`, a commit's position
/// as `archive --commits` lists it (`12:4096`), or a time, which is read
/// as UTC unless it says otherwise.
fn moment(text: &str) -> Result<Moment, String> {
    if text == "end" {
        return Ok(Moment::End);
    }
    if let Some((generation, offset)) = text.split_once(':').and_then(|(generation, offset)| Some((generation.parse().ok()?, offset.parse().ok()?))) {
        return Ok(Moment::Position { generation, offset });
    }
    database_protocol::time::parse_timestamp(text, 0).map(Moment::Time).ok_or_else(|| format!("{text:?} is not a moment: give a time (2026-01-31T12:00:00Z), a commit's position (12:4096) or `end`"))
}

fn one_name(args: &[String], usage: &str) -> Result<String, String> {
    match args {
        [name] => Ok(name.clone()),
        _ => Err(format!("usage: database {usage}")),
    }
}

/// A database's password comes from the environment only: an argument
/// would show in the process list for as long as the command runs.
fn new_password(args: &mut Vec<String>) -> Result<String, String> {
    if take_option(args, "--password").is_some() || take_flag(args, "--password") {
        return Err("a password on the command line shows in the process list: give it in DATABASE_PASSWORD".to_string());
    }
    env("DATABASE_PASSWORD").ok_or_else(|| "give the database's password in DATABASE_PASSWORD".to_string())
}

async fn run(command: &str, mut args: Vec<String>) -> Result<(), String> {
    match command {
        "serve" => serve().await,
        "ping" => admin().await?.ping().await.map_err(text),
        "create" => {
            let if_not_exists = take_flag(&mut args, "--if-not-exists");
            let shards = take_option(&mut args, "--shards");
            let password = new_password(&mut args)?;
            let name = one_name(&args, "create [--if-not-exists] [--shards <n>] <name>")?;
            let client = admin().await?;
            if let Some(shards) = shards {
                #[cfg(feature = "cluster")]
                {
                    let shards: u32 = shards.parse().map_err(|_| format!("--shards {shards}: a number of shards, a power of two"))?;
                    return if if_not_exists {
                        client.admin().create_sharded_database_if_not_exists(&name, &password, shards).await.map_err(text)
                    } else {
                        client.admin().create_sharded_database(&name, &password, shards).await.map_err(text)
                    };
                }
                #[cfg(not(feature = "cluster"))]
                return Err(format!("--shards {shards}: a sharded database is in a build with the cluster feature: cargo build --release -p hoie-database --features cluster"));
            }
            if if_not_exists {
                client.admin().create_database_if_not_exists(&name, &password).await.map_err(text)
            } else {
                client.admin().create_database(&name, &password).await.map_err(text)
            }
        }
        "drop" => admin().await?.admin().drop_database(&one_name(&args, "drop <name>")?).await.map_err(text),
        "password" => {
            let password = new_password(&mut args)?;
            admin().await?.admin().set_password(&one_name(&args, "password <name>")?, &password).await.map_err(text)
        }
        "list" => {
            for name in admin().await?.admin().list_databases().await.map_err(text)? {
                println!("{name}");
            }
            Ok(())
        }
        "role" => {
            let usage = "usage: database role create|password|drop <database> <role> | grant|revoke <database> <role> <rights> [table] | list <database>";
            let what = if args.is_empty() { String::new() } else { args.remove(0) };
            // The password is read before anything is asked of the server.
            let password = if matches!(what.as_str(), "create" | "password") { Some(new_password(&mut args)?) } else { None };
            let if_not_exists = what == "create" && take_flag(&mut args, "--if-not-exists");
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match (what.as_str(), args.as_slice(), password) {
                ("create", [database, role], Some(password)) => {
                    let client = admin_on(database).await?;
                    if if_not_exists {
                        client.roles().create_if_not_exists(role, &password).await.map_err(text)
                    } else {
                        client.roles().create(role, &password).await.map_err(text)
                    }
                }
                ("password", [database, role], Some(password)) => admin_on(database).await?.roles().set_password(role, &password).await.map_err(text),
                ("drop", [database, role], _) => admin_on(database).await?.roles().drop(role).await.map_err(text),
                ("grant" | "revoke", [database, role, rights, table @ ..], _) if table.len() <= 1 => {
                    let rights = Rights::parse(rights).map_err(text)?;
                    let client = admin_on(database).await?;
                    let roles = client.roles();
                    match (what.as_str(), table.first()) {
                        ("grant", Some(table)) => roles.grant(role, rights, table).await,
                        ("grant", None) => roles.grant_everywhere(role, rights).await,
                        (_, Some(table)) => roles.revoke(role, rights, table).await,
                        (_, None) => roles.revoke_everywhere(role, rights).await,
                    }
                    .map_err(text)
                }
                ("list", [database], _) => {
                    for held in admin_on(database).await?.roles().list().await.map_err(text)? {
                        let rights = if held.rights.is_empty() { "nothing".to_string() } else { held.rights.to_string() };
                        match held.table {
                            Some(table) => println!("{}: on {table}: {rights}", held.role),
                            None => println!("{}: on every table: {rights}", held.role),
                        }
                    }
                    Ok(())
                }
                _ => Err(usage.to_string()),
            }
        }
        "dump" => {
            if std::io::stdout().is_terminal() {
                return Err("stdout is a terminal; redirect the dump to a file or a pipe".to_string());
            }
            let names: Vec<&str> = args.iter().map(String::as_str).collect();
            let mut out = tokio::io::stdout();
            let bytes = admin().await?.admin().dump(&names, &mut out).await.map_err(text)?;
            eprintln!("database: dumped {bytes} bytes");
            Ok(())
        }
        "restore" => {
            let replace = take_flag(&mut args, "--replace");
            if !args.is_empty() {
                return Err("usage: database restore [--replace] < file".to_string());
            }
            if std::io::stdin().is_terminal() {
                return Err("stdin is a terminal; give the dump on it".to_string());
            }
            admin().await?.admin().restore(&mut tokio::io::stdin(), replace).await.map_err(text)?;
            eprintln!("database: restored");
            Ok(())
        }
        "check" => {
            print!("{}", admin().await?.admin().check().await.map_err(text)?);
            Ok(())
        }
        "checkpoint" => admin().await?.admin().checkpoint().await.map_err(text),
        "stats" => {
            print!("{}", admin().await?.admin().stats().await.map_err(text)?);
            Ok(())
        }
        "base" => {
            let names: Vec<&str> = args.iter().map(String::as_str).collect();
            print!("{}", admin().await?.admin().base(&names).await.map_err(text)?);
            Ok(())
        }
        "archive" => {
            let commits = take_flag(&mut args, "--commits");
            let history = match &args[..] {
                [] => String::new(),
                [history] => history.clone(),
                _ => return Err("usage: database archive [name] [--commits]".to_string()),
            };
            print!("{}", admin().await?.admin().archive(&history, commits).await.map_err(text)?);
            Ok(())
        }
        "recover" => {
            let usage = "recover <name> [--to <time> | <position> | end] [--as <name>] [--replace]";
            let replace = take_flag(&mut args, "--replace");
            let to = moment(&take_option(&mut args, "--to").unwrap_or_else(|| "end".to_string()))?;
            let target = take_option(&mut args, "--as");
            let from = one_name(&args, usage)?;
            // Restored under its own name, a database is the history's
            // name without the uuid that tells histories apart.
            let target = target.unwrap_or_else(|| from.split('.').next().unwrap_or_default().to_string());
            // Needed only where the database has no password yet.
            let password = env("DATABASE_PASSWORD").unwrap_or_default();
            print!("{}", admin().await?.admin().recover(&from, to, &target, replace, &password).await.map_err(text)?);
            Ok(())
        }
        #[cfg(feature = "cluster")]
        "move" => {
            let usage = "move <name> --to <host[:port]>";
            let to = take_option(&mut args, "--to").ok_or_else(|| format!("usage: database {usage}"))?;
            let name = one_name(&args, usage)?;
            // One connection holds the database while another dumps it.
            let mut config = admin_config("")?;
            config.pool_size = 2;
            let source = Client::connect(config).await.map_err(text)?;
            let destination = admin_at(&to).await?;
            let bytes = database_client::move_database(&source, &destination, &name).await.map_err(text)?;
            eprintln!("database: moved {name}: {bytes} bytes, now at {to} and no longer here");
            Ok(())
        }
        #[cfg(feature = "cluster")]
        "route" => {
            let cluster = env("DATABASE_CLUSTER").ok_or_else(|| "DATABASE_CLUSTER is not set: the directory the cluster's servers share".to_string())?;
            let mut config = hoie_database::route::RouterConfig::new(cluster);
            config.listen = listen_address()?;
            let router = hoie_database::route::Router::start(config).await.map_err(|e| format!("cannot start: {e}"))?;
            // As a server does, once it has started: what it ran to
            // start is read from its file again if it is ever wanted.
            #[cfg(target_os = "linux")]
            hoie_database::memory::settle();
            eprintln!("database: routing on {}", router.addr());
            let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).map_err(|e| e.to_string())?;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            router.stop().await;
            eprintln!("database: stopped");
            Ok(())
        }
        #[cfg(feature = "cluster")]
        "attach" => {
            let force = take_flag(&mut args, "--force");
            admin().await?.admin().attach(&one_name(&args, "attach <name> [--force]")?, force).await.map_err(text)
        }
        #[cfg(feature = "cluster")]
        "detach" => admin().await?.admin().detach(&one_name(&args, "detach <name>")?).await.map_err(text),
        #[cfg(feature = "cluster")]
        "shard" => {
            const USAGE: &str = "shard --shards <n> [--key <table>=<column>[,<column>...]]... [--reference <table>]... <name>";
            let shards = take_option(&mut args, "--shards").ok_or_else(|| format!("usage: database {USAGE}"))?;
            let shards: u32 = shards.parse().map_err(|_| format!("--shards {shards}: a number of shards"))?;
            // The columns each table is split by, none for a reference
            // table, in the order given.
            let mut tables: Vec<(String, Vec<&str>)> = Vec::new();
            let (mut keys, mut references) = (Vec::new(), Vec::new());
            while let Some(key) = take_option(&mut args, "--key") {
                keys.push(key);
            }
            while let Some(table) = take_option(&mut args, "--reference") {
                references.push(table);
            }
            for key in &keys {
                let Some((table, columns)) = key.split_once('=').filter(|(table, columns)| !table.is_empty() && !columns.is_empty()) else {
                    return Err(format!("--key {key}: a table and the columns it is split by, as orders=customer or lines=customer,order"));
                };
                tables.push((table.to_string(), columns.split(',').collect()));
            }
            tables.extend(references.into_iter().map(|table| (table, Vec::new())));
            let name = one_name(&args, USAGE)?;
            let tables: Vec<(&str, &[&str])> = tables.iter().map(|(table, columns)| (table.as_str(), columns.as_slice())).collect();
            admin().await?.admin().shard_database(&name, shards, &tables).await.map_err(text)
        }
        #[cfg(feature = "cluster")]
        "where" => {
            let cluster = env("DATABASE_CLUSTER").ok_or_else(|| "DATABASE_CLUSTER is not set: the directory the cluster's servers share".to_string())?;
            let catalog = hoie_database::cluster::Catalog::at(std::path::Path::new(&cluster), None).map_err(|e| e.to_string())?;
            for (name, record) in catalog.all().map_err(|e| e.to_string())? {
                if record.sharded() {
                    let shards = record.shards.iter().enumerate().filter(|(number, bits)| (*number as u64) < 1u64 << **bits).count();
                    println!("{name}\tsharded, {shards} shards, map version {}", record.map);
                    continue;
                }
                // The servers that keep its log beside the one that has it.
                let copies = if record.followers.is_empty() { String::new() } else { format!(", its log also on {}", record.followers.join(" and ")) };
                match (record.node.is_empty(), record.loaded) {
                    (true, _) => println!("{name}\tin the archive"),
                    (false, true) => println!("{name}\t{}{copies}", record.node),
                    (false, false) => println!("{name}\t{}, which has not taken it up yet{copies}", record.node),
                }
            }
            Ok(())
        }
        #[cfg(feature = "cluster")]
        "last-copy" => {
            let yes = take_flag(&mut args, "--yes");
            let name = one_name(&args, "last-copy <name> [--yes]")?;
            let cluster = env("DATABASE_CLUSTER").ok_or_else(|| "DATABASE_CLUSTER is not set: the directory the cluster's servers share".to_string())?;
            let catalog = hoie_database::cluster::Catalog::at(std::path::Path::new(&cluster), None).map_err(|e| e.to_string())?;
            print!("{}", hoie_database::cluster::last_copy(&catalog, &name, yes).map_err(|e| e.to_string())?);
            Ok(())
        }
        #[cfg(not(feature = "cluster"))]
        "move" | "route" | "attach" | "detach" | "shard" | "where" | "last-copy" => Err(format!("`database {command}` is in a build with the cluster feature: cargo build --release -p hoie-database --features cluster")),
        _ => Err("usage: database serve | ping | create [--shards <n>] <name> | drop <name> | password <name> | list | role ... | dump [name...] | restore [--replace] | check | checkpoint | stats | base [name...] | archive [name] [--commits] | recover <name> [--to <moment>] [--as <name>] [--replace]".to_string()),
    }
}

fn main() -> ExitCode {
    hoie_database::memory::configure();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let command = if args.is_empty() { String::new() } else { args.remove(0) };
    // Few threads, each with room for deeply nested expressions; the
    // blocking pool, where requests run, grows and shrinks with the load.
    let workers = std::thread::available_parallelism().map_or(2, |n| n.get().min(4));
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(workers).thread_stack_size(8 * 1024 * 1024).max_blocking_threads(256).enable_all().build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("database: cannot start: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(&command, args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("database: {message}");
            ExitCode::FAILURE
        }
    }
}
