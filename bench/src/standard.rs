//! `--tpcc` and `--ycsb`: the two standard workloads the cluster's
//! design is measured by, run on each target in turn, with what each
//! target took to run them.
//!
//! The targets are `ours`, `cluster`, `postgres` and `cockroach`, as
//! `--only` names them (this server and Postgres unless it does). Each
//! runs as one node on this machine, its client on the same cores.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::*;

/// A target, started: its server, the router in front of it for
/// `cluster`, and how it is spoken to.
struct Started {
    name: &'static str,
    server: Server,
    target: Target,
    _router: Option<Cluster>,
}

async fn start(name: &str, binary: &std::path::Path, cluster_binary: &std::path::Path) -> Option<Started> {
    match name {
        "ours" => {
            let (server, client) = start_ours(binary, 32).await;
            Some(Started { name: "database", server, target: Target::Ours(client), _router: None })
        }
        "cluster" if !has_cluster(cluster_binary) => {
            eprintln!("cluster: skipped: {} was built without the cluster feature", cluster_binary.display());
            None
        }
        "cluster" => {
            let (server, router, client) = start_cluster(cluster_binary, 32).await;
            Some(Started { name: CLUSTER, server, target: Target::Ours(client), _router: Some(router) })
        }
        "postgres" => match start_postgres().await {
            Some((server, pg)) => Some(Started { name: "Postgres 16", server, target: Target::Pg(Arc::new(pg)), _router: None }),
            None => {
                eprintln!("Postgres is not installed here, or would not start: skipping it");
                None
            }
        },
        "cockroach" => start_cockroach().await.map(|(server, pg)| Started { name: COCKROACH, server, target: Target::Pg(Arc::new(pg)), _router: None }),
        _ => None,
    }
}

/// Has the target write what it holds in memory to its files, so that
/// the disk it takes is measured whole.
async fn written(target: &Target) {
    match target {
        Target::Ours(db) => db.admin().checkpoint().await.expect("a checkpoint"),
        Target::Pg(pg) if pg.dialect == Dialect::Cockroach => {}
        Target::Pg(_) => target.pg(0).batch_execute("CHECKPOINT").await.expect("a checkpoint"),
    }
}

/// What a target took for the whole of its run.
struct Footprint {
    idle: u64,
    after: u64,
    peak: u64,
    cpu: f64,
    disk: (u64, u64),
    /// Of the data, the file of nothing CockroachDB sets aside in a new
    /// store, to delete when its disk is full.
    ballast: Option<u64>,
    binary: Option<u64>,
}

/// What one target did under TPC-C.
struct Tpcc {
    name: &'static str,
    load: f64,
    mix: tpcc::Mix,
    /// The server's CPU seconds over the mix.
    cpu: Option<f64>,
    failed: Vec<String>,
    retried: u64,
    footprint: Footprint,
}

/// What one target did under YCSB.
struct Ycsb {
    name: &'static str,
    load: Timing,
    workloads: Vec<Timing>,
    retried: u64,
    footprint: Footprint,
}

async fn footprint(started: &Started, pid: u32, idle: u64, peak: limits::Peak, binary: Option<u64>) -> Footprint {
    written(&started.target).await;
    let cost = cost(&started.server, pid, peak);
    Footprint { idle, after: cost.memory, peak: cost.peak, cpu: cost.cpu, disk: disk_bytes(&started.server.dir), ballast: std::fs::metadata(started.server.dir.join("auxiliary").join("EMERGENCY_BALLAST")).ok().map(|m| m.len()), binary }
}

fn binary_of(name: &str, binary: &std::path::Path, cluster_binary: &std::path::Path) -> Option<u64> {
    let path: PathBuf = match name {
        "ours" => binary.to_path_buf(),
        "cluster" => cluster_binary.to_path_buf(),
        "cockroach" => family::find("BENCH_COCKROACH", "cockroach")?,
        _ => return None,
    };
    std::fs::metadata(path).ok().map(|m| m.len())
}

