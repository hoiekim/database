//! What a transaction across shards costs a shard, measured on a model
//! of section 5 of `docs/SCALING.md` built on the engine, before the
//! server has any of it.
//!
//! ```text
//! ./target/release/bench-standard --order
//! BENCH_ORDER_HOP_US=250 BENCH_ORDER_SHARES=0,11,25 ./target/release/bench-standard --order
//! ```
//!
//! Each shard is a database of its own with one writer, a thread that
//! runs its jobs one after another as the write turn does, and hands
//! each commit to a second thread that syncs the log for all that are
//! waiting, as the server shares its syncs. The order is a database too:
//! an entry is a commit to it, and entries share syncs. Clients send
//! transfers of one unit between two accounts: on one shard, as a
//! transaction of two updates on that shard; across two, through the
//! order.
//!
//! An entry is run as section 5 says, with one copy of each shard (the
//! phase-1 case, where "a majority" is the shard's own disk):
//!
//! 1. **Ready.** When an entry is the next a shard has to run, the shard
//!    tells the entry's other shard, and goes on with its own commits.
//! 2. **Run.** When both are ready, it takes its turn and runs its part.
//! 3. **Vote.** It commits the part, which stands for the vote record,
//!    and holds its turn until that is on disk; it then sends its vote
//!    and holds its turn until the other's comes.
//! 4. **Decide.** It commits a record of the outcome and lets the turn
//!    go. The client is answered once both outcomes are on disk.
//!
//! What it leaves out does not change what a shard holds its turn for:
//! the part's writes are committed with the vote (a reader could see
//! them before the outcome, which the engine would prevent), and every
//! vote is yes. Messages between servers are delivered after
//! `BENCH_ORDER_HOP_US`, one way; everything runs on this machine, on
//! one disk.
//!
//! Two departures from section 5 can be measured beside it. With
//! `BENCH_ORDER_GROUP=n`, a shard runs up to `n` entries in one hold of
//! the turn, with one sync for all their votes. A shard is ready for an
//! entry only once its other shard is ready for every entry before it
//! here, so those it runs together are all that can run at once. With
//! `BENCH_ORDER_VOTE_SYNC=0` a shard sends its vote without waiting for
//! it to be on disk: what a shard that failed would do instead is run its
//! parts again from the order's log, which a batch's part allows, since it
//! is run from its statements alone.

