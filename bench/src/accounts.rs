//! One user's account list: the mail application's statement that counts
//! a user's mail per address, over the whole of it.
//!
//! ```text
//! ./target/release/bench --accounts
//! BENCH_SERVER_CPUS=1 ./target/release/bench --accounts
//! ```
//!
//! One user with 14,914 mails (`BENCH_ACCOUNTS_MAILS`), 150 addresses of
//! the user's own on three domains and 2,000 outside ones; 8% sent, 5%
//! spam, 1% expunged; bodies of 2 to 60 kB. The statement keeps the mail
//! that is neither expunged, a draft nor spam, counts it once under each
//! address it was sent to, keeps the addresses on the user's domains, and
//! gives for each the mails, the unread, the saved and the newest date,
//! newest first.
//!
//! It is run three ways: on this server over the rows, as the mail
//! application sends it (`mails_user_date`, `each`, `group_by`); on this
//! server from a summary index that keeps those totals; and on Postgres,
//! over its rows, where Postgres is installed. Each is timed as the
//! client sees it, with the server's own CPU per statement beside it
//! (Linux), and the two answers of this server must be the same. Then
//! what keeping the summary costs a write: single durable inserts and
//! flag changes, without the index and with it.

use std::time::{Duration, Instant};

use database_client::*;

use crate::{cpu_between, micros, server_cpu, start_ours, start_postgres};

const OWN: u64 = 150;
const OUTSIDE: u64 = 2_000;
const DOMAINS: [&str; 3] = ["home.example", "work.example", "shop.example"];
const USER: [u8; 16] = [7; 16];
const USER_TEXT: &str = "07070707-0707-0707-0707-070707070707";

fn mails() -> u64 {
    std::env::var("BENCH_ACCOUNTS_MAILS").ok().and_then(|n| n.parse().ok()).unwrap_or(14_914)
}

fn mix(n: u64) -> u64 {
    let mut z = n.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// One mail of the user's, made from its number alone.
struct Mail {
    id: [u8; 16],
    date: i64,
    from: String,
    to: Vec<String>,
    cc: Vec<String>,
    envelope_to: Option<String>,
    sent: bool,
    spam: bool,
    expunged: bool,
    read: bool,
    saved: bool,
    body: String,
}

fn mail(n: u64) -> Mail {
    let r = mix(n);
    let sent = r % 100 < 8;
    let spam = !sent && (r >> 8) % 100 < 5;
    let expunged = (r >> 16) % 100 < 1;
    let own = |k: u64| format!("user{}@{}", k % OWN, DOMAINS[(k % 3) as usize]);
    let outside = |k: u64| format!("person{}@far{}.example", k % OUTSIDE, k % 97);
    let (me, them) = (own(mix(r >> 24) % 1_000_003), outside(mix(r >> 32) % 1_000_003));
    // A mail in ten is to two, and one in ten has a copy to another.
    let second = (r >> 44).is_multiple_of(10).then(|| if sent { outside(r >> 47) } else { own(r >> 47) });
    let copy = (r >> 52).is_multiple_of(10).then(|| outside(r >> 55));
    let (from, mut to) = if sent { (me.clone(), vec![them]) } else { (them, vec![me.clone()]) };
    to.extend(second);
    let len = 2_000 + (mix(n ^ 0x55) % 58_000) as usize;
    let words = "the quick brown fox jumps over the lazy dog and keeps on running ";
    let body = words.repeat(len / words.len() + 1)[..len].to_string();
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&mix(n ^ 0xabc).to_be_bytes());
    id[8..].copy_from_slice(&n.to_be_bytes());
    Mail {
        id,
        date: 1_700_000_000_000_000 + n as i64 * 1_000_000_000,
        from,
        to,
        cc: copy.into_iter().collect(),
        envelope_to: (!sent).then_some(me),
        sent,
        spam,
        expunged,
        read: !(r >> 60).is_multiple_of(3),
        saved: (r >> 58).is_multiple_of(20),
        body,
    }
}

fn parties(addresses: &[String]) -> serde_json::Value {
    serde_json::Value::Array(addresses.iter().map(|a| serde_json::json!({"name": "Some Name", "address": a})).collect())
}

