//! Object storage, for what servers share: the archive, and a cluster's
//! catalog. Built in by the `objects` feature.
//!
//! A server keeps its databases on its own disk. What it shares with
//! other servers is the archive, and in a cluster the catalog, and both
//! are directories unless told otherwise: on one machine a directory,
//! across machines a network file system every one of them mounts. Named
//! `s3://<bucket>/<prefix>` instead, either is kept in a bucket, and the
//! servers share nothing but the network.
//!
//! This is the S3 interface, spoken by Amazon's S3 and by what was made
//! to stand in for it. It is spoken here over a socket, with nothing but
//! the standard library, and `rustls` where the endpoint is `https` (the
//! `tls` feature): requests are signed as the interface asks (Signature
//! Version 4), and answers are read as far as these operations need.
//!
//! **What is asked of the store** is little, and is what makes it a
//! shared disk:
//!
//! - an object is there whole or not at all, and once a `PUT` is answered
//!   it is read by whoever asks next, wherever they ask from;
//! - a `PUT` with `If-None-Match: *` writes only if no object has the
//!   key, and of several made at once one succeeds. That is the
//!   catalog's whole protocol (`Catalog::swap`), as a hard link is on a
//!   file system. A store that ignores the header would let two servers
//!   each have a database, so a catalog is not opened on a store until
//!   it has been seen to refuse one (`Objects::check_conditional`).
//!
//! **The archive** is written through the engine's `Vfs`
//! (`ObjectVfs`). The archive writes each file under a name that ends in
//! `--writing`, syncs it and renames it. Here the bytes written are an
//! upload that nobody sees, in parts once there are enough of them, and
//! the rename completes it under the file's own name: whole or not at
//! all, as on a disk, without a copy. A file is read with ranged `GET`s:
//! a few megabytes ahead of what was asked for where a read goes on from
//! the one before, as a base or a log file is read from front to back,
//! and a little beyond it anywhere else, as a page of a layer is read.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use database_engine::vfs::{File, Vfs};

use crate::access::sha256;
pub use crate::ObjectsConfig;

/// Ends the name the archive writes a file under before it is whole
/// (`database_engine::archive`).
const WRITING: &str = "--writing";
/// The least an upload's part may be, but for the last: the interface's
/// rule is 5 MiB. Parts are this size.
const PART: usize = 8 << 20;
/// How far ahead of a read the bytes are fetched, where it goes on
/// forward from the one before: a log file or a base read from front to
/// back, or a layer's pages in their order.
const AHEAD: u64 = 8 << 20;
/// How much is fetched as a file is opened, and for a read anywhere
/// else: a page of a layer or a base, which is read where it is asked
/// for and not much beyond. At tens of megabytes a second from a store,
/// fetching `AHEAD` for one page would take longer than the request.
const NEAR: u64 = 128 << 10;
/// A request that takes this long, in microseconds, on average lately,
/// makes the store's requests worth making at once (`Objects::slow`).
const SLOW_MICROS: u64 = 1000;
/// How long a request may wait on the socket.
const PATIENCE: Duration = Duration::from_secs(60);
/// How many times a request is made again after an answer that says to
/// (the store is busy, or failed within), each after a longer wait.
const RETRIES: u32 = 4;

/// `s3://<bucket>/<prefix>` as its two parts, the prefix without a slash
/// at either end. `None` for anything that is not written so: a
/// directory.
pub fn location(text: &str) -> Option<(String, String)> {
    let rest = text.strip_prefix("s3://")?;
    let (bucket, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    Some((bucket.to_string(), prefix.trim_matches('/').to_string()))
}

/// `location` of a path, which is how a place is named in a
/// configuration.
pub fn location_of(path: &Path) -> Option<(String, String)> {
    location(path.to_str()?)
}

fn invalid(what: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, what.into())
}

enum Stream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.read(buf),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(stream) => stream.write(buf),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(stream) => stream.flush(),
            #[cfg(feature = "tls")]
            Stream::Tls(stream) => stream.flush(),
        }
    }
}

/// An answer, read whole.
#[derive(Debug)]
struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    /// What the store said went wrong, as it words it.
    fn error(&self, what: &str) -> io::Error {
        let body = String::from_utf8_lossy(&self.body);
        let said = tag(&body, "Code").map(|code| format!("{code}: {}", tag(&body, "Message").unwrap_or_default())).unwrap_or_default();
        let kind = match self.status {
            404 => io::ErrorKind::NotFound,
            401 | 403 => io::ErrorKind::PermissionDenied,
            _ => io::ErrorKind::Other,
        };
        io::Error::new(kind, format!("the object store answered {} to {what}{}{said}", self.status, if said.is_empty() { "" } else { ": " }))
    }
}

/// The text of the first `<name>…</name>` in `xml`.
fn tag(xml: &str, name: &str) -> Option<String> {
    tags(xml, name).into_iter().next()
}

/// The text of every `<name>…</name>` in `xml`, in order. What is read
/// this way has no element of that name inside itself.
fn tags(xml: &str, name: &str) -> Vec<String> {
    let (open, close) = (format!("<{name}>"), format!("</{name}>"));
    let mut found = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(end) = after.find(&close) else { break };
        found.push(unescape(&after[..end]));
        rest = &after[end + close.len()..];
    }
    found
}

