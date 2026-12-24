//! A client of MySQL's protocol, as far as the benchmark speaks it to
//! TiDB (`docs/SCALING.md`, "How it is measured"): a connection and its
//! handshake, and statements sent as text, each answered with its rows
//! or with how many it changed. Nothing but `tokio`.
//!
//! A statement is written as the Postgres targets write theirs, with
//! `$1`, `$2` and so on for its values, and the values are written into
//! its text before it is sent: there are no prepared statements here.
//! TiDB plans a statement sent as text again each time it is sent, and
//! keeps no plan for it unless told to (`tidb_enable_non_prepared_plan_cache`,
//! which `My::connect` sets where the server has it).
//!
//! The handshake is protocol 4.1's, with `mysql_native_password`, or with
//! `caching_sha2_password` where the password is empty or already in the
//! server's cache; a server that asks for the full exchange of the second,
//! which wants TLS or a public key, is refused with what it asked.

use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt, BufStream};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

/// What the server said in refusing a statement, or what went wrong
/// between the two.
#[derive(Debug, Clone)]
pub struct MyError {
    /// The server's error number; 0 for one of the connection's own.
    pub code: u16,
    pub message: String,
}

impl std::fmt::Display for MyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

impl From<std::io::Error> for MyError {
    fn from(e: std::io::Error) -> Self {
        MyError { code: 0, message: e.to_string() }
    }
}

fn wrong(what: impl Into<String>) -> MyError {
    MyError { code: 0, message: what.into() }
}

impl MyError {
    /// Whether running the transaction again may succeed: a deadlock, a
    /// wait for a lock that ran out, and TiDB's conflicts between writes
    /// and of a schema that changed under it.
    pub fn retryable(&self) -> bool {
        matches!(self.code, 1205 | 1213 | 8002 | 8022 | 8028 | 9007)
    }
}

/// A value written into a statement.
#[derive(Clone, Copy, Debug)]
pub enum P<'a> {
    I(i64),
    S(&'a str),
}

impl From<i64> for P<'_> {
    fn from(n: i64) -> Self {
        P::I(n)
    }
}

impl<'a> From<&'a str> for P<'a> {
    fn from(s: &'a str) -> Self {
        P::S(s)
    }
}

impl<'a> From<&'a String> for P<'a> {
    fn from(s: &'a String) -> Self {
        P::S(s)
    }
}

/// `sql` with each `$n` replaced by the `n`th of `params`, a string
/// quoted and escaped as MySQL reads one in its default mode.
pub fn bind(sql: &str, params: &[P]) -> String {
    let mut out = String::with_capacity(sql.len() + 16 * params.len());
    let mut chars = sql.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c != '$' || !chars.peek().is_some_and(|(_, next)| next.is_ascii_digit()) {
            out.push(c);
            continue;
        }
        let mut n = 0usize;
        while let Some((_, digit)) = chars.peek().filter(|(_, d)| d.is_ascii_digit()) {
            n = n * 10 + digit.to_digit(10).unwrap() as usize;
            chars.next();
        }
        match params.get(n.wrapping_sub(1)) {
            Some(P::I(v)) => out.push_str(&v.to_string()),
            Some(P::S(s)) => {
                out.push('\'');
                for c in s.chars() {
                    match c {
                        '\'' => out.push_str("''"),
                        '\\' => out.push_str("\\\\"),
                        '\0' => out.push_str("\\0"),
                        c => out.push(c),
                    }
                }
                out.push('\'');
            }
            None => panic!("{sql}: no value for ${n}"),
        }
    }
    out
}

/// A row as the text protocol gives it: each value as text, or NULL.
#[derive(Debug, Clone)]
pub struct MyRow(pub Vec<Option<String>>);

impl MyRow {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// The value at `n`, a whole number: one with a fraction of zeros,
    /// as a decimal of whole value is written, is taken as one too.
    pub fn int(&self, n: usize) -> i64 {
        self.opt_int(n).unwrap_or_else(|| panic!("value {n} is NULL"))
    }

