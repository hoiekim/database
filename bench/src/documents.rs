//! The bulk insert of large JSON rows: documents saved whole, as an
//! editor saves a snapshot of each, a hundred to a statement.
//!
//! Each document is a JSON object of about 8 kB (blocks of text with
//! their marks and attributes), so that its row cannot hold it and the
//! value is stored apart from the row. Each belongs to one of the users,
//! by a foreign key the server checks, and each statement says to do
//! nothing with a document that is there already: a tenth of every
//! statement's documents were in the statement before (statement `s`
//! holds documents `90 s` to `90 s + 99`), so that the skip is taken and
//! not only checked for. Four connections send the statements.
//!
//! Every target that keeps its log for restoring to a moment runs this
//! with that log kept: this server with an archive (`DATABASE_ARCHIVE`),
//! Postgres with `archive_mode=on` and a command that copies each segment
//! and syncs it, as this server's archive does. Those are servers of
//! their own, started for this workload alone, so that what the archive
//! costs is not in any other workload's figures. SQLite has no such log
//! to keep, and runs without one.
//!
//! Timed: each statement, from before it is sent until it is answered.
//! Said beside the statements a second: the rows and the megabytes of
//! JSON a second, and the 95th percentile and the longest statement,
//! which a statement held up by a checkpoint lands in.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use database_client::*;

use crate::{measure, scramble, user_id, Pg, PgConn, Timing, USERS, WORDS};

pub const DOCUMENTS: &str = "bulk insert: 250 statements of 100 JSON documents of 8 kB, a foreign key, on conflict do nothing, the log archived (4 connections)";

/// Statements sent, documents in each, and how many of them are new:
/// the rest were in the statement before.
pub const STATEMENTS: u64 = 250;
pub const PER_STATEMENT: i64 = 100;
const NEW_PER_STATEMENT: i64 = 90;
/// Connections the statements are sent from.
pub const WORKERS: usize = 4;

/// The documents statement `s` holds.
pub fn of_statement(s: u64) -> std::ops::Range<i64> {
    let first = s as i64 * NEW_PER_STATEMENT;
    first..first + PER_STATEMENT
}

/// How many documents there are once every statement has run.
pub fn stored() -> i64 {
    (STATEMENTS as i64 - 1) * NEW_PER_STATEMENT + PER_STATEMENT
}

pub fn document_id(n: i64) -> Uuid {
    Uuid((0x3000_0000_0000_0000_0000_0000_0000_0000u128 + scramble(n as u64 + 1) as u128).to_be_bytes())
}

/// The user a document belongs to.
pub fn owner(n: i64) -> i64 {
    n % USERS
}

/// `count` words, mostly from a vocabulary of 5,000.
fn words(seed: u64, count: usize) -> String {
    // Made once: each statement's documents are made while it is timed,
    // for every target alike, and formatting each word took most of that.
    static TERMS: OnceLock<Vec<String>> = OnceLock::new();
    let terms = TERMS.get_or_init(|| (0..5000).map(|n| format!("term{n}")).collect());
    let mut out = String::with_capacity(count * 9);
    let mut k = seed;
    for i in 0..count {
        if i > 0 {
            out.push(' ');
        }
        k = scramble(k + 1);
        if k.is_multiple_of(16) {
            out.push_str(WORDS[((k >> 8) % 12) as usize]);
        } else {
            out.push_str(&terms[((k >> 8) % 5000) as usize]);
        }
    }
    out
}

/// A JSON object of `entries`, in their order. `json!` copies every
/// value it is given that is not written out in it, and copying each
/// document's blocks made it take twice as long to make.
fn object<const N: usize>(entries: [(&str, Json); N]) -> Json {
    Json::Object(entries.into_iter().map(|(key, value)| (key.to_string(), value)).collect())
}