fn unescape(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// Percent-encodes as the signature asks: everything but letters,
/// digits and `-._~`, and `/` where it separates the parts of a path.
fn encode(text: &str, slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            b'/' if !slash => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-SHA256 (RFC 2104).
fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&sha256(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = block.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(message);
    let mut outer: Vec<u8> = block.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&sha256(&inner));
    sha256(&outer)
}

/// A time as the signature writes it: `20130524T000000Z`.
fn stamp(seconds: u64) -> String {
    let (days, of_day) = (seconds / 86400, seconds % 86400);
    // The civil date of a day counted from 1970-01-01 (Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z", of_day / 3600, of_day % 3600 / 60, of_day % 60)
}

/// One request, before it is signed.
struct Request<'a> {
    method: &'a str,
    key: &'a str,
    query: Vec<(&'a str, String)>,
    /// Lowercase names. `host`, the date and the body's hash are added.
    headers: Vec<(&'a str, String)>,
    body: &'a [u8],
}

impl<'a> Request<'a> {
    fn new(method: &'a str, key: &'a str) -> Request<'a> {
        Request { method, key, query: Vec::new(), headers: Vec::new(), body: &[] }
    }

    fn query(mut self, name: &'a str, value: impl Into<String>) -> Self {
        self.query.push((name, value.into()));
        self
    }

    fn header(mut self, name: &'a str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn body(mut self, body: &'a [u8]) -> Self {
        self.body = body;
        self
    }
}

/// A bucket of a store, and how it is spoken to.
pub struct Objects {
    config: ObjectsConfig,
    bucket: String,
    host: String,
    port: u16,
    secure: bool,
    /// Whether the bucket is in the path (any store that was named) or
    /// in the host (Amazon's).
    in_path: bool,
    /// Connections that were answered whole and not closed.
    idle: Mutex<Vec<Stream>>,
    /// How long a request has taken lately, in microseconds: an average
    /// that weighs the newest an eighth (`slow`).
    took: AtomicU64,
    #[cfg(feature = "tls")]
    tls: Option<Arc<rustls::ClientConfig>>,
}

impl std::fmt::Debug for Objects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Objects({}://{}:{}/{})", if self.secure { "https" } else { "http" }, self.host, self.port, self.bucket)
    }
}

impl Objects {
    pub fn open(config: &ObjectsConfig, bucket: &str) -> io::Result<Objects> {
        if bucket.is_empty() {
            return Err(invalid("an object store is named s3://<bucket>/<prefix>: the bucket is missing"));
        }
        if config.access_key.is_empty() || config.secret_key.is_empty() {
            return Err(invalid("an object store is asked for with a key: set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"));
        }
        let (secure, host, port, in_path) = match &config.endpoint {
            None => (true, format!("{bucket}.s3.{}.amazonaws.com", config.region), 443, false),
            Some(endpoint) => {
                let (secure, rest) = match (endpoint.strip_prefix("https://"), endpoint.strip_prefix("http://")) {
                    (Some(rest), _) => (true, rest),
                    (_, Some(rest)) => (false, rest),
                    _ => return Err(invalid(format!("DATABASE_OBJECTS_ENDPOINT is {endpoint:?}: it begins http:// or https://"))),
                };
                let rest = rest.trim_end_matches('/');
                if rest.is_empty() || rest.contains('/') {
                    return Err(invalid(format!("DATABASE_OBJECTS_ENDPOINT is {endpoint:?}: it is a host, and a port if not the usual one, and nothing after")));
                }
                // An IPv6 address holds colons of its own, and takes
                // brackets, with or without a port after them.
                let (host, port) = match rest.rsplit_once(':') {
                    Some((host, port)) if !host.is_empty() && (!host.contains(':') || host.ends_with(']')) => (host, Some(port)),
                    _ => (rest, None),
                };
                let port = match port {
                    Some(port) => port.parse().map_err(|_| invalid(format!("DATABASE_OBJECTS_ENDPOINT is {endpoint:?}: {port:?} is not a port")))?,
                    None => if secure { 443 } else { 80 },
                };
                let host = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')).unwrap_or(host).to_string();
                if host.is_empty() {
                    return Err(invalid(format!("DATABASE_OBJECTS_ENDPOINT is {endpoint:?}: it names no host")));
                }
                (secure, host, port, true)
            }
        };
        #[cfg(not(feature = "tls"))]
        if secure {
            return Err(invalid("this server was built without TLS and cannot reach an object store over https: build it with `--features tls,objects`, or name a store that is reached over http in DATABASE_OBJECTS_ENDPOINT"));
        }
        #[cfg(feature = "tls")]
        let tls = if secure { Some(Arc::new(database_client::authorities(config.ca.as_deref()).map_err(|e| invalid(e.message))?)) } else { None };
        Ok(Objects {
            config: config.clone(),
            bucket: bucket.to_string(),
            host,
            port,
            secure,
            in_path,
            idle: Mutex::new(Vec::new()),
            took: AtomicU64::new(0),
            #[cfg(feature = "tls")]
            tls,
        })
    }

    fn connect(&self) -> io::Result<Stream> {
        let stream = TcpStream::connect((self.host.as_str(), self.port))?;
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.set_write_timeout(Some(PATIENCE))?;
        stream.set_nodelay(true)?;
        #[cfg(feature = "tls")]
        if let Some(tls) = &self.tls {
            let name = rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(|_| invalid(format!("{:?} is not a name a certificate can be for", self.host)))?;
            let connection = rustls::ClientConnection::new(tls.clone(), name).map_err(io::Error::other)?;
            return Ok(Stream::Tls(Box::new(rustls::StreamOwned::new(connection, stream))));
        }
        Ok(Stream::Plain(stream))
    }