    pub fn opt_int(&self, n: usize) -> Option<i64> {
        let text = self.0[n].as_deref()?;
        let whole = text.split_once('.').filter(|(_, fraction)| fraction.bytes().all(|b| b == b'0')).map_or(text, |(whole, _)| whole);
        Some(whole.parse().unwrap_or_else(|_| panic!("value {n} is not a whole number: {text}")))
    }

    pub fn text(&self, n: usize) -> &str {
        self.0[n].as_deref().unwrap_or_else(|| panic!("value {n} is NULL"))
    }
}

/// What a statement came to.
enum Answer {
    Done { affected: u64 },
    Rows(Vec<MyRow>),
}

struct Wire {
    stream: BufStream<TcpStream>,
    seq: u8,
}

impl Wire {
    async fn read(&mut self) -> Result<Vec<u8>, MyError> {
        let mut payload = Vec::new();
        loop {
            let mut head = [0u8; 4];
            self.stream.read_exact(&mut head).await?;
            let len = u32::from_le_bytes([head[0], head[1], head[2], 0]) as usize;
            self.seq = head[3].wrapping_add(1);
            let at = payload.len();
            payload.resize(at + len, 0);
            self.stream.read_exact(&mut payload[at..]).await?;
            // A packet of the largest length is followed by more of it.
            if len < 0xFF_FFFF {
                return Ok(payload);
            }
        }
    }

    async fn write(&mut self, payload: &[u8]) -> Result<(), MyError> {
        let mut rest = payload;
        loop {
            let len = rest.len().min(0xFF_FFFF);
            let head = (len as u32).to_le_bytes();
            self.stream.write_all(&[head[0], head[1], head[2], self.seq]).await?;
            self.stream.write_all(&rest[..len]).await?;
            self.seq = self.seq.wrapping_add(1);
            rest = &rest[len..];
            if len < 0xFF_FFFF {
                break;
            }
        }
        self.stream.flush().await?;
        Ok(())
    }
}

/// A length-encoded integer at `at`, and where what follows it begins.
fn lenenc(bytes: &[u8], at: usize) -> Result<(Option<u64>, usize), MyError> {
    let short = || wrong("an answer ended within a number");
    let first = *bytes.get(at).ok_or_else(short)?;
    let wide = |n: usize| -> Result<u64, MyError> {
        let slice = bytes.get(at + 1..at + 1 + n).ok_or_else(short)?;
        let mut eight = [0u8; 8];
        eight[..n].copy_from_slice(slice);
        Ok(u64::from_le_bytes(eight))
    };
    match first {
        0xFB => Ok((None, at + 1)),
        0xFC => Ok((Some(wide(2)?), at + 3)),
        0xFD => Ok((Some(wide(3)?), at + 4)),
        0xFE => Ok((Some(wide(8)?), at + 9)),
        n => Ok((Some(u64::from(n)), at + 1)),
    }
}

fn error_of(packet: &[u8]) -> MyError {
    let code = u16::from_le_bytes([packet.get(1).copied().unwrap_or(0), packet.get(2).copied().unwrap_or(0)]);
    // After the code, `#` and a five-letter state under protocol 4.1.
    let message = if packet.get(3) == Some(&b'#') { packet.get(9..) } else { packet.get(3..) };
    MyError { code, message: String::from_utf8_lossy(message.unwrap_or_default()).into_owned() }
}

const LONG_PASSWORD: u32 = 1;
/// An `UPDATE` counts the rows it matched, as Postgres does, and not only
/// those whose values it changed.
const FOUND_ROWS: u32 = 2;
const CONNECT_WITH_DB: u32 = 8;
const PROTOCOL_41: u32 = 0x200;
const TRANSACTIONS: u32 = 0x2000;
const SECURE_CONNECTION: u32 = 0x8000;
const PLUGIN_AUTH: u32 = 0x8_0000;

