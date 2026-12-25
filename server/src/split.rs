//! A shard split in two where it is (`docs/SCALING.md`, section 7).
//!
//! A shard of `d` bits, number `n`, becomes two of `d + 1`: `n` and
//! `n + 2^d`. Each half is made on this server from the archive's pages
//! of one checkpoint of the shard, which copies no page (`take_up_at`),
//! and is then told which shard it is, rid of the rows that are the
//! other's, and given what the shard committed since, but for the rows
//! that are the other's (`Tx::replay_held`). All of that while the shard
//! answers as before. Then the shard is held, the halves are given its
//! last commits, and one record makes the split: the database's, whose
//! map gives each key to one half from then on and which names the
//! halves' histories. The halves' own records follow, written by whoever
//! next finds them behind the database's (`finish_split`), and the
//! shard's file goes from this server. What a client waits for is that
//! last part, which does not grow with the shard.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use database_engine::engine::{order_name, shard_name};
use database_protocol::error::{DbError, DbResult, ErrorCode};

use crate::cluster::{self, Record};
use crate::State;

/// How many rows of the other half a transaction of a half removes.
const REMOVED_AT_A_TIME: usize = 2_000;
/// At most how many of the shard's commits are left to give the halves
/// once it is held, where the catching up before gains on the writer:
/// it is done again until fewer than this were left.
const LEFT_FOR_THE_HOLD: usize = 64;
/// How long a split waits for the transactions across shards that a
/// shard has voted on to be decided, before it holds the shard.
const VOTES_WAIT: Duration = Duration::from_secs(10);
/// How much of the shard's log a half is given in one transaction of
/// its own: commits, and bytes of them. Given a commit at a time, a half
/// commits as often as the shard does, and falls behind a busy writer.
const GIVEN_AT_ONCE: (usize, usize) = (1_000, 4 << 20);

/// Whether shard `number` of a database whose shards hold `bits` low
/// bits each is one: a number past a shard's bits is held by that one.
pub(crate) fn exists(bits: &[u8], number: u32) -> bool {
    bits.get(number as usize).is_some_and(|held| u64::from(number) < 1u64 << held)
}

/// Keeps everything in the archive of the database it was made for, as
/// a split or a making of a sharded database needs from the checkpoint
/// it is made from on (`Database::keep_archive`): until it is dropped,
/// on whatever way out, given up or done.
struct Keeping(Arc<database_engine::db::Database>);

impl Keeping {
    fn new(db: &Arc<database_engine::db::Database>) -> Keeping {
        db.keep_archive(true);
        Keeping(db.clone())
    }
}

impl Drop for Keeping {
    fn drop(&mut self) {
        self.0.keep_archive(false);
    }
}

/// Splits shard `number` of the sharded database `database`, which this
/// server has; and takes up both halves here, from where the balancing
/// of the cluster may give one to another server.
pub(crate) async fn split(state: &Arc<State>, database: &str, number: u32, bits: u8) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("a server of a cluster");
    let name = shard_name(database, number);
    let (made, sibling) = {
        let _turn = cluster.turn(&name).await;
        let (work, database) = (state.clone(), database.to_string());
        match cluster::blocking(move || split_here(&work, &database, number, bits)).await?? {
            Some(split) => split,
            // Split already, by an earlier asking.
            None => return Ok(()),
        }
    };
    // Taken up here, from the halves' histories, which the records name.
    for half in [name, sibling] {
        take_up(state, &half).await?;
    }
    let _ = made;
    Ok(())
}

/// Takes up here a shard that this server made: unless a server asked
/// for it first, by a client its map sent there, has taken it up, which
/// serves as well.
async fn take_up(state: &Arc<State>, name: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    let Err(e) = cluster::attach(state, name, false, false).await else {
        cluster.made_here(name);
        return Ok(());
    };
    let elsewhere = cluster.catalog.read(name).map_err(cluster::io_error)?.is_some_and(|now| !now.node.is_empty() && now.node != cluster.node);
    if elsewhere {
        return Ok(());
    }
    Err(e)
}