use std::collections::{BinaryHeap, HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use database_client::{col, Insert, Update};
use database_engine::db::{Committed, Database};
use database_engine::engine::{Engine, EngineOptions};
use database_protocol::message::Ddl;
use database_protocol::schema::{ColumnDef, TableDef};
use database_protocol::value::Type;

use crate::mix;

const WAIT: Duration = Duration::from_secs(30);
/// Accounts on each shard.
const ACCOUNTS: i64 = 10_000;

fn setting<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// A shard's part of an entry.
#[derive(Clone, Copy)]
enum Part {
    Debit(i64),
    Credit(i64),
}

/// Counts down the outcomes an entry waits for, and answers the client
/// at the last.
struct Coordinator {
    left: AtomicUsize,
    answer: Sender<()>,
}

enum Message {
    /// A transfer between two accounts of this shard.
    Local { from: i64, to: i64, answer: Sender<()> },
    /// This shard's part of the entry at `position`, which `peer` shares.
    Entry { position: u64, part: Part, peer: usize, coordinator: Arc<Coordinator> },
    Ready { position: u64 },
    Vote { position: u64 },
    /// The run is over: every shard holds a way to each, so none sees its
    /// inbox close.
    Stop,
}

/// Sends messages between servers, each after the hop's delay.
#[derive(Clone)]
struct Network {
    hop: Duration,
    queue: Option<Sender<(Instant, Sender<Message>, Message)>>,
}

impl Network {
    fn new(hop: Duration) -> Network {
        if hop.is_zero() {
            return Network { hop, queue: None };
        }
        let (send, receive) = channel::<(Instant, Sender<Message>, Message)>();
        std::thread::spawn(move || {
            // Ordered by time, then by when sent: one way's messages keep
            // their order.
            struct Due(Instant, u64, Sender<Message>, Message);
            impl PartialEq for Due {
                fn eq(&self, other: &Due) -> bool {
                    (self.0, self.1) == (other.0, other.1)
                }
            }
            impl Eq for Due {}
            impl PartialOrd for Due {
                fn partial_cmp(&self, other: &Due) -> Option<std::cmp::Ordering> {
                    Some(self.cmp(other))
                }
            }
            impl Ord for Due {
                fn cmp(&self, other: &Due) -> std::cmp::Ordering {
                    (other.0, other.1).cmp(&(self.0, self.1))
                }
            }
            let mut due = BinaryHeap::new();
            let mut n = 0;
            loop {
                let next = due.peek().map(|d: &Due| d.0);
                let got = match next {
                    Some(at) => receive.recv_timeout(at.saturating_duration_since(Instant::now())),
                    None => receive.recv().map_err(|_| std::sync::mpsc::RecvTimeoutError::Disconnected),
                };
                match got {
                    Ok((at, to, message)) => {
                        n += 1;
                        due.push(Due(at, n, to, message));
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) if due.is_empty() => return,
                    Err(_) => {}
                }
                while due.peek().is_some_and(|d| d.0 <= Instant::now()) {
                    let Due(_, _, to, message) = due.pop().unwrap();
                    let _ = to.send(message);
                }
            }
        });
        Network { hop, queue: Some(send) }
    }

    fn send(&self, to: &Sender<Message>, message: Message) {
        match &self.queue {
            None => {
                let _ = to.send(message);
            }
            Some(queue) => {
                let _ = queue.send((Instant::now() + self.hop, to.clone(), message));
            }
        }
    }
}

/// What a commit waits for before its answer is given.
enum Then {
    Client(Sender<()>),
    /// A vote on disk: send it.
    Send(Sender<Message>, Message),
    /// The outcomes of entries: each counts down its coordinator.
    Outcomes(Vec<Arc<Coordinator>>),
    /// Votes not waited for: nothing to answer.
    Nothing,
}

/// Syncs a database's log for the commits handed to it, as many at once
/// as have come, and answers each.
fn syncer(db: Arc<Database>, network: Network) -> Sender<(Committed, Then)> {
    let (send, receive) = channel::<(Committed, Then)>();
    std::thread::spawn(move || {
        while let Ok(first) = receive.recv() {
            let mut batch = vec![first];
            batch.extend(receive.try_iter());
            if db.has_pages_to_write_out() {
                db.write_out().expect("pages written out");
            }
            for (committed, then) in batch {
                committed.wait().expect("a commit on disk");
                match then {
                    Then::Client(answer) => {
                        let _ = answer.send(());
                    }
                    Then::Outcomes(coordinators) => {
                        for coordinator in coordinators {
                            if coordinator.left.fetch_sub(1, Ordering::AcqRel) == 1 {
                                let _ = coordinator.answer.send(());
                            }
                        }
                    }
                    Then::Send(to, message) => network.send(&to, message),
                    Then::Nothing => {}
                }
            }
        }
    });
    send
}

/// What a shard counts.
#[derive(Default)]
struct Counts {
    commits: AtomicU64,
    /// Nanoseconds the turn was held for entries: from taking it to run a
    /// part to letting it go after the outcome.
    held_for_entries: AtomicU64,
}

/// Adds `by` to the balances of `rows` accounts from `first` on.
fn change(txn: &mut database_engine::db::WriteTxn, first: i64, rows: usize, by: i64) {
    for k in 0..rows as i64 {
        txn.update(&Update::table("accounts").key([(first + k) % ACCOUNTS]).set("balance", col("balance") + by), None).expect("a change");
    }
}

/// A transfer on one shard: `rows` accounts, half debited and half
/// credited.
fn transfer(db: &Arc<Database>, from: i64, to: i64, rows: usize) -> Committed {
    let mut txn = db.begin_write(WAIT, false).expect("the turn");
    change(&mut txn, from, rows.div_ceil(2), -1);
    change(&mut txn, to, rows / 2, 1);
    txn.commit_start().expect("a commit").expect("something written")
}

/// How a shard runs its entries: `BENCH_ORDER_GROUP` entries at most in
/// one hold of the turn (1), and whether it waits for its votes to be on
/// disk before it sends them (`BENCH_ORDER_VOTE_SYNC`, 1).
#[derive(Clone, Copy)]
struct Rules {
    group: usize,
    vote_sync: bool,
    /// Rows each transaction writes (`BENCH_ORDER_WRITES`, 2): across
    /// shards, half on each.
    rows: usize,
    /// Whether what concerns entries goes ahead of the commits waiting
    /// for the turn (`BENCH_ORDER_FIRST`, 0): otherwise each waits its
    /// place.
    first: bool,
    /// Whether the shards of an entry exchange votes
    /// (`BENCH_ORDER_VOTES`, 1). Without, each runs its part at its place
    /// and decides alone, which an entry can do when nothing its part
    /// checks is on another shard.
    votes: bool,
    /// Whether a shard holds its turn from running its part until the
    /// votes are in (`BENCH_ORDER_HOLD`, 1). Without, it runs its part,
    /// sends its vote and lets the turn go: the rows its part reads and
    /// writes are set aside, its commits that touch them wait, and when
    /// the votes are in it takes the turn again to make the part's writes.
    hold: bool,
}

/// An entry a shard has been sent and has not yet run.
struct Pending {
    position: u64,
    part: Part,
    peer: usize,
    coordinator: Arc<Coordinator>,
    announced: bool,
}

/// The turn of shard `me`: its jobs, one after another.
#[allow(clippy::too_many_arguments)]
fn turn(me: usize, db: Arc<Database>, inbox: Receiver<Message>, shards: Vec<Sender<Message>>, network: Network, counts: Arc<Counts>, rules: Rules) {
    let sync = syncer(db.clone(), network.clone());
    let mut entries: VecDeque<Pending> = VecDeque::new();
    let mut ready: HashSet<u64> = HashSet::new();
    let mut votes: HashSet<u64> = HashSet::new();
    let mut set_aside: VecDeque<Message> = VecDeque::new();
    let mut locals: VecDeque<Message> = VecDeque::new();
    loop {
        // Without votes a shard runs each part at its place, alone: its
        // part and its outcome in one commit, waiting for nobody.
        if !rules.votes {
            if let Some(pending) = entries.pop_front() {
                let mut txn = db.begin_write(WAIT, false).expect("the turn");
                let (id, by) = match pending.part {
                    Part::Debit(id) => (id, -1),
                    Part::Credit(id) => (id, 1),
                };
                change(&mut txn, id, if by < 0 { rules.rows.div_ceil(2) } else { rules.rows / 2 }.max(1), by);
                txn.insert(&Insert::into("outcomes").set("position", pending.position as i64), None).expect("the outcome");
                let committed = txn.commit_start().expect("a part").expect("something written");
                counts.commits.fetch_add(1, Ordering::Relaxed);
                let _ = sync.send((committed, Then::Outcomes(vec![pending.coordinator])));
                continue;
            }
        }
        // Ready for an entry once every one before it here can run at
        // once: its other shard has said it is ready for it too.
        for pending in entries.iter_mut() {
            if !pending.announced {
                pending.announced = true;
                network.send(&shards[pending.peer], Message::Ready { position: pending.position });
            }
            if !ready.contains(&pending.position) {
                break;
            }
        }
        // Those that can run, run together, holding the turn to the end.
        let runnable = entries.iter().take(rules.group).take_while(|p| ready.contains(&p.position)).count();
        if runnable > 0 {
            let group: Vec<Pending> = entries.drain(..runnable).collect();
            let held = Instant::now();
            let mut last = None;
            for pending in &group {
                ready.remove(&pending.position);
                let mut txn = db.begin_write(WAIT, false).expect("the turn");
                let (id, by) = match pending.part {
                    Part::Debit(id) => (id, -1),
                    Part::Credit(id) => (id, 1),
                };
                change(&mut txn, id, if by < 0 { rules.rows.div_ceil(2) } else { rules.rows / 2 }.max(1), by);
                last = txn.commit_start().expect("the vote").or(last);
            }
            let last = last.expect("something written");
            if rules.vote_sync {
                if db.has_pages_to_write_out() {
                    db.write_out().expect("pages written out");
                }
                last.wait().expect("the votes on disk");
            } else {
                let _ = sync.send((last, Then::Nothing));
            }
            for pending in &group {
                network.send(&shards[pending.peer], Message::Vote { position: pending.position });
            }
            for pending in &group {
                while !votes.remove(&pending.position) {
                    match inbox.recv().expect("the other shard's vote") {
                        Message::Vote { position } => {
                            votes.insert(position);
                        }
                        Message::Ready { position } => {
                            ready.insert(position);
                        }
                        other => set_aside.push_back(other),
                    }
                }
            }
            let mut txn = db.begin_write(WAIT, false).expect("the turn");
            for pending in &group {
                txn.insert(&Insert::into("outcomes").set("position", pending.position as i64), None).expect("the outcome");
            }
            let outcome = txn.commit_start().expect("the outcome").expect("something written");
            counts.held_for_entries.fetch_add(held.elapsed().as_nanos() as u64, Ordering::Relaxed);
            counts.commits.fetch_add(group.len() as u64, Ordering::Relaxed);
            let _ = sync.send((outcome, Then::Outcomes(group.into_iter().map(|p| p.coordinator).collect())));
            continue;
        }
        let message = if rules.first {
            // Whatever has come is looked at now: what is about entries
            // at once, the commits of this shard alone after.
            let mut about_entries = false;
            let waiting: Vec<Message> = set_aside.drain(..).chain(inbox.try_iter()).collect();
            for message in waiting {
                match message {
                    Message::Local { .. } => locals.push_back(message),
                    other => {
                        about_entries = true;
                        if !note(other, &mut entries, &mut ready, &mut votes) {
                            return;
                        }
                    }
                }
            }
            if about_entries {
                continue;
            }
            match locals.pop_front() {
                Some(message) => message,
                None => match inbox.recv() {
                    Ok(message) => message,
                    Err(_) => return,
                },
            }
        } else {
            match set_aside.pop_front() {
                Some(message) => message,
                None => match inbox.recv() {
                    Ok(message) => message,
                    Err(_) => return,
                },
            }
        };
        match message {
            Message::Local { from, to, answer } => {
                let committed = transfer(&db, from, to, rules.rows);
                counts.commits.fetch_add(1, Ordering::Relaxed);
                let _ = sync.send((committed, Then::Client(answer)));
            }
            other => {
                if !note(other, &mut entries, &mut ready, &mut votes) {
                    return;
                }
            }
        }
        let _ = me;
    }
}

/// The accounts a part changes.
fn part_rows(part: Part, rows: usize) -> (i64, usize, i64) {
    match part {
        Part::Debit(id) => (id, rows.div_ceil(2).max(1), -1),
        Part::Credit(id) => (id, (rows / 2).max(1), 1),
    }
}

fn accounts(first: i64, n: usize) -> impl Iterator<Item = i64> {
    (0..n as i64).map(move |k| (first + k) % ACCOUNTS)
}

/// The turn of a shard that lets it go while the votes of its entries
/// are awaited (`Rules::hold` false).
fn turn_unheld(db: Arc<Database>, inbox: Receiver<Message>, shards: Vec<Sender<Message>>, network: Network, counts: Arc<Counts>, rules: Rules) {
    let sync = syncer(db.clone(), network.clone());
    let mut entries: VecDeque<Pending> = VecDeque::new();
    // Parts run and voted on, waiting for the other shard's vote.
    let mut voted: Vec<Pending> = Vec::new();
    let mut votes: HashSet<u64> = HashSet::new();
    let mut set_aside: HashSet<i64> = HashSet::new();
    let mut locals: VecDeque<Message> = VecDeque::new();
    let mut waiting_locals: VecDeque<Message> = VecDeque::new();
    loop {
        let mut worked = false;
        // Entries whose rows nothing set aside touches are run and voted
        // on, in order: the first that cannot be waits, and those after it.
        while let Some(pending) = entries.front() {
            let (first, n, by) = part_rows(pending.part, rules.rows);
            if accounts(first, n).any(|a| set_aside.contains(&a)) {
                break;
            }
            let pending = entries.pop_front().unwrap();
            let held = Instant::now();
            let mut txn = db.begin_write(WAIT, false).expect("the turn");
            change(&mut txn, first, n, by);
            // The part's writes are set aside, not made: here they are
            // dropped, and made again when the votes are in.
            drop(txn);
            let mut txn = db.begin_write(WAIT, false).expect("the turn");
            txn.insert(&Insert::into("outcomes").set("position", -(pending.position as i64)), None).expect("the vote");
            let vote = txn.commit_start().expect("the vote").expect("something written");
            counts.held_for_entries.fetch_add(held.elapsed().as_nanos() as u64, Ordering::Relaxed);
            let message = Message::Vote { position: pending.position };
            if rules.vote_sync {
                let _ = sync.send((vote, Then::Send(shards[pending.peer].clone(), message)));
            } else {
                network.send(&shards[pending.peer], message);
                let _ = sync.send((vote, Then::Nothing));
            }
            set_aside.extend(accounts(first, n));
            voted.push(pending);
            worked = true;
        }
        // Parts whose other vote has come: their writes made.
        let mut i = 0;
        while i < voted.len() {
            if !votes.remove(&voted[i].position) {
                i += 1;
                continue;
            }
            let pending = voted.swap_remove(i);
            let (first, n, by) = part_rows(pending.part, rules.rows);
            let held = Instant::now();
            let mut txn = db.begin_write(WAIT, false).expect("the turn");
            change(&mut txn, first, n, by);
            txn.insert(&Insert::into("outcomes").set("position", pending.position as i64), None).expect("the outcome");
            let outcome = txn.commit_start().expect("the outcome").expect("something written");
            counts.held_for_entries.fetch_add(held.elapsed().as_nanos() as u64, Ordering::Relaxed);
            counts.commits.fetch_add(1, Ordering::Relaxed);
            let _ = sync.send((outcome, Then::Outcomes(vec![pending.coordinator])));
            for account in accounts(first, n) {
                set_aside.remove(&account);
            }
            // What waited for those rows is tried again first.
            while let Some(local) = waiting_locals.pop_back() {
                locals.push_front(local);
            }
            worked = true;
        }
        // What has come is looked at: entries and votes at once.
        for message in inbox.try_iter() {
            match message {
                Message::Local { .. } => locals.push_back(message),
                Message::Entry { position, part, peer, coordinator } => entries.push_back(Pending { position, part, peer, coordinator, announced: true }),
                Message::Vote { position } => {
                    votes.insert(position);
                }
                Message::Ready { .. } => {}
                Message::Stop => return,
            }
            worked = true;
        }
        if worked {
            continue;
        }
        let message = match locals.pop_front() {
            Some(message) => message,
            None => match inbox.recv() {
                Ok(message) => message,
                Err(_) => return,
            },
        };
        match message {
            Message::Local { from, to, answer } => {
                let touches = accounts(from, rules.rows.div_ceil(2)).chain(accounts(to, rules.rows / 2)).any(|a| set_aside.contains(&a));
                if touches {
                    waiting_locals.push_back(Message::Local { from, to, answer });
                } else {
                    let committed = transfer(&db, from, to, rules.rows);
                    counts.commits.fetch_add(1, Ordering::Relaxed);
                    let _ = sync.send((committed, Then::Client(answer)));
                }
            }
            Message::Entry { position, part, peer, coordinator } => entries.push_back(Pending { position, part, peer, coordinator, announced: true }),
            Message::Vote { position } => {
                votes.insert(position);
            }
            Message::Ready { .. } => {}
            Message::Stop => return,
        }
    }
}

/// Takes note of a message about entries. False for `Stop`.
fn note(message: Message, entries: &mut VecDeque<Pending>, ready: &mut HashSet<u64>, votes: &mut HashSet<u64>) -> bool {
    match message {
        Message::Entry { position, part, peer, coordinator } => entries.push_back(Pending { position, part, peer, coordinator, announced: false }),
        Message::Ready { position } => {
            ready.insert(position);
        }
        Message::Vote { position } => {
            votes.insert(position);
        }
        Message::Local { .. } => unreachable!("a commit of this shard's alone is no note"),
        Message::Stop => return false,
    }
    true
}

/// A transfer across two shards, for the order.
struct Across {
    from: (usize, i64),
    to: (usize, i64),
    answer: Sender<()>,
}

/// The order: appends each transfer across shards as an entry, and once
/// a batch of them is on disk sends each shard its parts, in order.
fn order(db: Arc<Database>, inbox: Receiver<Across>, shards: Vec<Sender<Message>>, network: Network) {
    std::thread::spawn(move || {
        let mut position = 0u64;
        while let Ok(first) = inbox.recv() {
            let mut batch = vec![first];
            batch.extend(inbox.try_iter());
            let mut last = None;
            let mut entries = Vec::with_capacity(batch.len());
            for across in batch {
                position += 1;
                let mut txn = db.begin_write(WAIT, false).expect("the order's turn");
                let row = Insert::into("entries").set("position", position as i64).set("from_shard", across.from.0 as i64).set("to_shard", across.to.0 as i64).set("from_id", across.from.1).set("to_id", across.to.1);
                txn.insert(&row, None).expect("an entry");
                last = txn.commit_start().expect("an entry").or(last);
                entries.push((position, across));
            }
            if db.has_pages_to_write_out() {
                db.write_out().expect("pages written out");
            }
            if let Some(last) = last {
                last.wait().expect("the entries on disk");
            }
            for (position, across) in entries {
                let coordinator = Arc::new(Coordinator { left: AtomicUsize::new(2), answer: across.answer });
                network.send(&shards[across.from.0], Message::Entry { position, part: Part::Debit(across.from.1), peer: across.to.0, coordinator: coordinator.clone() });
                network.send(&shards[across.to.0], Message::Entry { position, part: Part::Credit(across.to.1), peer: across.from.0, coordinator });
            }
        }
    });
}

fn create(db: &Arc<Database>, def: TableDef) {
    let mut txn = db.begin_write(WAIT, false).unwrap();
    txn.ddl(&Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
    txn.commit().unwrap();
}

/// What one run at one share across shards came to.
struct Run {
    share: u32,
    seconds: f64,
    local: Vec<Duration>,
    across: Vec<Duration>,
    commits: Vec<u64>,
    held: Vec<u64>,
}

fn one_run(dir: &Path, shards: usize, clients: usize, share: u32, seconds: u64, hop: Duration, rules: Rules) -> Run {
    let _ = std::fs::remove_dir_all(dir);
    let engine = Engine::open(dir, EngineOptions { cache_bytes: 64 << 20, ..EngineOptions::default() }).expect("the engine");
    let mut dbs = Vec::new();
    for s in 0..shards {
        let db = engine.create_database(&format!("shard{s}")).unwrap();
        create(&db, TableDef::new("accounts").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("balance", Type::Int)).primary_key(["id"]));
        create(&db, TableDef::new("outcomes").column(ColumnDef::new("position", Type::Int)).primary_key(["position"]));
        let mut txn = db.begin_write(WAIT, false).unwrap();
        for chunk in 0..ACCOUNTS / 500 {
            let mut insert = Insert::into("accounts").columns(["id", "balance"]);
            for id in chunk * 500..(chunk + 1) * 500 {
                insert = insert.values([id, 1_000_000]);
            }
            txn.insert(&insert, None).unwrap();
        }
        txn.commit().unwrap();
        dbs.push(db);
    }
    let order_db = engine.create_database("order").unwrap();
    create(&order_db, TableDef::new("entries").column(ColumnDef::new("position", Type::Int)).column(ColumnDef::new("from_shard", Type::Int)).column(ColumnDef::new("to_shard", Type::Int)).column(ColumnDef::new("from_id", Type::Int)).column(ColumnDef::new("to_id", Type::Int)).primary_key(["position"]));

    let network = Network::new(hop);
    let (inboxes, receivers): (Vec<Sender<Message>>, Vec<Receiver<Message>>) = (0..shards).map(|_| channel()).unzip();
    let counts: Vec<Arc<Counts>> = (0..shards).map(|_| Arc::new(Counts::default())).collect();
    let mut turns = Vec::new();
    for (s, receiver) in receivers.into_iter().enumerate() {
        let (db, inboxes, network, counts) = (dbs[s].clone(), inboxes.clone(), network.clone(), counts[s].clone());
        turns.push(std::thread::spawn(move || if rules.hold || !rules.votes { turn(s, db, receiver, inboxes, network, counts, rules) } else { turn_unheld(db, receiver, inboxes, network, counts, rules) }));
    }
    let (to_order, order_inbox) = channel();
    order(order_db, order_inbox, inboxes.clone(), network.clone());

    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let mut threads = Vec::new();
    for c in 0..clients {
        let (inboxes, to_order) = (inboxes.clone(), to_order.clone());
        threads.push(std::thread::spawn(move || {
            let (mut local, mut across) = (Vec::new(), Vec::new());
            let mut n = 0u64;
            while Instant::now() < deadline {
                n += 1;
                let r = mix((c as u64) << 40 | n);
                let a = (r % shards as u64) as usize;
                let (from, to) = (((r >> 8) % ACCOUNTS as u64) as i64, ((r >> 24) % ACCOUNTS as u64) as i64);
                let (answer, answered) = channel();
                let at = Instant::now();
                if shards > 1 && ((r >> 40) % 1000) < u64::from(share) * 10 {
                    let b = (a + 1 + ((r >> 50) as usize % (shards - 1))) % shards;
                    to_order.send(Across { from: (a, from), to: (b, to), answer }).unwrap();
                    answered.recv().unwrap();
                    across.push(at.elapsed());
                } else {
                    if from == to {
                        continue;
                    }
                    inboxes[a].send(Message::Local { from, to, answer }).unwrap();
                    answered.recv().unwrap();
                    local.push(at.elapsed());
                }
            }
            (local, across)
        }));
    }
    let (mut local, mut across) = (Vec::new(), Vec::new());
    for thread in threads {
        let (l, a) = thread.join().unwrap();
        local.extend(l);
        across.extend(a);
    }
    let seconds = started.elapsed().as_secs_f64();
    drop(to_order);
    for inbox in &inboxes {
        let _ = inbox.send(Message::Stop);
    }
    drop(inboxes);
    for turn in turns {
        turn.join().unwrap();
    }
    let run = Run { share, seconds, local, across, commits: counts.iter().map(|c| c.commits.load(Ordering::Relaxed)).collect(), held: counts.iter().map(|c| c.held_for_entries.load(Ordering::Relaxed)).collect() };
    drop(engine);
    let _ = std::fs::remove_dir_all(dir);
    run
}

fn percentile(times: &mut [Duration], part: usize) -> String {
    if times.is_empty() {
        return "".to_string();
    }
    times.sort();
    format!("{:.2} ms", times[(times.len() * part / 100).min(times.len() - 1)].as_secs_f64() * 1000.0)
}

/// `bench-standard --order`: transfers on `BENCH_ORDER_SHARDS` shards (4) from
/// `BENCH_ORDER_CLIENTS` clients (512: enough that the shards, not the
/// clients waiting for their answers, set the rate), for `BENCH_ORDER_SECONDS` (10) at
/// each share across shards in `BENCH_ORDER_SHARES` (percent:
/// 0,1,5,11,25,50), messages between servers taking `BENCH_ORDER_HOP_US`
/// (0) one way.
pub fn order_bench() {
    let shards: usize = setting("BENCH_ORDER_SHARDS", 4).max(1);
    let clients: usize = setting("BENCH_ORDER_CLIENTS", 512).max(1);
    let seconds: u64 = setting("BENCH_ORDER_SECONDS", 10).max(1);
    let hop = Duration::from_micros(setting("BENCH_ORDER_HOP_US", 0));
    let rules = Rules { group: setting("BENCH_ORDER_GROUP", 1usize).max(1), vote_sync: setting("BENCH_ORDER_VOTE_SYNC", 1u8) != 0, rows: setting("BENCH_ORDER_WRITES", 2usize).max(2), first: setting("BENCH_ORDER_FIRST", 0u8) != 0, votes: setting("BENCH_ORDER_VOTES", 1u8) != 0, hold: setting("BENCH_ORDER_HOLD", 1u8) != 0 };
    let shares: Vec<u32> = std::env::var("BENCH_ORDER_SHARES").unwrap_or_else(|_| "0,1,5,11,25,50".to_string()).split(',').filter_map(|s| s.trim().parse().ok()).filter(|s| *s <= 100).collect();
    let dir = std::env::var("BENCH_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir()).join(format!("database-bench-order-{}", std::process::id()));
    println!(
        "\n## Transfers across shards, through the order: {shards} shards, {clients} clients, {} rows written a transfer, {seconds} s each, {} µs a hop, up to {} entries a hold of the turn, votes {}, entries {}{}{}\n",
        rules.rows,
        hop.as_micros(),
        rules.group,
        if rules.vote_sync { "on disk before they are sent" } else { "sent at once" },
        if rules.first { "ahead of waiting commits" } else { "in their place among waiting commits" },
        if rules.votes { "" } else { ", and no votes: each shard decides alone" },
        if rules.hold { "" } else { ", the turn let go while votes are awaited" }
    );
    println!("| Across shards | Transfers a second | Commits a second, each shard | On one shard: median, 99th | Across: median, 99th | Turn held for entries |");
    println!("|---:|---:|---:|---:|---:|---:|");
    for share in shares {
        eprintln!("order: {share}% across shards");
        let mut run = one_run(&dir, shards, clients, share, seconds, hop, rules);
        let total = (run.local.len() + run.across.len()) as f64 / run.seconds;
        let per_shard = run.commits.iter().sum::<u64>() as f64 / run.seconds / shards as f64;
        let held = run.held.iter().sum::<u64>() as f64 / 1e9 / run.seconds / shards as f64;
        println!(
            "| {}% | {:.0} | {:.0} | {}, {} | {}, {} | {:.0}% |",
            run.share,
            total,
            per_shard,
            percentile(&mut run.local, 50),
            percentile(&mut run.local, 99),
            percentile(&mut run.across, 50),
            percentile(&mut run.across, 99),
            held * 100.0
        );
    }
}
