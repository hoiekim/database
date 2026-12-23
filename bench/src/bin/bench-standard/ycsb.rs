//! YCSB's core workloads A, B, C and F, against this server, the
//! cluster's router in front of it, Postgres and CockroachDB.
//!
//! ```text
//! ./target/release/bench-standard --ycsb --only ours,postgres
//! BENCH_YCSB_RECORDS=1000000 ./target/release/bench-standard --ycsb --only cluster --cluster-binary target/release/database-cluster
//! ```
//!
//! As YCSB's own core workload defines them: a table of records of ten
//! fields of 100 bytes, keyed by `user` and a hash of the record's
//! number, and requests for records chosen by a Zipfian distribution
//! (constant 0.99) whose favourites are scattered over the keys.
//!
//! - **A:** half reads of a whole record, half updates of one field.
//! - **B:** 95% reads, 5% updates.
//! - **C:** reads alone.
//! - **F:** half reads, half read-modify-writes: a record read and one
//!   field of it written, in one transaction.
//!
//! A read or an update is one statement; a read-modify-write is
//! `Client::transaction` here, and a transaction with `FOR UPDATE` in
//! Postgres and CockroachDB, run again where CockroachDB asks.

use std::sync::Arc;

use database_client::*;

use crate::mysql::P;
use crate::tpcc::{my_transaction, pg_transaction, Outcome};
use crate::{measure, mix, Target, Timing};

/// How many records: `BENCH_YCSB_RECORDS`, 100,000 unless set.
pub fn records() -> u64 {
    std::env::var("BENCH_YCSB_RECORDS").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(100_000)
}

/// How many requests each workload makes: `BENCH_YCSB_OPERATIONS`,
/// 100,000 unless set.
pub fn operations() -> u64 {
    std::env::var("BENCH_YCSB_OPERATIONS").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(100_000)
}

/// Whether the records are there already, loaded by another client
/// machine or an earlier run: `BENCH_YCSB_LOADED=1`. The run on several
/// machines loads them once, from one.
pub fn loaded() -> bool {
    std::env::var("BENCH_YCSB_LOADED").is_ok_and(|v| v == "1")
}

/// Which workloads run: `BENCH_YCSB_WORKLOADS`, their letters separated
/// by commas (`A,F`), all four unless set.
pub fn wanted(index: usize) -> bool {
    match std::env::var("BENCH_YCSB_WORKLOADS") {
        Ok(list) => list.split(',').any(|letter| WORKLOADS[index].0.starts_with(&format!("{}:", letter.trim()))),
        Err(_) => true,
    }
}

/// Where this client's requests begin in the workload's sequence:
/// `BENCH_CLIENT`, the number of this client machine among several, 0
/// unless set. Each then asks for records of its own drawing, from the
/// same distribution, where machines that drew alike would ask the
/// same records at the same moments.
fn client() -> u64 {
    std::env::var("BENCH_CLIENT").ok().and_then(|n| n.parse().ok()).unwrap_or(0)
}

const FIELDS: usize = 10;
const FIELD_BYTES: usize = 100;

/// The workloads: name, and the share of reads in a hundred; the rest
/// are updates, or for F read-modify-writes.
pub const WORKLOADS: [(&str, u64); 4] = [("A: 50% reads, 50% updates", 50), ("B: 95% reads, 5% updates", 95), ("C: reads only", 100), ("F: 50% reads, 50% read-modify-writes", 50)];

/// FNV-1a over the eight bytes of `n`, as YCSB hashes a record's number.
fn fnv(n: u64) -> u64 {
    let mut hash: u64 = 0xCBF2_9CE4_8422_2325;
    for byte in n.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01B3);
    }
    hash
}

fn key(n: u64) -> String {
    format!("user{}", fnv(n))
}

/// A field's value: 100 letters, a different 100 for each `seed`.
fn value(seed: u64) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    (0..FIELD_BYTES as u64).map(|i| ALPHABET[(mix(seed.wrapping_mul(131).wrapping_add(i)) % ALPHABET.len() as u64) as usize] as char).collect()
}

/// YCSB's Zipfian distribution over `0..n` (Gray et al., "Quickly
/// generating billion-record synthetic databases"), its favourites
/// scattered by a hash, as YCSB's "scrambled" one is.
pub struct Zipf {
    n: u64,
    theta: f64,
    zeta_n: f64,
    alpha: f64,
    eta: f64,
}