/// `split`, but for taking the halves up. Returns the database's record
/// as the split left it, and the name of the half that is new.
fn split_here(state: &Arc<State>, database: &str, number: u32, expected: u8) -> DbResult<Option<(Record, String)>> {
    let cluster = state.cluster.as_ref().unwrap();
    let engine = &state.engine;
    let record = cluster.catalog.read(database).map_err(cluster::io_error)?.filter(Record::sharded).ok_or_else(|| DbError::not_found(format!("no sharded database {database:?}")))?;
    if !exists(&record.shards, number) {
        return Err(DbError::not_found(format!("sharded database {database:?} has no shard {number}")));
    }
    let bits = record.shards[number as usize];
    if bits > expected {
        return Ok(None);
    }
    if bits >= 31 {
        return Err(DbError::invalid(format!("shard {number} of {database:?} holds a key of 31 bits, and is split no further")));
    }
    let name = shard_name(database, number);
    let sibling_number = number + (1 << bits);
    let sibling = shard_name(database, sibling_number);
    let old = engine.database(&name).map_err(|_| DbError::new(ErrorCode::Unavailable, format!("{name:?} is not on this server")))?;
    let history = engine.history_of(&name).ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("{name:?} has no history in the archive")))?;
    // Every checkpoint's pages stay in the archive until this is done:
    // the halves are made from one of them.
    let _keeping = Keeping::new(&old);
    let at = old.checkpoint_layered().map_err(|e| e.into_db())?.ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("the archive does not hold the pages of {name:?}'s last checkpoint: it is split once it does")))?;
    // Made under numbers no shard can have while this one holds the keys
    // they would: the sibling's own, and the one after it. One left by a
    // split that was given up goes.
    let halves = [(shard_name(database, number + (2 << bits)), number), (sibling.clone(), sibling_number)];
    let mut made = Vec::new();
    let outcome = (|| {
        for (local, half) in &halves {
            if let Ok(left) = engine.database(local) {
                engine.abandon_database(&left).map_err(|e| e.into_db())?;
            }
            if !engine.take_up_at(&history, local, at).map_err(|e| e.into_db())? {
                return Err(DbError::new(ErrorCode::Unavailable, format!("the archive does not hold the pages of {name:?} as of log file {at}")));
            }
            let db = engine.database(local).map_err(|e| e.into_db())?;
            made.push(db.clone());
            let mut txn = db.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
            txn.raw().map_err(|e| e.into_db())?.set_shard(*half, bits + 1);
            txn.commit().map_err(|e| e.into_db())?;
            // Rid of the other half's rows, a transaction at a time.
            let mut from = HashMap::new();
            loop {
                let mut txn = db.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
                let removed = txn.raw().map_err(|e| e.into_db())?.remove_foreign(REMOVED_AT_A_TIME, &mut from).map_err(|e| e.into_db())?;
                txn.commit().map_err(|e| e.into_db())?;
                if removed == 0 {
                    break;
                }
            }
        }
        // What the shard committed since, while it goes on committing.
        let mut position = (at, 0u64);
        catch_up_to_the_hold(state, &name, &history, &mut position, &made)?;
        // The shard's pages as of now to the archive, and the halves',
        // so that what is left to write once it is held is the last of
        // its commits.
        old.checkpoint().map_err(|e| e.into_db())?;
        for db in &made {
            db.checkpoint().map_err(|e| e.into_db())?;
        }
        // And what the shard committed while they were made.
        catch_up_to_the_hold(state, &name, &history, &mut position, &made)?;
        // Held, with no transaction across shards it voted on waiting
        // for its outcome: an outcome would come to the shard, which
        // does not hold the other half's rows from then on.
        let began = Instant::now();
        let version = loop {
            while !old.shard().votes.is_empty() {
                if began.elapsed() > VOTES_WAIT {
                    return Err(DbError::new(ErrorCode::LockTimeout, format!("{name:?} had transactions across shards waiting for their outcome for {VOTES_WAIT:?}: it is split when it has none")));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            let version = old.hold(state.config.lock_wait).map_err(|e| e.into_db())?;
            if old.shard().votes.is_empty() {
                break version;
            }
            old.release();
        };
        let held = (|| {
            catch_up(state, &name, &history, &mut position, &made)?;
            old.settle(version).map_err(|e| e.into_db())?;
            // The halves to the archive, whole: their histories are what
            // the records name.
            let mut histories = Vec::new();
            for (db, (_, half)) in made.iter().zip(&halves) {
                histories.push((*half, engine.detach_database(db, false).map_err(|e| e.into_db())?));
            }
            // What a half that removed the other's rows lets go of when
            // it is dropped grows with its size: not while the shard is
            // held.
            let halves = std::mem::take(&mut made);
            std::thread::spawn(move || drop(halves));
            // Nobody is answered from the shard from here on.
            cluster.depose(&name);
            // The split: the database's record, with each half's bits and
            // the histories that its records are to name.
            let mut shards = record.shards.clone();
            shards.resize(shards.len().max(sibling_number as usize + 1), 0);
            shards[number as usize] = bits + 1;
            shards[sibling_number as usize] = bits + 1;
            let split = Record { epoch: record.epoch + 1, shards, map: record.map + 1, split: histories, ..record.clone() };
            if !cluster.catalog.swap(database, record.epoch, &split).map_err(cluster::io_error)? {
                return Err(DbError::new(ErrorCode::Unavailable, format!("sharded database {database:?} changed while {name:?} was being split: try again")));
            }
            Ok(split)
        })();
        match held {
            Ok(split) => Ok(split),
            Err(e) => {
                cluster.undepose(&name);
                old.release();
                Err(e)
            }
        }
    })();
    let split = match outcome {
        Ok(split) => split,
        Err(e) => {
            for db in made {
                let _ = engine.abandon_database(&db);
            }
            return Err(e);
        }
    };
    // The shard's file goes: what it holds is in the halves, and in the
    // archive under its own history, which they carry on.
    cluster::let_go_held(state, &name);
    let split = finish_split(cluster, database)?.unwrap_or(split);
    Ok(Some((split, sibling)))
}

/// Makes database `name` a sharded database of at least `shards` shards
/// where it is: first one of one shard, its tables split by `tables`,
/// where it is not sharded yet (`make`); then a shard of the fewest bits
/// split, one at a time, until there are that many (`split`). Each is
/// asked of the server that has the database or the shard, as any
/// request of it is (`Peers`).
pub(crate) async fn shard(state: &Arc<State>, name: &str, shards: u32, tables: Vec<(String, Vec<String>)>) -> DbResult<()> {
    use database_protocol::message::{Request, Shard};
    let cluster = state.cluster.as_ref().expect("a server of a cluster");
    let read = |name: &str| cluster.catalog.read(name).map_err(cluster::io_error);
    let Some(record) = read(name)?.filter(|record| !record.dropped) else { return Err(DbError::not_found(format!("no database {name:?}"))) };
    if !(1..=cluster::MOST_SHARDS).contains(&shards) {
        return Err(DbError::invalid(format!("a sharded database has from 1 to {} shards: not {shards}", cluster::MOST_SHARDS)));
    }
    if !record.sharded() {
        cluster.peers.forget(name);
        cluster.peers.ask_once(state, name, &Request::Shard(Shard::Make { tables }), 1).await?;
    } else if !tables.is_empty() {
        return Err(DbError::invalid(format!("{name:?} is sharded already: its tables say their keys, and are not told them again")));
    }
    // A split whose server stopped before it gave the halves their
    // records: asked again, they are given them, and it is done.
    finish_split(cluster, name)?;
    loop {
        let Some(record) = read(name)?.filter(Record::sharded) else { return Err(DbError::new(ErrorCode::Unavailable, format!("{name:?} changed while it was being sharded: try again"))) };
        let numbers: Vec<u32> = (0..record.shards.len() as u32).filter(|number| exists(&record.shards, *number)).collect();
        if numbers.len() >= shards as usize {
            return Ok(());
        }
        let number = *numbers.iter().min_by_key(|number| (record.shards[**number as usize], **number)).expect("a sharded database has a shard");
        // A connection kept from before is to what the name was: a shard
        // that was split since, whose connections were closed.
        let shard = shard_name(name, number);
        cluster.peers.forget(&shard);
        cluster.peers.ask_once(state, &shard, &Request::Shard(Shard::Split { number, bits: record.shards[number as usize] }), 1).await?;
    }
}

/// Makes database `name`, which this server has, a sharded database of
/// one shard where it is, and takes the shard up here. As a shard is
/// split, with the database for the shard: a shard made from the
/// archive's pages of a checkpoint of it, told its tables' keys, and
/// given what was committed since; then the database held, the shard
/// given its last commits, and one record that makes it sharded.
pub(crate) async fn make(state: &Arc<State>, name: &str, tables: Vec<(String, Vec<String>)>) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("a server of a cluster");
    {
        let _turn = cluster.turn(name).await;
        // And the order's, which is made here too, and let go.
        let _order = cluster.turn(&order_name(name)).await;
        let (work, name) = (state.clone(), name.to_string());
        cluster::blocking(move || make_here(&work, &name, &tables)).await??;
    }
    take_up(state, &shard_name(name, 0)).await
}