/// Document `n`, as its editor would save it: about 8 kB of JSON.
pub fn snapshot(n: i64) -> Json {
    let seed = n as u64 * 64;
    let blocks: Vec<Json> = (0..16u64)
        .map(|b| {
            object([
                ("type", (if b % 5 == 0 { "heading" } else { "paragraph" }).into()),
                ("id", format!("blk-{n}-{b}").into()),
                ("text", words(seed + b, if b % 5 == 0 { 6 } else { 48 }).into()),
                (
                    "marks",
                    Json::Array(vec![
                        object([("kind", "bold".into()), ("from", (b * 3).into()), ("to", (b * 3 + 7).into())]),
                        object([("kind", "link".into()), ("from", (b * 5).into()), ("to", (b * 5 + 12).into()), ("href", format!("https://example.com/notes/{}", scramble(seed + b) % 100_000).into())]),
                    ]),
                ),
                ("attrs", object([("indent", (b % 3).into()), ("align", (if b % 4 == 0 { "center" } else { "left" }).into()), ("collapsed", false.into())])),
            ])
        })
        .collect();
    object([
        ("title", words(seed + 99, 5).into()),
        ("revision", (1 + n % 9).into()),
        ("author", object([("id", format!("usr_{}", owner(n)).into()), ("name", format!("user{}", owner(n)).into())])),
        ("tags", Json::Array(vec![WORDS[n as usize % 12].into(), WORDS[(n as usize / 12) % 12].into()])),
        ("blocks", Json::Array(blocks)),
        ("settings", object([("locale", "en".into()), ("spellcheck", true.into()), ("width", (720 + n % 3 * 80).into())])),
    ])
}

/// The table of documents, for this server: the users it refers to are
/// made by the caller.
pub fn table() -> TableDef {
    TableDef::new("documents")
        .column(ColumnDef::new("id", Type::Uuid))
        .column(ColumnDef::new("owner", Type::Uuid))
        .column(ColumnDef::new("revision", Type::Int))
        .column(ColumnDef::new("snapshot", Type::Json))
        .column(ColumnDef::new("saved", Type::Timestamp).default_now())
        .primary_key(["id"])
        .foreign_key(["owner"], "users", OnDelete::Cascade)
}

/// The same table for Postgres, with the users it refers to.
pub const PG_SCHEMA: [&str; 2] = [
    "CREATE TABLE users (user_id uuid PRIMARY KEY, username text NOT NULL UNIQUE, disabled boolean NOT NULL DEFAULT false)",
    "CREATE TABLE documents (id uuid PRIMARY KEY, owner uuid NOT NULL REFERENCES users ON DELETE CASCADE, revision bigint NOT NULL, snapshot jsonb NOT NULL, saved timestamptz NOT NULL DEFAULT now())",
];

pub const PG_INSERT: &str = "INSERT INTO documents (id, owner, revision, snapshot) SELECT i::uuid, o::uuid, r, s::jsonb FROM unnest($1::text[], $2::text[], $3::int8[], $4::text[]) AS x(i, o, r, s) ON CONFLICT DO NOTHING";

/// Makes the users and the documents' table on this server.
pub async fn setup_ours(db: &Client) -> DbResult<()> {
    db.create_table(TableDef::new("users").column(ColumnDef::new("user_id", Type::Uuid)).column(ColumnDef::new("username", Type::Text)).column(ColumnDef::new("disabled", Type::Bool).default(false)).primary_key(["user_id"]).unique("users_username", ["username"]))
        .await?;
    db.create_table(table()).await?;
    let mut users = Insert::into("users").columns(["user_id", "username"]);
    for u in 0..USERS {
        users = users.values([val(user_id(u)), val(format!("user{u}"))]);
    }
    db.insert(users).await?;
    Ok(())
}

/// The rows every target is sent, and the bytes of JSON in them as
/// text: counted once, after the first run, and not while one is timed.
pub fn moved() -> (u64, u64) {
    static BYTES: OnceLock<u64> = OnceLock::new();
    let bytes = *BYTES.get_or_init(|| (0..STATEMENTS).flat_map(of_statement).map(|n| snapshot(n).to_string().len() as u64).sum());
    (STATEMENTS * PER_STATEMENT as u64, bytes)
}