    fn host_header(&self) -> String {
        // An IPv6 address is written in brackets here, and without them
        // where it is connected to.
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == if self.secure { 443 } else { 80 } {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// The request as it goes on the socket, signed for `now`.
    fn signed(&self, request: &Request, now: u64) -> Vec<u8> {
        let path = if self.in_path { format!("/{}/{}", self.bucket, request.key) } else { format!("/{}", request.key) };
        let path = encode(&path, false);
        let mut query: Vec<(String, String)> = request.query.iter().map(|(name, value)| (encode(name, true), encode(value, true))).collect();
        query.sort_unstable();
        let query = query.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("&");
        let (time, hash) = (stamp(now), hex(&sha256(request.body)));
        let date = &time[..8];
        let mut headers: Vec<(String, String)> = request.headers.iter().map(|(name, value)| (name.to_string(), value.trim().to_string())).collect();
        headers.push(("host".to_string(), self.host_header()));
        headers.push(("x-amz-content-sha256".to_string(), hash.clone()));
        headers.push(("x-amz-date".to_string(), time.clone()));
        if let Some(token) = &self.config.session_token {
            headers.push(("x-amz-security-token".to_string(), token.clone()));
        }
        headers.sort_unstable();
        let names = headers.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(";");
        let canonical = format!("{}\n{path}\n{query}\n{}\n{names}\n{hash}", request.method, headers.iter().map(|(name, value)| format!("{name}:{value}\n")).collect::<String>());
        let scope = format!("{date}/{}/s3/aws4_request", self.config.region);
        let to_sign = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", hex(&sha256(canonical.as_bytes())));
        let mut key = hmac(format!("AWS4{}", self.config.secret_key).as_bytes(), date.as_bytes());
        for part in [self.config.region.as_str(), "s3", "aws4_request"] {
            key = hmac(&key, part.as_bytes());
        }
        let signature = hex(&hmac(&key, to_sign.as_bytes()));
        let mut out = format!("{} {path}{}{query} HTTP/1.1\r\n", request.method, if query.is_empty() { "" } else { "?" });
        for (name, value) in &headers {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str(&format!("authorization: AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}\r\n", self.config.access_key));
        out.push_str(&format!("content-length: {}\r\n\r\n", request.body.len()));
        let mut out = out.into_bytes();
        out.extend_from_slice(request.body);
        out
    }

    /// Sends the request on `stream` and reads its answer. `Ok(None)`:
    /// the connection was closed before a byte of the answer came, as a
    /// connection kept from before may be.
    fn exchange(&self, stream: &mut Stream, bytes: &[u8], head: bool) -> io::Result<Option<(Answer, bool)>> {
        if let Err(e) = stream.write_all(bytes).and_then(|()| stream.flush()) {
            return if matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted) { Ok(None) } else { Err(e) };
        }
        let mut seen = Vec::with_capacity(4096);
        let mut buf = [0u8; 16 * 1024];
        let headers_end = loop {
            if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            let n = match stream.read(&mut buf) {
                Ok(n) => n,
                Err(e) if seen.is_empty() && matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::UnexpectedEof) => return Ok(None),
                Err(e) => return Err(e),
            };
            if n == 0 {
                return if seen.is_empty() { Ok(None) } else { Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the object store closed the connection within an answer")) };
            }
            seen.extend_from_slice(&buf[..n]);
            if seen.len() > 1 << 20 {
                return Err(io::Error::other("the object store's answer has no end to its headers"));
            }
        };
        let text = String::from_utf8_lossy(&seen[..headers_end]).into_owned();
        let mut lines = text.split("\r\n");
        let status: u16 = lines.next().and_then(|line| line.split(' ').nth(1)).and_then(|code| code.parse().ok()).ok_or_else(|| io::Error::other("the object store's answer is not HTTP"))?;
        let headers: Vec<(String, String)> = lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_string(), value.trim().to_string())).collect();
        let mut answer = Answer { status, headers, body: Vec::new() };
        let mut rest = seen.split_off(headers_end);
        let mut more = |stream: &mut Stream, into: &mut Vec<u8>| -> io::Result<()> {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the object store closed the connection within an answer"));
            }
            into.extend_from_slice(&buf[..n]);
            Ok(())
        };
        let mut keep = !answer.header("connection").is_some_and(|value| value.eq_ignore_ascii_case("close"));
        if head || status == 204 || status == 304 || status / 100 == 1 {
            // No body, whatever the headers say of one.
        } else if answer.header("transfer-encoding").is_some_and(|value| value.to_ascii_lowercase().contains("chunked")) {
            loop {
                let line_end = loop {
                    if let Some(at) = rest.windows(2).position(|w| w == b"\r\n") {
                        break at;
                    }
                    more(stream, &mut rest)?;
                };
                let size = std::str::from_utf8(&rest[..line_end]).ok().and_then(|line| usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).ok()).ok_or_else(|| io::Error::other("the object store's answer is not chunked as it says"))?;
                rest.drain(..line_end + 2);
                while rest.len() < size + 2 {
                    more(stream, &mut rest)?;
                }
                answer.body.extend_from_slice(&rest[..size]);
                rest.drain(..size + 2);
                if size == 0 {
                    break;
                }
            }
        } else if let Some(len) = answer.header("content-length").and_then(|len| len.parse::<usize>().ok()) {
            rest.reserve(len.saturating_sub(rest.len()));
            while rest.len() < len {
                more(stream, &mut rest)?;
            }
            rest.truncate(len);
            answer.body = rest;
        } else {
            // Until the connection closes.
            loop {
                let n = stream.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                rest.extend_from_slice(&buf[..n]);
            }
            answer.body = rest;
            keep = false;
        }
        Ok(Some((answer, keep)))
    }

    /// Makes the request and returns the answer, whatever its status.
    /// Again on a connection of its own if one kept from before was
    /// closed meanwhile, and after a wait if the store says it is busy.
    fn ask(&self, request: Request) -> io::Result<Answer> {
        Ok(self.ask_again(request)?.0)
    }

    /// Whether a request has taken long lately: a millisecond or more,
    /// against which starting a thread to make several at once costs
    /// little. A store in the same machine answers in less.
    pub fn slow(&self) -> bool {
        self.took.load(Ordering::Relaxed) >= SLOW_MICROS
    }

    /// `ask`, and whether the request was sent more than once: the store
    /// may then have done it the first time, and be answering the second.
    fn ask_again(&self, request: Request) -> io::Result<(Answer, bool)> {
        let began = std::time::Instant::now();
        let answered = self.ask_again_untimed(request);
        let took = u64::try_from(began.elapsed().as_micros()).unwrap_or(u64::MAX);
        let _ = self.took.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |before| Some(before - before / 8 + took / 8));
        answered
    }

    fn ask_again_untimed(&self, request: Request) -> io::Result<(Answer, bool)> {
        let mut again = false;
        let head = request.method == "HEAD";
        let mut wait = Duration::from_millis(100);
        for attempt in 0.. {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
            let bytes = self.signed(&request, now);
            let kept = self.idle.lock().unwrap().pop();
            let answered = match kept {
                Some(mut stream) => match self.exchange(&mut stream, &bytes, head) {
                    Ok(Some(answered)) => Some((stream, answered)),
                    // Closed, before the request was read or after it
                    // was done: there is no telling which.
                    _ => {
                        again = true;
                        None
                    }
                },
                None => None,
            };
            let (stream, (answer, keep)) = match answered {
                Some(answered) => answered,
                None => {
                    let mut stream = self.connect()?;
                    match self.exchange(&mut stream, &bytes, head)? {
                        Some(answered) => (stream, answered),
                        // A connection just made, and closed without an
                        // answer: the request may have been done all the
                        // same. Asked again, a few times.
                        None if attempt < RETRIES => {
                            again = true;
                            std::thread::sleep(wait);
                            wait *= 3;
                            continue;
                        }
                        None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the object store closed the connection without an answer")),
                    }
                }
            };
            if keep {
                let mut idle = self.idle.lock().unwrap();
                if idle.len() < 16 {
                    idle.push(stream);
                }
            }
            // Busy, or failed within, or two conditional writes met
            // (409): asked again.
            if matches!(answer.status, 500 | 502 | 503 | 504 | 429) && attempt < RETRIES {
                again = true;
                std::thread::sleep(wait);
                wait *= 3;
                continue;
            }
            return Ok((answer, again));
        }
        unreachable!("the loop returns")
    }

    /// The object's bytes, or those of `range` (first and last byte).
    /// `None` if there is no such object.
    pub fn get(&self, key: &str, range: Option<(u64, u64)>) -> io::Result<Option<Vec<u8>>> {
        let mut request = Request::new("GET", key);
        if let Some((first, last)) = range {
            request = request.header("range", format!("bytes={first}-{last}"));
        }
        let answer = self.ask(request)?;
        match (answer.status, range) {
            (206, _) | (200, None) => Ok(Some(answer.body)),
            // The whole of it, from a store that gives no ranges: the
            // bytes asked for are within, or the answer is not one.
            (200, Some((first, last))) => {
                let (first, end) = (usize::try_from(first).unwrap_or(usize::MAX), usize::try_from(last).unwrap_or(usize::MAX).saturating_add(1).min(answer.body.len()));
                match answer.body.get(first..end) {
                    Some(bytes) if !bytes.is_empty() => Ok(Some(bytes.to_vec())),
                    _ => Err(io::Error::other(format!("the object store gave all {} bytes of {key} where bytes {first} to {last} were asked for", answer.body.len()))),
                }
            }
            (404, _) => Ok(None),
            _ => Err(answer.error(&format!("a read of {key}"))),
        }
    }

    /// The object's first bytes, up to `most` of them, and its whole
    /// length: one request for both, and for a small object all there
    /// is to ask. `None` if there is no such object.
    pub fn begin(&self, key: &str, most: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        let answer = self.ask(Request::new("GET", key).header("range", format!("bytes=0-{}", most.max(1) - 1)))?;
        match answer.status {
            // `Content-Range: bytes 0-99/1234`.
            206 => {
                let len = answer.header("content-range").and_then(|range| range.rsplit_once('/')).and_then(|(_, len)| len.parse().ok());
                let len = len.ok_or_else(|| io::Error::other(format!("the object store did not say how long {key} is")))?;
                Ok(Some((answer.body, len)))
            }
            // The whole of it, from a store that gives no ranges.
            200 => {
                let len = answer.body.len() as u64;
                Ok(Some((answer.body, len)))
            }
            404 => Ok(None),
            // No byte to give: it is there, and empty.
            416 => Ok(self.head(key)?.map(|len| (Vec::new(), len))),
            _ => Err(answer.error(&format!("a read of {key}"))),
        }
    }

    /// The object's last `most` bytes, or all of it if it is shorter,
    /// and its whole length. `None` if there is no such object.
    #[cfg(feature = "cluster")]
    pub fn end(&self, key: &str, most: u64) -> io::Result<Option<(Vec<u8>, u64)>> {
        let answer = self.ask(Request::new("GET", key).header("range", format!("bytes=-{}", most.max(1))))?;
        match answer.status {
            // `Content-Range: bytes 1134-1233/1234`.
            206 => {
                let len = answer.header("content-range").and_then(|range| range.rsplit_once('/')).and_then(|(_, len)| len.parse().ok());
                let len = len.ok_or_else(|| io::Error::other(format!("the object store did not say how long {key} is")))?;
                Ok(Some((answer.body, len)))
            }
            // The whole of it, from a store that gives no ranges.
            200 => {
                let len = answer.body.len() as u64;
                Ok(Some((answer.body, len)))
            }
            404 => Ok(None),
            416 => Ok(self.head(key)?.map(|len| (Vec::new(), len))),
            _ => Err(answer.error(&format!("a read of {key}"))),
        }
    }

    /// The object's length, or `None` if there is no such object.
    pub fn head(&self, key: &str) -> io::Result<Option<u64>> {
        let answer = self.ask(Request::new("HEAD", key))?;
        match answer.status {
            200 => answer.header("content-length").and_then(|len| len.parse().ok()).map(Some).ok_or_else(|| io::Error::other(format!("the object store did not say how long {key} is"))),
            404 => Ok(None),
            _ => Err(answer.error(&format!("a look at {key}"))),
        }
    }

    /// Writes the object. With `new`, only if no object has the key:
    /// false, with nothing written, if one has.
    pub fn put(&self, key: &str, body: &[u8], new: bool) -> io::Result<bool> {
        let mut wait = Duration::from_millis(20);
        // Whether any try of this write went out more than once.
        let mut again = false;
        for attempt in 0.. {
            let mut request = Request::new("PUT", key).body(body);
            if new {
                request = request.header("if-none-match", "*");
            }
            let (answer, sent_again) = self.ask_again(request)?;
            again |= sent_again;
            match answer.status {
                200 | 201 | 204 => return Ok(true),
                // Sent twice, the first may be what took the key: then the
                // object is what this wrote. Records say who wrote them.
                412 if new && again => return Ok(self.get(key, None)?.is_some_and(|there| there == body)),
                412 if new => return Ok(false),
                // Another conditional write of the key is under way, and
                // has not said yet whether it took it.
                409 if new && attempt < RETRIES * 2 => {
                    std::thread::sleep(wait);
                    wait *= 2;
                }
                _ => return Err(answer.error(&format!("a write of {key}"))),
            }
        }
        unreachable!("the loop returns")
    }

    /// Removes the object. One that is not there is removed already.
    pub fn delete(&self, key: &str) -> io::Result<()> {
        let answer = self.ask(Request::new("DELETE", key))?;
        match answer.status {
            200 | 204 | 404 => Ok(()),
            _ => Err(answer.error(&format!("a removal of {key}"))),
        }
    }

    /// What is directly under `prefix`, which ends in a slash or is
    /// empty: the keys there, and the prefixes one part deeper, each
    /// without `prefix`, the latter without their slash.
    pub fn list(&self, prefix: &str) -> io::Result<(Vec<String>, Vec<String>)> {
        self.list_between(prefix, None, None)
    }

    /// `list`, of the names that sort after `after` and before `before`,
    /// where they are given: the listing is given in order, and is asked
    /// for from the first on; no further page is asked for once one
    /// reaches the second.
    pub fn list_between(&self, prefix: &str, after: Option<&str>, before: Option<&str>) -> io::Result<(Vec<String>, Vec<String>)> {
        let (mut keys, mut deeper) = (Vec::new(), Vec::new());
        let mut token: Option<String> = None;
        loop {
            let mut request = Request::new("GET", "").query("list-type", "2").query("delimiter", "/").query("prefix", prefix);
            if let Some(token) = &token {
                request = request.query("continuation-token", token.clone());
            } else if let Some(after) = after {
                request = request.query("start-after", format!("{prefix}{after}"));
            }
            let answer = self.ask(request)?;
            if answer.status != 200 {
                return Err(answer.error(&format!("a listing of {prefix}")));
            }
            let body = String::from_utf8_lossy(&answer.body).into_owned();
            let within = |full: String| full.strip_prefix(prefix).map(|name| name.trim_end_matches('/').to_string()).filter(|name| !name.is_empty());
            // A common prefix is written as a `Prefix` inside
            // `CommonPrefixes`; the listing's own is one outside it.
            for group in tags(&body, "CommonPrefixes") {
                deeper.extend(tags(&group, "Prefix").into_iter().filter_map(within));
            }
            keys.extend(tags(&body, "Key").into_iter().filter_map(within));
            token = tag(&body, "NextContinuationToken").filter(|_| tag(&body, "IsTruncated").as_deref() == Some("true"));
            if let Some(before) = before {
                let reached = keys.last().is_some_and(|last| last.as_str() >= before) || deeper.last().is_some_and(|last| last.as_str() >= before);
                if reached || token.is_none() {
                    keys.retain(|key| key.as_str() < before);
                    deeper.retain(|key| key.as_str() < before);
                    return Ok((keys, deeper));
                }
            }
            if token.is_none() {
                return Ok((keys, deeper));
            }
        }
    }

    fn begin_upload(&self, key: &str) -> io::Result<String> {
        let answer = self.ask(Request::new("POST", key).query("uploads", ""))?;
        if answer.status != 200 {
            return Err(answer.error(&format!("the beginning of an upload of {key}")));
        }
        tag(&String::from_utf8_lossy(&answer.body), "UploadId").ok_or_else(|| io::Error::other(format!("the object store began an upload of {key} without naming it")))
    }

    fn upload_part(&self, key: &str, upload: &str, number: usize, body: &[u8]) -> io::Result<String> {
        let answer = self.ask(Request::new("PUT", key).query("partNumber", number.to_string()).query("uploadId", upload).body(body))?;
        if answer.status != 200 {
            return Err(answer.error(&format!("part {number} of an upload of {key}")));
        }
        answer.header("etag").map(str::to_string).ok_or_else(|| io::Error::other(format!("the object store took part {number} of {key} without a tag for it")))
    }

    fn complete_upload(&self, key: &str, upload: &str, parts: &[String]) -> io::Result<()> {
        let mut body = String::from("<CompleteMultipartUpload>");
        for (i, etag) in parts.iter().enumerate() {
            body.push_str(&format!("<Part><PartNumber>{}</PartNumber><ETag>{}</ETag></Part>", i + 1, etag.replace('&', "&amp;").replace('"', "&quot;")));
        }
        body.push_str("</CompleteMultipartUpload>");
        let answer = self.ask(Request::new("POST", key).query("uploadId", upload).body(body.as_bytes()))?;
        // This one answers 200 and may still say, in its body, that it failed.
        if answer.status != 200 || tag(&String::from_utf8_lossy(&answer.body), "Code").is_some() {
            return Err(answer.error(&format!("the end of an upload of {key}")));
        }
        Ok(())
    }

    fn abort_upload(&self, key: &str, upload: &str) {
        let _ = self.ask(Request::new("DELETE", key).query("uploadId", upload));
    }

    /// Fails unless the store refuses a write that is to be made only if
    /// no object has the key, when one has: what a catalog rests on. A
    /// store that does not know the condition writes over the object and
    /// answers that it did.
    pub fn check_conditional(&self, prefix: &str) -> io::Result<()> {
        let key = format!("{prefix}conditional-writes");
        self.put(&key, b"this store refuses a write that is to be made only if no object has the key\n", false)?;
        if self.put(&key, b"", true)? {
            return Err(io::Error::other(format!(
                "the object store at {self:?} wrote over an object it was asked to write only if there was none (If-None-Match: *): a cluster's catalog cannot be kept in it, as two servers could each be given a database"
            )));
        }
        Ok(())
    }
}