fn make_here(state: &Arc<State>, name: &str, tables: &[(String, Vec<String>)]) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    let engine = &state.engine;
    let record = cluster.catalog.read(name).map_err(cluster::io_error)?.filter(|record| !record.dropped && record.node == cluster.node).ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("{name:?} is not on this server")))?;
    if record.sharded() {
        return Ok(());
    }
    let db = engine.database(name).map_err(|_| DbError::new(ErrorCode::Unavailable, format!("{name:?} is not on this server")))?;
    let history = engine.history_of(name).ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("{name:?} has no history in the archive")))?;
    let _keeping = Keeping::new(&db);
    let at = db.checkpoint_layered().map_err(|e| e.into_db())?.ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("the archive does not hold the pages of {name:?}'s last checkpoint: it is sharded once it does")))?;
    // The shard is made under the number of the half a split of it would
    // make, which no shard has while it is the only one.
    let (local, shard) = (shard_name(name, 1), shard_name(name, 0));
    if let Ok(left) = engine.database(&local) {
        engine.abandon_database(&left).map_err(|e| e.into_db())?;
    }
    if !engine.take_up_at(&history, &local, at).map_err(|e| e.into_db())? {
        return Err(DbError::new(ErrorCode::Unavailable, format!("the archive does not hold the pages of {name:?} as of log file {at}")));
    }
    let made = engine.database(&local).map_err(|e| e.into_db())?;
    let order = order_name(name);
    let outcome = (|| {
        // Told which shard it is, and its tables' keys: refused, with
        // nothing changed, where a table is not what a table of a sharded
        // database may be.
        let mut txn = made.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
        let tx = txn.raw().map_err(|e| e.into_db())?;
        tx.set_shard(0, 0);
        let mut named = Vec::new();
        for table in tx.catalog.tables.values() {
            let Some((_, columns)) = tables.iter().find(|(given, _)| *given == table.name) else {
                return Err(DbError::invalid(format!("table {:?} of {name:?} is given neither a shard key nor that it is a reference table", table.name)));
            };
            let key: Vec<&String> = table.pk.iter().take(columns.len()).map(|i| &table.cols[*i].def.name).collect();
            if key.len() < columns.len() || key.iter().zip(columns).any(|(theirs, given)| *theirs != given) {
                return Err(DbError::invalid(format!("table {:?} is split by {columns:?}, which are not the first columns of its primary key", table.name)));
            }
            named.push((table.name.clone(), columns.len() as u32));
        }
        if let Some((table, _)) = tables.iter().find(|(given, _)| !named.iter().any(|(table, _)| table == given)) {
            return Err(DbError::invalid(format!("{name:?} has no table {table:?}")));
        }
        for (table, key) in &named {
            tx.set_shard_key(table, *key).map_err(|e| e.into_db())?;
        }
        tx.check_shard_tables().map_err(|e| e.into_db())?;
        txn.commit().map_err(|e| e.into_db())?;
        let mut position = (at, 0u64);
        catch_up_to_the_hold(state, name, &history, &mut position, std::slice::from_ref(&made))?;
        made.checkpoint().map_err(|e| e.into_db())?;
        // Its order, as a sharded database that is made has: one left by
        // a making that was given up goes first.
        cluster::forget_left(state, &order)?;
        if let Ok(left) = engine.database(&order) {
            engine.abandon_database(&left).map_err(|e| e.into_db())?;
        }
        if !cluster::claim(state, &order)? {
            return Err(DbError::new(ErrorCode::Unavailable, format!("{order:?} is being made by another server: try again")));
        }
        let made_order = engine.create_shard(&order, 1).map_err(|e| e.into_db())?;
        let mut txn = made_order.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
        for def in crate::order::order_tables() {
            txn.ddl(&database_protocol::message::Ddl::CreateTable { def, if_not_exists: false }, None).map_err(|e| e.into_db())?;
        }
        txn.commit().map_err(|e| e.into_db())?;
        drop(made_order);
        state.access.lock().unwrap().set_note(&order, &record.note).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
        cluster::note(state, &order)?;
        cluster::let_go(state, &order, true, false)?;
        // Held: what it commits from here on would be lost.
        let version = db.hold(state.config.lock_wait).map_err(|e| e.into_db())?;
        let held = (|| {
            catch_up(state, name, &history, &mut position, std::slice::from_ref(&made))?;
            db.settle(version).map_err(|e| e.into_db())?;
            // As it has them now: its record may not hold the last change.
            let roles = cluster::roles_of(&db);
            let made_history = engine.detach_database(&made, false).map_err(|e| e.into_db())?;
            cluster.depose(name);
            // The shard's record first, which nothing reads before the
            // database's says it is sharded; then that one, which does.
            // As for a half (`finish_split`): after the newest record of
            // the name, also one that says it was dropped.
            let now = cluster.catalog.newest(&shard).map_err(cluster::io_error)?;
            let copies = now.as_ref().filter(|now| !now.dropped).map_or(0, |now| now.copies).max(if cluster::copies_for(cluster)? { 3 } else { 0 });
            let fresh = Record { epoch: now.as_ref().map_or(0, |now| now.epoch + 1), history: made_history, note: record.note.clone(), roles: roles.clone(), copies, ..Record::default() };
            let _ = cluster.catalog.swap(&shard, now.map_or(0, |now| now.epoch), &fresh).map_err(cluster::io_error)?;
            let sharded = Record { epoch: record.epoch + 1, note: record.note.clone(), roles, shards: vec![0], map: 1, ..Record::default() };
            if !cluster.catalog.swap(name, record.epoch, &sharded).map_err(cluster::io_error)? {
                return Err(DbError::new(ErrorCode::Unavailable, format!("{name:?} changed while it was being sharded: try again")));
            }
            Ok(())
        })();
        if let Err(e) = held {
            cluster.undepose(name);
            db.release();
            return Err(e);
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        let _ = engine.abandon_database(&made);
        return Err(e);
    }
    // The database's file goes: what it holds is in the shard, and in the
    // archive under its own history, which the shard carries on.
    cluster::let_go_held(state, name);
    Ok(())
}

/// Whether the database `name` this server has is what a split or a
/// making of a sharded database it was making when it stopped left: a
/// shard whose database has no such shard in its map, once a split that
/// was made is finished, or the order of a database that is not sharded.
pub(crate) fn leftover(cluster: &cluster::Cluster, name: &str) -> DbResult<bool> {
    let Some(database) = database_engine::engine::sharded_of(name) else { return Ok(false) };
    if name == order_name(database) {
        return Ok(cluster.catalog.read(database).map_err(cluster::io_error)?.is_some_and(|record| !record.dropped && !record.sharded()));
    }
    let Some(number) = name.rsplit_once(database_engine::engine::SHARD_SEPARATOR).and_then(|(_, number)| number.parse::<u32>().ok()) else { return Ok(false) };
    Ok(finish_split(cluster, database)?.is_none_or(|record| !exists(&record.shards, number)))
}

/// Gives the halves of the shards the record of `database` says were
/// split records that name the histories it names, and takes those off
/// the database's record. Whoever finds a split the database's record
/// has, and the halves' records not yet, does it: the server that split
/// the shard, or any that is asked for a half. Returns the database's
/// record as it is then.
pub(crate) fn finish_split(cluster: &cluster::Cluster, database: &str) -> DbResult<Option<Record>> {
    'again: for _ in 0..16 {
        let Some(record) = cluster.catalog.read(database).map_err(cluster::io_error)? else { return Ok(None) };
        if record.split.is_empty() {
            return Ok(Some(record));
        }
        for (number, history) in &record.split {
            let half = shard_name(database, *number);
            // A shard that a merge made one with its sibling: its record
            // says it was dropped, and its name answers that it is no
            // shard of the map (`cluster::admit`).
            if history.is_empty() {
                if let Some(now) = cluster.catalog.read(&half).map_err(cluster::io_error)? {
                    if !cluster.catalog.swap(&half, now.epoch, &Record { epoch: 0, dropped: true, ..Record::default() }).map_err(cluster::io_error)? {
                        continue 'again;
                    }
                }
                continue;
            }
            // The newest record of the name, also one that says it was
            // dropped: a database of this name before, sharded, leaves
            // its shards' names so, and the record written is the one
            // after it.
            let now = cluster.catalog.newest(&half).map_err(cluster::io_error)?;
            let live = now.as_ref().filter(|now| !now.dropped);
            if live.is_some_and(|now| now.history == *history) {
                continue;
            }
            // Or a half taken up since, under a history of its own, by a
            // server that found the split finished by another: the
            // database's record, read again after the half's, says so.
            if cluster.catalog.read(database).map_err(cluster::io_error)?.is_none_or(|now| now.epoch != record.epoch) {
                continue 'again;
            }
            // Given to no server: whichever is asked for it takes it up.
            // Its log on as many servers as a part made now has (`claim`),
            // or as the live record of its name had where that is more.
            let copies = live.map_or(0, |now| now.copies).max(if cluster::copies_for(cluster)? { 3 } else { 0 });
            let fresh = Record { epoch: now.as_ref().map_or(0, |now| now.epoch + 1), node: String::new(), loaded: false, history: history.clone(), note: record.note.clone(), roles: record.roles.clone(), copies, ..Record::default() };
            // Refused where another finished the split, or where the
            // server that had the shard noted something of it, with the
            // history from before: read again, which tells the two apart.
            if !cluster.catalog.swap(&half, now.map_or(0, |now| now.epoch), &fresh).map_err(cluster::io_error)? {
                continue 'again;
            }
        }
        let done = Record { epoch: record.epoch + 1, split: Vec::new(), ..record.clone() };
        if cluster.catalog.swap(database, record.epoch, &done).map_err(cluster::io_error)? {
            return Ok(Some(done));
        }
    }
    Err(DbError::new(ErrorCode::Unavailable, format!("the record of {database:?} changes faster than a split can be finished")))
}

