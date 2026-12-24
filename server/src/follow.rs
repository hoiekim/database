//! Copies of a database's log on other servers, and taking a database
//! over when its server is lost (`docs/SCALING.md`, section 4).
//!
//! A database whose record names **followers** has its log kept on
//! those servers as well as on its own, the **primary**. The primary
//! sends each of them what it has synced, as far as it has, and a
//! commit is answered and shown to readers only once the primary's own
//! disk and enough of the followers have it: one of two. The engine
//! asks after each sync of the log (`Wal::keep_elsewhere`), so commits
//! share that wait as they share the sync.
//!
//! **A follower keeps the log and nothing else**: the bytes of each log
//! file, at their places, under `<data>/followed/<name>/wal-<n>`, and
//! beside them which history they are of and the highest term it has
//! promised. The pages are in the archive (`layer.rs`), so what it
//! holds is what was committed since the archive last took a
//! checkpoint's pages, and the primary tells it when older files are
//! needed no more.
//!
//! **Taking over.** A follower that has not heard from the primary for
//! a while asks the other copies to promise it a term higher than any
//! they have promised. A copy that promises takes nothing more from a
//! primary of an earlier term, and one that still hears from the
//! primary does not promise. With the promise of one other, which with
//! its own is two of the three, it has what the more advanced of them
//! holds copied to itself, writes the database's next record in the
//! catalog with itself as the server that has it, and takes the
//! database up from the archive's pages and that log
//! (`Engine::take_up_with`), as a history of its own. From before it
//! writes that record until the database is taken up, it gives no
//! other server its word (`Cluster::arrive`): it hears from no primary
//! itself, and a second follower that asked it then would write the
//! next record over its own. Whoever is told so asks no further.
//!
//! **Why that loses nothing.** A history's log is written by one server
//! only, the primary that made the history, so every copy of it is a
//! beginning of the same log and the longest holds all of the others.
//! An answered commit is on two copies, any two copies include one of
//! those, and so the longer of two holds it. What a new primary takes
//! becomes a history of its own in the archive before the catalog names
//! it, and the catalog's record is made by one server only (`cluster.rs`):
//! of two that would take a database over, one writes the next record
//! and the other finds it written. No clock decides anything; a timeout
//! only says when to ask.
//!
//! **The old primary**, alive but cut off, cannot answer another
//! commit: the copies that promised refuse it, and with one copy it has
//! no majority. When it is told of a higher term it looks at the
//! catalog, finds the database another's, and stops serving it; its
//! files are handed to the archive as a history of their own when it
//! next starts (`cluster::begin`), with whatever it had not been
//! answered for.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use database_client::{Client, Config};
use database_engine::wal;
use database_protocol::codec::{Reader, Writer};
use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::{Follow, Request, Response, Shard};

use crate::cluster::Record;
use crate::State;

/// How much of a log file is sent or asked for at a time.
const AT_A_TIME: usize = 1 << 20;
/// How often a primary with nothing to send says that it is there.
const HEARTBEAT: Duration = Duration::from_millis(400);
/// How often a primary looks at whether its followers answer.
const LOOK_AFTER: Duration = Duration::from_millis(500);
/// How often it reads the zones of the cluster's servers, to see
/// whether its copies could be in more of them: one read of each
/// server's file in the catalog, which in an object store is a request
/// each.
const ZONES_EVERY: Duration = Duration::from_secs(30);
/// How long a new follower may take to have what was answered before
/// it was sent anything: the log since the archive's newest pages,
/// which a checkpoint keeps to some megabytes.
const CATCH_UP_MOST: Duration = Duration::from_secs(120);
/// The longest a primary waits to try again to replace a follower,
/// after a try that came to nothing.
const RETRY_MOST: Duration = Duration::from_secs(30);

/// Where a copy of a log stands: the highest term it has promised, the
/// history it holds the log of, and how far that log goes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Position {
    pub promised: u64,
    pub history: String,
    pub generation: u64,
    pub offset: u64,
}

impl Position {
    fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.varint(self.promised);
        w.str(&self.history);
        w.varint(self.generation);
        w.varint(self.offset);
        w.buf
    }

    pub(crate) fn decode(bytes: &[u8]) -> DbResult<Position> {
        let mut r = Reader::new(bytes);
        let position = Position { promised: r.varint()?, history: r.str()?, generation: r.varint()?, offset: r.varint()? };
        r.finish()?;
        Ok(position)
    }
}

/// A copy of another server's log, as this server keeps it.
struct Copy {
    promised: u64,
    history: String,
    /// When its primary was last heard from.
    heard: Instant,
}

/// What a primary knows of its log's copies.
struct Sent {
    /// How far its own disk has the log: what the copies are to have.
    wanted: (u64, u64),
    /// Where each log file before the one being written ended.
    ends: BTreeMap<u64, u64>,
    /// The servers that keep the log, as the database's record names
    /// them.
    followers: Vec<String>,
    /// While a follower is being replaced (`Following::replace`): the
    /// servers the record is to name instead.
    joining: Option<Vec<String>>,
    /// How far each server it sends to has said it has the log.
    acked: HashMap<String, (u64, u64)>,
    /// When each last answered it.
    answered: HashMap<String, Instant>,
}

impl Sent {
    fn new(wanted: (u64, u64), followers: Vec<String>) -> Sent {
        let answered = followers.iter().map(|follower| (follower.clone(), Instant::now())).collect();
        Sent { wanted, ends: BTreeMap::new(), followers, joining: None, acked: HashMap::new(), answered }
    }

    /// Whether enough of the copies have the log as far as `at`: half of
    /// the followers the record names, which with this server's own
    /// disk is a majority of the three; and while one is replaced, half
    /// of those the record is to name as well. So whichever of the two
    /// the record names when a server would take the database over,
    /// any majority of its copies holds it.
    fn kept(&self, at: (u64, u64)) -> bool {
        let enough = |nodes: &[String]| nodes.iter().filter(|node| self.acked.get(*node).is_some_and(|acked| *acked >= at)).count() >= nodes.len().div_ceil(2);
        enough(&self.followers) && self.joining.as_deref().is_none_or(enough)
    }

    /// Whether the log is sent to `node`.
    fn sends_to(&self, node: &str) -> bool {
        self.followers.iter().chain(self.joining.iter().flatten()).any(|follower| follower == node)
    }

    fn ack(&mut self, node: &str, at: (u64, u64)) {
        let acked = self.acked.entry(node.to_string()).or_default();
        *acked = (*acked).max(at);
    }
}

impl Leading {
    /// The servers its record names as keeping its log.
    pub(crate) fn followers(&self) -> Vec<String> {
        self.sent.lock().unwrap().followers.clone()
    }

    /// The history it leads.
    pub(crate) fn history(&self) -> &str {
        &self.history
    }
}

/// A database this server is the primary of, and has the log of kept
/// on others.
pub(crate) struct Leading {
    name: String,
    history: String,
    term: AtomicU64,
    sent: Mutex<Sent>,
    /// Told when a follower has more, or the database is another's.
    acked: Condvar,
    /// Told when there is more to send.
    more: tokio::sync::Notify,
    /// Another server has taken the database over.
    deposed: AtomicBool,
    /// Deposed, and being handed to the archive: `hand_over`.
    handed: AtomicBool,
    stopped: AtomicBool,
    /// Its server was dropped without being stopped: nothing more is
    /// committed, nor waited for its followers to keep (`abandon`).
    abandoned: AtomicBool,
    /// Where its log ended when it began to lead.
    began: (u64, u64),
    /// When a follower last answered it as its primary.
    heard: Mutex<Instant>,
    /// The highest term this server has itself promised to one that
    /// would take the database over: it commits nothing until it leads
    /// in a term past that, or finds the database another's.
    promised: AtomicU64,
    /// A follower is being replaced.
    replacing: AtomicBool,
}

impl Leading {
    /// Waits until enough of the followers have the log up to `offset`
    /// of file `generation`: what the engine asks after each sync.
    fn keep(&self, generation: u64, offset: u64) -> std::io::Result<()> {
        let mut sent = self.sent.lock().unwrap();
        if generation > sent.wanted.0 {
            // The file before ended where it was last synced to.
            let (before, end) = sent.wanted;
            sent.ends.insert(before, end);
        }
        sent.wanted = sent.wanted.max((generation, offset));
        self.more.notify_waiters();
        loop {
            // What it has is being handed to the archive, with nobody
            // writing: what is synced now is no commit's.
            if self.handed.load(Ordering::Relaxed) {
                return Ok(());
            }
            if self.deposed.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("another server has taken the database over: nothing more is committed to it here"));
            }
            if self.stopped.load(Ordering::Relaxed) {
                return Ok(());
            }
            if self.abandoned.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("this server was let go of without stopping: nothing more is committed to it"));
            }
            // Not while it has promised its own term away: what a copy
            // took from it before that may be what another server now
            // builds on, and nothing is added to it meanwhile.
            let leads = self.term.load(Ordering::Relaxed) > self.promised.load(Ordering::Relaxed);
            if leads && sent.kept((generation, offset)) {
                return Ok(());
            }
            sent = self.acked.wait_timeout(sent, Duration::from_millis(200)).unwrap().0;
        }
    }
}