/// An object store as the engine's file system, for the archive and for
/// what the archive does with one, which is not all a file system does:
/// see the module's words.
pub struct ObjectVfs {
    objects: Arc<Objects>,
    /// Files being written, by the name they are written under.
    writing: Mutex<HashMap<PathBuf, Arc<Upload>>>,
}

impl ObjectVfs {
    pub fn new(objects: Arc<Objects>) -> ObjectVfs {
        ObjectVfs { objects, writing: Mutex::new(HashMap::new()) }
    }
}

fn key_of(path: &Path) -> io::Result<String> {
    path.to_str().map(|key| key.trim_matches('/').to_string()).ok_or_else(|| invalid(format!("{} is not a name an object can have", path.display())))
}

fn prefix_of(dir: &Path) -> io::Result<String> {
    let key = key_of(dir)?;
    Ok(if key.is_empty() { key } else { format!("{key}/") })
}

fn unsupported(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, format!("an object store is not a file system: {what}"))
}

/// A file being written: bytes in order, sent in parts as they come, and
/// an object once it is given its name.
struct Upload {
    objects: Arc<Objects>,
    /// The key it will have: its name without `--writing`.
    key: String,
    state: Mutex<Uploading>,
}

#[derive(Default)]
struct Uploading {
    /// Written and not sent.
    pending: Vec<u8>,
    len: u64,
    upload: Option<String>,
    parts: Vec<String>,
    /// It is an object, or it was given up: nothing more is sent.
    done: bool,
}