/// `catch_up` again and again, until what was left was few, or no fewer
/// than the time before: the shard's writer is then as fast as the
/// catching up, and what the hold is left with is what one more time
/// would have given.
fn catch_up_to_the_hold(state: &Arc<State>, name: &str, history: &str, position: &mut (u64, u64), halves: &[Arc<database_engine::db::Database>]) -> DbResult<()> {
    let mut before = usize::MAX;
    loop {
        let given = catch_up(state, name, history, position, halves)?;
        if given < LEFT_FOR_THE_HOLD || given >= before {
            return Ok(());
        }
        before = given;
    }
}

/// Gives each half what the shard `name`, of history `history`, has
/// committed after `position`, but for the rows that are the other
/// half's: many commits of the shard in one transaction of the half's
/// (`GIVEN_AT_ONCE`). Returns how many commits it gave, and moves
/// `position` on past the last.
fn catch_up(state: &Arc<State>, name: &str, history: &str, position: &mut (u64, u64), halves: &[Arc<database_engine::db::Database>]) -> DbResult<usize> {
    catch_up_with(state, name, history, position, halves, &mut |tx, changes| tx.replay_held(changes))
}

/// `catch_up`, with each commit given to each of `into` by `replay`.
fn catch_up_with(state: &Arc<State>, name: &str, history: &str, position: &mut (u64, u64), into: &[Arc<database_engine::db::Database>], replay: &mut dyn FnMut(&mut database_engine::write::Tx, &[u8]) -> database_engine::error::Result<()>) -> DbResult<usize> {
    let (mut given, mut batch, mut bytes) = (0, 0, 0);
    let mut txns = Vec::new();
    let (generation, end) = *position;
    state
        .engine
        .read_log_since(name, history, generation, end, &mut |at, commit| {
            if txns.is_empty() {
                txns = into.iter().map(|db| db.begin_write(state.config.lock_wait, false)).collect::<database_engine::error::Result<_>>()?;
            }
            for txn in &mut txns {
                replay(txn.raw()?, commit.changes)?;
            }
            (batch, bytes) = (batch + 1, bytes + commit.changes.len());
            if batch >= GIVEN_AT_ONCE.0 || bytes >= GIVEN_AT_ONCE.1 {
                for txn in txns.drain(..) {
                    txn.commit()?;
                }
                (batch, bytes) = (0, 0);
            }
            *position = (at, commit.end);
            given += 1;
            Ok(())
        })
        .map_err(|e| e.into_db())?;
    for txn in txns {
        txn.commit().map_err(|e| e.into_db())?;
    }
    Ok(given)
}

