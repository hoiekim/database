//! The router of a cluster: the one address its clients connect to.
//!
//! A connection's first bytes say which database it is for. In the
//! clear that is its greeting, which names the database. Under TLS it is
//! the name the client asks the server to prove, sent before anything
//! is encrypted: `db-<database>.<anything>`. The router reads that much,
//! looks the database up in the cluster's catalog, connects to the
//! server that has it, sends on what it read, and from then on copies
//! bytes each way.
//!
//! So the router holds no key, ends no TLS, sees no password that the
//! network did not see, and knows nothing of the protocol past its
//! first frame. A database that no server has is given to the one with
//! the fewest, which restores it from the archive when the greeting
//! reaches it: that is how a database nobody was using wakes.
//!
//! A sharded database is on no server: its shards are databases, each
//! routed as any is, and a connection that names the database itself is
//! sent to whichever server this router has sent the fewest such
//! connections lately, since any of them answers for it.
//!
//! A router keeps nothing that is not in the catalog. Any number run
//! side by side, and one that dies takes only its connections with it.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use database_protocol::error::{DbError, ErrorCode};
use database_protocol::message::{decode_request, encode_response, Request, Response, ROLE_SEPARATOR};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::cluster::{Catalog, Record};

#[derive(Clone, Debug)]
pub struct RouterConfig {
    pub listen: SocketAddr,
    /// The cluster's catalog (`DATABASE_CLUSTER`).
    pub cluster: PathBuf,
    /// How long a server has to take a connection before the next is
    /// tried, where another may be.
    pub connect_timeout: Duration,
    /// How the object store is reached, if the catalog is in one.
    /// `None`: as the environment says.
    pub objects: Option<crate::ObjectsConfig>,
}

impl RouterConfig {
    pub fn new(cluster: impl Into<PathBuf>) -> RouterConfig {
        RouterConfig { listen: SocketAddr::from(([127, 0, 0, 1], 0)), cluster: cluster.into(), connect_timeout: Duration::from_secs(3), objects: None }
    }
}