/// Runs TPC-C (`tpcc`) or YCSB on each target `wanted` names.
pub async fn standard(tpcc: bool, wanted: impl Fn(&str) -> bool, binary: PathBuf, cluster_binary: PathBuf) {
    let connections: usize = std::env::var("BENCH_CONNECTIONS").ok().and_then(|n| n.parse().ok()).filter(|n| *n > 0).unwrap_or(CONNECTIONS);
    let (mut tpccs, mut ycsbs) = (Vec::new(), Vec::new());
    for name in ["ours", "cluster", "postgres", "cockroach"] {
        if !wanted(name) {
            continue;
        }
        let Some(started) = start(name, &binary, &cluster_binary).await else { continue };
        let pid = started.server.pid().expect("a server of its own");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let idle = memory(pid);
        let peak = limits::Peak::watch(pid);
        let target = started.target.clone();
        let size = binary_of(name, &binary, &cluster_binary);
        let retried = |target: &Target| match target {
            Target::Pg(pg) => pg.retried.load(Ordering::Relaxed),
            Target::Ours(_) => 0,
        };
        if tpcc {
            let warehouses = tpcc::warehouses();
            eprintln!("{}: loading {warehouses} warehouses", started.name);
            let at = std::time::Instant::now();
            tpcc::load(&target, warehouses).await;
            let load = at.elapsed().as_secs_f64();
            written(&target).await;
            quiet(pid).await;
            eprintln!("{}: the mix, {} s from {connections} terminals", started.name, tpcc::seconds());
            let before = server_cpu(pid);
            let mix = tpcc::run(&target, connections, warehouses, tpcc::seconds()).await;
            let cpu = cpu_between(before, server_cpu(pid));
            if let (Target::Ours(db), Some(_)) = (&target, std::env::var_os("BENCH_DETAILS")) {
                eprintln!("{}: {}", started.name, db.admin().stats().await.expect("the server's counts").trim_end().replace('\n', "; "));
            }
            eprintln!("{}: checking the consistency conditions", started.name);
            let failed = tpcc::check(&target, warehouses).await;
            let retried = retried(&target);
            let name = started.name;
            drop(target);
            tpccs.push(Tpcc { name, load, mix, cpu, failed, retried, footprint: footprint(&started, pid, idle, peak, size).await });
        } else {
            let records = ycsb::records();
            eprintln!("{}: loading {records} records", started.name);
            let load = with_cpu(|| server_cpu(pid), ycsb::load(&target, records)).await;
            written(&target).await;
            let mut workloads = Vec::new();
            for (index, (workload, _)) in ycsb::WORKLOADS.iter().enumerate() {
                quiet(pid).await;
                eprintln!("{}: {workload}", started.name);
                workloads.push(with_cpu(|| server_cpu(pid), ycsb::run(&target, index, records, connections)).await);
            }
            let retried = retried(&target);
            let name = started.name;
            drop(target);
            ycsbs.push(Ycsb { name, load, workloads, retried, footprint: footprint(&started, pid, idle, peak, size).await });
        }
    }
    if tpccs.is_empty() && ycsbs.is_empty() {
        eprintln!("nothing was run");
        std::process::exit(1);
    }
    if tpcc {
        print_tpcc(&tpccs, connections);
    } else {
        print_ycsb(&ycsbs, connections);
    }
}

fn row(cells: impl IntoIterator<Item = String>) {
    println!("| {} |", cells.into_iter().collect::<Vec<_>>().join(" | "));
}

fn header(first: &str, names: &[&str]) {
    row(std::iter::once(first.to_string()).chain(names.iter().map(|n| n.to_string())));
    row(std::iter::once("---".to_string()).chain(names.iter().map(|_| "---:".to_string())));
}

fn footprints<'a>(names: &[&str], footprints: impl Iterator<Item = &'a Footprint> + Clone) {
    println!();
    header("Whole run", names);
    row(std::iter::once("Memory when idle".to_string()).chain(footprints.clone().map(|f| mb(f.idle))));
    row(std::iter::once("Memory after the run".to_string()).chain(footprints.clone().map(|f| mb(f.after))));
    row(std::iter::once("Most memory held".to_string()).chain(footprints.clone().map(|f| mb(f.peak))));
    row(std::iter::once("CPU for the whole run".to_string()).chain(footprints.clone().map(|f| format!("{:.1} s", f.cpu))));
    row(std::iter::once("Data files on disk".to_string()).chain(footprints.clone().map(|f| mb(f.disk.0))));
    row(std::iter::once("Log files on disk".to_string()).chain(footprints.clone().map(|f| mb(f.disk.1))));
    row(std::iter::once("Binary".to_string()).chain(footprints.clone().map(|f| f.binary.map_or("".to_string(), |b| format!("{b} B")))));
    for (name, f) in names.iter().zip(footprints) {
        if let Some(ballast) = f.ballast {
            println!("\n{name}: {} of its data files is the ballast it sets aside in a new store, and holds no data", mb(ballast));
        }
    }
}