/// How many rows of the shard merged in a transaction of the merged
/// shard takes.
const TAKEN_AT_A_TIME: usize = 2_000;

/// Merges the last shard of the sharded database `database`, number
/// `last` of `bits` bits, into its sibling, the shard of the same bits
/// whose number differs from it in its highest bit alone: the split of
/// that one undone (`docs/SCALING.md`, section 7). Both are on this
/// server. The shard they become is taken up here, under the sibling's
/// number. Nothing is done if the map is no longer so.
pub(crate) async fn merge(state: &Arc<State>, database: &str, last: u32, bits: u8) -> DbResult<bool> {
    let cluster = state.cluster.as_ref().expect("a server of a cluster");
    if bits == 0 || last != (last & ((1u32 << bits) - 1)) || last < 1 << (bits - 1) {
        return Ok(false);
    }
    let sibling = last - (1 << (bits - 1));
    let (kept, gone) = (shard_name(database, sibling), shard_name(database, last));
    {
        let _first = cluster.turn(&kept).await;
        let _second = cluster.turn(&gone).await;
        let (work, database, handle) = (state.clone(), database.to_string(), tokio::runtime::Handle::current());
        if !cluster::blocking(move || merge_here(&work, &handle, &database, last, bits)).await?? {
            return Ok(false);
        }
    }
    take_up(state, &kept).await?;
    Ok(true)
}