impl Upload {
    /// Sends what is pending as the object, or as the upload's last
    /// part, and completes it.
    fn finish(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.done {
            return Err(unsupported("a file that could not be written whole is not given its name"));
        }
        match state.upload.clone() {
            None => {
                self.objects.put(&self.key, &state.pending, false)?;
            }
            Some(upload) => {
                if !state.pending.is_empty() || state.parts.is_empty() {
                    let number = state.parts.len() + 1;
                    let etag = self.objects.upload_part(&self.key, &upload, number, &state.pending)?;
                    state.parts.push(etag);
                    state.pending.clear();
                }
                self.objects.complete_upload(&self.key, &upload, &state.parts)?;
            }
        }
        state.done = true;
        state.pending = Vec::new();
        Ok(())
    }
}

impl Upload {
    fn write(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.done {
            return Err(unsupported("a file that was given up, or has its name already, is not written further"));
        }
        if offset != state.len {
            return Err(unsupported("a file is written from its beginning to its end, in order"));
        }
        state.pending.extend_from_slice(buf);
        state.len += buf.len() as u64;
        while state.pending.len() >= PART {
            let upload = match &state.upload {
                Some(upload) => upload.clone(),
                None => {
                    let upload = self.objects.begin_upload(&self.key)?;
                    state.upload = Some(upload.clone());
                    upload
                }
            };
            let number = state.parts.len() + 1;
            let etag = self.objects.upload_part(&self.key, &upload, number, &state.pending[..PART])?;
            state.parts.push(etag);
            state.pending.drain(..PART);
        }
        Ok(())
    }

