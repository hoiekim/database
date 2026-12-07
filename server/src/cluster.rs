//! A server that is one of several: where each database is, and how one
//! comes to a server and leaves it.
//!
//! The servers of a cluster share one archive (`DATABASE_ARCHIVE`, on
//! storage all of them mount) and a directory beside it, the **catalog**
//! (`DATABASE_CLUSTER`). A database's files are on one server at a time,
//! or on none: all of it is then in the archive, and the first server
//! asked for it restores it from there. So a database that nobody uses
//! costs no server anything, and any server can take any database.
//!
//! ```text
//! <cluster>/db/<name>/<epoch>     where the database is, as of that epoch
//! <cluster>/nodes/<node>          a server that takes databases
//! ```
//!
//! **A record is replaced, never changed.** Each state of a database is
//! a file named by a number one higher than the last, and a file comes
//! to be by a hard link from a finished one: the file system refuses the
//! link if the name exists. So of two servers that would both take a
//! database, or two routers that would send it to different servers, one
//! makes the next record and the other finds it made, reads it, and does
//! as it says. Nothing is locked and nothing expires: a server that dies
//! in the middle of anything leaves a record that says what it was
//! doing, which it finishes or undoes when it is back.
//!
//! What this asks of the shared storage: that a hard link to an existing
//! name fails, and that a file is seen by whoever lists the directory
//! after it was made. A POSIX file system on the network does both (NFS
//! from version 3, CephFS). An object store mounted as a file system
//! does neither.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use database_protocol::error::{DbError, DbResult, ErrorCode};
use database_protocol::message::Moment;

use crate::{ClusterConfig, State};

/// Where a database is, as of one epoch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    /// The number of this record: one more than the record it replaced.
    pub epoch: u64,
    /// The server the database is given to, as others reach it
    /// (`DATABASE_NODE`). Empty: no server has it, and all of it is in
    /// the archive.
    pub node: String,
    /// Whether that server has restored it and may have committed to
    /// it. While it has not, the database can be given to another
    /// server and nothing is lost by it.
    pub loaded: bool,
    /// The history in the archive that holds the database: all of it,
    /// when no server has it, and all but the last moments when one has.
    pub history: String,
    /// The database's password, as `ACCESS` keeps it.
    pub note: Vec<u8>,
    /// The database was dropped: the name is free.
    pub dropped: bool,
    /// The roles of the database and what each one's password is known
    /// by, as the database's own files keep them, when no server has it:
    /// so that a connection as a role is held to its password before
    /// anything is read from the archive.
    pub roles: Vec<(String, Vec<u8>)>,
    /// The server that had it last and kept its file, when no server
    /// has it: that one has it back at once, and is asked first.
    pub last: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    text.len().is_multiple_of(2).then(|| (0..text.len()).step_by(2).map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok()).collect::<Option<Vec<u8>>>()).flatten()
}

impl Record {
    fn text(&self) -> String {
        let mut text = format!("node {}\nloaded {}\nhistory {}\nnote {}\ndropped {}\nlast {}\n", self.node, self.loaded as u8, self.history, hex(&self.note), self.dropped as u8, self.last);
        for (role, secret) in &self.roles {
            text.push_str(&format!("role {role} {}\n", hex(secret)));
        }
        text
    }

    fn parse(epoch: u64, text: &str) -> Option<Record> {
        let mut record = Record { epoch, ..Record::default() };
        let mut seen = 0;
        for line in text.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            match key {
                "node" => record.node = value.to_string(),
                "loaded" => record.loaded = value == "1",
                "history" => record.history = value.to_string(),
                "note" => record.note = unhex(value)?,
                "dropped" => record.dropped = value == "1",
                "last" => {
                    record.last = value.to_string();
                    continue;
                }
                "role" => {
                    let (role, secret) = value.split_once(' ')?;
                    record.roles.push((role.to_string(), unhex(secret)?));
                    continue;
                }
                // What a later build wrote, and this one does not need.
                _ => continue,
            }
            seen += 1;
        }
        (seen == 5).then_some(record)
    }
}

/// The directory a cluster's servers and routers share.
#[derive(Clone, Debug)]
pub struct Catalog {
    dir: PathBuf,
}

static TEMPORARIES: AtomicU64 = AtomicU64::new(0);

/// How many records of a database stay behind its newest. One would do
/// for reading. The rest are what makes the hard link a decision: a
/// server that read a record and then took its time (restoring a large
/// database, say) must find the next name taken if anyone decided
/// meanwhile, and it does for as long as that record is still there.
/// Beyond that many decisions behind, its link succeeds on a name that
/// was freed, and is undone for the record before it being gone.
const KEPT: u64 = 64;

fn file_name_of(node: &str) -> String {
    node.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect()
}