impl Leading {
    /// Whether this primary gives a server that would take the
    /// database over in `term` its word, and with it commits no more
    /// until it leads in a later term. Not while a follower still
    /// answers it: the one that asks has then only lost its own way to
    /// this server, or was itself held up, and the database is served.
    fn promises(&self, term: u64, lately: Duration) -> bool {
        if term <= self.term.load(Ordering::Relaxed) || self.heard.lock().unwrap().elapsed() <= lately {
            return false;
        }
        self.promised.fetch_max(term, Ordering::Relaxed);
        self.more.notify_waiters();
        true
    }
}

/// This server's part in keeping logs on several servers: the copies
/// it keeps for others, and the databases whose log it has kept.
pub(crate) struct Following {
    dir: PathBuf,
    copies: Mutex<HashMap<String, Copy>>,
    leading: Mutex<HashMap<String, Arc<Leading>>>,
    /// Its connections to the other servers, by their addresses: used
    /// from its own threads only.
    nodes: Mutex<HashMap<String, Client>>,
    /// The thread its sending and its asking run on: not the ones that
    /// answer requests, which wait on it while they sync. Begun with
    /// the first log this server keeps or has kept: a server with
    /// neither has no thread for it.
    runtime: std::sync::OnceLock<tokio::runtime::Runtime>,
    /// The server, and the threads that answer its requests, for
    /// whoever looks at the copies kept here (`watch`); and whether
    /// somebody does.
    watched: std::sync::OnceLock<(std::sync::Weak<State>, tokio::runtime::Handle)>,
    watching: AtomicBool,
    /// How long a copy hears nothing from its primary before the server
    /// that keeps it asks to take the database over.
    pub lead_after: Duration,
    /// How long a follower of a database this server has goes without
    /// answering before another server is given its copy.
    replace_after: Duration,
    /// Whether somebody looks after the copies of the logs this server
    /// has (`look_after_copies`).
    looking: AtomicBool,
}

fn io(e: std::io::Error) -> DbError {
    DbError::new(ErrorCode::Io, format!("a copy of a log: {e}"))
}

fn log_file(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("wal-{generation}"))
}

/// The log files a copy holds, by their numbers, ascending.
fn files(dir: &Path) -> Vec<u64> {
    let mut files: Vec<u64> = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|entry| entry.file_name().to_str()?.strip_prefix("wal-")?.parse().ok()).collect();
    files.sort_unstable();
    files
}

/// Where a copy's log ends: its last file, and that file's length.
fn end_of(dir: &Path) -> (u64, u64) {
    match files(dir).last() {
        Some(last) => (*last, std::fs::metadata(log_file(dir, *last)).map_or(0, |file| file.len())),
        None => (0, 0),
    }
}

fn save(dir: &Path, copy: &Copy) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let writing = dir.join("state--writing");
    std::fs::write(&writing, format!("promised {}\nhistory {}\n", copy.promised, copy.history))?;
    std::fs::File::open(&writing)?.sync_all()?;
    std::fs::rename(&writing, dir.join("state"))?;
    std::fs::File::open(dir)?.sync_all()
}

fn load(dir: &Path, lead_after: Duration) -> Copy {
    let text = std::fs::read_to_string(dir.join("state")).unwrap_or_default();
    let field = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')).unwrap_or("").to_string();
    // Taken as heard from just now: a server that has just started
    // gives a primary time to say that it is there.
    let _ = lead_after;
    Copy { promised: field("promised").parse().unwrap_or(0), history: field("history"), heard: Instant::now() }
}

