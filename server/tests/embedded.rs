//! The database held in the application's own process (`Embedded`): a
//! client of the directory does what a client of a server does, with the
//! same answers and the same promises, on a runtime of several threads
//! or of one; what it commits is there when the directory is opened
//! again, by the application or by a server; one process has the
//! directory at a time; a restore let go of before its end keeps
//! nothing; and a client in another language, handed its
//! connections in place of sockets, is answered as a server answers it.

mod common;
use common::*;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use database_protocol::message::{Admin, Request, Response, CHOSEN_WAY_VERSION, COLUMN_FLAGS_VERSION, OLDEST_PROTOCOL_VERSION, PROTOCOL_VERSION, SUMMARY_VERSION};
use hoie_database::{Embedded, Server, ServerConfig};

/// The directory opened as a test opens it: commits do not wait for the
/// disk, but for the tests that are about what a commit survives.
async fn open(dir: &TempDir, sync: bool) -> Embedded {
    Embedded::open_with(ServerConfig { sync, ..ServerConfig::new(dir.path(), "") }).await.expect("the directory opens")
}

fn accounts() -> TableDef {
    TableDef::new("accounts").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::Int)).primary_key(["id"])
}

fn ledger() -> TableDef {
    TableDef::new("ledger").column(ColumnDef::new("id", Type::Int).auto_increment()).column(ColumnDef::new("from_id", Type::Int)).column(ColumnDef::new("to_id", Type::Int)).primary_key(["id"])
}

async fn balance(db: &impl Db, id: i64) -> DbResult<i64> {
    db.get("accounts", [id]).await?.expect("the account is there").get("balance")
}

async fn total(db: &Client) -> i64 {
    db.query_one(Query::table("accounts").whole().select("sum", sum(col("balance")))).await.unwrap().get("sum").unwrap()
}

