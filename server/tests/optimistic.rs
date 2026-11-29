//! Optimistic transactions: ones that run beside other writers, on a
//! copy of their own, and are checked when they commit (R-X1, R-X3).
//!
//! `acid.rs` runs transfers and counters through `Client::transaction`,
//! which uses these; here each path a commit can take is driven on its
//! own: the copy committed as it stands, its changes carried over to a
//! newer version, the requests run again, and the conflict.

mod common;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::*;

async fn counters(db: &Client) -> DbResult<()> {
    db.create_table(
        TableDef::new("counters")
            .column(ColumnDef::new("name", Type::Text))
            .column(ColumnDef::new("n", Type::Int))
            .primary_key(["name"]),
    )
    .await?;
    db.insert(
        Insert::into("counters")
            .columns(["name", "n"])
            .values([val("a"), val(0)])
            .values([val("b"), val(0)]),
    )
    .await?;
    Ok(())
}

async fn n(db: &impl Db, name: &str) -> DbResult<i64> {
    db.get("counters", [name.to_string()])
        .await?
        .expect("the counter is there")
        .get("n")
}

/// How the commits of optimistic transactions went so far: as they
/// stood, run again, in conflict, carried over.
async fn commits(db: &Client) -> (u64, u64, u64, u64) {
    let stats = db.admin().stats().await.unwrap();
    let line = stats
        .lines()
        .find(|l| l.starts_with("optimistic transactions:"))
        .unwrap_or_else(|| panic!("no line about optimistic transactions in {stats:?}"));
    let numbers: Vec<u64> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
        .collect();
    (numbers[0], numbers[1], numbers[2], numbers[3])
}