// ------------------------------------------------------------ this server

fn recipients() -> Expr {
    col("to_address").json_pluck("address").list_concat(col("cc_address").json_pluck("address")).list_concat(col("bcc_address").json_pluck("address")).list_concat(col("envelope_to").json_pluck("address"))
}

fn on_own_domains(address: Expr) -> Expr {
    any(DOMAINS.iter().map(|d| address.clone().ilike(format!("%@{d}")).or(address.clone().lower().eq(val(*d)))))
}

fn kept() -> Expr {
    col("expunged").eq(false).and(col("draft").eq(false)).and(col("is_spam").eq(false))
}

fn table() -> TableDef {
    let opt = |name: &str, ty: Type| ColumnDef::new(name, ty).nullable();
    let mut t = TableDef::new("mails")
        .column(ColumnDef::new("mail_id", Type::Uuid))
        .column(ColumnDef::new("user_id", Type::Uuid))
        .column(ColumnDef::new("message_id", Type::Text))
        .column(ColumnDef::new("subject", Type::Text).default(""))
        .column(ColumnDef::new("date", Type::Timestamp))
        .column(ColumnDef::new("html", Type::Text).default(""))
        .column(ColumnDef::new("text", Type::Text).default(""));
    for h in ["from", "to", "cc", "bcc", "reply_to"] {
        t = t.column(opt(&format!("{h}_address"), Type::Json)).column(opt(&format!("{h}_text"), Type::Text));
    }
    for n in ["envelope_from", "envelope_to", "attachments"] {
        t = t.column(opt(n, Type::Json));
    }
    for f in ["read", "saved", "sent", "deleted", "draft", "answered", "expunged"] {
        t = t.column(ColumnDef::new(f, Type::Bool).default(false));
    }
    t.column(opt("insight", Type::Json))
        .column(ColumnDef::new("is_spam", Type::Bool).default(false))
        .column(ColumnDef::new("updated", Type::Timestamp))
        .primary_key(["mail_id"])
        .index(IndexDef::new("mails_user_date").on(["user_id"]).on_desc("date").on_desc("mail_id"))
}

/// The totals the account list reads, kept per user and address.
fn summary() -> IndexDef {
    IndexDef::new("mails_accounts").on(["user_id"]).on_each(recipients()).filter(kept()).summary(
        ["user_id", "address"],
        [("count", count()), ("unread", count().filter(col("read").eq(false))), ("saved_count", count().filter(col("saved").eq(true))), ("latest", max(col("date")))],
    )
}

/// The statement as the mail application sends it: over the rows.
fn over_rows() -> Query {
    Query::table("mails")
        .index("mails_user_date", KeyRange::eq([Value::Uuid(USER)]))
        .filter(kept())
        .each("address", recipients())
        .filter(col("address").is_not_null())
        .filter(on_own_domains(col("address")))
        .group_by([col("address")])
        .select("address", col("address"))
        .select("count", count())
        .select("unread", count().filter(col("read").eq(false)))
        .select("saved_count", count().filter(col("saved").eq(true)))
        .select("latest", max(col("date")))
        .order_by(max(col("date")).desc())
}

/// The same answer, read from the summary index.
fn from_summary() -> Query {
    Query::table("mails")
        .index("mails_accounts", KeyRange::eq([Value::Uuid(USER)]))
        .filter(col("address").is_not_null())
        .filter(on_own_domains(col("address")))
        .columns(["address", "count", "unread", "saved_count", "latest"])
        .order_by(col("latest").desc())
}

