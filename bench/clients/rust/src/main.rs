//! The Rust client's side of bench/clients/across.py: the client is the
//! crate the Cargo.toml beside this file is pointed at.

use hoie_database_client::{col, Client, Db, DbError, Update};
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), DbError> {
    let args: Vec<String> = std::env::args().collect();
    let (port, runs, warm, shape) = (&args[1], args[2].parse::<usize>().unwrap(), args[3].parse::<usize>().unwrap(), &args[4]);
    let db = Client::connect_url(&format!("database://bank:secret@127.0.0.1:{port}")).await?;
    let ids: &[i64] = if shape == "two" { &[1, 2] } else { &[1] };
    let run = || {
        db.transaction(|tx| async move {
            for id in ids {
                tx.get("accounts", [*id]).await?;
            }
            for id in ids {
                tx.update(Update::table("accounts").key([*id]).set("balance", col("balance") + 1)).await?;
            }
            Ok::<(), DbError>(())
        })
    };
    for _ in 0..warm {
        run().await?;
    }
    let mut times = Vec::with_capacity(runs);
    for _ in 0..runs {
        let start = Instant::now();
        run().await?;
        times.push(start.elapsed().as_nanos() as f64 / 1000.0);
    }
    times.sort_by(f64::total_cmp);
    println!("{:.1} {:.1}", times[times.len() / 2], times[times.len() * 99 / 100]);
    Ok(())
}