/// Whether the order of `database` holds an entry that touches one of
/// `shards`: one that some shard it touched may not have the outcome of.
fn in_order(state: &Arc<State>, handle: &tokio::runtime::Handle, database: &str, shards: [u32; 2]) -> DbResult<bool> {
    use database_protocol::message::{Request, Response};
    use database_protocol::query::{KeyRange, Query};
    let cluster = state.cluster.as_ref().unwrap();
    for shard in shards {
        let asked = Request::Query(Query::table("ran").range(KeyRange::eq([i64::from(shard)])).limit(1).columns(["position"]));
        match handle.block_on(cluster.peers.ask(state, &order_name(database), &asked, 1))?.pop() {
            Some(Response::Rows { set, .. }) if set.rows.is_empty() => {}
            Some(Response::Rows { .. }) => return Ok(true),
            other => return Err(DbError::new(ErrorCode::Internal, format!("the order of {database:?} answered {other:?}"))),
        }
    }
    Ok(false)
}

/// `merge`, but for taking the shard up.
fn merge_here(state: &Arc<State>, handle: &tokio::runtime::Handle, database: &str, last: u32, bits: u8) -> DbResult<bool> {
    let cluster = state.cluster.as_ref().unwrap();
    let engine = &state.engine;
    let record = cluster.catalog.read(database).map_err(cluster::io_error)?.filter(Record::sharded).ok_or_else(|| DbError::not_found(format!("no sharded database {database:?}")))?;
    let sibling = last - (1 << (bits - 1));
    if record.shards.len() != last as usize + 1 || record.shards[last as usize] != bits || record.shards[sibling as usize] != bits {
        return Ok(false);
    }
    let (kept_name, gone_name) = (shard_name(database, sibling), shard_name(database, last));
    let here = |name: &str| engine.database(name).map_err(|_| DbError::new(ErrorCode::Unavailable, format!("{name:?} is not on this server")));
    let (kept, gone) = (here(&kept_name)?, here(&gone_name)?);
    let history_of = |name: &str| engine.history_of(name).ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("{name:?} has no history in the archive")));
    let (kept_history, gone_history) = (history_of(&kept_name)?, history_of(&gone_name)?);
    let (_keeping, _keeping_gone) = (Keeping::new(&kept), Keeping::new(&gone));
    let layered = |db: &Arc<database_engine::db::Database>, name: &str| db.checkpoint_layered().map_err(|e| e.into_db())?.ok_or_else(|| DbError::new(ErrorCode::Unavailable, format!("the archive does not hold the pages of {name:?}'s last checkpoint: it is merged once it does")));
    let (kept_at, gone_at) = (layered(&kept, &kept_name)?, layered(&gone, &gone_name)?);
    // Made under numbers no shard has while `last` is the last: the one
    // a split of `last` would make, and the one after it.
    let (local, copy_name) = (shard_name(database, last + (1 << (bits - 1))), shard_name(database, last + (1 << bits)));
    let mut made: Option<Arc<database_engine::db::Database>> = None;
    let outcome = (|| {
        for name in [&local, &copy_name] {
            if let Ok(left) = engine.database(name) {
                engine.abandon_database(&left).map_err(|e| e.into_db())?;
            }
        }
        let take_up_at = |history: &str, name: &str, at: u64| -> DbResult<Arc<database_engine::db::Database>> {
            if !engine.take_up_at(history, name, at).map_err(|e| e.into_db())? {
                return Err(DbError::new(ErrorCode::Unavailable, format!("the archive does not hold the pages of {name:?} as of log file {at}")));
            }
            engine.database(name).map_err(|e| e.into_db())
        };
        // The sibling as of its checkpoint, told it is the shard of
        // fewer bits: so it holds the keys of both.
        let merged = take_up_at(&kept_history, &local, kept_at)?;
        made = Some(merged.clone());
        let mut txn = merged.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
        txn.raw().map_err(|e| e.into_db())?.set_shard(sibling, bits - 1);
        txn.commit().map_err(|e| e.into_db())?;
        // And the rows of the last as of its own, a transaction at a time.
        let copy = take_up_at(&gone_history, &copy_name, gone_at)?;
        let mut votes: std::collections::BTreeMap<u64, Vec<u8>> = copy.shard().votes.iter().map(|(position, vote)| (*position, vote.writes.clone())).collect();
        let taken = (|| {
            let read = copy.begin_read();
            let mut from = HashMap::new();
            loop {
                let mut txn = merged.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
                let taken = txn.raw().map_err(|e| e.into_db())?.take_rows(&read, TAKEN_AT_A_TIME, &mut from).map_err(|e| e.into_db())?;
                txn.commit().map_err(|e| e.into_db())?;
                if taken == 0 {
                    return Ok::<(), DbError>(());
                }
            }
        })();
        let _ = engine.abandon_database(&copy);
        taken?;
        // What each committed since, while they go on committing.
        let into = std::slice::from_ref(&merged);
        let (mut kept_position, mut gone_position) = ((kept_at, 0u64), (gone_at, 0u64));
        let mut round = |votes: &mut std::collections::BTreeMap<u64, Vec<u8>>| -> DbResult<usize> {
            let given = catch_up_with(state, &kept_name, &kept_history, &mut kept_position, into, &mut |tx, changes| tx.replay_merged(changes))?;
            Ok(given + catch_up_with(state, &gone_name, &gone_history, &mut gone_position, into, &mut |tx, changes| tx.replay_other(changes, votes))?)
        };
        let mut to_the_hold = |votes: &mut std::collections::BTreeMap<u64, Vec<u8>>| -> DbResult<()> {
            let mut before = usize::MAX;
            loop {
                let given = round(votes)?;
                if given < LEFT_FOR_THE_HOLD || given >= before {
                    return Ok(());
                }
                before = given;
            }
        };
        to_the_hold(&mut votes)?;
        for db in [&kept, &gone, &merged] {
            db.checkpoint().map_err(|e| e.into_db())?;
        }
        to_the_hold(&mut votes)?;
        // Held, with no transaction across shards that touched either
        // in the order: a shard of such an entry could ask either of
        // them for its outcome, and the last answers nothing from here on.
        let began = Instant::now();
        let unsettled = || !kept.shard().votes.is_empty() || !gone.shard().votes.is_empty();
        let versions = loop {
            if began.elapsed() > VOTES_WAIT {
                return Err(DbError::new(ErrorCode::LockTimeout, format!("{kept_name:?} and {gone_name:?} had transactions across shards in their database's order for {VOTES_WAIT:?}: they are merged when they have none")));
            }
            if unsettled() || in_order(state, handle, database, [sibling, last])? {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let first = kept.hold(state.config.lock_wait).map_err(|e| e.into_db())?;
            let second = match gone.hold(state.config.lock_wait) {
                Ok(version) => version,
                Err(e) => {
                    kept.release();
                    return Err(e.into_db());
                }
            };
            if !unsettled() && !in_order(state, handle, database, [sibling, last])? {
                break (first, second);
            }
            kept.release();
            gone.release();
        };
        let held = (|| {
            round(&mut votes)?;
            kept.settle(versions.0).map_err(|e| e.into_db())?;
            gone.settle(versions.1).map_err(|e| e.into_db())?;
            let history = engine.detach_database(&merged, false).map_err(|e| e.into_db())?;
            let dropping = made.take().expect("made above");
            std::thread::spawn(move || drop(dropping));
            // Nobody is answered from either from here on.
            cluster.depose(&kept_name);
            cluster.depose(&gone_name);
            // The merge: the database's record, with the sibling's bits one
            // fewer and the last shard gone, and what the records of the
            // two are to say (`finish_split`).
            let mut shards = record.shards.clone();
            shards.truncate(last as usize);
            shards[sibling as usize] = bits - 1;
            let merge = Record { epoch: record.epoch + 1, shards, map: record.map + 1, split: vec![(sibling, history), (last, String::new())], ..record.clone() };
            if !cluster.catalog.swap(database, record.epoch, &merge).map_err(cluster::io_error)? {
                return Err(DbError::new(ErrorCode::Unavailable, format!("sharded database {database:?} changed while {gone_name:?} was being merged: try again")));
            }
            Ok(())
        })();
        if let Err(e) = held {
            cluster.undepose(&kept_name);
            cluster.undepose(&gone_name);
            kept.release();
            gone.release();
            return Err(e);
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        if let Some(merged) = made {
            let _ = engine.abandon_database(&merged);
        }
        return Err(e);
    }
    // The records first, while nobody is answered from either here: a
    // greeting for the last shard then finds it is no shard of the map,
    // and one for the sibling finds the merged shard to take up.
    let finished = finish_split(cluster, database);
    // Both files go: what they hold is in the merged shard. The sibling's
    // history it carries on; the last's is carried on by nobody, and
    // goes from the archive as a dropped database's does.
    cluster::let_go_held(state, &kept_name);
    cluster::let_go_held(state, &gone_name);
    let _ = engine.end_history_named(&gone_history);
    finished?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shard_is_a_number_its_own_bits_cover() {
        assert!(exists(&[0], 0) && !exists(&[0], 1));
        assert!(exists(&[1, 1], 0) && exists(&[1, 1], 1) && !exists(&[1, 1], 2));
        // Shard 1 of two split into 1 and 3.
        let after = [1, 2, 0, 2];
        assert!(exists(&after, 0) && exists(&after, 1) && !exists(&after, 2) && exists(&after, 3));
    }
}