/// A running router.
pub struct Router {
    addr: SocketAddr,
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

/// What a connection has to say what it is for: as long as a server
/// gives it for its greeting.
const PATIENCE: Duration = Duration::from_secs(10);

/// The most that is read to learn a connection's database: a greeting
/// is at most this (`GREETING_FRAME`), and so is one record of TLS.
const MOST: usize = 16_384 + 5;

/// The prefix of a database's name in the name a TLS client asks for.
pub const NAME_PREFIX: &str = "db-";

/// The database a TLS connection is for, from the name in its first
/// message (`server_name`, RFC 6066): `db-shop.cluster.example` is for
/// `shop`. `None` if the message names no server, or one that is not a
/// database's: the connection is then for no database in particular.
fn named_in(hello: &[u8]) -> Option<String> {
    // Handshake type 1, a three-byte length, the version, 32 bytes of
    // randomness, then three lists to pass over.
    let mut at = hello.get(4..)?;
    at = at.get(2 + 32..)?;
    let session = *at.first()? as usize;
    at = at.get(1 + session..)?;
    let suites = u16::from_be_bytes([*at.first()?, *at.get(1)?]) as usize;
    at = at.get(2 + suites..)?;
    let compressions = *at.first()? as usize;
    at = at.get(1 + compressions..)?;
    let extensions = u16::from_be_bytes([*at.first()?, *at.get(1)?]) as usize;
    let mut at = at.get(2..2 + extensions)?;
    while at.len() >= 4 {
        let kind = u16::from_be_bytes([at[0], at[1]]);
        let len = u16::from_be_bytes([at[2], at[3]]) as usize;
        let body = at.get(4..4 + len)?;
        if kind == 0 {
            // A list of names, of which a host name (type 0) is the one.
            let mut names = body.get(2..)?;
            while names.len() >= 3 {
                let len = u16::from_be_bytes([names[1], names[2]]) as usize;
                let name = names.get(3..3 + len)?;
                if names[0] == 0 {
                    let host = std::str::from_utf8(name).ok()?;
                    return host.split('.').next()?.strip_prefix(NAME_PREFIX).map(str::to_string);
                }
                names = &names[3 + len..];
            }
            return None;
        }
        at = &at[4 + len..];
    }
    None
}

/// What was read of a connection to learn what it is for.
struct Opening {
    /// Every byte read so far, to be sent on.
    bytes: Vec<u8>,
    /// The database, if the connection names one.
    database: Option<String>,
    /// Whether an answer can be written that the client will read: it
    /// greeted in the clear.
    plain: bool,
}

async fn read_to(stream: &mut TcpStream, bytes: &mut Vec<u8>, to: usize) -> io::Result<()> {
    while bytes.len() < to {
        let mut chunk = [0u8; 2048];
        let most = chunk.len().min(to - bytes.len());
        let n = stream.read(&mut chunk[..most]).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    Ok(())
}

async fn opening(stream: &mut TcpStream) -> io::Result<Opening> {
    let mut bytes = Vec::with_capacity(512);
    read_to(stream, &mut bytes, 5).await?;
    if bytes[0] == 0x16 && bytes[1] == 0x03 {
        // One record of TLS, which holds the client's first message.
        let len = u16::from_be_bytes([bytes[3], bytes[4]]) as usize;
        if len > MOST {
            return Err(io::ErrorKind::InvalidData.into());
        }
        read_to(stream, &mut bytes, 5 + len).await?;
        let database = named_in(&bytes[5..]);
        return Ok(Opening { bytes, database, plain: false });
    }
    // A frame: its length, then a greeting.
    let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if len > MOST {
        return Err(io::ErrorKind::InvalidData.into());
    }
    read_to(stream, &mut bytes, 4 + len).await?;
    let database = match decode_request(&bytes[4..]) {
        Ok((Request::Hello { database, .. }, _)) => Some(database.split(ROLE_SEPARATOR).next().unwrap_or_default().to_string()).filter(|name| !name.is_empty()),
        _ => None,
    };
    Ok(Opening { bytes, database, plain: true })
}

/// The server a database should be reached at, and whether the catalog
/// was changed to say so. A database that no server has is given to the
/// one that has the fewest; one that was given to a server in `not`
/// (it did not answer) and has not been taken up there is given to
/// another.
pub(crate) fn placed(catalog: &Catalog, name: &str, not: &[String], recent: &Recent) -> io::Result<Option<String>> {
    for _ in 0..16 {
        let Some(now) = catalog.read(name)? else { return Ok(None) };
        // A sharded database is given to no server: any answers for it.
        if now.sharded() {
            return Ok(None);
        }
        if !now.node.is_empty() && (now.loaded || !not.contains(&now.node)) {
            return Ok(Some(now.node));
        }
        let loads: Vec<(String, usize)> = catalog.loads()?.into_iter().filter(|(node, _)| !not.contains(node)).collect();
        if loads.is_empty() {
            return Ok(None);
        }
        let nodes: Vec<String> = loads.iter().map(|(node, _)| node.clone()).collect();
        // The server that had it last may have kept its file, and has
        // it back at once; otherwise the one with the fewest: as many
        // as each said it has, and as many as this router gave it just
        // now, which it may not have said yet.
        let chosen = nodes.iter().position(|node| *node == now.last).unwrap_or_else(|| {
            let given = recent.given();
            (0..nodes.len()).min_by_key(|at| loads[*at].1 + given.iter().filter(|node| **node == nodes[*at]).count()).expect("there is a server")
        });
        let given = Record { epoch: 0, node: nodes[chosen].clone(), loaded: false, ..now.clone() };
        if catalog.swap(name, now.epoch, &given)? {
            recent.give(&given.node);
            return Ok(Some(given.node));
        }
        // Somebody else placed it meanwhile: read what they decided.
    }
    Ok(None)
}

/// The servers this router gave a database to in the last while. A
/// server says how many databases it has once it has them, and several
/// placed in a row would otherwise all go to the one that had fewest.
#[derive(Default)]
pub(crate) struct Recent(std::sync::Mutex<Vec<(std::time::Instant, String)>>);

impl Recent {
    /// How long a placement is counted for: longer than a server takes
    /// to say it has what it was given, where it was restored at all.
    const FOR: Duration = Duration::from_secs(10);

    fn give(&self, node: &str) {
        let mut recent = self.0.lock().unwrap();
        recent.retain(|(at, _)| at.elapsed() < Recent::FOR);
        recent.push((std::time::Instant::now(), node.to_string()));
    }

    fn given(&self) -> Vec<String> {
        let mut recent = self.0.lock().unwrap();
        recent.retain(|(at, _)| at.elapsed() < Recent::FOR);
        recent.iter().map(|(_, node)| node.clone()).collect()
    }
}

async fn refuse(stream: &mut TcpStream, plain: bool, why: &str) {
    // Under TLS there is nothing to say that the client would read
    // before it has proved the server: the connection closes.
    if plain {
        let payload = encode_response(&Response::Error(DbError::new(ErrorCode::Unavailable, why)));
        let mut frame = (payload.len() as u32).to_le_bytes().to_vec();
        frame.extend_from_slice(&payload);
        let _ = stream.write_all(&frame).await;
    }
}

async fn route(mut client: TcpStream, catalog: Arc<Catalog>, recent: Arc<Recent>, spread: Arc<Recent>, patience: Duration) {
    let Ok(Ok(opening)) = tokio::time::timeout(PATIENCE, opening(&mut client)).await else { return };
    let mut tried: Vec<String> = Vec::new();
    let server = loop {
        let target = match &opening.database {
            Some(name) => {
                let (catalog, name, not, recent) = (catalog.clone(), name.clone(), tried.clone(), recent.clone());
                match tokio::task::spawn_blocking(move || placed(&catalog, &name, &not, &recent)).await {
                    Ok(Ok(Some(node))) => Some(node),
                    Ok(Ok(None)) => None,
                    _ => return refuse(&mut client, opening.plain, "the cluster's catalog cannot be read").await,
                }
            }
            None => None,
        };
        // A connection for no database, or for one the cluster does not
        // have, goes to any server: for an administrator that is the
        // cluster, and anyone else is refused there as on one server.
        let target = match target {
            Some(node) => node,
            None => {
                let (reading, name) = (catalog.clone(), opening.database.clone());
                // A sharded database is on no server, and any answers
                // for it: its connections are spread over them.
                let read = tokio::task::spawn_blocking(move || {
                    let sharded = name.is_some_and(|name| reading.read(&name).ok().flatten().is_some_and(|record| record.sharded()));
                    (reading.nodes().unwrap_or_default(), sharded)
                });
                let (nodes, sharded) = read.await.unwrap_or_default();
                let mut nodes = nodes.into_iter().filter(|node| !tried.contains(node));
                let chosen = if sharded {
                    let given = spread.given();
                    let fewest = nodes.min_by_key(|node| given.iter().filter(|to| *to == node).count());
                    fewest.inspect(|node| spread.give(node))
                } else {
                    nodes.next()
                };
                match chosen {
                    Some(node) => node,
                    None => return refuse(&mut client, opening.plain, "no server of the cluster answers").await,
                }
            }
        };
        match tokio::time::timeout(patience, TcpStream::connect(&target)).await {
            Ok(Ok(server)) => break server,
            _ => {
                if tried.contains(&target) || tried.len() >= 8 {
                    return refuse(&mut client, opening.plain, &format!("the server that has this database ({target}) does not answer")).await;
                }
                tried.push(target);
            }
        }
    };
    let mut server = server;
    let _ = server.set_nodelay(true);
    if server.write_all(&opening.bytes).await.is_err() {
        return;
    }
    drop(opening);
    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
}

impl Router {
    pub async fn start(config: RouterConfig) -> io::Result<Router> {
        let catalog = Arc::new(Catalog::at(&config.cluster, config.objects.as_ref())?);
        let listener = TcpListener::bind(config.listen).await?;
        let addr = listener.local_addr()?;
        let (stop, mut stopping) = watch::channel(false);
        let patience = config.connect_timeout;
        // The databases it has just placed, and the connections for
        // sharded databases it has just sent on: each by server.
        let (recent, spread) = (Arc::new(Recent::default()), Arc::new(Recent::default()));
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    accepted = listener.accept() => accepted,
                    _ = stopping.changed() => return,
                };
                let Ok((stream, _)) = accepted else {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let _ = stream.set_nodelay(true);
                tokio::spawn(route(stream, catalog.clone(), recent.clone(), spread.clone(), patience));
            }
        });
        Ok(Router { addr, stop, task: Some(task) })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting. Connections that are open go on until they end.
    pub async fn stop(mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client's first message, as RFC 8446 lays it out, asking for `host`.
    fn client_hello(host: Option<&str>) -> Vec<u8> {
        let mut extensions = Vec::new();
        // Another extension first, to be passed over.
        extensions.extend_from_slice(&[0x00, 0x2b, 0x00, 0x03, 0x02, 0x03, 0x04]);
        if let Some(host) = host {
            let mut list = vec![0u8];
            list.extend_from_slice(&(host.len() as u16).to_be_bytes());
            list.extend_from_slice(host.as_bytes());
            let mut body = (list.len() as u16).to_be_bytes().to_vec();
            body.extend_from_slice(&list);
            extensions.extend_from_slice(&[0, 0]);
            extensions.extend_from_slice(&(body.len() as u16).to_be_bytes());
            extensions.extend_from_slice(&body);
        }
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[7; 32]);
        body.push(32);
        body.extend_from_slice(&[9; 32]);
        body.extend_from_slice(&[0, 2, 0x13, 0x01]);
        body.extend_from_slice(&[1, 0]);
        body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
        body.extend_from_slice(&extensions);
        let mut hello = vec![1, 0];
        hello.extend_from_slice(&(body.len() as u16).to_be_bytes());
        hello.extend_from_slice(&body);
        hello
    }