fn insert_of(m: &Mail, n: u64) -> Vec<Expr> {
    vec![
        Value::Uuid(m.id).into(),
        Value::Uuid(USER).into(),
        Value::Text(format!("<{n}@mail.example>")).into(),
        Value::Text(format!("A subject line of mail number {n}")).into(),
        Value::Timestamp(m.date).into(),
        Value::Text(format!("<p>{}</p>", m.body)).into(),
        Value::Text(m.body.clone()).into(),
        Value::Json(parties(std::slice::from_ref(&m.from))).into(),
        Value::Text(format!("Some Name <{}>", m.from)).into(),
        Value::Json(parties(&m.to)).into(),
        if m.cc.is_empty() { Value::Null.into() } else { Value::Json(parties(&m.cc)).into() },
        m.envelope_to.as_ref().map_or(Value::Null, |e| Value::Json(parties(std::slice::from_ref(e)))).into(),
        Value::Bool(m.read).into(),
        Value::Bool(m.saved).into(),
        Value::Bool(m.sent).into(),
        Value::Bool(m.expunged).into(),
        Value::Bool(m.spam).into(),
        Value::Timestamp(m.date).into(),
    ]
}

const COLUMNS: [&str; 18] =
    ["mail_id", "user_id", "message_id", "subject", "date", "html", "text", "from_address", "from_text", "to_address", "cc_address", "envelope_to", "read", "saved", "sent", "expunged", "is_spam", "updated"];

/// How a statement ran, `runs` times one after another.
struct Timed {
    median: Duration,
    p90: Duration,
    max: Duration,
    /// The server's CPU per statement, where it can be read.
    cpu: Option<Duration>,
    /// The median of the server's own time for the statement, as
    /// `explain` and the slow log give it: what it took, with no
    /// network. Only this server says.
    own: Option<Duration>,
}

impl Timed {
    fn row(&self, what: &str) -> String {
        let cpu = self.cpu.map_or("-".to_string(), micros);
        let own = self.own.map_or("-".to_string(), micros);
        format!("| {what} | {} | {} | {} | {own} | {cpu} |", micros(self.median), micros(self.p90), micros(self.max))
    }
}

async fn timed<F, Fut>(pid: Option<u32>, runs: usize, mut once: F) -> Timed
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // One before, not counted: the pages it reads are then in the cache.
    once().await;
    let cpu_before = pid.and_then(server_cpu);
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let started = Instant::now();
        once().await;
        times.push(started.elapsed());
    }
    let cpu = cpu_between(cpu_before, pid.and_then(server_cpu)).map(|s| Duration::from_secs_f64(s / runs as f64));
    times.sort();
    Timed { median: times[runs / 2], p90: times[runs * 9 / 10], max: times[runs - 1], cpu, own: None }
}

/// The median of what the server says a statement took (`explain`).
async fn own_time(db: &Client, q: Query, runs: usize) -> Duration {
    let mut took = Vec::with_capacity(runs);
    for _ in 0..runs {
        took.push(db.explain(q.clone()).await.unwrap().took);
    }
    took.sort();
    took[runs / 2]
}

fn values(rows: &Rows) -> Vec<Vec<Value>> {
    rows.iter().map(|r| r.values().to_vec()).collect()
}

/// A write's time as the client sees it, and the server's CPU for it.
struct Write {
    wall: Duration,
    cpu: Option<Duration>,
}

impl Write {
    fn cell(&self) -> String {
        format!("{} ({} CPU)", micros(self.wall), self.cpu.map_or("-".to_string(), micros))
    }
}

/// Durable writes one at a time, as mail arrives and is read: `inserts`
/// new mails from number `first`, then `flips` changes of the read flag
/// among them, each to what it was not.
async fn writes(db: &Client, pid: Option<u32>, first: u64, inserts: u64, flips: u64) -> (Write, Write) {
    let cpu = pid.and_then(server_cpu);
    let started = Instant::now();
    for k in first..first + inserts {
        db.insert(Insert::into("mails").columns(COLUMNS).values(insert_of(&mail(k), k))).await.unwrap();
    }
    let per = |d: Option<f64>, n: u64| d.map(|s| Duration::from_secs_f64(s / n as f64));
    let insert = Write { wall: started.elapsed() / inserts as u32, cpu: per(cpu_between(cpu, pid.and_then(server_cpu)), inserts) };
    let cpu = pid.and_then(server_cpu);
    let started = Instant::now();
    for j in 0..flips {
        let k = first + j % inserts;
        db.update(Update::table("mails").set("read", col("read").not()).key([Value::Uuid(mail(k).id)])).await.unwrap();
    }
    let flip = Write { wall: started.elapsed() / flips as u32, cpu: per(cpu_between(cpu, pid.and_then(server_cpu)), flips) };
    (insert, flip)
}