/// Everything a client is for, once each, on whatever runtime calls.
async fn everything(db: &Client) -> DbResult<()> {
    db.create_table(accounts()).await?;
    db.create_table(ledger()).await?;
    assert_eq!(db.create_table(accounts()).await.unwrap_err().code, ErrorCode::AlreadyExists);
    assert_eq!(db.describe().await?.len(), 2);

    // Statements on their own: each its own transaction.
    let mut insert = Insert::into("accounts").columns(["id", "balance"]);
    for id in 0..20 {
        insert = insert.values([val(id), val(100)]);
    }
    assert_eq!(db.insert(insert).await?.affected(), 20);
    assert_eq!(db.insert(Insert::into("accounts").set("id", 3).set("balance", 1)).await.unwrap_err().code, ErrorCode::UniqueViolation);
    assert_eq!(balance(db, 3).await?, 100);
    assert_eq!(db.update(Update::table("accounts").key([3]).set("balance", col("balance") + 5)).await?.affected(), 1);
    assert_eq!(db.delete(Delete::from("accounts").key([19])).await?.affected(), 1);
    assert!(db.get("accounts", [19]).await?.is_none());

    // Prepared statements: a query, which is answered where it is
    // asked, and a write, which takes its turn.
    let by_id = Prepared::new(Query::table("accounts").key([param(0)]));
    let credit = Prepared::new(Update::table("accounts").key([param(0)]).set("balance", col("balance") + param(1)).returning(["balance"]));
    assert_eq!(db.execute(&by_id, [3]).await?.one()?.get::<i64>("balance")?, 105);
    assert_eq!(db.execute(&credit, [3, 5]).await?.one()?.get::<i64>("balance")?, 110);
    assert_eq!(db.execute(&by_id, [3]).await?.one()?.get::<i64>("balance")?, 110);
    assert!(db.execute(&by_id, [77]).await?.is_empty());
    // A query that fails says why, here as over a connection.
    assert_eq!(db.query(Query::table("nothing").whole()).await.unwrap_err().code, ErrorCode::NotFound);
    let explained = db.explain_prepared(&by_id, [3]).await?;
    assert_eq!((explained.rows_read, explained.rows_returned), (1, 1));

    // A transaction that commits, and one that is rolled back by its
    // own error.
    db.transaction(|tx| async move {
        let from = balance(&tx, 1).await?;
        tx.update(Update::table("accounts").key([1]).set("balance", from - 30)).await?;
        tx.execute(&Prepared::new(Update::table("accounts").key([param(0)]).set("balance", col("balance") + 30)), [2]).await?;
        tx.insert(Insert::into("ledger").set("from_id", 1).set("to_id", 2)).await?;
        Ok::<_, DbError>(())
    })
    .await?;
    assert_eq!((balance(db, 1).await?, balance(db, 2).await?), (70, 130));
    let refused: Result<(), DbError> = db
        .transaction(|tx| async move {
            tx.update(Update::table("accounts").key([1]).set("balance", 0)).await?;
            Err(DbError::invalid("not after all"))
        })
        .await;
    assert_eq!(refused.unwrap_err().message, "not after all");
    assert_eq!(balance(db, 1).await?, 70);

    // The other kinds of transaction.
    db.exclusive(|tx| async move {
        tx.savepoint("before").await?;
        tx.update(Update::table("accounts").key([4]).set("balance", 0)).await?;
        tx.rollback_to("before").await?;
        tx.update(Update::table("accounts").key([5]).set("balance", 1)).await?;
        Ok::<_, DbError>(())
    })
    .await?;
    assert_eq!((balance(db, 4).await?, balance(db, 5).await?), (100, 1));
    let seen = db
        .read(|tx| async move {
            let before = balance(&tx, 6).await?;
            // Written beside the reading transaction, which goes on
            // seeing the moment it began at.
            Ok::<_, DbError>(before)
        })
        .await?;
    assert_eq!(seen, 100);
    let reading = db.begin_read().await?;
    assert_eq!(balance(&reading, 6).await?, 100);
    db.update(Update::table("accounts").key([6]).set("balance", 7)).await?;
    assert_eq!(balance(&reading, 6).await?, 100);
    reading.rollback().await?;
    assert_eq!(balance(db, 6).await?, 7);

    // A serial transaction: its value when it commits, its error and
    // nothing written when it does not.
    let left = db
        .serial(|tx| async move {
            let from = balance(&tx, 7).await?;
            tx.update(Update::table("accounts").key([7]).set("balance", from - 1)).await?;
            Ok::<_, DbError>(from - 1)
        })
        .await?;
    assert_eq!((left, balance(db, 7).await?), (99, 99));
    let undone: Result<(), DbError> = db
        .serial(|tx| async move {
            tx.update(Update::table("accounts").key([7]).set("balance", 0)).await?;
            Err(DbError::invalid("undone"))
        })
        .await;
    assert_eq!((undone.unwrap_err().message.as_str(), balance(db, 7).await?), ("undone", 99));
    // One that only read is ended like any other.
    assert_eq!(db.serial(|tx| async move { balance(&tx, 7).await }).await?, 99);

    // A batch, whole or not at all.
    let moved = db
        .batch(
            Batch::new()
                .add(Update::table("accounts").key([8]).filter(col("balance").ge(100)).set("balance", col("balance") - 100))
                .expect(1)
                .add_prepared(&credit, [9, 100])
                .expect(1),
        )
        .await?;
    assert_eq!(moved.len(), 2);
    let unmet = db.batch(Batch::new().add(Update::table("accounts").key([8]).filter(col("balance").ge(100)).set("balance", col("balance") - 100)).expect(1).add_prepared(&credit, [9, 100])).await;
    assert_eq!(unmet.unwrap_err().code, ErrorCode::Unmet);
    assert_eq!((balance(db, 8).await?, balance(db, 9).await?), (0, 200));

    // Named locks, and what is about the database whole.
    let held = db.lock("migrations").await?;
    assert!(db.try_lock("migrations").await?.is_none());
    held.unlock().await?;
    assert!(db.try_lock("migrations").await?.is_some());
    assert!(db.admin().check().await?.contains("table accounts"));
    assert!(db.admin().stats().await?.contains("requests:"));
    db.admin().checkpoint().await?;
    // A dump is a stream over a connection, and says so.
    let dump = db.admin().dump(&[], &mut Vec::new()).await.unwrap_err();
    assert!(dump.message.contains("in the application's own process"), "{}", dump.message);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_of_the_directory_does_what_a_client_of_a_server_does() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, false).await;
    let db = here.database("shop").await?;
    everything(&db).await?;
    assert_eq!(here.databases(), ["shop"]);
    drop(db);
    here.close().await
}