impl Zipf {
    pub fn new(n: u64) -> Zipf {
        let theta = 0.99;
        let zeta = |n: u64| (1..=n).map(|i| 1.0 / (i as f64).powf(theta)).sum::<f64>();
        let zeta_n = zeta(n);
        let eta = (1.0 - (2.0 / n as f64).powf(1.0 - theta)) / (1.0 - zeta(2) / zeta_n);
        Zipf { n, theta, zeta_n, alpha: 1.0 / (1.0 - theta), eta }
    }

    /// The rank drawn by `u`, from 0 to 1: 0 is the most asked for.
    fn rank(&self, u: f64) -> u64 {
        let uz = u * self.zeta_n;
        if uz < 1.0 {
            return 0;
        }
        if uz < 1.0 + 0.5f64.powf(self.theta) {
            return 1;
        }
        ((self.n as f64 * (self.eta * u - self.eta + 1.0).powf(self.alpha)) as u64).min(self.n - 1)
    }

    /// The record drawn by `r`, a random number.
    pub fn record(&self, r: u64) -> u64 {
        let u = (r >> 11) as f64 / (1u64 << 53) as f64;
        fnv(self.rank(u)) % self.n
    }
}

struct Ours {
    read: Prepared,
    /// One for each field.
    update: Vec<Prepared>,
}

fn ours() -> &'static Ours {
    static OURS: std::sync::OnceLock<Ours> = std::sync::OnceLock::new();
    OURS.get_or_init(|| Ours {
        read: Prepared::new(Query::table("usertable").key([param(0)])),
        update: (0..FIELDS).map(|f| Prepared::new(Update::table("usertable").key([param(0)]).set(&format!("field{f}"), param(1)))).collect(),
    })
}

fn fields() -> Vec<String> {
    (0..FIELDS).map(|f| format!("field{f}")).collect()
}

/// Makes the table and loads `records` records, from 16 tasks.
pub async fn load(target: &Target, records: u64) -> Timing {
    match target {
        Target::Ours(db) => {
            let mut def = TableDef::new("usertable").column(ColumnDef::new("ycsb_key", Type::Text));
            for field in fields() {
                def = def.column(ColumnDef::new(&field, Type::Text));
            }
            let def = def.primary_key(["ycsb_key"]);
            #[cfg(feature = "cluster")]
            if crate::tpcc::SHARDED.load(std::sync::atomic::Ordering::Relaxed) {
                db.create_sharded_table(def, ["ycsb_key"]).await.expect("the table, split by its key");
            } else {
                db.create_table(def).await.expect("the table");
            }
            #[cfg(not(feature = "cluster"))]
            db.create_table(def).await.expect("the table");
        }
        Target::Pg(_) => {
            let columns: Vec<String> = fields().iter().map(|f| format!("{f} text NOT NULL")).collect();
            target.pg(0).batch_execute(&format!("CREATE TABLE usertable (ycsb_key text PRIMARY KEY, {})", columns.join(", "))).await.expect("the table");
        }
        Target::My(_) => {
            let columns: Vec<String> = fields().iter().map(|f| format!("{f} text NOT NULL")).collect();
            target.my(0).batch_execute(&format!("CREATE TABLE usertable (ycsb_key varchar(64) PRIMARY KEY, {})", columns.join(", "))).await.expect("the table");
        }
    }
    const PART: u64 = 100;
    let target = target.clone();
    measure(16, records.div_ceil(PART), move |worker, part| {
        let target = target.clone();
        async move {
            let numbers = part * PART..((part + 1) * PART).min(records);
            match &target {
                Target::Ours(db) => {
                    let mut insert = Insert::into("usertable").columns(std::iter::once("ycsb_key".to_string()).chain(fields()));
                    for n in numbers {
                        insert = insert.values(std::iter::once(key(n)).chain((0..FIELDS as u64).map(|f| value(n * 16 + f))));
                    }
                    db.insert(insert).await.expect("loading the records");
                }
                Target::Pg(_) | Target::My(_) => {
                    let rows: Vec<String> = numbers.map(|n| format!("('{}', {})", key(n), (0..FIELDS as u64).map(|f| format!("'{}'", value(n * 16 + f))).collect::<Vec<_>>().join(", "))).collect();
                    let sql = format!("INSERT INTO usertable VALUES {}", rows.join(", "));
                    match &target {
                        Target::Pg(_) => target.pg(worker).batch_execute(&sql).await.expect("loading the records"),
                        _ => target.my(worker).batch_execute(&sql).await.expect("loading the records"),
                    }
                }
            }
        }
    })
    .await
}