    /// Gives it up: what was sent of it is taken back, as well as that
    /// can be done, and what was not is let go of.
    fn abandon(&self) {
        let mut state = self.state.lock().unwrap();
        if !state.done {
            state.done = true;
            state.pending = Vec::new();
            if let Some(upload) = state.upload.take() {
                self.objects.abort_upload(&self.key, &upload);
            }
        }
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        self.abandon();
    }
}

impl File for Upload {
    fn read_at(&self, _buf: &mut [u8], _offset: u64) -> io::Result<usize> {
        Err(unsupported("a file is not read while it is written"))
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let written = self.write(buf, offset);
        // A file the store would not take is not written further: its
        // writer begins again, under this name or another. A write this
        // refused itself, for where it was to go, sent nothing.
        if written.as_ref().is_err_and(|e| e.kind() != io::ErrorKind::Unsupported) {
            self.abandon();
        }
        written
    }
    /// Nothing: it is an object, and durable, once it has its name.
    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.state.lock().unwrap().len)
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if len == self.state.lock().unwrap().len {
            Ok(())
        } else {
            Err(unsupported("a file being written is not cut or grown"))
        }
    }
}

/// How many stretches of an object that were fetched are kept: one for
/// each of several readers of it at once, as a count over a database's
/// pages reads a layer from every core.
const WINDOWS: usize = 4;

/// An object, read.
struct Object {
    objects: Arc<Objects>,
    key: String,
    len: u64,
    /// The stretches last fetched, each with where in the object it
    /// begins, the newest first.
    windows: Mutex<Vec<(u64, Vec<u8>)>>,
    /// Its last bytes, where they were fetched as it was opened, and
    /// where they begin.
    tail: (u64, Vec<u8>),
}

impl Object {
    fn new(objects: Arc<Objects>, key: String, len: u64, first: Vec<u8>, tail: (u64, Vec<u8>)) -> Object {
        Object { objects, key, len, windows: Mutex::new(vec![(0, first)]), tail }
    }
}