// The runtime a test has unless it asks for another, and the one an
// application has that calls from `main` on one thread: nothing in it
// may be asked to move its tasks to another thread, which it has not.
#[tokio::test]
async fn a_runtime_of_one_thread_holds_it_too() -> DbResult<()> {
    let dir = TempDir::new();
    // With every commit synced: the commit that syncs does it where it
    // is, on the one thread there is.
    let here = open(&dir, true).await;
    let db = here.database("shop").await?;
    everything(&db).await?;
    // A large insert into a table with text to cut into words goes the
    // way of a bulk load, which cuts beside the writers where it can.
    db.create_table(
        TableDef::new("notes")
            .column(ColumnDef::new("id", Type::Int))
            .column(ColumnDef::new("text", Type::Text))
            .primary_key(["id"])
            .index(IndexDef::new("notes_search").full_text(TextConfig::English, [(col("text"), 1.0)])),
    )
    .await?;
    let mut insert = Insert::into("notes").columns(["id", "text"]);
    for id in 0..200 {
        insert = insert.values([val(id), val(format!("note number {id} about invoices and holidays"))]);
    }
    assert_eq!(db.insert(insert).await?.affected(), 200);
    let found = db.query(Query::table("notes").search("notes_search", Vec::<Expr>::new(), "invoice").limit(5)).await?;
    assert_eq!(found.len(), 5);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_query_that_takes_longer_than_a_moment_is_answered_all_the_same() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, false).await;
    let db = here.database("shop").await?;
    db.create_table(TableDef::new("numbers").column(ColumnDef::new("n", Type::Int)).column(ColumnDef::new("text", Type::Text)).primary_key(["n"])).await?;
    for chunk in 0..40 {
        let mut insert = Insert::into("numbers").columns(["n", "text"]);
        for n in chunk * 1000..(chunk + 1) * 1000 {
            insert = insert.values([val(n), val(format!("the number {n}, written out at some length"))]);
        }
        db.insert(insert).await?;
    }
    // Every row read and compared: more than the quarter millisecond a
    // query is tried for on the thread that asks.
    let counted = Prepared::new(Query::table("numbers").whole().filter(col("text").like("%number 3%")).select("n", count()));
    for _ in 0..3 {
        assert_eq!(db.execute(&counted, Vec::<Value>::new()).await?.one()?.get::<i64>("n")?, 11_111);
    }
    // And one given less time than it needs is refused as a server
    // refuses it.
    let hurried = here.database_with("shop", Config { statement_timeout: std::time::Duration::from_micros(50), ..Config::new("", 0, "shop", "") }).await?;
    assert_eq!(hurried.execute(&counted, Vec::<Value>::new()).await.unwrap_err().code, ErrorCode::Timeout);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transactions_from_many_tasks_lose_nothing_and_make_nothing() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, true).await;
    let db = here.database("bank").await?;
    db.create_table(accounts()).await?;
    db.create_table(ledger()).await?;
    let mut insert = Insert::into("accounts").columns(["id", "balance"]);
    for id in 0..10 {
        insert = insert.values([val(id), val(1000)]);
    }
    db.insert(insert).await?;

    const TASKS: u64 = 8;
    const EACH: u64 = 40;
    let debit = Prepared::new(Update::table("accounts").key([param(0)]).set("balance", col("balance") - 1));
    let credit = Prepared::new(Update::table("accounts").key([param(0)]).set("balance", col("balance") + 1));
    let line = Prepared::new(Insert::into("ledger").columns(["from_id", "to_id"]).values([param(0), param(1)]));
    let by_id = Prepared::new(Query::table("accounts").key([param(0)]));
    // How many times the work of a transaction was begun: more often
    // than transactions were made, where they were in each other's way.
    let runs = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();
    for task in 0..TASKS {
        let (db, debit, credit, line, by_id, runs) = (db.clone(), debit.clone(), credit.clone(), line.clone(), by_id.clone(), runs.clone());
        tasks.push(tokio::spawn(async move {
            for n in 0..EACH {
                // Every transfer credits account 0, and reads it first:
                // each is in every other's way. Lookups go on beside.
                let from = 1 + ((task * EACH + n) % 9) as i64;
                let work = |tx: Transaction| {
                    let (debit, credit, line, by_id, runs) = (debit.clone(), credit.clone(), line.clone(), by_id.clone(), runs.clone());
                    async move {
                        runs.fetch_add(1, Ordering::Relaxed);
                        let _to: i64 = tx.execute(&by_id, [0]).await?.one()?.get("balance")?;
                        tx.execute(&debit, [from]).await?;
                        tx.execute(&credit, [0]).await?;
                        tx.execute(&line, [from, 0]).await?;
                        Ok::<_, DbError>(())
                    }
                };
                // The three ways a transaction of several statements is
                // run, in turn.
                match n % 3 {
                    0 => db.transaction(work).await?,
                    1 => db.serial(work).await?,
                    _ => db.exclusive(work).await?,
                }
                assert!(db.execute(&by_id, [from]).await?.one()?.get::<i64>("balance")? < 1000);
            }
            Ok::<_, DbError>(())
        }));
    }
    for task in tasks {
        task.await.unwrap()?;
    }
    let transfers = (TASKS * EACH) as i64;
    assert_eq!(total(&db).await, 10 * 1000);
    assert_eq!(balance(&db, 0).await?, 1000 + transfers);
    assert_eq!(db.query_one(Query::table("ledger").whole().select("n", count())).await?.get::<i64>("n")?, transfers);
    assert!(runs.load(Ordering::Relaxed) >= transfers as u64);
    assert!(db.admin().check().await?.contains("table ledger"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn what_was_committed_is_there_when_the_directory_is_opened_again() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, true).await;
    let db = here.database("shop").await?;
    db.create_table(accounts()).await?;
    db.insert(Insert::into("accounts").set("id", 1).set("balance", 10)).await?;
    drop(db);
    here.close().await?;

    // Opened again after a clean stop; then written to and let go of
    // with no stop at all, as a process that is killed lets go: the next
    // opening replays the log.
    let here = open(&dir, true).await;
    let db = here.database("shop").await?;
    assert_eq!(balance(&db, 1).await?, 10);
    db.update(Update::table("accounts").key([1]).set("balance", 11)).await?;
    db.serial(|tx| async move { tx.insert(Insert::into("accounts").set("id", 2).set("balance", 20)).await.map(|_| ()) }).await?;
    db.transaction(|tx| async move { tx.insert(Insert::into("accounts").set("id", 3).set("balance", 30)).await.map(|_| ()) }).await?;
    drop(db);
    drop(here);

    let here = open(&dir, true).await;
    let db = here.database("shop").await?;
    assert_eq!((balance(&db, 1).await?, balance(&db, 2).await?, balance(&db, 3).await?), (11, 20, 30));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn one_process_has_the_directory_at_a_time_and_a_server_serves_what_was_written() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, false).await;
    let db = here.database("shop").await?;
    db.create_table(accounts()).await?;
    db.insert(Insert::into("accounts").set("id", 1).set("balance", 10)).await?;

    // Not a second time while it is held, by another embedding or by a
    // server.
    let second = Embedded::open_with(ServerConfig::new(dir.path(), "")).await;
    assert!(second.err().expect("the directory is taken").to_string().contains("in use"));
    let server = Server::start(ServerConfig::new(dir.path(), ADMIN_PASSWORD)).await;
    assert!(server.err().expect("the directory is taken").to_string().contains("in use"));

    // Its administrator sees it, and may give it the password a server
    // will ask for.
    let admin = here.admin();
    assert_eq!(admin.admin().list_databases().await?, ["shop"]);
    admin.admin().set_password("shop", PASSWORD).await?;
    drop((db, admin));
    here.close().await?;

    // A server of its own making, whatever these tests are otherwise
    // run against (`common::embedded`).
    let server = Server::start(ServerConfig { sync: false, ..ServerConfig::new(dir.path(), ADMIN_PASSWORD) }).await.expect("the server starts on the directory");
    let db = Client::connect_url(&format!("database://shop:{PASSWORD}@127.0.0.1:{}", server.addr().port())).await?;
    assert_eq!(balance(&db, 1).await?, 10);
    // Over a connection a serial transaction is an exclusive one.
    db.serial(|tx| async move { tx.update(Update::table("accounts").key([1]).set("balance", 12)).await.map(|_| ()) }).await?;
    assert_eq!(balance(&db, 1).await?, 12);
    server.stop().await;
    Ok(())
}