impl Following {
    pub fn new(data: &Path, lead_after: Duration, replace_after: Duration) -> std::io::Result<Following> {
        Ok(Following { dir: data.join("followed"), copies: Mutex::new(HashMap::new()), leading: Mutex::new(HashMap::new()), nodes: Mutex::new(HashMap::new()), runtime: Default::default(), watched: Default::default(), watching: AtomicBool::new(false), lead_after, replace_after, looking: AtomicBool::new(false) })
    }

    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime.get_or_init(|| tokio::runtime::Builder::new_multi_thread().worker_threads(1).thread_name("database-copies").enable_all().build().expect("a thread for the copies of logs"))
    }

    fn copy_dir(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// The directory that holds this server's copy of the log of
    /// `history`, if it keeps one of that history.
    pub fn copy_of(&self, name: &str, history: &str) -> Option<PathBuf> {
        let dir = self.copy_dir(name);
        // Asked of every database this server takes up, most of which
        // it keeps no copy of: nothing is noted of those.
        if files(&dir).is_empty() {
            return None;
        }
        let held = match self.copies.lock().unwrap().get(name) {
            Some(copy) => copy.history.clone(),
            None => load(&dir, self.lead_after).history,
        };
        (held == history).then_some(dir)
    }

    /// Removes this server's copy of a database's log: the database is
    /// its own now, or is no more.
    pub fn forget(&self, name: &str) {
        self.copies.lock().unwrap().remove(name);
        let _ = std::fs::remove_dir_all(self.copy_dir(name));
    }

    /// Answers what a primary, or a server that would be one, asks of
    /// this server's copy of the log of `name`.
    pub fn answer(self: &Arc<Self>, state: &Arc<State>, name: &str, term: u64, history: &str, ask: Follow) -> DbResult<Response> {
        // The database's primary, asked by a server that would take it
        // over: it says how far its own log goes, and with a promise it
        // commits no more.
        let leading = self.leading.lock().unwrap().get(name).cloned();
        if let Some(leading) = leading {
            return self.answer_as_primary(state, &leading, term, history, ask);
        }
        // One this server is taking up is its own by the record, or is
        // about to be, and it is at work on it: it gives no other
        // server its word, as a primary that is heard from gives none.
        if matches!(ask, Follow::Promise) && state.cluster.as_ref().is_some_and(|cluster| cluster.is_arriving(name)) {
            return Err(DbError::new(ErrorCode::Unavailable, format!("this server is taking database {name:?} up, and promises it to no other")));
        }
        let answer = self.answer_as_copy(name, term, history, ask);
        // A copy is kept from here on, perhaps the first: looked at
        // from now on, in case its primary is lost.
        self.watch_if_any();
        answer
    }

    /// What a copy of a log answers: see `answer`.
    fn answer_as_copy(&self, name: &str, term: u64, history: &str, ask: Follow) -> DbResult<Response> {
        let dir = self.copy_dir(name);
        let mut copies = self.copies.lock().unwrap();
        let copy = copies.entry(name.to_string()).or_insert_with(|| load(&dir, self.lead_after));
        let position = |copy: &Copy| {
            let (generation, offset) = end_of(&dir);
            Response::Chunk(Position { promised: copy.promised, history: copy.history.clone(), generation, offset }.encode())
        };
        match ask {
            Follow::Promise => {
                // Not while its primary is heard from: a server that
                // has only lost its own way to the primary takes
                // nothing over.
                // And only for the history whose log it holds: its
                // promise is that this log grows no more.
                if term > copy.promised && copy.history == history && copy.heard.elapsed() > self.lead_after / 2 {
                    copy.promised = term;
                    save(&dir, copy).map_err(io)?;
                }
                Ok(position(copy))
            }
            Follow::Fetch { generation, offset, most } => {
                use std::os::unix::fs::FileExt;
                let file = std::fs::File::open(log_file(&dir, generation)).map_err(io)?;
                let len = file.metadata().map_err(io)?.len();
                let mut bytes = vec![0u8; (len.saturating_sub(offset)).min(u64::from(most)) as usize];
                file.read_exact_at(&mut bytes, offset).map_err(io)?;
                Ok(Response::Chunk(bytes))
            }
            Follow::Lead | Follow::Append { .. } | Follow::Forget { .. } => {
                // A primary of a term this copy has promised past is
                // told so, and given nothing.
                if term < copy.promised {
                    return Ok(position(copy));
                }
                let mut changed = term > copy.promised;
                copy.promised = term;
                if copy.history != history {
                    // Another history's log: what is here is of no use
                    // to it.
                    for generation in files(&dir) {
                        std::fs::remove_file(log_file(&dir, generation)).map_err(io)?;
                    }
                    copy.history = history.to_string();
                    changed = true;
                }
                if changed {
                    save(&dir, copy).map_err(io)?;
                }
                copy.heard = Instant::now();
                match ask {
                    Follow::Append { generation, offset, bytes } => {
                        use std::os::unix::fs::FileExt;
                        let path = log_file(&dir, generation);
                        if offset == 0 {
                            // A file from its beginning: whatever is
                            // here of it or after it is not the log's.
                            for later in files(&dir).into_iter().filter(|kept| *kept >= generation) {
                                std::fs::remove_file(log_file(&dir, later)).map_err(io)?;
                            }
                        } else if std::fs::metadata(&path).map_or(true, |file| file.len() != offset) {
                            // Not where this copy's file ends: it says
                            // where that is, and is sent from there.
                            return Ok(position(copy));
                        }
                        let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(&path).map_err(io)?;
                        file.write_all_at(&bytes, offset).map_err(io)?;
                        file.sync_data().map_err(io)?;
                        if offset == 0 {
                            std::fs::File::open(&dir).and_then(|dir| dir.sync_all()).map_err(io)?;
                        }
                    }
                    Follow::Forget { generation } => {
                        for old in files(&dir).into_iter().filter(|kept| *kept < generation) {
                            std::fs::remove_file(log_file(&dir, old)).map_err(io)?;
                        }
                    }
                    _ => {}
                }
                // Heard from again as its request is done: a write the
                // disk held up is not the primary's silence.
                copy.heard = Instant::now();
                Ok(position(copy))
            }
        }
    }

    fn answer_as_primary(&self, state: &Arc<State>, leading: &Arc<Leading>, term: u64, history: &str, ask: Follow) -> DbResult<Response> {
        let data = &state.config.data_dir;
        let mine = leading.term.load(Ordering::Relaxed);
        if history != leading.history {
            // Asked about a history this server carried on, by one that
            // has not read the database's record since: it is told
            // which history the log here is of, and promised nothing.
            let (generation, offset) = state.engine.database(&leading.name).map(|db| db.log_kept()).unwrap_or((0, 0));
            return Ok(Response::Chunk(Position { promised: mine, history: leading.history.clone(), generation, offset }.encode()));
        }
        match ask {
            Follow::Fetch { generation, offset, most } => {
                use std::os::unix::fs::FileExt;
                let file = std::fs::File::open(wal::wal_path(data, &leading.name, generation)).map_err(io)?;
                // An older file as far as its records go, which this
                // server may not have looked for yet: it began to send
                // after the file was written.
                let end = match state.engine.database(&leading.name).map(|db| db.log_kept()) {
                    Ok((newest, end)) if newest == generation => end,
                    _ => self.end_here(state, leading, generation),
                };
                let mut bytes = vec![0u8; (end.saturating_sub(offset)).min(u64::from(most)) as usize];
                file.read_exact_at(&mut bytes, offset).map_err(io)?;
                Ok(Response::Chunk(bytes))
            }
            ask => {
                let promises = matches!(ask, Follow::Promise) && leading.promises(term, self.lead_after / 2);
                let (generation, offset) = state.engine.database(&leading.name).map(|db| db.log_kept()).unwrap_or((0, 0));
                Ok(Response::Chunk(Position { promised: if promises { term } else { mine }, history: leading.history.clone(), generation, offset }.encode()))
            }
        }
    }

    /// A connection to another server of the cluster, as the
    /// administrator and to no database.
    fn node(&self, state: &Arc<State>, node: &str) -> DbResult<Client> {
        if let Some(client) = self.nodes.lock().unwrap().get(node) {
            return Ok(client.clone());
        }
        let (host, port) = node.rsplit_once(':').and_then(|(host, port)| Some((host, port.parse::<u16>().ok()?))).ok_or_else(|| DbError::new(ErrorCode::Internal, format!("a server of the cluster gave {node:?} as its address")))?;
        let mut config = Config::new(host, port, "", &state.config.admin_password);
        config.name = "a server of its cluster".to_string();
        config.connect_timeout = Duration::from_secs(1);
        config.statement_timeout = Duration::from_secs(3);
        #[cfg(feature = "tls")]
        if let Some(tls) = &state.config.tls {
            config.tls = Some(database_client::Tls::certificate(&tls.certificate));
        }
        let client = Client::lazy(config);
        self.nodes.lock().unwrap().insert(node.to_string(), client.clone());
        Ok(client)
    }

    /// Asks a server about its copy of a log, and reads where it stands.
    async fn ask(&self, state: &Arc<State>, node: &str, name: &str, term: u64, history: &str, ask: Follow) -> DbResult<Position> {
        let request = Request::Shard(Shard::Follow { name: name.to_string(), term, history: history.to_string(), ask });
        let asked = self.node(state, node)?.answers(request, 1).await;
        match asked {
            Ok(mut answers) => match answers.pop() {
                Some(Response::Chunk(position)) => Position::decode(&position),
                other => Err(DbError::new(ErrorCode::Internal, format!("a server answered {other:?} about its copy of a log"))),
            },
            Err(e) => {
                // A connection that failed is not kept for the next try.
                if e.code == ErrorCode::Connection {
                    if let Some(client) = self.nodes.lock().unwrap().remove(node) {
                        client.close();
                    }
                }
                Err(e)
            }
        }
    }

    /// Has the log of a database this server has, whose record names
    /// followers, kept on them from here on.
    pub fn lead(self: &Arc<Self>, state: &Arc<State>, name: &str, record: &Record) {
        if record.followers.is_empty() || self.leading.lock().unwrap().contains_key(name) {
            return;
        }
        let Ok(db) = state.engine.database(name) else { return };
        // Its own copy of what it now writes is the log itself.
        self.forget(name);
        let at = db.log_kept();
        let leading = Arc::new(Leading {
            name: name.to_string(),
            history: record.history.clone(),
            term: AtomicU64::new(record.term),
            began: at,
            heard: Mutex::new(Instant::now()),
            sent: Mutex::new(Sent::new(at, record.followers.clone())),
            acked: Condvar::new(),
            more: tokio::sync::Notify::new(),
            deposed: AtomicBool::new(false),
            handed: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            promised: AtomicU64::new(0),
            replacing: AtomicBool::new(false),
        });
        self.leading.lock().unwrap().insert(name.to_string(), leading.clone());
        for follower in &record.followers {
            self.send_to(state, &leading, follower);
        }
        self.look_after_copies(state);
        let kept = leading.clone();
        db.keep_log_elsewhere(Arc::new(move |generation, offset| kept.keep(generation, offset)));
        // And it removes from the archive only while the database is
        // still its own: a follower that takes it over reads what the
        // archive held of this history when it began.
        if let Some(cluster) = &state.cluster {
            let (catalog, wanted, node, history) = (cluster.catalog.clone(), name.to_string(), cluster.node.clone(), record.history.clone());
            db.tidy_archive_if(Arc::new(move || matches!(catalog.read(&wanted), Ok(Some(now)) if now.node == node && now.loaded && now.history == history)));
        }
    }

    /// Whether enough of the followers of a database this server leads
    /// have its log as far as it went when this server began to lead:
    /// what a server that has just started waits for before it serves,
    /// so that nobody reads from it a commit its followers never had.
    pub fn caught_up(&self, name: &str) -> bool {
        let Some(leading) = self.leading.lock().unwrap().get(name).cloned() else { return true };
        let kept = leading.sent.lock().unwrap().kept(leading.began);
        kept
    }

    /// The database `name` as this server leads it, where it keeps its
    /// log on followers.
    pub(crate) fn leading_of(&self, name: &str) -> Option<Arc<Leading>> {
        self.leading.lock().unwrap().get(name).cloned()
    }

    /// Waits up to `most` until `node` has said it holds the log of the
    /// database `leading` leads as far as this server's disk has it now.
    /// For a database that is held, so that this is every commit: the
    /// server it is handed to then has every one of them. Returns
    /// whether it did.
    pub(crate) async fn until_kept_by(&self, leading: &Arc<Leading>, node: &str, most: Duration) -> bool {
        let began = Instant::now();
        loop {
            {
                let sent = leading.sent.lock().unwrap();
                if !sent.sends_to(node) {
                    return false;
                }
                if sent.acked.get(node).is_some_and(|acked| *acked >= sent.wanted) {
                    return true;
                }
            }
            if began.elapsed() > most || leading.stopped.load(Ordering::Relaxed) || leading.deposed.load(Ordering::Relaxed) {
                return false;
            }
            leading.more.notify_waiters();
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// How long a follower waits without hearing from a primary before
    /// it asks to take over.
    pub fn lead_after(&self) -> Duration {
        self.lead_after
    }

    /// For a database that another server has taken over, and that is
    /// held with every commit it made on disk, so that no commit waits
    /// for an answer or will: while `handing`, its log is synced
    /// without its followers, to be handed to the archive.
    pub fn hand_over(&self, name: &str, handing: bool) {
        if let Some(leading) = self.leading.lock().unwrap().get(name) {
            leading.handed.store(handing, Ordering::Relaxed);
            leading.acked.notify_all();
        }
    }

    /// Its server dropped without being stopped, whose tasks and
    /// connections are gone: what waits for followers to keep a log is
    /// refused rather than waited for, so that a commit, a split or a
    /// merge running on a thread of its own ends, and with it the
    /// runtime the server ran on. Nothing is said committed that was not.
    pub fn abandon(&self) {
        for leading in self.leading.lock().unwrap().values() {
            leading.abandoned.store(true, Ordering::Relaxed);
            leading.acked.notify_all();
            leading.more.notify_waiters();
        }
    }

    /// Stops keeping a database's log elsewhere: it is let go of here,
    /// or dropped.
    pub fn stop(&self, name: &str) {
        if let Some(leading) = self.leading.lock().unwrap().remove(name) {
            leading.stopped.store(true, Ordering::Relaxed);
            leading.acked.notify_all();
            leading.more.notify_waiters();
        }
    }

    /// Where a log file of a database this server has ends: as far as
    /// it is synced, for the one being written.
    fn end_here(&self, state: &Arc<State>, leading: &Leading, generation: u64) -> u64 {
        let sent = leading.sent.lock().unwrap();
        if sent.wanted.0 == generation {
            return sent.wanted.1;
        }
        if let Some(end) = sent.ends.get(&generation) {
            return *end;
        }
        drop(sent);
        // An older file, from before this server began to send: as far
        // as its records go.
        let path = wal::wal_path(&state.config.data_dir, &leading.name, generation);
        let Some(uuid) = database_engine::archive::parse_history(&leading.history).map(|(_, uuid)| uuid) else { return 0 };
        let end = database_engine::vfs::Vfs::open(&database_engine::vfs::DiskVfs, &path, false).ok().and_then(|file| wal::replay_file(&*file, &uuid, generation, &mut |_| Ok(())).ok()).map_or(0, |read| read.at);
        leading.sent.lock().unwrap().ends.insert(generation, end);
        end
    }

    /// Has the log of a database this server leads sent to `follower`
    /// from here on.
    fn send_to(self: &Arc<Self>, state: &Arc<State>, leading: &Arc<Leading>, follower: &str) {
        let (following, state, leading, follower) = (self.clone(), state.clone(), leading.clone(), follower.to_string());
        self.runtime().spawn(async move { following.send(state, leading, follower).await });
    }

    /// Sends one follower the log as far as this server's disk has it,
    /// for as long as this server leads and the follower is one.
    async fn send(self: Arc<Self>, state: Arc<State>, leading: Arc<Leading>, follower: String) {
        use std::os::unix::fs::FileExt;
        let data = state.config.data_dir.clone();
        // Where the follower's copy ends, once it has said.
        let mut at: Option<(u64, u64)> = None;
        let mut forgotten = 0;
        loop {
            if leading.stopped.load(Ordering::Relaxed) || leading.deposed.load(Ordering::Relaxed) || !leading.sent.lock().unwrap().sends_to(&follower) {
                return;
            }
            let term = leading.term.load(Ordering::Relaxed);
            // It has promised its own term away: it leads on in a later
            // one, if the database is still its own.
            let promised = leading.promised.load(Ordering::Relaxed);
            if promised >= term {
                if !self.still_mine(&state, &leading, promised).await {
                    return;
                }
                continue;
            }
            let wanted = leading.sent.lock().unwrap().wanted;
            let ask = match at {
                // Not known: it is asked, and says.
                None => Follow::Lead,
                Some((generation, offset)) if (generation, offset) < wanted => {
                    let end = self.end_here(&state, &leading, generation);
                    if offset >= end && generation < wanted.0 {
                        // All of that file: the next, from its start.
                        at = Some((generation + 1, 0));
                        continue;
                    }
                    let path = wal::wal_path(&data, &leading.name, generation);
                    let mut bytes = vec![0u8; ((end - offset) as usize).min(AT_A_TIME)];
                    let read = std::fs::File::open(&path).and_then(|file| file.read_exact_at(&mut bytes, offset));
                    if read.is_err() {
                        // A file this server has let go of since: the
                        // copy begins again with the oldest it has.
                        at = None;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    Follow::Append { generation, offset, bytes }
                }
                Some(_) => {
                    // Nothing to send: it waits to be told of more, and
                    // says that it is there meanwhile.
                    let _ = tokio::time::timeout(HEARTBEAT, leading.more.notified()).await;
                    let wanted = leading.sent.lock().unwrap().wanted;
                    if at.is_some_and(|at| at < wanted) {
                        continue;
                    }
                    // The files before the archive's newest pages are
                    // needed by nobody. (Not asked where the log ends: a
                    // checkpoint may hold that while it waits for this.)
                    match state.engine.database(&leading.name).ok().and_then(|db| db.log_layered()) {
                        Some(layered) if layered > forgotten => {
                            forgotten = layered;
                            // A copy of this history, which this one is
                            // since it answered, needs none of the files
                            // before the archive's newest pages: a new
                            // follower of a database that wrote nothing
                            // since its last checkpoint has all there is.
                            // Learned only here, with nothing to send: the
                            // log's place is read under the lock a sync
                            // holds while it waits for the followers.
                            let mut sent = leading.sent.lock().unwrap();
                            sent.ack(&follower, (layered, 0));
                            sent.ends.retain(|generation, _| *generation >= layered);
                            drop(sent);
                            leading.acked.notify_all();
                            Follow::Forget { generation: layered }
                        }
                        _ => Follow::Lead,
                    }
                }
            };
            let sent_from = match &ask {
                Follow::Append { generation, offset, bytes } => Some((*generation, *offset, bytes.len() as u64)),
                _ => None,
            };
            let asked_where = matches!(ask, Follow::Lead) && at.is_none();
            let asked = self.ask(&state, &follower, &leading.name, term, &leading.history, ask).await;
            if asked.is_ok() {
                leading.sent.lock().unwrap().answered.insert(follower.clone(), Instant::now());
            }
            match asked {
                Ok(position) if position.promised > term => {
                    // A copy has promised a later term: the database is
                    // another server's, or soon will be, or the asking
                    // came to nothing and this server leads on under a
                    // term past it.
                    if !self.still_mine(&state, &leading, position.promised).await {
                        return;
                    }
                }
                Ok(position) => {
                    *leading.heard.lock().unwrap() = Instant::now();
                    let theirs = (position.generation, position.offset);
                    match sent_from {
                        Some((generation, offset, len)) if theirs == (generation, offset + len) => {
                            at = Some(theirs);
                            leading.sent.lock().unwrap().ack(&follower, theirs);
                            leading.acked.notify_all();
                        }
                        // It was not where this server took it to be.
                        Some(_) => at = None,
                        None if asked_where => {
                            // Sent on from where its copy ends, if that
                            // is a place in a file this server has; and
                            // else from the oldest file it has.
                            let oldest = wal::list_logs(&database_engine::vfs::DiskVfs, &data, &leading.name).ok().and_then(|logs| logs.first().copied()).unwrap_or(wanted.0);
                            let known = position.history == leading.history && position.generation >= oldest && theirs <= wanted && position.offset <= self.end_here(&state, &leading, position.generation);
                            at = Some(if known { theirs } else { (oldest, 0) });
                            if known {
                                leading.sent.lock().unwrap().ack(&follower, theirs);
                                leading.acked.notify_all();
                            }
                        }
                        None => {}
                    }
                }
                // Not reached, or not answering: asked again in a while.
                Err(_) => {
                    at = None;
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }

    /// Looks, now and then, after the copies of the logs of the
    /// databases this server has, for as long as it has any whose log
    /// others keep: a follower that has not answered for
    /// `replace_after` is replaced by another server (`replace`), and
    /// so is one that shares a zone with another copy where a server in
    /// a zone none of them is in could have it instead (looked at only by
    /// a server that says its zone). A server that leads no database's
    /// log has nothing that wakes for it.
    fn look_after_copies(self: &Arc<Self>, state: &Arc<State>) {
        if self.looking.swap(true, Ordering::AcqRel) {
            return;
        }
        let (following, state) = (self.clone(), Arc::downgrade(state));
        self.runtime().spawn(async move {
            // The zones are read from the catalog only now and then.
            let mut zones_read: Option<Instant> = None;
            loop {
                tokio::time::sleep(LOOK_AFTER).await;
                let Some(state) = state.upgrade() else { return };
                let Some(cluster) = &state.cluster else { return };
                let leading: Vec<Arc<Leading>> = following.leading.lock().unwrap().values().cloned().collect();
                if leading.is_empty() {
                    // None led any more: this ends, and is begun again
                    // with the next.
                    following.looking.store(false, Ordering::Release);
                    if following.leading.lock().unwrap().is_empty() || following.looking.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    continue;
                }
                // Only by a server that says its zone: in a cluster that
                // says none there is nothing to read.
                let zones = match zones_read {
                    _ if cluster.zone.is_empty() => None,
                    Some(read) if read.elapsed() < ZONES_EVERY => None,
                    _ => {
                        zones_read = Some(Instant::now());
                        let catalog = cluster.catalog.clone();
                        tokio::task::spawn_blocking(move || catalog.zones()).await.ok().and_then(Result::ok)
                    }
                };
                for leading in leading {
                    let busy = leading.stopped.load(Ordering::Relaxed) || leading.deposed.load(Ordering::Relaxed) || leading.handed.load(Ordering::Relaxed) || leading.promised.load(Ordering::Relaxed) >= leading.term.load(Ordering::Relaxed);
                    if busy || leading.replacing.load(Ordering::Relaxed) {
                        continue;
                    }
                    let (followers, lost) = {
                        let sent = leading.sent.lock().unwrap();
                        let lost: Vec<String> = sent.followers.iter().filter(|follower| sent.answered.get(*follower).is_none_or(|at| at.elapsed() > following.replace_after)).cloned().collect();
                        (sent.followers.clone(), lost)
                    };
                    // For a lost follower, or else only to put the copies in
                    // more zones.
                    let for_zones = lost.is_empty();
                    let out = match (&zones, lost.is_empty()) {
                        (_, false) => lost,
                        (Some(zones), true) => {
                            let others: Vec<(String, String)> = zones.iter().filter(|(node, _)| *node != cluster.node).cloned().collect();
                            crate::cluster::out_of_place(&cluster.zone, &followers, &others).into_iter().collect()
                        }
                        (None, true) => continue,
                    };
                    if out.is_empty() || leading.replacing.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    let (replacing, state) = (following.clone(), state.clone());
                    following.runtime().spawn(async move {
                        if let Err(e) = replacing.replace(&state, &leading, &out, None, for_zones).await {
                            eprintln!("database: cluster: the copies of {:?} on {} could not be given to another server yet: {}", leading.name, out.join(" and "), e.message);
                            // Not tried again at once: what kept it from
                            // being done is still so for a while.
                            tokio::time::sleep(replacing.replace_after.min(RETRY_MOST)).await;
                        }
                        leading.replacing.store(false, Ordering::Release);
                    });
                }
            }
        });
    }

    /// Gives the copies of the log of a database this server leads that
    /// `out` names to other servers: `to` where it is given, which then
    /// keep the log in their place, and else those `followers_for`
    /// chooses of the servers that take a connection. Returns whether
    /// the record names the new followers.
    ///
    /// The new ones are sent the log from the oldest file this server
    /// has, which is all a copy needs, since the pages before it are in
    /// the archive. Meanwhile a commit waits for half of the followers
    /// the record names and half of those it is to name (`Sent::kept`),
    /// so it is on a majority of either; and once every new one has all
    /// that was answered before (so on a majority of the new ones too),
    /// the record is written, in one write that a server taking the
    /// database over at the same moment would make first or not at all.
    /// Only then does a commit wait for the new ones alone. A follower
    /// that is replaced while it lives finds its copy named by no record
    /// when it next looks, and forgets it (`take_over`).
    ///
    /// What a move of a database to a server that is to keep its log
    /// first (and then take it over) is built on: with `to`, that server.
    ///
    /// With `for_zones`, the copies of `out` are not lost, and are given
    /// away only if that puts the copies in more zones than they are in:
    /// the server of a zone they are not in may be on the list and not
    /// take a connection, and a copy is then not moved for nothing.
    pub(crate) async fn replace(self: &Arc<Self>, state: &Arc<State>, leading: &Arc<Leading>, out: &[String], to: Option<Vec<String>>, for_zones: bool) -> DbResult<bool> {
        let Some(cluster) = &state.cluster else { return Ok(false) };
        let (catalog, name) = (cluster.catalog.clone(), leading.name.clone());
        let record = tokio::task::spawn_blocking(move || catalog.read(&name)).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?.map_err(io)?;
        let followers = leading.sent.lock().unwrap().followers.clone();
        // Not as this server leads it: the record was written meanwhile,
        // and what it says is looked at again.
        let Some(record) = record.filter(|record| record.node == cluster.node && record.loaded && !record.dropped && record.history == leading.history && record.followers == followers) else { return Ok(false) };
        let kept: Vec<String> = followers.iter().filter(|follower| !out.contains(follower)).cloned().collect();
        let joining = match to {
            Some(to) => kept.iter().cloned().chain(to.into_iter().filter(|node| !kept.contains(node) && *node != cluster.node)).collect::<Vec<String>>(),
            None => {
                let (chosen, nodes) = self.choose(state, &kept, &followers, followers.len()).await?;
                if for_zones && !crate::cluster::in_more_zones(&cluster.zone, &followers, &chosen, &nodes) {
                    return Ok(false);
                }
                chosen
            }
        };
        let added: Vec<String> = joining.iter().filter(|node| !followers.contains(node)).cloned().collect();
        if added.is_empty() || joining.len() < followers.len() {
            return Err(DbError::new(ErrorCode::Unavailable, format!("no other server of the cluster takes a connection to keep the log of {:?} in their place", leading.name)));
        }
        let wanted = {
            let mut sent = leading.sent.lock().unwrap();
            sent.joining = Some(joining.clone());
            for node in &added {
                sent.answered.insert(node.clone(), Instant::now());
            }
            sent.wanted
        };
        for node in &added {
            self.send_to(state, leading, node);
        }
        let given_up = |why: String| {
            let mut sent = leading.sent.lock().unwrap();
            sent.joining = None;
            for node in &added {
                sent.acked.remove(node);
                sent.answered.remove(node);
            }
            drop(sent);
            leading.acked.notify_all();
            Err(DbError::new(ErrorCode::Unavailable, why))
        };
        // Until each new one has what was answered before it was sent
        // anything; and in the meantime each has answered.
        let began = Instant::now();
        loop {
            if leading.stopped.load(Ordering::Relaxed) || leading.deposed.load(Ordering::Relaxed) {
                return given_up("the database is not this server's any more".to_string());
            }
            let (caught_up, silent) = {
                let sent = leading.sent.lock().unwrap();
                (added.iter().all(|node| sent.acked.get(node).is_some_and(|acked| *acked >= wanted)), added.iter().find(|node| sent.answered.get(*node).is_none_or(|at| at.elapsed() > self.replace_after)).cloned())
            };
            if caught_up {
                break;
            }
            if let Some(node) = silent {
                return given_up(format!("{node} took the copy, and has not answered since"));
            }
            if began.elapsed() > CATCH_UP_MOST {
                return given_up(format!("{} did not have the log in {} s", added.join(" and "), CATCH_UP_MOST.as_secs()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let next = Record { epoch: record.epoch + 1, followers: joining.clone(), ..record.clone() };
        let (catalog, name, written) = (cluster.catalog.clone(), leading.name.clone(), next.clone());
        let won = tokio::task::spawn_blocking(move || catalog.swap(&name, record.epoch, &written)).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?;
        if !matches!(won, Ok(true)) {
            return given_up("its record was written meanwhile".to_string());
        }
        {
            let mut sent = leading.sent.lock().unwrap();
            sent.followers = joining.clone();
            sent.joining = None;
            sent.acked.retain(|node, _| joining.contains(node));
            sent.answered.retain(|node, _| joining.contains(node));
        }
        leading.acked.notify_all();
        let gone: Vec<&String> = followers.iter().filter(|follower| !joining.contains(follower)).collect();
        eprintln!("database: cluster: the log of {:?} is kept on {} in place of {}", leading.name, added.join(" and "), gone.iter().map(|node| node.as_str()).collect::<Vec<_>>().join(" and "));
        Ok(true)
    }

    /// `count` servers to keep the log of a database this server is to
    /// lead, as `followers_for` chooses them: `kept` first where their
    /// zones allow, and else of the servers that are neither `kept` nor
    /// `not` those that take a connection now, since a server killed for
    /// good is still on the cluster's list.
    /// Returns the servers chosen, and every server on the list with its
    /// zone.
    async fn choose(&self, state: &Arc<State>, kept: &[String], not: &[String], count: usize) -> DbResult<(Vec<String>, Vec<(String, String)>)> {
        let Some(cluster) = &state.cluster else { return Ok((Vec::new(), Vec::new())) };
        let catalog = cluster.catalog.clone();
        let nodes = tokio::task::spawn_blocking(move || catalog.zones()).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?.map_err(io)?;
        // Tried all at once, each for a second at most.
        let others: Vec<String> = nodes.iter().map(|(node, _)| node.clone()).filter(|node| *node != cluster.node && !kept.contains(node) && !not.contains(node)).collect();
        let reached = tokio::task::spawn_blocking(move || std::thread::scope(|scope| others.iter().map(|node| (node, scope.spawn(|| crate::cluster::reachable(node)))).collect::<Vec<_>>().into_iter().filter_map(|(node, up)| up.join().unwrap_or(false).then(|| node.clone())).collect::<Vec<String>>())).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?;
        let candidates: Vec<(String, String)> = nodes.iter().filter(|(node, _)| kept.contains(node) || reached.contains(node)).cloned().collect();
        Ok((crate::cluster::followers_for(&cluster.zone, count, kept, &candidates), nodes))
    }

    /// What a primary does when a copy has promised a term later than
    /// its own: it stops if the catalog gives the database to another,
    /// and else leads on under a term past the promise.
    async fn still_mine(&self, state: &Arc<State>, leading: &Arc<Leading>, promised: u64) -> bool {
        let Some(cluster) = &state.cluster else { return false };
        let (catalog, name, node) = (cluster.catalog.clone(), leading.name.clone(), cluster.node.clone());
        let read = tokio::task::spawn_blocking(move || {
            let record = catalog.read(&name)?;
            match record {
                // Its own still, and in a term past the promise already:
                // another of its tasks got there first.
                Some(now) if now.node == node && now.loaded && now.term > promised => Ok(Some(now.term)),
                Some(now) if now.node == node && now.loaded => {
                    let next = Record { epoch: now.epoch + 1, term: promised + 1, ..now.clone() };
                    // Not written: asked again, and read again.
                    Ok(Some(if catalog.swap(&name, now.epoch, &next)? { next.term } else { 0 }))
                }
                _ => Ok::<_, std::io::Error>(None),
            }
        })
        .await;
        match read {
            Ok(Ok(Some(term))) => {
                leading.term.fetch_max(term, Ordering::Relaxed);
                true
            }
            // Not read: nothing is decided, and it is asked again.
            Ok(Err(_)) | Err(_) => {
                tokio::time::sleep(Duration::from_millis(200)).await;
                true
            }
            Ok(Ok(None)) => {
                leading.deposed.store(true, Ordering::Relaxed);
                leading.acked.notify_all();
                crate::cluster::deposed(state, &leading.name);
                eprintln!("database: cluster: {:?} was taken over by another server: this one serves it no more, and hands what it has of it to the archive", leading.name);
                false
            }
        }
    }

    /// Has the copies this server keeps looked at from here on, those
    /// it kept before it last stopped among them: their primaries may
    /// be gone, and nobody then sends them anything.
    pub fn watch(self: &Arc<Self>, state: &Arc<State>, main: tokio::runtime::Handle) {
        let _ = self.watched.set((Arc::downgrade(state), main));
        if let Ok(kept) = std::fs::read_dir(&self.dir) {
            let mut copies = self.copies.lock().unwrap();
            for entry in kept.flatten() {
                if let Some(name) = entry.file_name().to_str() {
                    copies.entry(name.to_string()).or_insert_with(|| load(&entry.path(), self.lead_after));
                }
            }
        }
        self.watch_if_any();
    }

    /// Whether this server keeps the log of any database.
    fn keeps_any(&self) -> bool {
        self.copies.lock().unwrap().values().any(|copy| !copy.history.is_empty())
    }

    /// Looks, now and then, at the copies this server keeps, for as
    /// long as it keeps any: one whose primary has not been heard from
    /// for long enough is asked for. A server that keeps none has
    /// nothing that wakes for it.
    fn watch_if_any(self: &Arc<Self>) {
        let Some((state, main)) = self.watched.get().cloned() else { return };
        if !self.keeps_any() || self.watching.swap(true, Ordering::AcqRel) {
            return;
        }
        let following = self.clone();
        self.runtime().spawn(async move {
            let mut tried: HashMap<String, Instant> = HashMap::new();
            loop {
                tokio::time::sleep(Duration::from_millis(250)).await;
                let Some(state) = state.upgrade() else { return };
                if !following.keeps_any() {
                    // None kept any more: this ends, and is begun again
                    // with the next. One noted between the look and
                    // the saying so is seen by the look after it.
                    following.watching.store(false, Ordering::Release);
                    if !following.keeps_any() || following.watching.swap(true, Ordering::AcqRel) {
                        return;
                    }
                }
                let waited = Instant::now();
                let silent: Vec<String> = {
                    let copies = following.copies.lock().unwrap();
                    // Kept waiting by a write to a copy here: the disk
                    // held this server up, and what its primaries sent
                    // meanwhile is still to be taken. Looked at again
                    // in a while.
                    if waited.elapsed() > following.lead_after / 8 {
                        continue;
                    }
                    copies.iter().filter(|(name, copy)| !copy.history.is_empty() && copy.heard.elapsed() > following.lead_after + jitter(name, following.lead_after / 2)).map(|(name, _)| name.clone()).collect()
                };
                for name in silent {
                    // Not again at once after a try that came to nothing.
                    if tried.get(&name).is_some_and(|at| at.elapsed() < following.lead_after / 2 + jitter(&name, following.lead_after)) {
                        continue;
                    }
                    tried.insert(name.clone(), Instant::now());
                    match following.take_over(&state, &name, &main).await {
                        Ok(true) => eprintln!("database: cluster: the server that had {name:?} was not heard from, and this one has taken it over with every commit that was answered"),
                        Ok(false) => {}
                        Err(e) => eprintln!("database: cluster: {name:?} could not be taken over yet: {}", e.message),
                    }
                }
            }
        });
    }

    /// Asks the other copies of a database's log to let this server
    /// have the database, and takes it up if enough of them do.
    async fn take_over(self: &Arc<Self>, state: &Arc<State>, name: &str, main: &tokio::runtime::Handle) -> DbResult<bool> {
        let Some(cluster) = &state.cluster else { return Ok(false) };
        let (catalog, wanted) = (cluster.catalog.clone(), name.to_string());
        let record = tokio::task::spawn_blocking(move || catalog.read(&wanted)).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?.map_err(io)?;
        let Some(record) = record else {
            // Dropped: nothing to keep a copy of.
            self.forget(name);
            return Ok(false);
        };
        let me = cluster.node.clone();
        if record.dropped || record.node == me || !record.followers.contains(&me) {
            if record.node != me {
                // No copy of this server's to keep any more.
                self.forget(name);
            }
            return Ok(false);
        }
        if record.node.is_empty() {
            // Let go of in good order: whoever is asked for it has it.
            return Ok(false);
        }
        let dir = self.copy_dir(name);
        let (term, mine, holds) = {
            let mut copies = self.copies.lock().unwrap();
            let Some(copy) = copies.get_mut(name) else { return Ok(false) };
            // Heard from meanwhile.
            if copy.heard.elapsed() < self.lead_after {
                return Ok(false);
            }
            copy.promised = copy.promised.max(record.term) + 1;
            save(&dir, copy).map_err(io)?;
            let holds = copy.history == record.history;
            (copy.promised, if holds { end_of(&dir) } else { (0, 0) }, holds)
        };
        // The others that keep it: the server that has it, and the
        // other follower.
        let others: Vec<String> = std::iter::once(record.node.clone()).chain(record.followers.iter().filter(|node| **node != me).cloned()).collect();
        let mut promised = Vec::new();
        for node in &others {
            match self.ask(state, node, name, term, &record.history, Follow::Promise).await {
                // Of a server that holds this history's log, however
                // little of it: one that holds none of it says nothing
                // about where it ends.
                Ok(position) if position.promised == term && position.history == record.history => promised.push((node.clone(), (position.generation, position.offset))),
                // A server that is taking the database up: the record
                // gives it the database, or is about to. It is there,
                // and nothing is taken from it, whatever the others
                // would promise.
                Err(e) if e.code == ErrorCode::Unavailable => return Ok(false),
                _ => {}
            }
        }
        // With its own, more than half of the copies there are; or its
        // own alone, of the history the record names, where an operator
        // has said so of this very record (`database last-copy`): the
        // others are lost, and what this copy lacks of what they held
        // is lost with them.
        let majority = (promised.len() + 1) * 2 > others.len() + 1;
        let alone = !majority && holds && record.alone();
        if !majority && !alone {
            return Ok(false);
        }
        // What the most advanced of them holds beyond this copy.
        if let Some((node, end)) = promised.iter().max_by_key(|(_, end)| *end).filter(|(_, end)| *end > mine) {
            self.fetch(state, node, name, term, &record.history, &dir, mine, *end).await?;
        }
        // The database's next record: this server's, in this term. Made
        // by one server only: another that would take it over finds it,
        // and is told by this server that it is taking the database up
        // from before the record is written until it is taken up.
        let _arriving = crate::cluster::Cluster::arrive(state, name);
        // Those that kept it, which hold its log, to keep the next
        // history's; taken up alone, those that answered and others in
        // place of the lost ones.
        let followers: Vec<String> = match alone {
            false => others.clone(),
            true => {
                let answered: Vec<String> = promised.iter().map(|(node, _)| node.clone()).collect();
                self.choose(state, &answered, &others, others.len()).await?.0
            }
        };
        if alone {
            eprintln!("database: cluster: {name:?} is taken up from the copy of its log on this server alone, as an operator said: a commit the lost copies held and this one did not is lost");
        }
        let claim = Record { epoch: record.epoch + 1, node: me.clone(), loaded: false, term, followers, ..record.clone() };
        let (catalog, wanted, claimed) = (cluster.catalog.clone(), name.to_string(), claim.clone());
        let won = tokio::task::spawn_blocking(move || catalog.swap(&wanted, record.epoch, &claimed)).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))?.map_err(io)?;
        if !won {
            return Ok(false);
        }
        // Taken up as any database the record gives this server is:
        // from the archive's pages, and the copy of the log kept here.
        let (state, wanted) = (state.clone(), name.to_string());
        main.spawn(async move { crate::cluster::attach(&state, &wanted, false, false).await }).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))??;
        Ok(true)
    }

    /// Copies to this server's copy of a log what another holds of it
    /// from `from` up to `to`.
    #[allow(clippy::too_many_arguments)]
    async fn fetch(&self, state: &Arc<State>, node: &str, name: &str, term: u64, history: &str, dir: &Path, from: (u64, u64), to: (u64, u64)) -> DbResult<()> {
        use std::os::unix::fs::FileExt;
        std::fs::create_dir_all(dir).map_err(io)?;
        let (mut generation, mut offset) = if from == (0, 0) { (to.0, 0) } else { from };
        // A copy that holds nothing of this history begins with the
        // files the other has: asked for from the first it may have.
        if from == (0, 0) {
            generation = to.0;
            while generation > 1 && self.bytes(state, node, name, term, history, generation - 1, 0, 1).await.is_ok_and(|bytes| !bytes.is_empty()) {
                generation -= 1;
            }
            {
                let mut copies = self.copies.lock().unwrap();
                if let Some(copy) = copies.get_mut(name) {
                    for old in files(dir) {
                        std::fs::remove_file(log_file(dir, old)).map_err(io)?;
                    }
                    copy.history = history.to_string();
                    save(dir, copy).map_err(io)?;
                }
            }
        }
        while (generation, offset) < to {
            let bytes = self.bytes(state, node, name, term, history, generation, offset, AT_A_TIME as u32).await?;
            if bytes.is_empty() {
                if generation >= to.0 {
                    break;
                }
                (generation, offset) = (generation + 1, 0);
                continue;
            }
            let file = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(log_file(dir, generation)).map_err(io)?;
            file.write_all_at(&bytes, offset).map_err(io)?;
            file.sync_data().map_err(io)?;
            offset += bytes.len() as u64;
        }
        std::fs::File::open(dir).and_then(|dir| dir.sync_all()).map_err(io)
    }

    #[allow(clippy::too_many_arguments)]
    async fn bytes(&self, state: &Arc<State>, node: &str, name: &str, term: u64, history: &str, generation: u64, offset: u64, most: u32) -> DbResult<Vec<u8>> {
        let request = Request::Shard(Shard::Follow { name: name.to_string(), term, history: history.to_string(), ask: Follow::Fetch { generation, offset, most } });
        match self.node(state, node)?.answers(request, 1).await?.pop() {
            Some(Response::Chunk(bytes)) => Ok(bytes),
            other => Err(DbError::new(ErrorCode::Internal, format!("a server answered {other:?} where part of a log was asked for"))),
        }
    }
}

impl Drop for Following {
    fn drop(&mut self) {
        // Its threads are not waited for: one may be the thread this
        // is dropped on, and what they were sending is asked for again
        // by whoever leads next.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// A wait of its own for each database, so that two servers that keep
/// the same copy do not ask at the same moment again and again.
fn jitter(name: &str, most: Duration) -> Duration {
    let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ u64::from(std::process::id());
    for byte in name.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    most.mul_f64((hash >> 40) as f64 / (1u64 << 24) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leading(followers: usize) -> Arc<Leading> {
        Arc::new(Leading {
            name: "shop--0".into(),
            history: "h".into(),
            term: AtomicU64::new(1),
            began: (1, 0),
            heard: Mutex::new(Instant::now()),
            sent: Mutex::new(Sent::new((1, 0), (0..followers).map(|n| format!("node-{n}")).collect())),
            acked: Condvar::new(),
            more: tokio::sync::Notify::new(),
            deposed: AtomicBool::new(false),
            handed: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            promised: AtomicU64::new(0),
            replacing: AtomicBool::new(false),
        })
    }

    /// Whether `keep` has answered within a moment.
    fn answered(leading: &Arc<Leading>, generation: u64, offset: u64) -> (std::sync::mpsc::Receiver<std::io::Result<()>>, bool) {
        let (tell, told) = std::sync::mpsc::channel();
        let kept = leading.clone();
        std::thread::spawn(move || tell.send(kept.keep(generation, offset)));
        std::thread::sleep(Duration::from_millis(150));
        let done = told.try_recv();
        let (again, there) = std::sync::mpsc::channel();
        if let Ok(outcome) = done {
            again.send(outcome).unwrap();
            return (there, true);
        }
        (told, false)
    }

    fn ack(leading: &Arc<Leading>, follower: usize, at: (u64, u64)) {
        leading.sent.lock().unwrap().acked.insert(format!("node-{follower}"), at);
        leading.acked.notify_all();
    }

    // R-O24: a commit is answered once its record is on this server's
    // disk and on one of the two others, and not before.
    #[test]
    fn a_commit_waits_for_one_of_the_two_other_copies() {
        let two = leading(2);
        let (told, done) = answered(&two, 1, 100);
        assert!(!done, "no copy has it");
        ack(&two, 1, (1, 60));
        assert!(told.recv_timeout(Duration::from_millis(150)).is_err(), "a copy has some of it");
        ack(&two, 1, (1, 100));
        told.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        // The next file's records wait for the next file's.
        let (told, done) = answered(&two, 2, 16);
        assert!(!done);
        ack(&two, 0, (2, 16));
        told.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert_eq!(two.sent.lock().unwrap().ends.get(&1), Some(&100), "where the file before ended is kept for the copy that lacks it");
        // With one other copy, that one; with none, nobody.
        let one = leading(1);
        assert!(!answered(&one, 1, 10).1);
        let alone = leading(0);
        assert!(answered(&alone, 1, 10).1);
    }

    // R-O30. While a follower is replaced, a commit waits for one of the
    // two followers the record names and one of the two it is to name:
    // whichever names them when a server would take the database over,
    // a majority of its copies has the commit. With both followers lost,
    // only the new ones, once the record names them.
    #[test]
    fn while_a_follower_is_replaced_a_commit_waits_for_a_majority_of_both() {
        let two = leading(2);
        two.sent.lock().unwrap().joining = Some(vec!["node-0".into(), "node-9".into()]);
        let (told, done) = answered(&two, 1, 100);
        assert!(!done);
        // The one being replaced has it, and the new one does not: a
        // majority of the copies the record names, not of those it is to.
        ack(&two, 1, (1, 100));
        assert!(told.recv_timeout(Duration::from_millis(150)).is_err(), "only the follower that goes has it");
        two.sent.lock().unwrap().acked.insert("node-9".into(), (1, 100));
        two.acked.notify_all();
        told.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        // The one that stays has it: one of each.
        let (told, done) = answered(&two, 1, 200);
        assert!(!done);
        ack(&two, 0, (1, 200));
        told.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        // Both followers lost: nothing is answered until the record
        // names the new ones.
        let lost = leading(2);
        lost.sent.lock().unwrap().joining = Some(vec!["node-8".into(), "node-9".into()]);
        lost.sent.lock().unwrap().acked.insert("node-9".into(), (1, 100));
        assert!(!answered(&lost, 1, 100).1);
        {
            let mut sent = lost.sent.lock().unwrap();
            sent.followers = sent.joining.take().unwrap();
        }
        lost.acked.notify_all();
        assert!(answered(&lost, 1, 100).1);
        assert!(!lost.sent.lock().unwrap().sends_to("node-0") && lost.sent.lock().unwrap().sends_to("node-8"));
    }

    // A primary that has promised its own term to a server that would
    // take the database over commits nothing until it leads in a later
    // term; one that finds the database another's commits no more.
    #[test]
    fn a_primary_that_gave_its_term_away_commits_nothing_in_it() {
        let two = leading(2);
        ack(&two, 0, (1, 100));
        two.promised.store(5, Ordering::Relaxed);
        let (told, done) = answered(&two, 1, 100);
        assert!(!done, "a copy has it, and the term is not this server's any more");
        two.term.store(6, Ordering::Relaxed);
        two.acked.notify_all();
        told.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let (told, done) = answered(&two, 1, 200);
        assert!(!done);
        two.deposed.store(true, Ordering::Relaxed);
        two.acked.notify_all();
        assert!(told.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
    }

    // docs/PROTOCOL.md, "Copies of a log": where a copy stands, as it
    // is answered.
    #[test]
    fn where_a_copy_stands_is_the_bytes_the_specification_gives() {
        let position = Position { promised: 3, history: "h".into(), generation: 7, offset: 4099 };
        assert_eq!(position.encode(), [0x03, 0x01, b'h', 0x07, 0x83, 0x20]);
        assert_eq!(Position::decode(&position.encode()).unwrap(), position);
        assert!(Position::decode(&[0x03, 0x01, b'h', 0x07]).is_err());
    }

    // A primary that a follower still answers gives no server its
    // word to take the database over; one that hears from none does,
    // and for a later term only.
    #[test]
    fn a_primary_that_is_heard_from_promises_nothing() {
        let two = leading(2);
        assert!(!two.promises(5, Duration::from_millis(100)), "a follower answered it just now");
        assert_eq!(two.promised.load(Ordering::Relaxed), 0);
        *two.heard.lock().unwrap() = Instant::now() - Duration::from_millis(300);
        assert!(!two.promises(1, Duration::from_millis(100)), "its own term");
        assert!(two.promises(5, Duration::from_millis(100)));
        assert_eq!(two.promised.load(Ordering::Relaxed), 5);
    }

    fn position(response: DbResult<Response>) -> Position {
        match response.unwrap() {
            Response::Chunk(bytes) => Position::decode(&bytes).unwrap(),
            other => panic!("{other:?}"),
        }
    }

    // What a copy keeps: the bytes it is sent, where they belong, of
    // one history, from a primary of no earlier term than it promised.
    // A server that has a database began to send its log at the file
    // it was writing then. A file from before, which it still has,
    // it gives whole to a server that asks for it to take the
    // database's log up from its beginning.
    #[test]
    fn a_primary_gives_a_log_file_from_before_it_began_to_send() {
        use database_engine::engine::{Engine, EngineOptions};
        use database_protocol::query::Insert;
        use database_protocol::message::Ddl;
        use database_protocol::schema::{ColumnDef, TableDef};
        use database_protocol::value::Type;
        let dir = std::env::temp_dir().join(format!("database-follow-fetch-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Engine::open(&dir, EngineOptions::default()).unwrap();
        let db = engine.create_database("shop").unwrap();
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        txn.ddl(&Ddl::CreateTable { def: TableDef::new("items").column(ColumnDef::new("id", Type::Int)).primary_key(["id"]), if_not_exists: false }, None).unwrap();
        txn.insert(&Insert::into("items").set("id", 1), None).unwrap();
        txn.commit().unwrap();
        // The file it wrote those to, as it is when the next is begun
        // and the server starts again with both.
        let (generation, end) = db.log_kept();
        let path = wal::wal_path(&dir, "shop", generation);
        let file = std::fs::read(&path).unwrap();
        assert!(end > wal::FIRST_RECORD && file.len() as u64 >= end);
        db.checkpoint().unwrap();
        let newest = db.log_kept();
        assert!(newest.0 > generation);
        std::fs::write(&path, &file).unwrap();
        let history = database_engine::archive::history_name("shop", &db.store().meta().uuid);
        let access = crate::access::Access::load(Path::new("/a-directory-that-is-not-there")).unwrap();
        let state = Arc::new(State::of(engine, access, crate::ServerConfig::new(&dir, "")));
        let following = Following::new(&dir, Duration::from_millis(200), Duration::from_secs(30)).unwrap();
        let mut led = Arc::try_unwrap(leading(2)).ok().unwrap();
        (led.name, led.history) = ("shop".into(), history.clone());
        led.sent.lock().unwrap().wanted = newest;
        let led = Arc::new(led);
        let fetched = |generation: u64, offset: u64| following.answer_as_primary(&state, &led, 1, &history, Follow::Fetch { generation, offset, most: u32::MAX }).unwrap();
        assert_eq!(fetched(generation, 0), Response::Chunk(file[..end as usize].to_vec()));
        assert_eq!(fetched(generation, end - 5), Response::Chunk(file[end as usize - 5..end as usize].to_vec()));
        // And of the file it writes, as far as it has written.
        let Response::Chunk(now) = fetched(newest.0, 0) else { panic!("part of a log") };
        assert_eq!(now.len() as u64, newest.1);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copy_keeps_what_its_primary_sends_and_no_other() {
        let dir = std::env::temp_dir().join(format!("database-follow-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&dir);
        let following = Following::new(&dir, Duration::from_millis(200), Duration::from_secs(30)).unwrap();
        let append = |term: u64, history: &str, generation: u64, offset: u64, bytes: &[u8]| position(following.answer_as_copy("shop--0", term, history, Follow::Append { generation, offset, bytes: bytes.to_vec() }));
        let at = |position: &Position| (position.promised, position.history.clone(), position.generation, position.offset);
        assert_eq!(at(&append(1, "h", 3, 0, b"abcd")), (1, "h".into(), 3, 4));
        assert_eq!(at(&append(1, "h", 3, 4, b"ef")), (1, "h".into(), 3, 6));
        // Not where its file ends: it says where that is, and keeps
        // what it has.
        assert_eq!(at(&append(1, "h", 3, 9, b"zz")), (1, "h".into(), 3, 6));
        assert_eq!(at(&append(1, "h", 3, 2, b"zz")), (1, "h".into(), 3, 6));
        assert_eq!(at(&append(1, "h", 4, 0, b"0123")), (1, "h".into(), 4, 4));
        assert_eq!(following.copy_of("shop--0", "h"), Some(dir.join("followed").join("shop--0")));
        assert_eq!(following.copy_of("shop--0", "another"), None);
        let fetched = following.answer_as_copy("shop--0", 9, "h", Follow::Fetch { generation: 3, offset: 2, most: 3 }).unwrap();
        assert_eq!(fetched, Response::Chunk(b"cde".to_vec()));
        // While its primary is heard from, it promises nothing.
        assert_eq!(position(following.answer_as_copy("shop--0", 2, "h", Follow::Promise)).promised, 1);
        std::thread::sleep(Duration::from_millis(150));
        // Nor for a history whose log it does not hold: it says which
        // it holds, and its promise would say nothing of the other.
        assert_eq!(at(&position(following.answer_as_copy("shop--0", 9, "another", Follow::Promise))), (1, "h".into(), 4, 4));
        assert_eq!(at(&position(following.answer_as_copy("shop--0", 2, "h", Follow::Promise))), (2, "h".into(), 4, 4));
        // The primary of the term before is told of the promise, and
        // given nothing; one of the term, or a later, is taken from,
        // and is heard from again by that.
        assert_eq!(at(&append(2, "h", 4, 4, b"")), (2, "h".into(), 4, 4));
        assert_eq!(position(following.answer_as_copy("shop--0", 3, "h", Follow::Promise)).promised, 2, "its primary was heard from just now");
        assert_eq!(at(&append(1, "h", 4, 4, b"lost")), (2, "h".into(), 4, 4));
        assert_eq!(std::fs::read(dir.join("followed/shop--0/wal-4")).unwrap(), b"0123");
        assert_eq!(at(&append(2, "h", 4, 4, b"kept")), (2, "h".into(), 4, 8));
        // What is promised and held is there after a stop.
        drop(following);
        let following = Following::new(&dir, Duration::from_millis(200), Duration::from_secs(30)).unwrap();
        assert_eq!(at(&position(following.answer_as_copy("shop--0", 2, "h", Follow::Lead))), (2, "h".into(), 4, 8));
        // Files that are needed no more go; another history's log
        // begins with nothing of this one's.
        following.answer_as_copy("shop--0", 2, "h", Follow::Forget { generation: 4 }).unwrap();
        assert!(!dir.join("followed/shop--0/wal-3").exists() && dir.join("followed/shop--0/wal-4").exists());
        assert_eq!(at(&position(following.answer_as_copy("shop--0", 3, "next", Follow::Lead))), (3, "next".into(), 0, 0));
        assert!(!dir.join("followed/shop--0/wal-4").exists());
        // A file sent from its beginning replaces it and what follows.
        following.answer_as_copy("shop--0", 3, "next", Follow::Append { generation: 7, offset: 0, bytes: b"seven".to_vec() }).unwrap();
        following.answer_as_copy("shop--0", 3, "next", Follow::Append { generation: 8, offset: 0, bytes: b"eight".to_vec() }).unwrap();
        assert_eq!(at(&position(following.answer_as_copy("shop--0", 3, "next", Follow::Append { generation: 7, offset: 0, bytes: b"7".to_vec() }))), (3, "next".into(), 7, 1));
        following.forget("shop--0");
        assert!(!dir.join("followed/shop--0").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}