/// Sends the statements to this server, and checks that every document
/// is there once.
pub async fn run_ours(db: &Client) -> Timing {
    let client = db.clone();
    let mut timing = measure(WORKERS, STATEMENTS, move |_, s| {
        let db = client.clone();
        async move {
            let mut insert = Insert::into("documents").columns(["id", "owner", "revision", "snapshot"]).on_conflict_do_nothing();
            for n in of_statement(s) {
                insert = insert.values([val(document_id(n)), val(user_id(owner(n))), val(1 + n % 9), val(Value::Json(snapshot(n)))]);
            }
            db.insert(insert).await.unwrap();
        }
    })
    .await;
    let count = db.query_one(Query::table("documents").whole().select("n", count())).await.unwrap().get::<i64>("n").unwrap();
    assert_eq!(count, stored(), "the documents, each once");
    timing.moved = Some(moved());
    timing
}

/// Makes the users and the documents' table on Postgres.
pub async fn setup_pg(pg: &PgConn) {
    for statement in PG_SCHEMA {
        pg.batch_execute(statement).await.unwrap();
    }
    for u in 0..USERS {
        pg.execute("INSERT INTO users (user_id, username) VALUES ($1::text::uuid, $2)", &[&user_id(u).to_string(), &format!("user{u}")]).await.unwrap();
    }
}

/// Sends the statements to Postgres, from a connection of `pg` each,
/// and checks that every document is there once.
pub async fn run_pg(pg: Arc<Pg>) -> Timing {
    let asked = pg.clone();
    let mut timing = measure(WORKERS, STATEMENTS, move |worker, s| {
        let pg = asked.clone();
        async move {
            let range = of_statement(s);
            let ids: Vec<String> = range.clone().map(|n| document_id(n).to_string()).collect();
            let owners: Vec<String> = range.clone().map(|n| user_id(owner(n)).to_string()).collect();
            let revisions: Vec<i64> = range.clone().map(|n| 1 + n % 9).collect();
            let docs: Vec<String> = range.map(|n| snapshot(n).to_string()).collect();
            pg.clients[worker % pg.clients.len()].execute(PG_INSERT, &[&ids, &owners, &revisions, &docs]).await.unwrap();
        }
    })
    .await;
    let count: i64 = pg.clients[0].query_one("SELECT count(*) FROM documents", &[]).await.unwrap().get(0);
    assert_eq!(count, stored(), "the documents, each once");
    timing.moved = Some(moved());
    timing
}

/// The command Postgres archives each segment of its log with: copied,
/// and synced with its directory, unless one of the name is there.
pub fn pg_archive_command(archive: &Path) -> String {
    let dir = archive.display();
    format!("test ! -f '{dir}/%f' && cp %p '{dir}/%f' && sync '{dir}/%f' '{dir}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_document_is_about_eight_kilobytes_and_every_statement_holds_some_of_the_one_before() {
        let sizes: Vec<usize> = (0..200).map(|n| snapshot(n).to_string().len()).collect();
        let (least, most) = (*sizes.iter().min().unwrap(), *sizes.iter().max().unwrap());
        assert!((7_000..=9_500).contains(&least) && (7_000..=9_500).contains(&most), "{least} to {most} bytes");
        // The same document is the same JSON however often it is made.
        assert_eq!(snapshot(17), snapshot(17));
        assert_ne!(document_id(1), document_id(2));
        let (first, second) = (of_statement(0), of_statement(1));
        assert_eq!(first.end - second.start, PER_STATEMENT - NEW_PER_STATEMENT);
        assert_eq!(of_statement(STATEMENTS - 1).end, stored());
        let distinct: std::collections::HashSet<i64> = (0..STATEMENTS).flat_map(of_statement).collect();
        assert_eq!(distinct.len() as i64, stored());
    }

    #[test]
    fn postgres_archives_a_segment_once_and_syncs_it_with_its_directory() {
        assert_eq!(pg_archive_command(Path::new("/tmp/a")), "test ! -f '/tmp/a/%f' && cp %p '/tmp/a/%f' && sync '/tmp/a/%f' '/tmp/a'");
    }
}