pub async fn accounts(binary: &std::path::Path) {
    let n = mails();
    let (server, db) = start_ours(binary, 32).await;
    let pid = server.pid();
    db.create_table(table()).await.unwrap();
    let started = Instant::now();
    let mut k = 0;
    while k < n {
        let end = (k + 100).min(n);
        let mut ins = Insert::into("mails").columns(COLUMNS);
        for i in k..end {
            ins = ins.values(insert_of(&mail(i), i));
        }
        db.insert(ins).await.unwrap();
        k = end;
    }
    let loaded = started.elapsed();
    let rows_way = db.explain(over_rows()).await.unwrap();
    let mut before = timed(pid, 20, || async { db.query(over_rows()).await.unwrap(); }).await;
    before.own = Some(own_time(&db, over_rows(), 20).await);
    // What the load or the index's build left to write out is written
    // first: a checkpoint in the middle of the writes would be counted
    // to them.
    db.admin().checkpoint().await.unwrap();
    let (insert_without, update_without) = writes(&db, pid, n, 500, 2_000).await;

    let started = Instant::now();
    db.create_index("mails", summary()).await.unwrap();
    let built = started.elapsed();
    let summary_way = db.explain(from_summary()).await.unwrap();
    let mut after = timed(pid, 200, || async { db.query(from_summary()).await.unwrap(); }).await;
    after.own = Some(own_time(&db, from_summary(), 200).await);
    // What the load or the index's build left to write out is written
    // first: a checkpoint in the middle of the writes would be counted
    // to them.
    db.admin().checkpoint().await.unwrap();
    let (insert_with, update_with) = writes(&db, pid, n + 500, 500, 2_000).await;
    // Groups whose newest mails share a date (a mail to two of the
    // user's addresses) may come in either order: the sort says nothing
    // of them. Apart from that the two must be the same.
    let (mut a, mut b) = (values(&db.query(over_rows()).await.unwrap()), values(&db.query(from_summary()).await.unwrap()));
    let order = |rows: &mut Vec<Vec<Value>>| rows.sort_by(|x, y| y[4].sort_cmp(&x[4]).then_with(|| x[0].sort_cmp(&y[0])));
    order(&mut a);
    order(&mut b);
    assert_eq!(a, b, "the summary index answers as the rows do");
    drop(db);
    drop(server);

    let postgres = postgres(n).await;

    let limits = std::env::var("BENCH_SERVER_CPUS").map(|c| format!(", servers on {c} CPU(s)")).unwrap_or_default();
    println!("## One user's account list: {n} mails{limits}\n");
    println!("{} groups; loaded in {:.1} s; the summary index built over the loaded rows in {:.0} ms\n", a.len(), loaded.as_secs_f64(), built.as_secs_f64() * 1e3);
    println!("| statement | median | p90 | max | server's own time (median) | server CPU each |");
    println!("|---|---:|---:|---:|---:|---:|");
    println!("{}", before.row("this server, over the rows"));
    println!("{}", after.row("this server, from the summary index"));
    if let Some((timed, _)) = &postgres {
        println!("{}", timed.row("Postgres 16, over the rows"));
    }
    println!();
    println!("- over the rows: {} entries and {} rows read ({})", rows_way.index_entries, rows_way.rows_read, rows_way.way);
    println!("- from the summary: {} entries and {} rows read ({})", summary_way.index_entries, summary_way.rows_read, summary_way.way);
    if let Some((_, groups)) = &postgres {
        println!("- Postgres gave {groups} groups");
    }
    println!();
    println!("| a durable write, one connection | without the summary index | with it |");
    println!("|---|---:|---:|");
    println!("| insert a mail (500) | {} | {} |", insert_without.cell(), insert_with.cell());
    println!("| mark one read or unread (2,000) | {} | {} |", update_without.cell(), update_with.cell());
}

// ------------------------------------------------------------ Postgres