fn print_tpcc(runs: &[Tpcc], terminals: usize) {
    let names: Vec<&str> = runs.iter().map(|r| r.name).collect();
    println!("\n## TPC-C: {} warehouses, {terminals} terminals, {} s, no keying or thinking time\n", tpcc::warehouses(), tpcc::seconds());
    header("", &names);
    let per_minute = |r: &Tpcc, n: usize| n as f64 * 60.0 / r.mix.seconds;
    row(std::iter::once("New-Orders a minute (tpmC)".to_string()).chain(runs.iter().map(|r| format!("{:.0}", per_minute(r, r.mix.latencies[0].len())))));
    row(std::iter::once("Transactions a minute, all five".to_string()).chain(runs.iter().map(|r| format!("{:.0}", per_minute(r, r.mix.latencies.iter().map(Vec::len).sum())))));
    row(std::iter::once("Server cores kept busy".to_string()).chain(runs.iter().map(|r| r.cpu.map_or("".to_string(), |cpu| format!("{:.2}", cpu / r.mix.seconds)))));
    row(std::iter::once("tpmC a busy core".to_string()).chain(runs.iter().map(|r| r.cpu.map_or("".to_string(), |cpu| format!("{:.0}", per_minute(r, r.mix.latencies[0].len()) / (cpu / r.mix.seconds))))));
    for (kind, name) in tpcc::KINDS.iter().enumerate() {
        row(std::iter::once(format!("{name}: median, 99th percentile")).chain(runs.iter().map(|r| {
            let timing = Timing::of(r.mix.latencies[kind].len() as u64, r.mix.seconds, r.mix.latencies[kind].clone());
            format!("{} ms, {} ms", ms(timing.p50), ms(timing.p99))
        })));
    }
    row(std::iter::once("New-Orders rolled back (1% asked)".to_string()).chain(runs.iter().map(|r| r.mix.rolled_back.to_string())));
    row(std::iter::once("Run again, as the server asked".to_string()).chain(runs.iter().map(|r| r.retried.to_string())));
    row(std::iter::once("The load".to_string()).chain(runs.iter().map(|r| format!("{:.1} s", r.load))));
    row(std::iter::once("Consistency conditions 1 to 12".to_string()).chain(runs.iter().map(|r| if r.failed.is_empty() { "all hold".to_string() } else { format!("{} fail", r.failed.len()) })));
    footprints(&names, runs.iter().map(|r| &r.footprint));
    for r in runs {
        for failed in &r.failed {
            println!("\n{}: {failed}", r.name);
        }
    }
}

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1000.0)
}

fn print_ycsb(runs: &[Ycsb], connections: usize) {
    let names: Vec<&str> = runs.iter().map(|r| r.name).collect();
    println!("\n## YCSB: {} records of 1 kB, {} requests a workload, {connections} connections, Zipfian\n", ycsb::records(), ycsb::operations());
    header("", &names);
    let rate_row = |label: String, timing: &dyn Fn(&Ycsb) -> &Timing| {
        row(std::iter::once(label).chain(runs.iter().map(|r| {
            let t = timing(r);
            format!("{} ({} / {})", rate(t.ops as f64 / t.seconds), micros(t.p50), micros(t.p99))
        })));
    };
    rate_row("Load: statements of 100 records".to_string(), &|r| &r.load);
    for (index, (workload, _)) in ycsb::WORKLOADS.iter().enumerate() {
        rate_row(workload.to_string(), &|r| &r.workloads[index]);
    }
    row(std::iter::once("CPU a request, A to F".to_string()).chain(runs.iter().map(|r| {
        r.workloads.iter().map(|t| t.cpu.map_or("-".to_string(), |cpu| format!("{:.0}", cpu * 1e6 / t.ops as f64))).collect::<Vec<_>>().join(", ") + " µs"
    })));
    row(std::iter::once("Run again, as the server asked".to_string()).chain(runs.iter().map(|r| r.retried.to_string())));
    println!("\nEach rate is a second, with the median and 99th percentile of a request in brackets.");
    footprints(&names, runs.iter().map(|r| &r.footprint));
}