impl File for Object {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if offset >= self.len || buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.len - offset) as usize;
        if offset >= self.tail.0 && offset + want as u64 <= self.tail.0 + self.tail.1.len() as u64 {
            let at = (offset - self.tail.0) as usize;
            buf[..want].copy_from_slice(&self.tail.1[at..at + want]);
            return Ok(want);
        }
        let goes_on = {
            let windows = self.windows.lock().unwrap();
            let mut goes_on = false;
            for (start, bytes) in windows.iter() {
                let end = start + bytes.len() as u64;
                if offset >= *start && offset + want as u64 <= end {
                    let at = (offset - start) as usize;
                    buf[..want].copy_from_slice(&bytes[at..at + want]);
                    return Ok(want);
                }
                // Forward of what was fetched, and not far: a file read
                // from front to back, or a layer's pages read in order
                // with others' between.
                goes_on |= offset >= *start && offset <= end.saturating_add(AHEAD);
            }
            goes_on
        };
        // An object no larger than what is fetched ahead is fetched
        // whole: one request, as one for a part of it would be, and none
        // after. Not held while the store is asked: other readers of the
        // object read what is fetched already, or ask for their own.
        let (from, ahead) = if self.len <= AHEAD { (0, self.len) } else if goes_on { (offset, AHEAD) } else { (offset, NEAR) };
        let last = (offset + want as u64).max(from + ahead).min(self.len) - 1;
        let bytes = self.objects.get(&self.key, Some((from, last)))?.ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("{} went from the object store while it was read", self.key)))?;
        let at = (offset - from) as usize;
        if bytes.len() < at + want {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("the object store gave {} bytes of {} where {} were asked for", bytes.len(), self.key, at + want)));
        }
        buf[..want].copy_from_slice(&bytes[at..at + want]);
        let mut windows = self.windows.lock().unwrap();
        windows.insert(0, (from, bytes));
        windows.truncate(WINDOWS);
        Ok(want)
    }

    fn write_at(&self, _buf: &[u8], _offset: u64) -> io::Result<()> {
        Err(unsupported("an object is not written into"))
    }

    fn sync(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.len)
    }

    fn set_len(&self, _len: u64) -> io::Result<()> {
        Err(unsupported("an object is not cut or grown"))
    }
}

impl Vfs for ObjectVfs {
    fn open(&self, path: &Path, create: bool) -> io::Result<Arc<dyn File>> {
        let key = key_of(path)?;
        if create {
            let Some(key) = key.strip_suffix(WRITING) else { return Err(unsupported("a file is written under a name that ends in --writing, and is an object once it is renamed")) };
            let upload = Arc::new(Upload { objects: self.objects.clone(), key: key.to_string(), state: Mutex::new(Uploading::default()) });
            // Whatever was being written under the name is given up, which
            // speaks to the store: after the lock is let go.
            let displaced = self.writing.lock().unwrap().insert(path.to_path_buf(), upload.clone());
            drop(displaced);
            return Ok(upload);
        }
        // Its length, and with it the bytes a reader begins with: a
        // file of the archive is small more often than not, and is then
        // read whole by the request that found it.
        match self.objects.begin(&key, NEAR)? {
            Some((first, len)) => Ok(Arc::new(Object::new(self.objects.clone(), key, len, first, (len, Vec::new())))),
            None => Err(io::Error::new(io::ErrorKind::NotFound, format!("no object {key}"))),
        }
    }