const PG_TABLE: &str = "CREATE TABLE mails (mail_id uuid PRIMARY KEY, user_id uuid NOT NULL, message_id text NOT NULL, subject text NOT NULL DEFAULT '', date timestamptz NOT NULL,
  html text NOT NULL DEFAULT '', text text NOT NULL DEFAULT '', from_address jsonb, from_text text, to_address jsonb, cc_address jsonb, bcc_address jsonb, envelope_to jsonb,
  read boolean NOT NULL DEFAULT false, saved boolean NOT NULL DEFAULT false, sent boolean NOT NULL DEFAULT false, draft boolean NOT NULL DEFAULT false,
  expunged boolean NOT NULL DEFAULT false, is_spam boolean NOT NULL DEFAULT false, updated timestamptz NOT NULL);
CREATE INDEX mails_user_date ON mails (user_id, date DESC, mail_id DESC)";

fn pg_statement() -> String {
    let domains: Vec<String> = DOMAINS.iter().map(|d| format!("a.address ILIKE '%@{d}' OR lower(a.address) = '{d}'")).collect();
    format!(
        "SELECT a.address, count(*), count(*) FILTER (WHERE NOT m.read), count(*) FILTER (WHERE m.saved), max(m.date) \
         FROM mails m CROSS JOIN LATERAL (SELECT DISTINCT e->>'address' AS address FROM jsonb_array_elements( \
           coalesce(m.to_address, '[]') || coalesce(m.cc_address, '[]') || coalesce(m.bcc_address, '[]') || coalesce(m.envelope_to, '[]')) e) a \
         WHERE m.user_id = '{USER_TEXT}' AND NOT m.expunged AND NOT m.draft AND NOT m.is_spam AND a.address IS NOT NULL AND ({}) \
         GROUP BY a.address ORDER BY max(m.date) DESC",
        domains.join(" OR ")
    )
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn uuid_text(id: &[u8; 16]) -> String {
    let h: String = id.iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

async fn postgres(n: u64) -> Option<(Timed, usize)> {
    let (server, pg) = start_postgres().await?;
    let conn = pg.clients[0].clone();
    conn.batch_execute(PG_TABLE).await.unwrap();
    let mut k = 0;
    while k < n {
        let end = (k + 100).min(n);
        let rows: Vec<String> = (k..end)
            .map(|i| {
                let m = mail(i);
                let json = |v: serde_json::Value| format!("{}::jsonb", literal(&v.to_string()));
                format!(
                    "('{}', '{USER_TEXT}', '<{i}@mail.example>', 'A subject line of mail number {i}', to_timestamp({}), {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, to_timestamp({}))",
                    uuid_text(&m.id),
                    m.date as f64 / 1e6,
                    literal(&format!("<p>{}</p>", m.body)),
                    literal(&m.body),
                    json(parties(std::slice::from_ref(&m.from))),
                    literal(&format!("Some Name <{}>", m.from)),
                    json(parties(&m.to)),
                    if m.cc.is_empty() { "NULL".to_string() } else { json(parties(&m.cc)) },
                    m.envelope_to.as_ref().map_or("NULL".to_string(), |e| json(parties(std::slice::from_ref(e)))),
                    m.read,
                    m.saved,
                    m.sent,
                    m.expunged,
                    m.spam,
                    m.date as f64 / 1e6,
                )
            })
            .collect();
        conn.batch_execute(&format!(
            "INSERT INTO mails (mail_id, user_id, message_id, subject, date, html, text, from_address, from_text, to_address, cc_address, envelope_to, read, saved, sent, expunged, is_spam, updated) VALUES {}",
            rows.join(", ")
        ))
        .await
        .unwrap();
        k = end;
    }
    conn.batch_execute("VACUUM ANALYZE mails").await.unwrap();
    let statement = pg_statement();
    let groups = conn.query(&statement, &[]).await.unwrap().len();
    let pid = server.pid();
    let t = timed(pid, 20, || async { conn.query(&statement, &[]).await.unwrap(); }).await;
    drop(pg);
    drop(server);
    Some((t, groups))
}