impl Catalog {
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Catalog> {
        let dir = dir.into();
        std::fs::create_dir_all(dir.join("db"))?;
        std::fs::create_dir_all(dir.join("nodes"))?;
        Ok(Catalog { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn of(&self, name: &str) -> PathBuf {
        self.dir.join("db").join(name)
    }

    /// The newest record of a database, whatever it says: also that the
    /// database was dropped. `None` if the name was never used.
    pub fn newest(&self, name: &str) -> io::Result<Option<Record>> {
        // A name that could not be a database's is no path to look at.
        if database_engine::engine::check_database_name(name).is_err() {
            return Ok(None);
        }
        // Read again if the newest record went between the listing and
        // the read: it is removed only once two newer ones exist.
        for _ in 0..8 {
            let entries = match std::fs::read_dir(self.of(name)) {
                Ok(entries) => entries,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e),
            };
            let Some(epoch) = entries.flatten().filter_map(|entry| entry.file_name().to_str()?.parse::<u64>().ok()).max() else { return Ok(None) };
            match std::fs::read_to_string(self.of(name).join(epoch.to_string())) {
                Ok(text) => return Record::parse(epoch, &text).map(Some).ok_or_else(|| io::Error::other(format!("the cluster's record {epoch} of {name:?} cannot be read"))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other(format!("the cluster's records of {name:?} change faster than they can be read")))
    }

    /// Where a database is, if it exists.
    pub fn read(&self, name: &str) -> io::Result<Option<Record>> {
        Ok(self.newest(name)?.filter(|record| !record.dropped))
    }

    /// Makes `to` the record after the one numbered `after` (0: the
    /// first of that name). False, with nothing changed, if a record
    /// after that one exists already: somebody else decided first.
    pub fn swap(&self, name: &str, after: u64, to: &Record) -> io::Result<bool> {
        let dir = self.of(name);
        std::fs::create_dir_all(&dir)?;
        let temporary = dir.join(format!(".new-{}-{}", std::process::id(), TEMPORARIES.fetch_add(1, Ordering::Relaxed)));
        let written = (|| {
            let mut file = std::fs::File::create(&temporary)?;
            file.write_all(to.text().as_bytes())?;
            file.sync_all()
        })();
        // The link is the decision: it is made whole or not at all, and
        // not at all if the name is taken.
        let linked = written.and_then(|()| std::fs::hard_link(&temporary, dir.join((after + 1).to_string())));
        let _ = std::fs::remove_file(&temporary);
        match linked {
            Ok(()) => {
                // A name is also free when its record was removed for its
                // age, and whoever links such a name has decided nothing:
                // the cluster is many records on. A record goes only when
                // one `KEPT` after it is there, and the newest never goes:
                // so the newest record tells the two apart, whatever was
                // read before, also that the name had no record at all.
                if self.epochs(&dir).into_iter().max().is_some_and(|newest| newest >= after + 1 + KEPT) {
                    let _ = std::fs::remove_file(dir.join((after + 1).to_string()));
                    return Ok(false);
                }
                let _ = std::fs::File::open(&dir).and_then(|dir| dir.sync_all());
                self.prune(&dir, after + 1);
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The numbers of the records there are of a database.
    fn epochs(&self, dir: &Path) -> Vec<u64> {
        let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
        entries.flatten().filter_map(|entry| entry.file_name().to_str()?.parse::<u64>().ok()).collect()
    }

    /// Removes the records of a database that are `KEPT` or more behind
    /// its `newest`. `swap` rests on that, and on the newest never going.
    fn prune(&self, dir: &Path, newest: u64) {
        let Some(until) = newest.checked_sub(KEPT) else { return };
        for epoch in self.epochs(dir).into_iter().filter(|epoch| *epoch <= until) {
            let _ = std::fs::remove_file(dir.join(epoch.to_string()));
        }
    }

    /// Every database of the cluster, with where it is.
    pub fn all(&self) -> io::Result<Vec<(String, Record)>> {
        let mut all = Vec::new();
        for entry in std::fs::read_dir(self.dir.join("db"))?.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
            if let Some(record) = self.read(&name)? {
                all.push((name, record));
            }
        }
        all.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(all)
    }

    /// Says that a server takes databases, by the address it is reached at.
    pub fn register(&self, node: &str) -> io::Result<()> {
        std::fs::write(self.dir.join("nodes").join(file_name_of(node)), node)
    }

    pub fn unregister(&self, node: &str) {
        let _ = std::fs::remove_file(self.dir.join("nodes").join(file_name_of(node)));
    }

    /// The servers that take databases, in no order that means anything.
    pub fn nodes(&self) -> io::Result<Vec<String>> {
        let mut nodes = Vec::new();
        for entry in std::fs::read_dir(self.dir.join("nodes"))?.flatten() {
            if let Ok(node) = std::fs::read_to_string(entry.path()) {
                if !node.is_empty() {
                    nodes.push(node);
                }
            }
        }
        nodes.sort();
        Ok(nodes)
    }
}

/// This server's part in a cluster.
pub(crate) struct Cluster {
    pub catalog: Catalog,
    pub node: String,
    idle: Duration,
    warm: u64,
    /// One attach or detach of a database at a time.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The use made of each database this server has.
    uses: Mutex<HashMap<String, Arc<Activity>>>,
    stopping: AtomicBool,
}

fn io_error(e: io::Error) -> DbError {
    DbError::new(ErrorCode::Io, format!("the cluster's catalog: {e}"))
}

fn elsewhere(name: &str, node: &str) -> DbError {
    DbError::new(ErrorCode::Unavailable, format!("database {name:?} is at another server of the cluster ({node}); reconnect"))
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> DbResult<T> {
    tokio::task::spawn_blocking(work).await.map_err(|e| DbError::new(ErrorCode::Internal, e.to_string()))
}

/// What is known of the use of a database this server has: how many
/// requests it has had, and a word to its connections when it goes.
pub(crate) struct Activity {
    pub requests: AtomicU64,
    /// Requests being answered now. A database is not let go for being
    /// idle while one is (a dump may take longer than a database may
    /// sit idle), and its file is not kept if one still reads it.
    pub busy: AtomicU64,
    gone: tokio::sync::watch::Sender<bool>,
}

impl Activity {
    /// Told when the database has gone from this server: a connection
    /// that waits for its next request closes then, so that its client
    /// connects again, to wherever the database wakes.
    pub fn gone(&self) -> tokio::sync::watch::Receiver<bool> {
        self.gone.subscribe()
    }
}

/// The turn to attach or detach one database, given up when dropped.
struct Turn<'a> {
    cluster: &'a Cluster,
    name: String,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
    held: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        drop(self.held.take());
        let Some(lock) = self.lock.take() else { return };
        // Whoever waits for this turn took its lock from the map, under
        // the map's own lock: with none but the map's and this one, the
        // name is nobody's business, and its entry goes.
        let mut turns = self.cluster.turns.lock().unwrap();
        if Arc::strong_count(&lock) == 2 {
            turns.remove(&self.name);
        }
    }
}

impl Cluster {
    pub fn open(config: &ClusterConfig) -> io::Result<Cluster> {
        Ok(Cluster { catalog: Catalog::open(&config.dir)?, node: config.node.clone(), idle: config.idle, warm: config.warm, turns: Mutex::new(HashMap::new()), uses: Mutex::new(HashMap::new()), stopping: AtomicBool::new(false) })
    }

    /// Waits for the turn to attach or detach `name`. An entry is kept
    /// for a name only while somebody has its turn or waits for it.
    async fn turn(&self, name: &str) -> Turn<'_> {
        let lock = self.turns.lock().unwrap().entry(name.to_string()).or_default().clone();
        let held = lock.clone().lock_owned().await;
        Turn { cluster: self, name: name.to_string(), lock: Some(lock), held: Some(held) }
    }

    /// Notes a use of a database this server has, and returns what
    /// counts them. The first use of one sets a watch on it: every
    /// `idle`, whoever watches looks whether a request has come since,
    /// and lets the database go if none has. An idle database is so
    /// looked at once, and a database that is not here not at all.
    pub fn activity(&self, state: &Arc<State>, name: &str) -> Arc<Activity> {
        let mut uses = self.uses.lock().unwrap();
        if let Some(activity) = uses.get(name) {
            activity.requests.fetch_add(1, Ordering::Relaxed);
            return activity.clone();
        }
        let activity = Arc::new(Activity { requests: AtomicU64::new(1), busy: AtomicU64::new(0), gone: tokio::sync::watch::channel(false).0 });
        uses.insert(name.to_string(), activity.clone());
        drop(uses);
        if !self.idle.is_zero() {
            let (state, name, idle, watched) = (Arc::downgrade(state), name.to_string(), self.idle, activity.clone());
            tokio::spawn(async move {
                loop {
                    let seen = watched.requests.load(Ordering::Relaxed);
                    tokio::time::sleep(idle).await;
                    let Some(state) = state.upgrade() else { return };
                    let Some(cluster) = &state.cluster else { return };
                    // Gone meanwhile, and perhaps back under another watch.
                    if cluster.stopping.load(Ordering::Relaxed) || !cluster.uses.lock().unwrap().get(&name).is_some_and(|now| Arc::ptr_eq(now, &watched)) {
                        return;
                    }
                    if watched.requests.load(Ordering::Relaxed) != seen || watched.busy.load(Ordering::Relaxed) > 0 {
                        continue;
                    }
                    match detach(&state, &name).await {
                        Ok(()) => return,
                        // Not here any more, and nobody said so to this
                        // watch: what it watched is forgotten, so that
                        // the database is watched anew if it comes back.
                        Err(e) if e.code == ErrorCode::NotFound => {
                            let mut uses = cluster.uses.lock().unwrap();
                            if uses.get(&name).is_some_and(|now| Arc::ptr_eq(now, &watched)) {
                                uses.remove(&name);
                            }
                            return;
                        }
                        // It stays, and is looked at again.
                        Err(e) => eprintln!("database: cluster: {name:?} was idle and could not be let go: {}", e.message),
                    }
                }
            });
        }
        activity
    }

    /// A database has gone from this server: its connections are told.
    fn gone(&self, name: &str) {
        if let Some(activity) = self.uses.lock().unwrap().remove(name) {
            activity.gone.send_replace(true);
        }
    }
}

/// Before a greeting is answered: has the database it names here, if it
/// is this server's to have. `password` is checked against the
/// cluster's record before anything is restored, so that a database is
/// not woken by whoever does not hold its password: the database's own,
/// or a role's, which the record holds as the database does.
pub(crate) async fn admit(state: &Arc<State>, database: &str, password: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    let (name, role) = match database.split_once(database_protocol::message::ROLE_SEPARATOR) {
        Some((name, role)) => (name, Some(role)),
        None => (database, None),
    };
    // A name that could be no database's, or the name of one that is
    // here: the greeting is answered as on any server. Nothing is kept
    // or waited for on the word of a peer that has proved nothing.
    if name.is_empty() || database_engine::engine::check_database_name(name).is_err() || state.engine.database(name).is_ok() {
        return Ok(());
    }
    let (catalog, known) = (cluster.catalog.clone(), name.to_string());
    let Some(record) = blocking(move || catalog.read(&known)).await?.map_err(io_error)? else { return Ok(()) };
    // Before a turn is taken, a record written or anything read from
    // the archive: the password, against what the record holds of it.
    let admin = crate::access::same(&crate::access::sha256(password.as_bytes()), &crate::access::sha256(state.config.admin_password.as_bytes()));
    let proved = match role {
        None => crate::access::matches(Some(&record.note), password),
        Some(role) => crate::access::matches(record.roles.iter().find(|(name, _)| name == role).map(|(_, secret)| secret.as_slice()), password),
    };
    if !admin && !proved {
        return Err(denied());
    }
    attach(state, name, true, false).await
}

fn denied() -> DbError {
    DbError::new(ErrorCode::AccessDenied, "no such database, or the wrong password")
}

/// Has the named database on this server, restoring it from the archive
/// if it is not. `greeting` says the asker is a connection that has
/// shown its password (`admit`), and is told nothing an administrator
/// would be of a database that is not there. With `force`, also when the record gives it to another
/// server.
pub(crate) async fn attach(state: &Arc<State>, name: &str, greeting: bool, force: bool) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    if database_engine::engine::check_database_name(name).is_err() {
        return Err(DbError::not_found(format!("no database {name:?}")));
    }
    let _turn = cluster.turn(name).await;
    if state.engine.database(name).is_ok() {
        return Ok(());
    }
    if cluster.stopping.load(Ordering::Relaxed) {
        return Err(DbError::new(ErrorCode::Unavailable, "this server is stopping; reconnect"));
    }
    let (work, name) = (state.clone(), name.to_string());
    blocking(move || {
        let state = work;
        let unknown = || if greeting { denied() } else { DbError::not_found(format!("no database {name:?}")) };
        let cluster = state.cluster.as_ref().unwrap();
        // Until the record gives the database to this server.
        let mut record = None;
        for _ in 0..16 {
            let Some(now) = cluster.catalog.read(&name).map_err(io_error)? else { return Err(unknown()) };
            if now.node == cluster.node {
                record = Some(now);
                break;
            }
            // Another server's, taken up there or about to be: only
            // force takes it from there.
            if !now.node.is_empty() && !force {
                return Err(elsewhere(&name, &now.node));
            }
            // Nobody's, or taken by force: this server's, if it is first
            // to say so.
            let mine = Record { epoch: now.epoch + 1, node: cluster.node.clone(), loaded: false, ..now.clone() };
            if cluster.catalog.swap(&name, now.epoch, &mine).map_err(io_error)? {
                if !now.node.is_empty() {
                    eprintln!("database: cluster: {name:?} is taken from {} by force, as its archive has it: what that server committed since its last log file went to the archive is not in it", now.node);
                }
                record = Some(mine);
                break;
            }
        }
        let Some(record) = record else { return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is changing hands; reconnect"))) };
        if record.history.is_empty() {
            // Created, and its server died before it had a history.
            return Err(unknown());
        }
        // If this server let it go and kept its file, and no server has
        // had it since, the file is the database: the archive is not read.
        let warm = kept_history(&state, &name).is_some_and(|kept| kept == record.history) && state.engine.resume_database(&name).map_err(|e| e.into_db())?;
        forget_kept(&state, &name);
        if !warm {
            state.engine.recover_database(&record.history, Moment::End, &name, false).map_err(|e| e.into_db())?;
        }
        state.access.lock().unwrap().set_note(&name, &record.note).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
        let history = state.engine.history_of(&name).unwrap_or_default();
        let loaded = Record { epoch: record.epoch + 1, loaded: true, history, ..record.clone() };
        if !cluster.catalog.swap(&name, record.epoch, &loaded).map_err(io_error)? {
            // Taken away meanwhile, which only force does: the copy made
            // here was written to by nobody. One restored from the
            // archive has a history of its own, which ends with it. One
            // resumed carries on the history the record names, which is
            // the database's still, wherever it is now: only the files go.
            if warm {
                if let Ok(db) = state.engine.database(&name) {
                    let _ = state.engine.abandon_database(&db);
                }
            } else {
                let _ = state.engine.drop_database(&name);
            }
            let _ = state.access.lock().unwrap().remove(&name);
            return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} was given to another server meanwhile; reconnect")));
        }
        // What it was restored from is carried on under the new history.
        // Taken by force, the old one is another server's still, to be
        // looked at when that server is back.
        if !force && !warm {
            let _ = state.engine.end_history_named(&record.history);
        }
        cluster.activity(&state, &name);
        Ok(())
    })
    .await?
}

/// Lets the named database go from this server: all of it is then in
/// the archive, and the record says no server has it. Its connections
/// are answered `Unavailable` at their next request, and connect again.
pub(crate) async fn detach(state: &Arc<State>, name: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    if database_engine::engine::check_database_name(name).is_err() {
        return Err(DbError::not_found(format!("no database {name:?}")));
    }
    let _turn = cluster.turn(name).await;
    let (work, name) = (state.clone(), name.to_string());
    blocking(move || let_go(&work, &name, true)).await?
}

/// `detach`, by whoever has the database's turn. With `record` false
/// the cluster's record is left as it is: for a copy that the record
/// does not give to this server.
fn let_go(state: &Arc<State>, name: &str, record: bool) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    let db = state.engine.database(name).map_err(|e| e.into_db())?;
    // No write from here on: what the archive is handed is all of it.
    let version = db.hold(state.config.lock_wait).map_err(|e| e.into_db())?;
    let size = std::fs::metadata(state.config.data_dir.join(format!("{name}.db"))).map_or(u64::MAX, |file| file.len());
    // Kept, if it is this server's to keep, not more than it keeps, and
    // read by nobody now: a file that is kept may be opened and written
    // again, and a request still reading it must find it as it was.
    let read_now = cluster.uses.lock().unwrap().get(name).is_some_and(|activity| activity.busy.load(Ordering::Relaxed) > 0);
    let keep = record && size <= cluster.warm && !read_now;
    // What each role's password is known by, for the record: read now,
    // while the database is here to be read and takes no more changes.
    let roles = roles_of(&db);
    let gone = db.settle(version).and_then(|()| state.engine.detach_database(&db, keep));
    let history = match gone {
        Ok(history) => history,
        Err(e) => {
            db.release();
            return Err(e.into_db());
        }
    };
    if keep {
        keep_history(state, name, &history);
        make_room(state, name);
    }
    let note = state.access.lock().unwrap().note(name);
    let _ = state.access.lock().unwrap().remove(name);
    state.gates.lock().unwrap().remove(name);
    cluster.gone(name);
    if !record {
        return Ok(());
    }
    match cluster.catalog.read(name).map_err(io_error)? {
        Some(now) if now.node == cluster.node => {
            let free = Record { epoch: now.epoch + 1, node: String::new(), loaded: false, history, note, dropped: false, roles, last: if keep { cluster.node.clone() } else { String::new() } };
            // Refused only if it was taken by force meanwhile: then the
            // record is the taker's.
            let _ = cluster.catalog.swap(name, now.epoch, &free).map_err(io_error)?;
        }
        _ => {}
    }
    Ok(())
}

/// Where the history of a kept file is noted: the file is the database
/// only for as long as the cluster's record names that history.
fn kept_note(state: &Arc<State>, name: &str) -> PathBuf {
    state.config.data_dir.join(format!("{name}--asleep.history"))
}

fn keep_history(state: &Arc<State>, name: &str, history: &str) {
    let _ = std::fs::write(kept_note(state, name), history);
}

fn kept_history(state: &Arc<State>, name: &str) -> Option<String> {
    std::fs::read_to_string(kept_note(state, name)).ok()
}

fn forget_kept(state: &Arc<State>, name: &str) {
    let _ = std::fs::remove_file(kept_note(state, name));
    let _ = state.engine.forget_kept(name);
}

/// Keeps what is kept within what the server was told to keep: the
/// files kept longest go first, and `spare` last.
fn make_room(state: &Arc<State>, spare: &str) {
    let cluster = state.cluster.as_ref().unwrap();
    let mut kept: Vec<(std::time::SystemTime, u64, String)> = state
        .engine
        .kept()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|name| {
            let file = std::fs::metadata(state.config.data_dir.join(format!("{name}--asleep.db"))).ok()?;
            Some((file.modified().ok()?, file.len(), name))
        })
        .collect();
    kept.sort();
    let mut total: u64 = kept.iter().map(|(_, size, _)| size).sum();
    for (_, size, name) in kept {
        if total <= cluster.warm {
            break;
        }
        if name != spare {
            forget_kept(state, &name);
            total -= size;
        }
    }
}

/// Brings the record of every database this server has in line with
/// what it has: a database the record knows nothing of is entered as
/// this server's (one made by a restore, or there from before the
/// server was one of a cluster), and one whose history changed (a
/// restore over it) has the new one noted. A name that another server
/// holds is an error, and the newcomer here is removed.
pub(crate) fn note_local(state: &Arc<State>) -> DbResult<()> {
    if state.cluster.is_none() {
        return Ok(());
    }
    for name in state.engine.names() {
        note(state, &name)?;
    }
    Ok(())
}

/// `note_local` of one database; also after its roles changed, which
/// the record holds so that a role's password is checked before the
/// database is woken, or said to be elsewhere, for it.
pub(crate) fn note(state: &Arc<State>, name: &str) -> DbResult<()> {
    let Some(cluster) = &state.cluster else { return Ok(()) };
    let Ok(db) = state.engine.database(name) else { return Ok(()) };
    cluster.activity(state, name);
    let history = state.engine.history_of(name).unwrap_or_default();
    let note = state.access.lock().unwrap().note(name);
    let roles = roles_of(&db);
    let now = cluster.catalog.newest(name).map_err(io_error)?;
    let mine = Record { epoch: 0, node: cluster.node.clone(), loaded: true, history: history.clone(), note: note.clone(), dropped: false, roles: roles.clone(), last: String::new() };
    // The one here is not the cluster's: it goes. If it carries on the
    // history the cluster's record names (this server was away while
    // the database was taken from it, and nobody has restored it
    // since), that history is the database's still and is not ended:
    // what was committed here goes to it, and the files go.
    let remove = |named: Option<&Record>| {
        if named.is_some_and(|named| !history.is_empty() && named.history == history) {
            if state.engine.detach_database(&db, false).is_err() {
                let _ = state.engine.abandon_database(&db);
            }
        } else {
            let _ = state.engine.drop_database(name);
        }
        let _ = state.access.lock().unwrap().remove(name);
    };
    match now {
        Some(now) if !now.dropped && now.node == cluster.node => {
            if now.history != history || now.note != note || now.roles != roles || !now.loaded {
                cluster.catalog.swap(name, now.epoch, &mine).map_err(io_error)?;
            }
        }
        Some(now) if !now.dropped => {
            remove(Some(&now));
            return Err(DbError::new(ErrorCode::AlreadyExists, format!("the cluster already has a database {name:?}, {}: the one made here was removed", if now.node.is_empty() { "in its archive".to_string() } else { format!("at {}", now.node) })));
        }
        other => {
            let after = other.map_or(0, |dropped| dropped.epoch);
            if !cluster.catalog.swap(name, after, &mine).map_err(io_error)? {
                remove(cluster.catalog.read(name).ok().flatten().as_ref());
                return Err(DbError::new(ErrorCode::AlreadyExists, format!("the cluster already has a database {name:?}: the one made here was removed")));
            }
        }
    }
    Ok(())
}

/// The roles of a database and what each one's password is known by,
/// as a record holds them.
fn roles_of(db: &Arc<database_engine::db::Database>) -> Vec<(String, Vec<u8>)> {
    db.begin_read().catalog().roles.values().map(|role| (role.name.clone(), role.secret.clone())).collect()
}

/// Takes a name for a database about to be created here. `Ok(false)`:
/// the cluster has a database of that name.
pub(crate) fn claim(state: &Arc<State>, name: &str) -> DbResult<bool> {
    let cluster = state.cluster.as_ref().unwrap();
    let now = cluster.catalog.newest(name).map_err(io_error)?;
    if now.as_ref().is_some_and(|now| !now.dropped) {
        return Ok(false);
    }
    let mine = Record { epoch: 0, node: cluster.node.clone(), loaded: false, history: String::new(), note: Vec::new(), dropped: false, roles: Vec::new(), last: String::new() };
    cluster.catalog.swap(name, now.map_or(0, |dropped| dropped.epoch), &mine).map_err(io_error)
}

/// Says that a database is no more.
pub(crate) fn forget(state: &Arc<State>, name: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    cluster.gone(name);
    forget_kept(state, name);
    if let Some(now) = cluster.catalog.read(name).map_err(io_error)? {
        cluster.catalog.swap(name, now.epoch, &Record { epoch: 0, dropped: true, ..Record::default() }).map_err(io_error)?;
    }
    Ok(())
}

/// Drops a database that is not on this server. One that no server has
/// goes from the archive's keeping as any dropped database does; one
/// that another server has is that server's to drop.
pub(crate) fn drop_elsewhere(state: &Arc<State>, name: &str) -> DbResult<bool> {
    let cluster = state.cluster.as_ref().unwrap();
    let Some(now) = cluster.catalog.read(name).map_err(io_error)? else { return Ok(false) };
    if !now.node.is_empty() && now.node != cluster.node {
        return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is at another server of the cluster ({}): drop it there", now.node)));
    }
    if !cluster.catalog.swap(name, now.epoch, &Record { epoch: 0, dropped: true, ..Record::default() }).map_err(io_error)? {
        return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is changing hands: try again")));
    }
    if !now.history.is_empty() {
        let _ = state.engine.end_history_named(&now.history);
    }
    forget_kept(state, name);
    Ok(true)
}

/// Gives a database that no server has another password.
pub(crate) fn set_password_elsewhere(state: &Arc<State>, name: &str, password: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    let Some(now) = cluster.catalog.read(name).map_err(io_error)? else { return Err(DbError::not_found(format!("no database {name:?}"))) };
    if !now.node.is_empty() {
        return Err(elsewhere(name, &now.node));
    }
    let Some(note) = crate::access::secret(password) else { return Err(DbError::invalid("a database's password must not be empty")) };
    let changed = Record { note, ..now.clone() };
    if !cluster.catalog.swap(name, now.epoch, &changed).map_err(io_error)? {
        return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is changing hands: try again")));
    }
    Ok(())
}

/// When the server starts: every database in its directory is this
/// server's by the record, or is entered as such if the cluster has
/// none of that name, or else is a copy the cluster has moved on from
/// (taken by force while this server was away). Such a copy is not
/// served. Its log goes to the archive, where its history stays, to be
/// looked at and restored from by hand, and its files go from here.
pub(crate) fn begin(state: &Arc<State>) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    for name in state.engine.names() {
        let stale = match cluster.catalog.read(&name).map_err(io_error)? {
            Some(now) => now.node != cluster.node,
            None => false,
        };
        if stale {
            let history = state.engine.history_of(&name).unwrap_or_default();
            match let_go(state, &name, false) {
                Ok(()) => eprintln!("database: cluster: {name:?} was given to another server while this one was away, and the copy here is not served: it is in the archive as {history}, with every commit this server made (`database recover {history} --as <name>`)"),
                Err(e) => return Err(DbError::new(e.code, format!("{name:?} was given to another server while this one was away, and the copy here could not be handed to the archive: {}", e.message))),
            }
        }
    }
    note_local(state)?;
    cluster.catalog.register(&cluster.node).map_err(io_error)
}