    /// Its first bytes and its last at once: two requests that take
    /// about as long as one.
    #[cfg(feature = "cluster")]
    fn open_with_tail(&self, path: &Path, tail: u64, most: u64) -> io::Result<Arc<dyn File>> {
        // What opening it fetches holds all of it; or the store answers
        // at once, and its end is read when it is asked for.
        if most <= NEAR || !self.objects.slow() {
            return self.open(path, false);
        }
        let key = key_of(path)?;
        let (first, last) = std::thread::scope(|scope| {
            let last = scope.spawn(|| self.objects.end(&key, tail));
            let first = self.objects.begin(&key, NEAR);
            (first, last.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
        });
        // The end is only fetched ahead: where its request failed, it is
        // read when it is asked for.
        match (first?, last.ok().flatten()) {
            (Some((first, len)), Some((last, also))) if also == len => {
                let at = len - last.len() as u64;
                Ok(Arc::new(Object::new(self.objects.clone(), key, len, first, (at, last))))
            }
            // Written again between the two: read as `open` reads it.
            (Some((first, len)), _) => Ok(Arc::new(Object::new(self.objects.clone(), key, len, first, (len, Vec::new())))),
            (None, _) => Err(io::Error::new(io::ErrorKind::NotFound, format!("no object {key}"))),
        }
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        // A file that was being written is an upload given up: the last
        // of it goes when its writer lets go of it.
        let writing = self.writing.lock().unwrap().remove(path);
        if let Some(upload) = writing {
            upload.abandon();
            return Ok(());
        }
        self.objects.delete(&key_of(path)?)
    }

    fn exists(&self, path: &Path) -> bool {
        key_of(path).and_then(|key| self.objects.head(&key)).is_ok_and(|found| found.is_some())
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        Ok(self.objects.list(&prefix_of(dir)?)?.0)
    }

    fn list_dirs(&self, dir: &Path) -> io::Result<Vec<String>> {
        Ok(self.objects.list(&prefix_of(dir)?)?.1)
    }

    #[cfg(feature = "cluster")]
    fn list_before(&self, dir: &Path, before: &str) -> io::Result<Vec<String>> {
        Ok(self.objects.list_between(&prefix_of(dir)?, None, Some(before))?.0)
    }

    #[cfg(feature = "cluster")]
    fn list_after(&self, dir: &Path, after: &str) -> io::Result<Vec<String>> {
        Ok(self.objects.list_between(&prefix_of(dir)?, Some(after), None)?.0)
    }

    #[cfg(feature = "cluster")]
    fn slow(&self) -> bool {
        self.objects.slow()
    }

    /// Nothing: a directory is the objects under its name.
    fn remove_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn create_dir_all(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    /// Nothing: a write or a removal that was answered is durable.
    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    /// A file whose writer gave up: its upload is given up with it.
    fn abandon(&self, path: &Path) {
        let writing = self.writing.lock().unwrap().remove(path);
        if let Some(upload) = writing {
            upload.abandon();
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        let writing = self.writing.lock().unwrap().remove(from);
        let Some(upload) = writing else { return Err(unsupported("only a file that was just written is given another name")) };
        if upload.key != key_of(to)? {
            return Err(unsupported("a file written under a name is given that name without --writing, and no other"));
        }
        upload.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> Objects {
        // The interface's own worked example of a signature.
        let config = ObjectsConfig { endpoint: None, region: "us-east-1".into(), access_key: "AKIAIOSFODNN7EXAMPLE".into(), secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(), session_token: None, ca: None };
        Objects { config, bucket: "examplebucket".into(), host: "examplebucket.s3.amazonaws.com".into(), port: 443, secure: true, in_path: false, idle: Mutex::new(Vec::new()), took: AtomicU64::new(0), #[cfg(feature = "tls")] tls: None }
    }

    // 2013-05-24T00:00:00Z.
    const THEN: u64 = 1_369_353_600;

    #[test]
    fn a_time_is_written_as_the_signature_writes_it() {
        assert_eq!(stamp(THEN), "20130524T000000Z");
        assert_eq!(stamp(0), "19700101T000000Z");
        assert_eq!(stamp(951_782_399), "20000228T235959Z");
        assert_eq!(stamp(951_782_400), "20000229T000000Z");
        assert_eq!(stamp(1_709_251_199), "20240229T235959Z");
        assert_eq!(stamp(4_102_444_799), "20991231T235959Z");
    }

    #[test]
    fn hmac_matches_the_standard_vectors() {
        // RFC 4231, cases 1, 2 and 6 (a key longer than a block).
        assert_eq!(hex(&hmac(&[0x0b; 20], b"Hi There")), "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7");
        assert_eq!(hex(&hmac(b"Jefe", b"what do ya want for nothing?")), "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
        assert_eq!(hex(&hmac(&[0xaa; 131], b"Test Using Larger Than Block-Size Key - Hash Key First")), "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
    }

    // The signatures the interface's documentation works out by hand
    // ("Signature Calculations for the Authorization Header: Transferring
    // Payload in a Single Chunk"): what a store checks a request against.
    #[test]
    fn requests_are_signed_as_the_interface_s_examples_are() {
        let objects = example();
        let signature = |request: Request| {
            let text = String::from_utf8_lossy(&objects.signed(&request, THEN)).into_owned();
            text.split("Signature=").nth(1).unwrap().split("\r\n").next().unwrap().to_string()
        };
        assert_eq!(signature(Request::new("GET", "test.txt").header("range", "bytes=0-9")), "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41");
        assert_eq!(signature(Request::new("GET", "").query("lifecycle", "")), "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543");
        assert_eq!(signature(Request::new("GET", "").query("max-keys", "2").query("prefix", "J")), "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7");
        assert_eq!(
            signature(Request::new("PUT", "test$file.text").header("date", "Fri, 24 May 2013 00:00:00 GMT").header("x-amz-storage-class", "REDUCED_REDUNDANCY").body(b"Welcome to Amazon S3.")),
            "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd"
        );
    }

    #[test]
    fn a_place_is_an_object_store_s_if_it_is_named_as_one() {
        assert_eq!(location("s3://bucket/a/b/"), Some(("bucket".into(), "a/b".into())));
        assert_eq!(location("s3://bucket"), Some(("bucket".into(), String::new())));
        assert_eq!(location("/var/lib/archive"), None);
        assert_eq!(location_of(Path::new("s3://bucket/archive")), Some(("bucket".into(), "archive".into())));
    }

    #[test]
    fn a_store_is_reached_at_an_address_of_any_kind() {
        let config = |endpoint: &str| ObjectsConfig { endpoint: Some(endpoint.into()), access_key: "key".into(), secret_key: "secret".into(), ..ObjectsConfig::default() };
        let at = |endpoint: &str| Objects::open(&config(endpoint), "bucket").map(|objects| (objects.host.clone(), objects.port, objects.host_header()));
        assert_eq!(at("http://minio.storage.svc:9000").unwrap(), ("minio.storage.svc".into(), 9000, "minio.storage.svc:9000".into()));
        assert_eq!(at("http://store/").unwrap(), ("store".into(), 80, "store".into()));
        assert_eq!(at("http://127.0.0.1:9000").unwrap(), ("127.0.0.1".into(), 9000, "127.0.0.1:9000".into()));
        // An IPv6 address: in brackets where it is written, not where it
        // is connected to.
        assert_eq!(at("http://[::1]:9000").unwrap(), ("::1".into(), 9000, "[::1]:9000".into()));
        assert_eq!(at("http://[::1]").unwrap(), ("::1".into(), 80, "[::1]".into()));
        for wrong in ["store:9000", "http://", "http://store/path", "http://store:port", "http://[]:9000"] {
            assert!(at(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_listing_is_read_for_its_keys_and_what_is_deeper() {
        let xml = "<ListBucketResult><Name>b</Name><Prefix>a/</Prefix><IsTruncated>true</IsTruncated><NextContinuationToken>t&amp;1</NextContinuationToken><Contents><Key>a/one</Key></Contents><Contents><Key>a/two&amp;three</Key></Contents><CommonPrefixes><Prefix>a/deep/</Prefix></CommonPrefixes></ListBucketResult>";
        assert_eq!(tags(xml, "Key"), ["a/one", "a/two&three"]);
        assert_eq!(tags(xml, "CommonPrefixes").iter().flat_map(|group| tags(group, "Prefix")).collect::<Vec<_>>(), ["a/deep/"]);
        assert_eq!(tag(xml, "NextContinuationToken").as_deref(), Some("t&1"));
    }
}
