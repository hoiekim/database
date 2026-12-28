//! An object store for the tests to keep things in.
//!
//! With `DATABASE_TEST_OBJECTS_ENDPOINT` in the environment it is a real
//! one, at that address: `DATABASE_TEST_OBJECTS_BUCKET` names a bucket,
//! made if it is not there, and the keys are the environment's as ever. The
//! continuous build runs the tests that way, against a store that checks
//! every request's signature. Each test keeps to a prefix of its own.
//!
//! Without, it is the stand-in below: the part of the interface the
//! server speaks, held in memory, behind a socket. It answers as a store
//! does, and can be told to fail as one does: to answer that it is busy,
//! to do what it was asked and close the connection without saying so,
//! or to know nothing of conditions and write over what is there.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hoie_database::ObjectsConfig;

/// What the stand-in lists at a time, so that a listing of any length is
/// read in more than one answer.
const PAGE: usize = 50;

#[derive(Default)]
pub struct Faults {
    /// The next this-many requests are answered 503.
    pub busy: AtomicUsize,
    /// The next this-many writes are made, and the connection closed
    /// without an answer.
    pub silent: AtomicUsize,
    /// The next this-many requests are not done, and the connection is
    /// closed without an answer.
    pub dropped: AtomicUsize,
    /// A write that is to be made only if the key is free is made anyway.
    pub unconditional: AtomicBool,
    /// A read of some bytes of an object is answered with all of it.
    pub no_ranges: AtomicBool,
    /// How long a write of what a server says of itself takes, in
    /// milliseconds.
    pub slow_nodes: AtomicU64,
    /// How long a write of anything under the archive takes, in
    /// milliseconds: an archive that is behind what was committed.
    pub slow_archive: AtomicU64,
    /// Uploads begun and neither completed nor given up: counted
    /// before the answer goes out, on which a test reads it.
    pub uploads: AtomicUsize,
    /// Requests answered, ever.
    pub requests: AtomicU64,
    /// How long every request waits before it is answered, in
    /// microseconds: what a store across a network takes. Requests made
    /// at once wait at once.
    pub latency: AtomicU64,
}

#[derive(Default)]
struct Held {
    objects: BTreeMap<String, Vec<u8>>,
    uploads: HashMap<String, BTreeMap<usize, Vec<u8>>>,
    next_upload: u64,
}

/// A store, and a place in it that is this test's alone.
pub struct Store {
    pub config: ObjectsConfig,
    pub bucket: String,
    /// The prefix, without a slash at either end.
    pub prefix: String,
    /// The stand-in's faults; `None` of a real store, which has its own.
    pub faults: Option<Arc<Faults>>,
}

impl Store {
    pub fn new() -> Store {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let prefix = format!("test-{}-{}-{nanos}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        if let Ok(endpoint) = std::env::var("DATABASE_TEST_OBJECTS_ENDPOINT") {
            let bucket = std::env::var("DATABASE_TEST_OBJECTS_BUCKET").expect("DATABASE_TEST_OBJECTS_BUCKET names the bucket to test in");
            let config = ObjectsConfig { endpoint: Some(endpoint), ..ObjectsConfig::from_env() };
            // The bucket is made if it is not there: a write of the
            // bucket's own name is how the interface makes one.
            static MADE: std::sync::Once = std::sync::Once::new();
            MADE.call_once(|| {
                let _ = hoie_database::objects::Objects::open(&config, &bucket).and_then(|objects| objects.put("", b"", false));
            });
            return Store { config, bucket, prefix, faults: None };
        }
        let faults = Arc::new(Faults::default());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (held, serving) = (Arc::new(Mutex::new(Held::default())), faults.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (held, faults) = (held.clone(), serving.clone());
                std::thread::spawn(move || serve(stream, &held, &faults));
            }
        });
        let config = ObjectsConfig { endpoint: Some(format!("http://127.0.0.1:{port}")), region: "us-east-1".into(), access_key: "test".into(), secret_key: "test".into(), session_token: None, ca: None };
        Store { config, bucket: "bucket".into(), prefix, faults: Some(faults) }
    }

    /// Whether this is the stand-in, whose faults a test can ask for.
    pub fn stands_in(&self) -> bool {
        self.faults.is_some()
    }

    /// `s3://<bucket>/<prefix>/<name>`, as a configuration names a place.
    pub fn place(&self, name: &str) -> std::path::PathBuf {
        format!("s3://{}/{}/{name}", self.bucket, self.prefix).into()
    }
}

fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let (mut out, mut i) = (Vec::new(), 0);
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                out.push(u8::from_str_radix(&text[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn answer(stream: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &[u8], head: bool) -> bool {
    let mut out = format!("HTTP/1.1 {status}\r\n");
    for (name, value) in headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    if !status.starts_with("204") {
        out.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    if !head && !status.starts_with("204") {
        out.extend_from_slice(body);
    }
    stream.write_all(&out).is_ok()
}

fn failure(stream: &mut TcpStream, status: &str, code: &str, head: bool) -> bool {
    answer(stream, status, &[], format!("<?xml version=\"1.0\"?><Error><Code>{code}</Code><Message>the stand-in says {code}</Message></Error>").as_bytes(), head)
}

fn serve(mut stream: TcpStream, held: &Mutex<Held>, faults: &Faults) {
    let mut seen: Vec<u8> = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let end = loop {
            if let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
                break at + 4;
            }
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                _ => return,
            }
        };
        let text = String::from_utf8_lossy(&seen[..end]).into_owned();
        let mut lines = text.split("\r\n");
        let mut first = lines.next().unwrap_or("").split(' ');
        let (method, target) = (first.next().unwrap_or("").to_string(), first.next().unwrap_or("").to_string());
        let headers: HashMap<String, String> = lines.filter_map(|line| line.split_once(':')).map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string())).collect();
        let len: usize = headers.get("content-length").and_then(|len| len.parse().ok()).unwrap_or(0);
        while seen.len() < end + len {
            match stream.read(&mut buf) {
                Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                _ => return,
            }
        }
        let body = seen[end..end + len].to_vec();
        seen.drain(..end + len);
        let head = method == "HEAD";
        faults.requests.fetch_add(1, Ordering::Relaxed);
        let latency = faults.latency.load(Ordering::Relaxed);
        if latency > 0 {
            std::thread::sleep(std::time::Duration::from_micros(latency));
        }
        if std::env::var_os("DATABASE_TEST_OBJECTS_TRACE").is_some() {
            let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            eprintln!("store: {}.{:03} {method} {target} {}", at.as_secs() % 1000, at.subsec_millis(), headers.get("range").map_or("", |range| range.as_str()));
        }
        // A request is signed, or it is nobody's.
        if !headers.get("authorization").is_some_and(|value| value.starts_with("AWS4-HMAC-SHA256 ")) || !headers.contains_key("x-amz-content-sha256") {
            if !failure(&mut stream, "403 Forbidden", "AccessDenied", head) {
                return;
            }
            continue;
        }
        if faults.dropped.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1)).is_ok() {
            return;
        }
        if faults.busy.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1)).is_ok() {
            if !failure(&mut stream, "503 Service Unavailable", "SlowDown", head) {
                return;
            }
            continue;
        }
        let (path, query) = target.split_once('?').unwrap_or((&target, ""));
        let query: HashMap<String, String> = query.split('&').filter(|pair| !pair.is_empty()).map(|pair| pair.split_once('=').unwrap_or((pair, ""))).map(|(name, value)| (decode(name), decode(value))).collect();
        // The bucket is the first part of the path.
        let key = decode(path.trim_start_matches('/').split_once('/').map_or("", |(_, key)| key));
        let slow = faults.slow_nodes.load(Ordering::Relaxed);
        if slow > 0 && method == "PUT" && key.contains("/nodes/") {
            std::thread::sleep(std::time::Duration::from_millis(slow));
        }
        let slow = faults.slow_archive.load(Ordering::Relaxed);
        if slow > 0 && matches!(method.as_str(), "PUT" | "POST") && key.contains("/archive/") {
            std::thread::sleep(std::time::Duration::from_millis(slow));
        }
        let mut held = held.lock().unwrap();
        let sent = match (method.as_str(), key.is_empty()) {
            ("GET", true) => {
                let prefix = query.get("prefix").cloned().unwrap_or_default();
                let after = query.get("continuation-token").or(query.get("start-after")).cloned().unwrap_or_default();
                let delimited = query.get("delimiter").is_some_and(|delimiter| delimiter == "/");
                // Each key under the prefix is itself, or the group it is
                // deeper in: in order, each once.
                let mut entries: Vec<(String, bool)> = Vec::new();
                for key in held.objects.keys().filter(|key| key.starts_with(&prefix)) {
                    let rest = &key[prefix.len()..];
                    let entry = match rest.find('/') {
                        Some(at) if delimited => (format!("{prefix}{}", &rest[..=at]), true),
                        _ => (key.clone(), false),
                    };
                    if entries.last() != Some(&entry) {
                        entries.push(entry);
                    }
                }
                let entries: Vec<_> = entries.into_iter().filter(|(name, _)| *name > after).collect();
                let truncated = entries.len() > PAGE;
                let mut xml = format!("<?xml version=\"1.0\"?><ListBucketResult><Prefix>{}</Prefix><IsTruncated>{truncated}</IsTruncated>", escape(&prefix));
                for (name, group) in entries.iter().take(PAGE) {
                    xml.push_str(&if *group { format!("<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>", escape(name)) } else { format!("<Contents><Key>{}</Key></Contents>", escape(name)) });
                }
                if truncated {
                    xml.push_str(&format!("<NextContinuationToken>{}</NextContinuationToken>", escape(&entries[PAGE - 1].0)));
                }
                xml.push_str("</ListBucketResult>");
                answer(&mut stream, "200 OK", &[], xml.as_bytes(), head)
            }
            ("GET" | "HEAD", false) => match held.objects.get(&key) {
                None => failure(&mut stream, "404 Not Found", "NoSuchKey", head),
                Some(bytes) => match headers.get("range").filter(|_| !faults.no_ranges.load(Ordering::Relaxed)).and_then(|range| range.strip_prefix("bytes=")).and_then(|range| range.split_once('-')) {
                    Some((first, last)) => {
                        // `bytes=-N`: the last N.
                        let (first, last) = match first {
                            "" => (bytes.len().saturating_sub(last.parse().unwrap_or(0)), bytes.len().saturating_sub(1)),
                            first => (first.parse().unwrap_or(0), last.parse::<usize>().unwrap_or(usize::MAX).min(bytes.len().saturating_sub(1))),
                        };
                        if first >= bytes.len() {
                            failure(&mut stream, "416 Range Not Satisfiable", "InvalidRange", head)
                        } else {
                            answer(&mut stream, "206 Partial Content", &[("Content-Range", format!("bytes {first}-{last}/{}", bytes.len()))], &bytes[first..=last], head)
                        }
                    }
                    None => answer(&mut stream, "200 OK", &[], bytes, head),
                },
            },
            ("PUT", false) => match (query.get("uploadId"), query.get("partNumber").and_then(|number| number.parse::<usize>().ok())) {
                (Some(upload), Some(number)) => match held.uploads.get_mut(upload) {
                    Some(parts) => {
                        parts.insert(number, body);
                        answer(&mut stream, "200 OK", &[("ETag", format!("\"part-{number}\""))], b"", head)
                    }
                    None => failure(&mut stream, "404 Not Found", "NoSuchUpload", head),
                },
                _ => {
                    let conditional = headers.get("if-none-match").is_some_and(|value| value == "*") && !faults.unconditional.load(Ordering::Relaxed);
                    if conditional && held.objects.contains_key(&key) {
                        failure(&mut stream, "412 Precondition Failed", "PreconditionFailed", head)
                    } else {
                        held.objects.insert(key, body);
                        // Made, and this once never answered.
                        if faults.silent.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1)).is_ok() {
                            return;
                        }
                        answer(&mut stream, "200 OK", &[("ETag", "\"whole\"".to_string())], b"", head)
                    }
                }
            },
            ("POST", false) if query.contains_key("uploads") => {
                held.next_upload += 1;
                let upload = format!("upload-{}", held.next_upload);
                held.uploads.insert(upload.clone(), BTreeMap::new());
                faults.uploads.store(held.uploads.len(), Ordering::Relaxed);
                answer(&mut stream, "200 OK", &[], format!("<?xml version=\"1.0\"?><InitiateMultipartUploadResult><UploadId>{upload}</UploadId></InitiateMultipartUploadResult>").as_bytes(), head)
            }
            ("POST", false) => match query.get("uploadId").and_then(|upload| held.uploads.remove(upload)) {
                Some(parts) => {
                    faults.uploads.store(held.uploads.len(), Ordering::Relaxed);
                    // Every part but the last is as large as the interface asks.
                    let sizes: Vec<usize> = parts.values().map(Vec::len).collect();
                    let said = String::from_utf8_lossy(&body).matches("<Part>").count();
                    if said != parts.len() || sizes.iter().rev().skip(1).any(|size| *size < 5 << 20) {
                        failure(&mut stream, "400 Bad Request", "EntityTooSmall", head)
                    } else {
                        held.objects.insert(key, parts.into_values().flatten().collect());
                        answer(&mut stream, "200 OK", &[], b"<?xml version=\"1.0\"?><CompleteMultipartUploadResult></CompleteMultipartUploadResult>", head)
                    }
                }
                None => failure(&mut stream, "404 Not Found", "NoSuchUpload", head),
            },
            ("DELETE", false) => {
                match query.get("uploadId") {
                    Some(upload) => drop(held.uploads.remove(upload)),
                    None => drop(held.objects.remove(&key)),
                }
                faults.uploads.store(held.uploads.len(), Ordering::Relaxed);
                answer(&mut stream, "204 No Content", &[], b"", head)
            }
            _ => failure(&mut stream, "400 Bad Request", "InvalidRequest", head),
        };
        drop(held);
        if !sent {
            return;
        }
    }
}