/// When the server stops: it takes no more databases, and lets go of
/// those it has, so that the others take them up at once. One that
/// cannot be let go stays this server's, on its volume.
pub(crate) async fn end(state: &Arc<State>) {
    let Some(cluster) = &state.cluster else { return };
    cluster.stopping.store(true, Ordering::Relaxed);
    cluster.catalog.unregister(&cluster.node);
    for name in state.engine.names() {
        if let Err(e) = detach(state, &name).await {
            eprintln!("database: cluster: {name:?} stays with this server, which could not let it go: {}", e.message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> (Catalog, PathBuf) {
        let dir = std::env::temp_dir().join(format!("database-catalog-{}-{}", std::process::id(), TEMPORARIES.fetch_add(1, Ordering::Relaxed)));
        (Catalog::open(&dir).unwrap(), dir)
    }

    #[test]
    fn a_record_is_replaced_by_one_of_those_who_would() {
        let (catalog, dir) = catalog();
        assert_eq!(catalog.read("shop").unwrap(), None);
        let first = Record { node: "a:1".into(), history: "shop.00".into(), note: vec![7; 48], ..Record::default() };
        assert!(catalog.swap("shop", 0, &first).unwrap());
        assert!(!catalog.swap("shop", 0, &Record { node: "b:1".into(), ..Record::default() }).unwrap(), "the name is taken");
        let read = catalog.read("shop").unwrap().unwrap();
        assert_eq!(read, Record { epoch: 1, ..first.clone() });

        // Many at once, from the same record: one of them.
        let winners: Vec<bool> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..16).map(|n| { let catalog = catalog.clone(); scope.spawn(move || catalog.swap("shop", 1, &Record { node: format!("n{n}:1"), ..Record::default() }).unwrap()) }).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        assert_eq!(winners.iter().filter(|won| **won).count(), 1);
        let now = catalog.read("shop").unwrap().unwrap();
        assert_eq!(now.epoch, 2);
        assert_eq!(now.node, format!("n{}:1", winners.iter().position(|won| *won).unwrap()));

        // Dropped, the name reads as free and can be taken again.
        assert!(catalog.swap("shop", 2, &Record { dropped: true, ..Record::default() }).unwrap());
        assert_eq!(catalog.read("shop").unwrap(), None);
        assert_eq!(catalog.newest("shop").unwrap().unwrap().epoch, 3);
        assert!(catalog.all().unwrap().is_empty());
        assert!(catalog.swap("shop", 3, &first).unwrap());
        assert_eq!(catalog.all().unwrap().len(), 1);
        // A name that is no database's is no path.
        assert_eq!(catalog.read("../nodes").unwrap(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O16: a link decides only while the record it follows is there.
    // Records go for their age, and a name freed so is nobody's to take:
    // whoever read a record long ago and links the one after it has
    // decided nothing, and is told so.
    #[test]
    fn a_record_many_decisions_old_is_not_followed() {
        let (catalog, dir) = catalog();
        let record = |node: &str| Record { node: node.into(), ..Record::default() };
        for epoch in 0..4 {
            assert!(catalog.swap("shop", epoch, &record("a:1")).unwrap());
        }
        // A few behind: the name is taken, as ever.
        assert!(!catalog.swap("shop", 1, &record("late:1")).unwrap());
        // Far behind: the records it read and the one after are gone.
        for epoch in 4..(KEPT * 3) {
            assert!(catalog.swap("shop", epoch, &record("a:1")).unwrap());
        }
        let newest = catalog.read("shop").unwrap().unwrap();
        assert_eq!(newest.epoch, KEPT * 3);
        for after in [0, 1, 2, 3, KEPT, KEPT * 2 - 1] {
            assert!(!catalog.swap("shop", after, &record("late:1")).unwrap(), "after record {after}");
            assert_eq!(catalog.read("shop").unwrap().unwrap(), newest, "and nothing is changed by it");
        }
        // What is kept is bounded, and unbroken from the newest back.
        let mut kept: Vec<u64> = std::fs::read_dir(dir.join("db/shop")).unwrap().flatten().filter_map(|entry| entry.file_name().to_str()?.parse().ok()).collect();
        kept.sort_unstable();
        assert_eq!(kept, ((KEPT * 2 + 1)..=(KEPT * 3)).collect::<Vec<_>>());
        // The first record after a name was never used has none before it.
        assert!(catalog.swap("blog", 0, &record("a:1")).unwrap());
        assert!(!catalog.swap("blog", 0, &record("b:1")).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // What a peer can make a server keep by naming databases: nothing. A
    // turn's entry is there only while it is held or waited for.
    #[tokio::test]
    async fn a_turn_leaves_nothing_behind() {
        let (catalog, dir) = catalog();
        let cluster = Cluster::open(&ClusterConfig::new(catalog.dir(), "a:1")).unwrap();
        for n in 0..100 {
            let _turn = cluster.turn(&format!("name-{n}")).await;
            assert_eq!(cluster.turns.lock().unwrap().len(), 1);
        }
        assert!(cluster.turns.lock().unwrap().is_empty());
        // Held by one and waited for by another: kept until both are done.
        let first = cluster.turn("shop").await;
        let waiting = cluster.turn("shop");
        tokio::pin!(waiting);
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut waiting).await.is_err());
        drop(first);
        assert_eq!(cluster.turns.lock().unwrap().len(), 1);
        drop(waiting.await);
        assert!(cluster.turns.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn servers_are_listed_by_the_address_they_gave() {
        let (catalog, dir) = catalog();
        catalog.register("database-1.nodes:5454").unwrap();
        catalog.register("[::1]:5454").unwrap();
        assert_eq!(catalog.nodes().unwrap(), ["[::1]:5454", "database-1.nodes:5454"]);
        catalog.unregister("[::1]:5454");
        assert_eq!(catalog.nodes().unwrap(), ["database-1.nodes:5454"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