// R-O1: a restore the application lets go of before asking for its end
// keeps nothing, though the whole dump was handed over.
#[tokio::test(flavor = "multi_thread")]
async fn a_restore_let_go_of_before_its_end_keeps_nothing() -> DbResult<()> {
    // A dump is made by a server: there is no other way to one.
    let served = TempDir::new();
    let server = Server::start(ServerConfig { sync: false, ..ServerConfig::new(served.path(), ADMIN_PASSWORD) }).await.expect("the server starts");
    let source = Client::connect_url(&format!("database://{ADMIN_PASSWORD}@127.0.0.1:{}", server.addr().port())).await?;
    source.admin().create_database("shop", PASSWORD).await?;
    let shop = Client::connect_url(&format!("database://shop:{PASSWORD}@127.0.0.1:{}", server.addr().port())).await?;
    shop.create_table(accounts()).await?;
    shop.insert(Insert::into("accounts").set("id", 1).set("balance", 10)).await?;
    let mut dump = Vec::new();
    source.admin().dump(&["shop"], &mut dump).await?;
    server.stop().await;

    let dir = TempDir::new();
    let here = open(&dir, false).await;
    let admin = here.admin();
    restore_cut_off_before_its_end(&admin, &dump, dir.path(), &["shop"]).await;
    assert!(admin.admin().list_databases().await?.is_empty(), "a restore let go of was kept");

    // The same dump, with its end asked for, is restored whole.
    admin.admin().restore(&mut dump.as_slice(), false).await?;
    assert_eq!(balance(&here.database("shop").await?, 1).await?, 10);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_that_was_dropped_is_gone_for_those_who_held_it() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, false).await;
    let db = here.database("shop").await?;
    db.create_table(accounts()).await?;
    db.insert(Insert::into("accounts").set("id", 1).set("balance", 10)).await?;
    let by_id = Prepared::new(Query::table("accounts").key([param(0)]));
    assert_eq!(db.execute(&by_id, [1]).await?.len(), 1);

    here.admin().admin().drop_database("shop").await?;
    assert!(here.databases().is_empty());
    // Asked where it stands and asked through a connection alike.
    assert_eq!(db.execute(&by_id, [1]).await.unwrap_err().code, ErrorCode::Unavailable);
    assert_eq!(db.insert(Insert::into("accounts").set("id", 2).set("balance", 1)).await.unwrap_err().code, ErrorCode::Unavailable);
    // Asked for again, it is a new one.
    let again = here.database("shop").await?;
    assert!(again.describe().await?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_statement_to_be_logged_if_slow_is_answered_the_same() -> DbResult<()> {
    let dir = TempDir::new();
    let config = ServerConfig { sync: false, slow_statement: Some(std::time::Duration::from_secs(3600)), ..ServerConfig::new(dir.path(), "") };
    let here = Embedded::open_with(config).await.expect("the directory opens");
    let db = here.database("shop").await?;
    db.create_table(accounts()).await?;
    db.insert(Insert::into("accounts").set("id", 1).set("balance", 10)).await?;
    assert_eq!(db.execute(&Prepared::new(Query::table("accounts").key([param(0)])), [1]).await?.one()?.get::<i64>("balance")?, 10);
    Ok(())
}

fn hello(version: u32, database: &str) -> Request {
    Request::Hello { version, database: database.to_string(), password: String::new(), client: "another language".to_string() }
}

// A client in another language is handed connections of the directory in
// place of sockets (`Embedded::local`). It greets as it would greet a
// server, and is answered in the version of the protocol it greeted with:
// a client older than a column's flags is described the column without
// them, and one older than the way a query took is told nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_handed_to_a_client_in_another_language_answers_in_its_version() -> DbResult<()> {
    let dir = TempDir::new();
    let here = open(&dir, false).await;
    let db = here.database("shop").await?;
    db.create_table(TableDef::new("notes").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("body", Type::Text).keep_start(64)).primary_key(["id"]).index(IndexDef::new("notes_totals").summary(Vec::<&str>::new(), [("n", count())]))).await?;
    let local = here.local("shop").await?;
    for version in OLDEST_PROTOCOL_VERSION..=PROTOCOL_VERSION {
        let mut conn = local.connect()?;
        let greeted = conn.call(Box::new(hello(version, "shop")), Duration::ZERO).await?;
        assert!(matches!(greeted[..], [Response::Hello { version: PROTOCOL_VERSION, .. }]), "{greeted:?}");
        let described = conn.call(Box::new(Request::Describe), Duration::ZERO).await?;
        let [Response::Tables(tables)] = &described[..] else { panic!("{described:?}") };
        assert_eq!(tables[0].columns[1].keep_start, if version >= COLUMN_FLAGS_VERSION { 64 } else { 0 }, "version {version}");
        // A summary index is a kind of version 10; an older client is
        // described the table without it, and can still read it by name.
        assert_eq!(tables[0].indexes.len(), usize::from(version >= SUMMARY_VERSION), "version {version}");
        let counted = conn.call(Box::new(Request::Query(Query::table("notes").index("notes_totals", KeyRange::all()))), Duration::ZERO).await?;
        assert!(matches!(&counted[..], [Response::Rows { set, .. }] if set.rows.is_empty() && set.columns == ["n"]), "version {version}: {counted:?}");
        // `Explain` is a request of version 4 on.
        if version >= 4 {
            let explained = conn.call(Box::new(Request::Explain(Box::new(Request::Query(Query::table("notes").whole())))), Duration::ZERO).await?;
            let [Response::Rows { set, .. }] = &explained[..] else { panic!("{explained:?}") };
            assert_eq!(set.columns.len(), if version >= CHOSEN_WAY_VERSION { 5 } else { 4 }, "version {version}");
        }
    }
    // Refused as a server refuses a greeting: a version it does not
    // speak. And a greeting that names another database than the one
    // the connection is to, or a role of it: whoever holds the directory
    // is its owner.
    let mut conn = local.connect()?;
    for (version, database, refused) in [
        (OLDEST_PROTOCOL_VERSION - 1, "shop", ErrorCode::ProtocolMismatch),
        (PROTOCOL_VERSION + 1, "shop", ErrorCode::ProtocolMismatch),
        (PROTOCOL_VERSION, "other", ErrorCode::InvalidRequest),
        (PROTOCOL_VERSION, "shop/reader", ErrorCode::InvalidRequest),
        (PROTOCOL_VERSION, "", ErrorCode::InvalidRequest),
    ] {
        assert_eq!(conn.call(Box::new(hello(version, database)), Duration::ZERO).await.unwrap_err().code, refused, "{version} {database:?}");
    }
    // On no database, for administering, the greeting names none.
    let mut admin = here.local_admin().connect()?;
    assert_eq!(admin.call(Box::new(hello(PROTOCOL_VERSION, "shop")), Duration::ZERO).await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert!(matches!(admin.call(Box::new(hello(OLDEST_PROTOCOL_VERSION, "")), Duration::ZERO).await?[..], [Response::Hello { .. }]));
    let listed = admin.call(Box::new(Request::Admin(Admin::ListDatabases)), Duration::ZERO).await?;
    assert!(matches!(&listed[..], [Response::Names(names)] if names == &["shop"]), "{listed:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn embedded_opens_without_an_admin_password_but_refuses_empty_passwords_for_databases_and_roles() -> DbResult<()> {
    let dir1 = TempDir::new();
    let here1 = Embedded::open(dir1.path()).await.expect("Embedded::open opens without an admin password");
    here1.close().await.expect("clean close");

    let dir2 = TempDir::new();
    let here = Embedded::open_with(ServerConfig::new(dir2.path(), "")).await.expect("Embedded::open_with ignores an empty admin password");
    let admin = here.admin();

    assert_eq!(admin.admin().create_database("empty", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(admin.admin().create_database_if_not_exists("empty", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert!(admin.admin().list_databases().await?.is_empty(), "neither refused create left a database behind");

    let shop = here.database("shop").await?;
    assert_eq!(admin.admin().create_database_if_not_exists("shop", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(admin.admin().set_password("shop", "").await.unwrap_err().code, ErrorCode::InvalidRequest);

    assert_eq!(shop.roles().create("empty", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(shop.roles().create_if_not_exists("empty", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert!(shop.roles().list().await?.is_empty());

    shop.roles().create("reader", "role-password").await?;
    assert_eq!(shop.roles().create_if_not_exists("reader", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(shop.roles().set_password("reader", "").await.unwrap_err().code, ErrorCode::InvalidRequest);
    drop((shop, admin));
    here.close().await.expect("clean close");
    Ok(())
}
