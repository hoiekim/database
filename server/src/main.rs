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
//!
//! The other commands connect to `DATABASE_HOST` (default `127.0.0.1`) on
//! the port of `DATABASE_LISTEN`, or through `DATABASE_SOCKET` if that is
//! set, with `DATABASE_ADMIN_PASSWORD`: run inside the server's container,
//! they need nothing else. Where `DATABASE_TLS_CERT` is set and no socket
//! is, they connect under TLS and take for the server whoever presents
//! exactly that certificate.

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::process::ExitCode;

use database_client::{Client, Config, DbError, Rights, Tls, DEFAULT_PORT};
use database_server::{Server, ServerConfig, TlsConfig};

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
    Client::connect(config).await.map_err(|e| e.to_string())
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
    if let Some(ms) = env("DATABASE_SLOW_MS") {
        config.slow_statement = Some(std::time::Duration::from_millis(ms.parse().map_err(|_| "DATABASE_SLOW_MS is not a number of milliseconds".to_string())?));
    }
    let (data_dir, tls) = (config.data_dir.clone(), config.tls.clone());
    let server = Server::start(config).await.map_err(|e| format!("cannot start: {e}"))?;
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
            let password = new_password(&mut args)?;
            let name = one_name(&args, "create [--if-not-exists] <name>")?;
            let client = admin().await?;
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
        _ => Err("usage: database serve | ping | create <name> | drop <name> | password <name> | list | role ... | dump [name...] | restore [--replace] | check | checkpoint | stats".to_string()),
    }
}

fn main() -> ExitCode {
    database_server::memory::configure();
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