/// SHA-1 (FIPS 180-4), which `mysql_native_password` is made of.
pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut message = data.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes(word.try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            (e, d, c, b, a) = (d, c, b.rotate_left(30), a, t);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// `mysql_native_password`'s answer to `scramble`: SHA1(password) XOR
/// SHA1(scramble, SHA1(SHA1(password))). Nothing for no password.
fn native(password: &str, scramble: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let once = sha1(password.as_bytes());
    let twice = sha1(&once);
    let mut salted = scramble.to_vec();
    salted.extend_from_slice(&twice);
    let mask = sha1(&salted);
    once.iter().zip(mask).map(|(a, b)| a ^ b).collect()
}

/// `caching_sha2_password`'s first answer: SHA256(password) XOR
/// SHA256(SHA256(SHA256(password)), scramble).
fn caching(password: &str, scramble: &[u8]) -> Vec<u8> {
    if password.is_empty() {
        return Vec::new();
    }
    let once = database_server::sha256(password.as_bytes());
    let twice = database_server::sha256(&once);
    let mut salted = twice.to_vec();
    salted.extend_from_slice(scramble);
    let mask = database_server::sha256(&salted);
    once.iter().zip(mask).map(|(a, b)| a ^ b).collect()
}

/// One connection.
pub struct MyConn {
    wire: Mutex<Wire>,
}

impl MyConn {
    /// Connects to `host:port` as `user`, to database `db` where one is
    /// named.
    pub async fn connect(address: &str, user: &str, password: &str, db: Option<&str>) -> Result<MyConn, MyError> {
        let stream = TcpStream::connect(address).await?;
        stream.set_nodelay(true)?;
        let mut wire = Wire { stream: BufStream::new(stream), seq: 0 };
        let greeting = wire.read().await?;
        if greeting.first() == Some(&0xFF) {
            return Err(error_of(&greeting));
        }
        if greeting.first() != Some(&10) {
            return Err(wrong(format!("{address} greets with protocol {:?}, not 10", greeting.first())));
        }
        // Version, to its NUL; the connection's id; eight bytes of the
        // scramble; a filler; the low capabilities; the character set;
        // the status; the high capabilities; the scramble's length; ten
        // reserved; the rest of the scramble; the plugin's name.
        let short = || wrong("the server's greeting ended early");
        let mut at = greeting[1..].iter().position(|b| *b == 0).ok_or_else(short)? + 2;
        at += 4;
        let mut scramble = greeting.get(at..at + 8).ok_or_else(short)?.to_vec();
        at += 8 + 1 + 2 + 1 + 2 + 2;
        let scramble_len = usize::from(*greeting.get(at).ok_or_else(short)?);
        at += 1 + 10;
        let more = scramble_len.saturating_sub(8).max(13);
        let rest = greeting.get(at..(at + more).min(greeting.len())).ok_or_else(short)?;
        // The scramble's twenty bytes, without the NUL that ends them.
        scramble.extend(rest.iter().take_while(|b| **b != 0));
        at += more;
        let plugin = greeting.get(at..).map(|name| String::from_utf8_lossy(name.split(|b| *b == 0).next().unwrap_or_default()).into_owned()).unwrap_or_default();
        let (plugin, answer) = match plugin.as_str() {
            "caching_sha2_password" => (plugin.clone(), caching(password, &scramble)),
            _ => ("mysql_native_password".to_string(), native(password, &scramble)),
        };
        let mut capabilities = LONG_PASSWORD | FOUND_ROWS | PROTOCOL_41 | TRANSACTIONS | SECURE_CONNECTION | PLUGIN_AUTH;
        if db.is_some() {
            capabilities |= CONNECT_WITH_DB;
        }
        let mut response = Vec::new();
        response.extend_from_slice(&capabilities.to_le_bytes());
        response.extend_from_slice(&(16u32 << 20).to_le_bytes());
        // utf8mb4.
        response.push(45);
        response.extend_from_slice(&[0u8; 23]);
        response.extend_from_slice(user.as_bytes());
        response.push(0);
        response.push(answer.len() as u8);
        response.extend_from_slice(&answer);
        if let Some(db) = db {
            response.extend_from_slice(db.as_bytes());
            response.push(0);
        }
        response.extend_from_slice(plugin.as_bytes());
        response.push(0);
        wire.write(&response).await?;
        loop {
            let packet = wire.read().await?;
            match packet.first() {
                Some(0x00) => break,
                Some(0xFF) => return Err(error_of(&packet)),
                // Asked to answer by another plugin, with a new scramble.
                Some(0xFE) => {
                    let mut parts = packet[1..].splitn(2, |b| *b == 0);
                    let asked = String::from_utf8_lossy(parts.next().unwrap_or_default()).into_owned();
                    let scramble: Vec<u8> = parts.next().unwrap_or_default().iter().copied().take_while(|b| *b != 0).collect();
                    let answer = match asked.as_str() {
                        "mysql_native_password" => native(password, &scramble),
                        "caching_sha2_password" => caching(password, &scramble),
                        other => return Err(wrong(format!("the server asks to be answered by {other}, which this client does not speak"))),
                    };
                    wire.write(&answer).await?;
                }
                // `caching_sha2_password`: 3 is "found in the cache", and an
                // OK follows; 4 asks for the password in full.
                Some(0x01) if packet.get(1) == Some(&3) => continue,
                Some(0x01) => return Err(wrong("the server asks for the password in full (caching_sha2_password without a cached entry), which needs TLS: give the user a mysql_native_password, or connect once with another client first")),
                other => return Err(wrong(format!("an answer to the handshake that begins {other:?}"))),
            }
        }
        Ok(MyConn { wire: Mutex::new(wire) })
    }

    async fn ask(&self, sql: &str) -> Result<Answer, MyError> {
        let mut wire = self.wire.lock().await;
        wire.seq = 0;
        let mut command = Vec::with_capacity(sql.len() + 1);
        command.push(0x03);
        command.extend_from_slice(sql.as_bytes());
        wire.write(&command).await?;
        let first = wire.read().await?;
        match first.first() {
            Some(0x00) => return Ok(Answer::Done { affected: lenenc(&first, 1)?.0.unwrap_or(0) }),
            Some(0xFF) => return Err(error_of(&first)),
            _ => {}
        }
        let columns = lenenc(&first, 0)?.0.unwrap_or(0) as usize;
        // The columns, then the EOF that ends them.
        for _ in 0..columns {
            wire.read().await?;
        }
        let ended = wire.read().await?;
        if ended.first() != Some(&0xFE) {
            return Err(wrong("the columns of an answer were not ended"));
        }
        let mut rows = Vec::new();
        loop {
            let packet = wire.read().await?;
            match packet.first() {
                Some(0xFE) if packet.len() < 9 => return Ok(Answer::Rows(rows)),
                Some(0xFF) => return Err(error_of(&packet)),
                _ => {}
            }
            let (mut values, mut at) = (Vec::with_capacity(columns), 0);
            for _ in 0..columns {
                let (len, after) = lenenc(&packet, at)?;
                match len {
                    None => {
                        values.push(None);
                        at = after;
                    }
                    Some(len) => {
                        let end = after + len as usize;
                        values.push(Some(String::from_utf8_lossy(packet.get(after..end).ok_or_else(|| wrong("a row ended within a value"))?).into_owned()));
                        at = end;
                    }
                }
            }
            rows.push(MyRow(values));
        }
    }

    pub async fn query(&self, sql: &str, params: &[P<'_>]) -> Result<Vec<MyRow>, MyError> {
        match self.ask(&bind(sql, params)).await? {
            Answer::Rows(rows) => Ok(rows),
            Answer::Done { .. } => Ok(Vec::new()),
        }
    }

    pub async fn query_one(&self, sql: &str, params: &[P<'_>]) -> Result<MyRow, MyError> {
        let mut rows = self.query(sql, params).await?;
        match rows.len() {
            1 => Ok(rows.pop().unwrap()),
            n => Err(wrong(format!("{n} rows where one was asked for: {sql}"))),
        }
    }

    /// How many rows the statement changed.
    pub async fn execute(&self, sql: &str, params: &[P<'_>]) -> Result<u64, MyError> {
        match self.ask(&bind(sql, params)).await? {
            Answer::Done { affected } => Ok(affected),
            Answer::Rows(rows) => Ok(rows.len() as u64),
        }
    }

    pub async fn batch_execute(&self, sql: &str) -> Result<(), MyError> {
        self.ask(sql).await.map(drop)
    }
}

/// A server that speaks MySQL's protocol, a connection for each worker.
pub struct My {
    pub clients: Vec<Arc<MyConn>>,
    /// Transactions run again because the server asked for it.
    pub retried: AtomicU64,
}

impl My {
    /// `connections` connections to database `db` at `address`, made if
    /// it is not there.
    pub async fn connect(address: &str, user: &str, password: &str, db: &str, connections: usize) -> Result<My, MyError> {
        let first = MyConn::connect(address, user, password, None).await?;
        first.batch_execute(&format!("CREATE DATABASE IF NOT EXISTS {db}")).await?;
        let mut clients = Vec::with_capacity(connections);
        for _ in 0..connections {
            let conn = MyConn::connect(address, user, password, Some(db)).await?;
            // Plans kept for statements sent as text, where TiDB has
            // them; another server refuses the name, which is no matter.
            let _ = conn.batch_execute("SET SESSION tidb_enable_non_prepared_plan_cache = ON").await;
            clients.push(Arc::new(conn));
        }
        Ok(My { clients, retried: AtomicU64::new(0) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_the_standard_vectors() {
        let hex = |bytes: [u8; 20]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")), "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
        assert_eq!(hex(sha1(&[b'a'; 1000])), "291e9a6c66994949b57ba5e650361e98fc36b1ba");
    }

    #[test]
    fn values_are_written_into_a_statement_where_it_numbers_them() {
        assert_eq!(bind("SELECT a FROM t WHERE k = $1 AND n = $2", &[P::S("x'y\\z"), P::I(-7)]), "SELECT a FROM t WHERE k = 'x''y\\\\z' AND n = -7");
        // `$10` is the tenth, not the first followed by a zero.
        let ten: Vec<P> = (1..=10).map(P::I).collect();
        assert_eq!(bind("$10 $1", &ten), "10 1");
        assert_eq!(bind("cost $ 5", &[]), "cost $ 5");
    }

    #[test]
    fn a_whole_number_is_read_also_where_written_as_a_decimal() {
        let row = MyRow(vec![Some("12".into()), Some("-3.00".into()), None]);
        assert_eq!((row.int(0), row.int(1), row.opt_int(2)), (12, -3, None));
    }

    #[test]
    fn a_native_password_answer_is_what_the_server_works_out() {
        // The server keeps SHA1(SHA1(password)) and checks that
        // SHA1(answer XOR SHA1(scramble, kept)) is what it keeps.
        let scramble = b"0123456789abcdefghij";
        let answer = native("secret", scramble);
        let kept = sha1(&sha1(b"secret"));
        let mut salted = scramble.to_vec();
        salted.extend_from_slice(&kept);
        let mask = sha1(&salted);
        let once: Vec<u8> = answer.iter().zip(mask).map(|(a, b)| a ^ b).collect();
        assert_eq!(sha1(&once), kept);
        assert!(native("", scramble).is_empty());
    }
}