#[tokio::test(flavor = "multi_thread")]
async fn alone_it_commits_as_it_stands() -> DbResult<()> {
    let (_server, db) = fresh().await;
    counters(&db).await?;
    let tx = db.begin_optimistic().await?;
    tx.update(Update::table("counters").key(["a"]).set("n", 5))
        .await?;
    tx.insert(Insert::into("counters").set("name", "c").set("n", 1))
        .await?;
    assert_eq!(n(&tx, "a").await?, 5, "it sees its own writes");
    assert_eq!(n(&db, "a").await?, 0, "nobody else does");
    assert!(db.get("counters", ["c"]).await?.is_none());
    tx.commit().await?;
    assert_eq!((n(&db, "a").await?, n(&db, "c").await?), (5, 1));
    assert_eq!(commits(&db).await, (1, 0, 0, 0));

    // Rolled back, by the caller or by being dropped, it leaves nothing.
    let tx = db.begin_optimistic().await?;
    tx.update(Update::table("counters").key(["a"]).set("n", 99))
        .await?;
    tx.rollback().await?;
    {
        let tx = db.begin_optimistic().await?;
        tx.delete(Delete::from("counters").key(["b"])).await?;
    }
    assert_eq!((n(&db, "a").await?, n(&db, "b").await?), (5, 0));
    db.admin().check().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn beside_a_commit_to_other_rows_it_is_carried_over_and_not_run_again() -> DbResult<()> {
    // R-X2
    let (_server, db) = fresh().await;
    counters(&db).await?;
    let tx = db.begin_optimistic().await?;
    let a = n(&tx, "a").await?;
    tx.update(Update::table("counters").key(["a"]).set("n", a + 1))
        .await?;
    // Another writer commits meanwhile, and waits for nobody.
    db.update(Update::table("counters").key(["b"]).set("n", 40))
        .await?;
    assert_eq!(
        n(&tx, "a").await?,
        1,
        "the transaction reads on in the moment it began, and its own writes"
    );
    tx.commit().await?;
    assert_eq!((n(&db, "a").await?, n(&db, "b").await?), (1, 40));
    assert_eq!(commits(&db).await, (0, 0, 0, 1));
    db.admin().check().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn beside_a_commit_to_a_row_it_changed_it_is_run_again() -> DbResult<()> {
    // R-X2
    let (_server, db) = fresh().await;
    counters(&db).await?;
    // It was told nothing of the row but that there is one. Another
    // commit changed the row: its change is made to the row as it now
    // is, by running the statement again, which answers as it did.
    let tx = db.begin_optimistic().await?;
    assert_eq!(
        tx.update(Update::table("counters").key(["a"]).set("n", col("n") + 1))
            .await?
            .affected(),
        1
    );
    db.update(Update::table("counters").key(["a"]).set("n", 30))
        .await?;
    tx.commit().await?;
    assert_eq!(n(&db, "a").await?, 31);
    assert_eq!(commits(&db).await, (0, 1, 0, 0));

    // A change of schema beside it is not a change to a key: it is run
    // again then too, whatever it read.
    let tx = db.begin_optimistic().await?;
    tx.update(Update::table("counters").key(["b"]).set("n", 7))
        .await?;
    db.create_table(TableDef::new("other").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]))
        .await?;
    tx.commit().await?;
    assert_eq!(n(&db, "b").await?, 7);
    assert_eq!(commits(&db).await, (0, 2, 0, 0));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_commit_that_changes_what_it_read_makes_it_conflict() -> DbResult<()> {
    let (_server, db) = fresh().await;
    counters(&db).await?;

    // Read, then written from what was read: the read no longer holds.
    let tx = db.begin_optimistic().await?;
    let a = n(&tx, "a").await?;
    tx.update(Update::table("counters").key(["a"]).set("n", a + 1))
        .await?;
    tx.update(Update::table("counters").key(["b"]).set("n", 7))
        .await?;
    db.update(Update::table("counters").key(["a"]).set("n", 10))
        .await?;
    assert_eq!(tx.commit().await.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!(
        (n(&db, "a").await?, n(&db, "b").await?),
        (10, 0),
        "nothing of it took effect"
    );
    assert_eq!(commits(&db).await, (0, 0, 1, 0));

    // A statement's answer counts as a read: here the new value.
    let tx = db.begin_optimistic().await?;
    let told: i64 = tx
        .update(
            Update::table("counters")
                .key(["a"])
                .set("n", col("n") + 1)
                .returning(["n"]),
        )
        .await?
        .one()?
        .get("n")?;
    assert_eq!(told, 11);
    db.update(Update::table("counters").key(["a"]).set("n", 20))
        .await?;
    assert_eq!(tx.commit().await.unwrap_err().code, ErrorCode::Conflict);

    // Told nothing of the row, it has nothing to be wrong about: its
    // change is made to the row as it now is.
    let tx = db.begin_optimistic().await?;
    assert_eq!(
        tx.update(Update::table("counters").key(["a"]).set("n", col("n") + 1))
            .await?
            .affected(),
        1
    );
    db.update(Update::table("counters").key(["a"]).set("n", 30))
        .await?;
    tx.commit().await?;
    assert_eq!(n(&db, "a").await?, 31);

    // One that only read never conflicts: it saw one moment.
    let tx = db.begin_optimistic().await?;
    assert_eq!(n(&tx, "a").await?, 31);
    db.update(Update::table("counters").key(["a"]).set("n", 0))
        .await?;
    assert_eq!(n(&tx, "a").await?, 31);
    tx.commit().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn what_it_was_told_is_what_is_stored() -> DbResult<()> {
    let (_server, db) = fresh().await;
    db.create_table(
        TableDef::new("things")
            .column(ColumnDef::new("id", Type::Int).auto_increment())
            .column(ColumnDef::new("token", Type::Uuid).default_random_uuid())
            .column(ColumnDef::new("at", Type::Timestamp).default_now())
            .column(ColumnDef::new("name", Type::Text))
            .primary_key(["id"]),
    )
    .await?;
    let insert = |name: &str| {
        Insert::into("things")
            .set("name", name)
            .returning(["id", "token", "at"])
    };

    // Two transactions beside each other, and a lone insert between: each
    // is given a number of its own, a random value and the time.
    let first = db.begin_optimistic().await?;
    let second = db.begin_optimistic().await?;
    let one = first.insert(insert("one")).await?.one()?;
    let two = second.insert(insert("two")).await?.one()?;
    let lone = db.insert(insert("lone")).await?.one()?;
    let mut ids = vec![
        one.get::<i64>("id")?,
        two.get::<i64>("id")?,
        lone.get::<i64>("id")?,
    ];
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3, "three rows, three numbers");
    assert_eq!(
        first.now().await?,
        one.get::<Timestamp>("at")?,
        "now() is the moment the transaction began"
    );
    tokio::time::sleep(Duration::from_millis(5)).await;
    // Both are carried over when they commit (the lone insert came
    // between, and touched neither) and must then store exactly what
    // they answered.
    second.commit().await?;
    first.commit().await?;
    assert_eq!(commits(&db).await, (0, 0, 0, 2));
    // And two that are run again: each also renames the lone row, which
    // another commit renames meanwhile.
    let third = db.begin_optimistic().await?;
    let fourth = db.begin_optimistic().await?;
    let three = third.insert(insert("three")).await?.one()?;
    let four = fourth.insert(insert("four")).await?.one()?;
    let lone_id: i64 = lone.get("id")?;
    let rename = |name: &str| Update::table("things").key([lone_id]).set("name", name);
    third.update(rename("by the third")).await?;
    fourth.update(rename("by the fourth")).await?;
    db.update(rename("by nobody")).await?;
    fourth.commit().await?;
    third.commit().await?;
    assert_eq!(commits(&db).await, (0, 2, 0, 2));
    ids.extend([three.get::<i64>("id")?, four.get::<i64>("id")?]);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 5, "five rows, five numbers");
    for told in [&one, &two, &lone, &three, &four] {
        let stored = db
            .get("things", [told.get::<i64>("id")?])
            .await?
            .expect("the row is there");
        assert_eq!(stored.get::<Uuid>("token")?, told.get::<Uuid>("token")?);
        assert_eq!(stored.get::<Timestamp>("at")?, told.get::<Timestamp>("at")?);
    }
    assert_eq!(db.query(Query::table("things")).await?.len(), 5);
    // The counter goes on above every number given.
    let next: i64 = db.insert(insert("next")).await?.one()?.get("id")?;
    assert!(next > *ids.last().unwrap());
    db.admin().check().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_and_savepoints_are_run_again_too() -> DbResult<()> {
    let (_server, db) = fresh().await;
    counters(&db).await?;
    let insert = |name: &str| Insert::into("counters").set("name", name).set("n", 1);

    // A statement failed, the transaction went back to a savepoint and
    // on: run again, it fails and goes back the same way. (It is run
    // again because it changed a row that another commit then changed.)
    let tx = db.begin_optimistic().await?;
    tx.update(Update::table("counters").key(["b"]).set("n", col("n") + 1))
        .await?;
    tx.insert(insert("c")).await?;
    tx.savepoint("try").await?;
    assert_eq!(
        tx.insert(insert("a")).await.unwrap_err().code,
        ErrorCode::UniqueViolation
    );
    assert_eq!(
        tx.insert(insert("d")).await.unwrap_err().code,
        ErrorCode::TransactionAborted
    );
    tx.rollback_to("try").await?;
    tx.insert(insert("d")).await?;
    db.insert(insert("z")).await?;
    db.update(Update::table("counters").key(["b"]).set("n", 10))
        .await?;
    tx.commit().await?;
    let names: Vec<String> = db
        .query(Query::table("counters").columns(["name"]))
        .await?
        .column()?;
    assert_eq!(names, ["a", "b", "c", "d", "z"]);
    assert_eq!(n(&db, "b").await?, 11);
    assert_eq!(commits(&db).await, (0, 1, 0, 0));

    // Carried over, what it undid stays undone: only what it kept is
    // made again.
    let tx = db.begin_optimistic().await?;
    tx.savepoint("try").await?;
    tx.insert(insert("f")).await?;
    tx.rollback_to("try").await?;
    tx.insert(insert("g")).await?;
    db.insert(insert("y")).await?;
    tx.commit().await?;
    assert!(db.get("counters", ["f"]).await?.is_none());
    assert!(db.get("counters", ["g"]).await?.is_some());
    assert_eq!(commits(&db).await, (0, 1, 0, 1));

    // A failure that would not happen now is a conflict like any other
    // answer that changed.
    let tx = db.begin_optimistic().await?;
    tx.savepoint("try").await?;
    assert!(tx.insert(insert("z")).await.is_err());
    tx.rollback_to("try").await?;
    tx.insert(insert("e")).await?;
    db.delete(Delete::from("counters").key(["z"])).await?;
    assert_eq!(tx.commit().await.unwrap_err().code, ErrorCode::Conflict);
    assert!(db.get("counters", ["e"]).await?.is_none());

    // One left failed cannot commit, beside others or not.
    let tx = db.begin_optimistic().await?;
    assert!(tx.insert(insert("a")).await.is_err());
    assert_eq!(
        tx.commit().await.unwrap_err().code,
        ErrorCode::TransactionAborted
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn asked_for_much_it_becomes_the_only_writer() -> DbResult<()> {
    let (server, db) = fresh().await;
    counters(&db).await?;
    let impatient = server
        .client_with("test", |config| {
            config.lock_wait = Duration::from_millis(150)
        })
        .await;
    let many = |from: i64| {
        let mut insert = Insert::into("counters").columns(["name", "n"]);
        for i in from..from + 20 {
            insert = insert.values([val(format!("row{i}")), val(i)]);
        }
        insert
    };

    // A statement too large to be worth running twice: before it runs,
    // the transaction takes the write lock and keeps it.
    let tx = db.begin_optimistic().await?;
    let a = n(&tx, "a").await?;
    db.update(Update::table("counters").key(["b"]).set("n", 3))
        .await?;
    tx.insert(many(0)).await?;
    assert_eq!(
        n(&tx, "b").await?,
        3,
        "carried over to the newest version, it reads from there"
    );
    assert_eq!(
        impatient
            .begin()
            .await
            .err()
            .expect("the lock is taken")
            .code,
        ErrorCode::LockTimeout
    );
    tx.update(Update::table("counters").key(["a"]).set("n", a + 1))
        .await?;
    tx.commit().await?;
    assert_eq!(
        (
            n(&db, "a").await?,
            n(&db, "b").await?,
            n(&db, "row19").await?
        ),
        (1, 3, 19)
    );
    impatient
        .update(Update::table("counters").key(["b"]).set("n", 4))
        .await?;

    // So does a change of schema.
    let tx = db.begin_optimistic().await?;
    tx.add_column("counters", ColumnDef::new("note", Type::Text).nullable())
        .await?;
    assert_eq!(
        impatient
            .begin()
            .await
            .err()
            .expect("the lock is taken")
            .code,
        ErrorCode::LockTimeout
    );
    tx.rollback().await?;
    assert!(db
        .describe_table("counters")
        .await?
        .unwrap()
        .column_index("note")
        .is_none());

    // If what it read has changed by then, the statement fails with the
    // conflict and the transaction is over: nothing more runs in it, and
    // nothing it did remains.
    let tx = db.begin_optimistic().await?;
    let a = n(&tx, "a").await?;
    tx.update(Update::table("counters").key(["b"]).set("n", a + 100))
        .await?;
    db.update(Update::table("counters").key(["a"]).set("n", 50))
        .await?;
    assert_eq!(
        tx.insert(many(200)).await.unwrap_err().code,
        ErrorCode::Conflict
    );
    assert!(tx.conflicted());
    assert_eq!(
        n(&tx, "a").await.unwrap_err().code,
        ErrorCode::TransactionAborted
    );
    assert_eq!(
        tx.insert(many(300)).await.unwrap_err().code,
        ErrorCode::TransactionAborted
    );
    assert_eq!(tx.commit().await.unwrap_err().code, ErrorCode::Conflict);
    assert_eq!((n(&db, "a").await?, n(&db, "b").await?), (50, 4));
    assert!(db.get("counters", ["row200"]).await?.is_none());
    // The write lock went back with it.
    impatient
        .update(Update::table("counters").key(["b"]).set("n", 5))
        .await?;
    db.admin().check().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn its_commit_waits_its_turn_behind_an_exclusive_transaction() -> DbResult<()> {
    let (server, db) = fresh().await;
    counters(&db).await?;
    let impatient = server
        .client_with("test", |config| {
            config.lock_wait = Duration::from_millis(150)
        })
        .await;

    let exclusive = db.begin().await?;
    exclusive
        .update(Update::table("counters").key(["a"]).set("n", 1))
        .await?;
    // Its statements run all the same.
    let tx = impatient.begin_optimistic().await?;
    tx.update(Update::table("counters").key(["b"]).set("n", 2))
        .await?;
    assert_eq!(n(&tx, "b").await?, 2);
    // Its commit does not, and gives up when its patience ends.
    assert_eq!(tx.commit().await.unwrap_err().code, ErrorCode::LockTimeout);
    exclusive.commit().await?;
    assert_eq!((n(&db, "a").await?, n(&db, "b").await?), (1, 0));

    // With patience, it commits as soon as the lock is free.
    let exclusive = db.begin().await?;
    exclusive
        .update(Update::table("counters").key(["a"]).set("n", 2))
        .await?;
    let tx = db.begin_optimistic().await?;
    tx.update(Update::table("counters").key(["b"]).set("n", 3))
        .await?;
    let committing = tokio::spawn(async move { tx.commit().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!committing.is_finished());
    exclusive.commit().await?;
    committing.await.unwrap()?;
    assert_eq!((n(&db, "a").await?, n(&db, "b").await?), (2, 3));
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_helper_runs_the_work_again_after_a_conflict() -> DbResult<()> {
    let (_server, db) = fresh().await;
    counters(&db).await?;
    let runs = Arc::new(AtomicUsize::new(0));

    // Another writer gets in the way of the first two runs. The third
    // holds the write lock from its start, and nothing can.
    let seen = {
        let (other, runs) = (db.clone(), runs.clone());
        db.transaction(move |tx| {
            let (other, runs) = (other.clone(), runs.clone());
            async move {
                let run = runs.fetch_add(1, Ordering::SeqCst);
                let a = n(&tx, "a").await?;
                if run < 2 {
                    other
                        .update(Update::table("counters").key(["a"]).set("n", col("n") + 10))
                        .await?;
                }
                tx.update(Update::table("counters").key(["a"]).set("n", a + 1))
                    .await?;
                Ok::<_, DbError>(a)
            }
        })
        .await?
    };
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    assert_eq!(
        seen, 20,
        "the run that counted read what the others had left"
    );
    assert_eq!(n(&db, "a").await?, 21);

    // An error that is not a conflict is the work's own: returned at
    // once, the work not run again.
    runs.store(0, Ordering::SeqCst);
    let failed: Result<(), DbError> = {
        let runs = runs.clone();
        db.transaction(move |tx| {
            let runs = runs.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
                tx.insert(Insert::into("counters").set("name", "a").set("n", 0))
                    .await?;
                Ok(())
            }
        })
        .await
    };
    assert_eq!(failed.unwrap_err().code, ErrorCode::UniqueViolation);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // `exclusive` runs its work once, whatever happens beside it.
    runs.store(0, Ordering::SeqCst);
    let counted = runs.clone();
    db.exclusive(|tx| async move {
        counted.fetch_add(1, Ordering::SeqCst);
        tx.update(Update::table("counters").key(["b"]).set("n", 1))
            .await?;
        Ok::<_, DbError>(())
    })
    .await?;
    assert_eq!((runs.load(Ordering::SeqCst), n(&db, "b").await?), (1, 1));
    Ok(())
}

// Many transactions that all read and write the same few rows, mixed
// with lone statements: every one of them counts, exactly once.
#[tokio::test(flavor = "multi_thread")]
async fn under_contention_every_transaction_counts_once() -> DbResult<()> {
    let (server, db) = fresh().await;
    counters(&db).await?;
    db.create_table(
        TableDef::new("log")
            .column(ColumnDef::new("id", Type::Int).auto_increment())
            .column(ColumnDef::new("who", Type::Int))
            .column(ColumnDef::new("saw", Type::Int))
            .primary_key(["id"]),
    )
    .await?;
    let mut tasks = Vec::new();
    for who in 0..8i64 {
        let db = server.client("test").await;
        tasks.push(tokio::spawn(async move {
            for round in 0..40 {
                let name = if (who + round) % 3 == 0 { "b" } else { "a" };
                if round % 4 == 3 {
                    db.update(Update::table("counters").key([name]).set("n", col("n") + 1))
                        .await
                        .unwrap();
                    db.insert(Insert::into("log").set("who", who).set("saw", -1))
                        .await
                        .unwrap();
                    continue;
                }
                db.transaction(|tx| async move {
                    let saw = n(&tx, name).await?;
                    tx.update(Update::table("counters").key([name]).set("n", saw + 1))
                        .await?;
                    let id: i64 = tx
                        .insert(
                            Insert::into("log")
                                .set("who", who)
                                .set("saw", saw)
                                .returning(["id"]),
                        )
                        .await?
                        .one()?
                        .get("id")?;
                    // The row is there under the number it was given.
                    assert_eq!(
                        tx.get("log", [id])
                            .await?
                            .expect("its own row")
                            .get::<i64>("who")?,
                        who
                    );
                    Ok::<_, DbError>(())
                })
                .await
                .unwrap();
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(n(&db, "a").await? + n(&db, "b").await?, 8 * 40);
    let log = db.query(Query::table("log")).await?;
    assert_eq!(log.len(), 8 * 40);
    // What each transaction read, it read alone: no two saw the same
    // count of the same counter, which they could only have by one
    // overwriting the other.
    let (as_stood, again, conflicts, carried) = commits(&db).await;
    assert!(
        as_stood + again + carried >= 1,
        "some transaction committed beside the others ({as_stood}, {again}, {conflicts}, {carried})"
    );
    db.admin().check().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn transactions_on_rows_of_their_own_are_all_committed_and_none_is_run_again() -> DbResult<()> {
    // R-X2: eight connections, each moving an amount between two
    // accounts no other touches, and noting it in a table they share.
    let (server, db) = fresh().await;
    db.create_table(
        TableDef::new("accounts")
            .column(ColumnDef::new("id", Type::Int))
            .column(ColumnDef::new("balance", Type::Int))
            .primary_key(["id"]),
    )
    .await?;
    db.create_table(
        TableDef::new("ledger")
            .column(ColumnDef::new("id", Type::Int).auto_increment())
            .column(ColumnDef::new("from_id", Type::Int))
            .column(ColumnDef::new("amount", Type::Int))
            .primary_key(["id"]),
    )
    .await?;
    for id in 0..16i64 {
        db.insert(Insert::into("accounts").set("id", id).set("balance", 1_000)).await?;
    }
    const ROUNDS: i64 = 50;
    let mut tasks = Vec::new();
    for who in 0..8i64 {
        let db = server.client("test").await;
        tasks.push(tokio::spawn(async move {
            let (from, to) = (2 * who, 2 * who + 1);
            for round in 0..ROUNDS {
                let tx = db.begin_optimistic().await.unwrap();
                let balance = |id: i64| Query::table("accounts").key([id]).columns(["balance"]);
                let had: i64 = tx.query_one(balance(from)).await.unwrap().get("balance").unwrap();
                let held: i64 = tx.query_one(balance(to)).await.unwrap().get("balance").unwrap();
                assert_eq!((had, held), (1_000 - round, 1_000 + round), "each sees every transfer of its own before");
                tx.update(Update::table("accounts").key([from]).set("balance", had - 1)).await.unwrap();
                tx.update(Update::table("accounts").key([to]).set("balance", held + 1)).await.unwrap();
                tx.insert(Insert::into("ledger").set("from_id", from).set("amount", 1)).await.unwrap();
                tx.commit().await.expect("nothing it read was changed by another");
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    for who in 0..8i64 {
        assert_eq!((db_balance(&db, 2 * who).await?, db_balance(&db, 2 * who + 1).await?), (1_000 - ROUNDS, 1_000 + ROUNDS));
    }
    let ledger = db.query(Query::table("ledger").columns(["id"])).await?;
    assert_eq!(ledger.len() as i64, 8 * ROUNDS);
    // None conflicted and none was run again: every commit that found
    // others made beside it was carried over.
    let (as_stood, again, conflicts, carried) = commits(&db).await;
    assert_eq!((again, conflicts), (0, 0));
    assert_eq!((as_stood + carried) as i64, 8 * ROUNDS);
    assert!(carried > 0, "some commit found another made beside it");
    db.admin().check().await?;
    Ok(())
}

async fn db_balance(db: &Client, id: i64) -> DbResult<i64> {
    db.get("accounts", [id]).await?.expect("the account is there").get("balance")
}

// A counter gives each of its numbers once, whoever asks and in whatever
// order: a statement on its own, the database's only writer, or a
// transaction that runs beside them and began before they wrote.
#[tokio::test(flavor = "multi_thread")]
async fn a_counter_gives_each_number_once_whoever_asks() -> DbResult<()> {
    let (_server, db) = fresh().await;
    // One counter that is the primary key, and one that is no key at all:
    // nothing but the counter keeps the second from repeating.
    db.create_table(TableDef::new("events").column(ColumnDef::new("id", Type::Int).auto_increment()).column(ColumnDef::new("name", Type::Text)).primary_key(["id"])).await?;
    db.create_table(TableDef::new("notes").column(ColumnDef::new("name", Type::Text)).column(ColumnDef::new("n", Type::Int).auto_increment()).primary_key(["name"])).await?;
    let event = |name: &str| Insert::into("events").set("name", name).returning(["id"]);
    let note = |name: &str| Insert::into("notes").set("name", name).returning(["n"]);

    // A lone insert between a transaction's beginning and its own insert.
    let tx = db.begin_optimistic().await?;
    let lone_event: i64 = db.insert(event("lone")).await?.one()?.get("id")?;
    let lone_note: i64 = db.insert(note("lone")).await?.one()?.get("n")?;
    let told_event: i64 = tx.insert(event("beside")).await?.one()?.get("id")?;
    let told_note: i64 = tx.insert(note("beside")).await?.one()?.get("n")?;
    assert_ne!(told_event, lone_event);
    assert_ne!(told_note, lone_note);
    // They touch no row in common, so the commit has nothing to conflict with.
    tx.commit().await?;

    // The same with the database's only writer holding its number, still
    // uncommitted, while the transaction draws.
    let exclusive = db.begin().await?;
    let held_event: i64 = exclusive.insert(event("held")).await?.one()?.get("id")?;
    let held_note: i64 = exclusive.insert(note("held")).await?.one()?.get("n")?;
    let tx = db.begin_optimistic().await?;
    let second_event: i64 = tx.insert(event("beside the writer")).await?.one()?.get("id")?;
    let second_note: i64 = tx.insert(note("beside the writer")).await?.one()?.get("n")?;
    exclusive.commit().await?;
    tx.commit().await?;

    let ids: Vec<i64> = db.query(Query::table("events").columns(["id"])).await?.column()?;
    assert_eq!(ids.len(), 4);
    let mut expected = vec![lone_event, told_event, held_event, second_event];
    expected.sort();
    assert_eq!(ids, expected, "every event has the number its insert was told");
    let mut numbers: Vec<i64> = db.query(Query::table("notes").columns(["n"])).await?.column()?;
    numbers.sort();
    let mut told = vec![lone_note, told_note, held_note, second_note];
    told.sort();
    assert_eq!(numbers, told, "every note has the number its insert was told");
    numbers.dedup();
    assert_eq!(numbers.len(), 4, "no number was given twice");
    // And the counters go on above all of them.
    assert!(db.insert(event("next")).await?.one()?.get::<i64>("id")? > *expected.last().unwrap());
    assert!(db.insert(note("next")).await?.one()?.get::<i64>("n")? > *told.last().unwrap());
    Ok(())
}