    // What a router remembers of its own placements is bounded by time,
    // also when it is never asked what it remembers.
    #[test]
    fn placements_are_forgotten_as_they_age() {
        let recent = Recent::default();
        let Some(long_ago) = std::time::Instant::now().checked_sub(Recent::FOR * 2) else { return };
        for _ in 0..1000 {
            recent.0.lock().unwrap().push((long_ago, "a:1".to_string()));
        }
        recent.give("b:1");
        assert_eq!(recent.0.lock().unwrap().len(), 1);
        assert_eq!(recent.given(), ["b:1"]);
    }

    #[test]
    fn the_database_is_read_from_the_name_a_tls_client_asks_for() {
        assert_eq!(named_in(&client_hello(Some("db-shop.cluster.example"))).as_deref(), Some("shop"));
        assert_eq!(named_in(&client_hello(Some("db-my_shop-2"))).as_deref(), Some("my_shop-2"));
        // A name that is not a database's, and no name at all.
        assert_eq!(named_in(&client_hello(Some("database.cluster.example"))), None);
        assert_eq!(named_in(&client_hello(None)), None);
        // Cut anywhere, it is no name and no panic.
        let whole = client_hello(Some("db-shop.cluster.example"));
        for cut in 0..whole.len() {
            let _ = named_in(&whole[..cut]);
        }
        for at in 0..whole.len() {
            let mut damaged = whole.clone();
            damaged[at] ^= 0xFF;
            let _ = named_in(&damaged);
        }
    }
}