/// Runs workload `index` of `WORKLOADS` from `connections` tasks.
pub async fn run(target: &Target, index: usize, records: u64, connections: usize) -> Timing {
    let (_, reads) = WORKLOADS[index];
    let zipf = Arc::new(Zipf::new(records));
    let target = target.clone();
    measure(connections, operations(), move |worker, n| {
        let (target, zipf) = (target.clone(), zipf.clone());
        async move {
            let r = mix(n.wrapping_add(0x5C5B_0000 * (index as u64 + 1)).wrapping_add(client() << 40));
            let record = key(zipf.record(r));
            let read = r % 100 < reads;
            let field = (r >> 8) as usize % FIELDS;
            let new = value(r >> 16);
            let st = ours();
            match (&target, read, index == 3) {
                (Target::Ours(db), true, _) => {
                    assert_eq!(db.execute(&st.read, [record]).await.expect("a read").len(), 1);
                }
                (Target::Ours(db), false, false) => {
                    assert_eq!(db.execute(&st.update[field], [record, new]).await.expect("an update").affected(), 1);
                }
                (Target::Ours(db), false, true) => {
                    let (record, new) = (&record, &new);
                    db.transaction(|tx| async move {
                        tx.execute(&st.read, [record]).await?.one()?;
                        tx.execute(&st.update[field], [record, new]).await?;
                        Ok::<_, DbError>(())
                    })
                    .await
                    .expect("a read-modify-write");
                }
                (Target::Pg(_), true, _) => {
                    assert_eq!(target.pg(worker).query("SELECT * FROM usertable WHERE ycsb_key = $1", &[&record]).await.expect("a read").len(), 1);
                }
                (Target::Pg(_), false, false) => {
                    let sql = format!("UPDATE usertable SET field{field} = $2 WHERE ycsb_key = $1");
                    assert_eq!(target.pg(worker).execute(&sql, &[&record, &new]).await.expect("an update"), 1);
                }
                (Target::Pg(pg), false, true) => {
                    let sql = format!("UPDATE usertable SET field{field} = $2 WHERE ycsb_key = $1");
                    let pg_conn = target.pg(worker);
                    pg_transaction!(pg_conn, &pg.retried, "a read-modify-write", async {
                        let pg = pg_conn;
                        pg.query_one("SELECT * FROM usertable WHERE ycsb_key = $1 FOR UPDATE", &[&record]).await?;
                        pg.execute(&sql, &[&record, &new]).await?;
                        Ok(Outcome::Committed)
                    });
                }
                (Target::My(_), true, _) => {
                    assert_eq!(target.my(worker).query("SELECT * FROM usertable WHERE ycsb_key = $1", &[P::S(&record)]).await.expect("a read").len(), 1);
                }
                (Target::My(_), false, false) => {
                    let sql = format!("UPDATE usertable SET field{field} = $2 WHERE ycsb_key = $1");
                    assert_eq!(target.my(worker).execute(&sql, &[P::S(&record), P::S(&new)]).await.expect("an update"), 1);
                }
                (Target::My(my), false, true) => {
                    let sql = format!("UPDATE usertable SET field{field} = $2 WHERE ycsb_key = $1");
                    let conn = target.my(worker);
                    my_transaction!(conn, &my.retried, "a read-modify-write", async {
                        conn.query_one("SELECT * FROM usertable WHERE ycsb_key = $1 FOR UPDATE", &[P::S(&record)]).await?;
                        conn.execute(&sql, &[P::S(&record), P::S(&new)]).await?;
                        Ok(Outcome::Committed)
                    });
                }
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zipfian_draw_favours_a_few_records_scattered_over_the_keys() {
        let zipf = Zipf::new(100_000);
        let mut counts = std::collections::HashMap::new();
        for n in 0..200_000u64 {
            let record = zipf.record(mix(n));
            assert!(record < 100_000);
            *counts.entry(record).or_insert(0u32) += 1;
        }
        let mut most: Vec<(u64, u32)> = counts.into_iter().collect();
        most.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        // The favourite is asked for far more than an even share (2).
        assert!(most[0].1 > 1_000, "{:?}", &most[..3]);
        // And the favourites are not the first records.
        assert!(most[..10].iter().any(|(record, _)| *record > 1_000), "{:?}", &most[..10]);
    }

    #[test]
    fn a_record_s_key_and_fields_are_as_ycsb_makes_them() {
        assert!(key(0).starts_with("user") && key(0) != key(1));
        assert_eq!(value(7).len(), FIELD_BYTES);
        assert_ne!(value(7), value(8));
    }
}
