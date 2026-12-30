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
//! does neither; spoken to as what it is, it does both in its own words
//! (a write made only if the key is free, and a listing that shows what
//! was written), and the catalog is kept in one that way with the
//! `objects` feature: see `objects.rs`.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    /// For a sharded database, the number of low bits of the hash of a
    /// shard key that each of its shards holds the keys of: one entry
    /// for each shard, in the order of their numbers (`docs/SCALING.md`,
    /// section 1). Empty for a database that is not sharded. A sharded
    /// database has no files of its own: its shards and its order are
    /// databases, each with a record of its own.
    pub shards: Vec<u8>,
    /// For a sharded database, the version of its shard map: one more
    /// with each change of it.
    pub map: u64,
    /// How many servers keep its log, the one that has it among them
    /// (`follow.rs`): 3 for a part of a sharded database made in a
    /// cluster of three servers or more, and else none beside its own.
    pub copies: u8,
    /// The servers that keep a copy of its log beside the one that has
    /// it, chosen when it is taken up.
    pub followers: Vec<String>,
    /// The term its server has it in: one that would take it over asks
    /// the copies to promise a higher one.
    pub term: u64,
    /// For a sharded database whose shard was split: each half's number,
    /// and the history its record is to name, until it does
    /// (`split::finish_split`).
    pub split: Vec<(u32, String)>,
    /// The number of the record in which an operator said that the one
    /// copy of its log still there may take it up alone (`database
    /// last-copy`), without the promise of another. Of that record only:
    /// any record written after it, which copies this one's fields,
    /// leaves it said of an earlier record, and so not said (`alone`).
    pub alone: u64,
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
        if !self.shards.is_empty() {
            let bits: Vec<String> = self.shards.iter().map(u8::to_string).collect();
            text.push_str(&format!("shards {}\nmap {}\n", bits.join(","), self.map));
        }
        if self.copies > 0 {
            text.push_str(&format!("copies {}\nterm {}\n", self.copies, self.term));
            for follower in &self.followers {
                text.push_str(&format!("follower {follower}\n"));
            }
        }
        for (number, history) in &self.split {
            text.push_str(&format!("split {number} {history}\n"));
        }
        if self.alone > 0 {
            text.push_str(&format!("alone {}\n", self.alone));
        }
        text
    }

    /// Whether an operator has said, of this very record, that the one
    /// copy of the database's log still there may take it up alone.
    pub fn alone(&self) -> bool {
        self.alone > 0 && self.alone == self.epoch
    }

    /// Whether this is the record of a sharded database.
    pub fn sharded(&self) -> bool {
        !self.shards.is_empty()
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
                "shards" => {
                    record.shards = value.split(',').map(|bits| bits.parse::<u8>().ok().filter(|bits| *bits < 32)).collect::<Option<Vec<u8>>>()?;
                    continue;
                }
                "map" => {
                    record.map = value.parse().ok()?;
                    continue;
                }
                "copies" => {
                    record.copies = value.parse().ok()?;
                    continue;
                }
                "term" => {
                    record.term = value.parse().ok()?;
                    continue;
                }
                "follower" => {
                    record.followers.push(value.to_string());
                    continue;
                }
                "split" => {
                    let (number, history) = value.split_once(' ')?;
                    record.split.push((number.parse().ok()?, history.to_string()));
                    continue;
                }
                "alone" => {
                    record.alone = value.parse().ok()?;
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

/// What a cluster's servers and routers share: a directory every one of
/// them mounts, or a place in an object store (`objects.rs`).
#[derive(Clone, Debug)]
pub struct Catalog {
    shelf: Shelf,
}

/// Where the catalog's records are kept, and the few things asked of the
/// place: to list the records of a name, to read one, to remove one, and
/// to make one only if there is none of its number. The last is the
/// decision, and is what the place must not get wrong: a hard link in a
/// directory, a conditional write in an object store.
#[derive(Clone, Debug)]
enum Shelf {
    Dir(PathBuf),
    #[cfg(feature = "objects")]
    Objects(Arc<crate::objects::Objects>, String),
}

static TEMPORARIES: AtomicU64 = AtomicU64::new(0);

/// How many records of a database stay behind its newest. One would do
/// for reading. The rest are what makes the hard link a decision: a
/// server that read a record and then took its time (restoring a large
/// database, say) must find the next name taken if anyone decided
/// meanwhile, and it does for as long as that record is still there.
/// Beyond that many decisions behind, its link succeeds on a name that
/// was freed, and is undone for the newest record being that far on.
const KEPT: u64 = 64;

fn file_name_of(node: &str) -> String {
    node.chars().map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' }).collect()
}

impl Shelf {
    /// The numbers of the records there are of a database.
    fn epochs(&self, name: &str) -> io::Result<Vec<u64>> {
        let names: Vec<String> = match self {
            Shelf::Dir(dir) => match std::fs::read_dir(dir.join("db").join(name)) {
                Ok(entries) => entries.flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(e) => return Err(e),
            },
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => objects.list(&format!("{prefix}db/{name}/"))?.0,
        };
        Ok(names.iter().filter_map(|name| name.parse::<u64>().ok()).collect())
    }

    /// The text of a record, or `None` if there is none of that number.
    fn text(&self, name: &str, epoch: u64) -> io::Result<Option<String>> {
        match self {
            Shelf::Dir(dir) => match std::fs::read_to_string(dir.join("db").join(name).join(epoch.to_string())) {
                Ok(text) => Ok(Some(text)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            },
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => Ok(objects.get(&format!("{prefix}db/{name}/{epoch}"), None)?.map(|bytes| String::from_utf8_lossy(&bytes).into_owned())),
        }
    }

    /// Makes the record of that number, whole, if there is none: false
    /// if there is one.
    fn link(&self, name: &str, epoch: u64, text: &str) -> io::Result<bool> {
        match self {
            Shelf::Dir(dir) => {
                let dir = dir.join("db").join(name);
                std::fs::create_dir_all(&dir)?;
                let temporary = dir.join(format!(".new-{}-{}", std::process::id(), TEMPORARIES.fetch_add(1, Ordering::Relaxed)));
                let written = (|| {
                    let mut file = std::fs::File::create(&temporary)?;
                    file.write_all(text.as_bytes())?;
                    file.sync_all()
                })();
                // The link is the decision: it is made whole or not at
                // all, and not at all if the name is taken.
                let linked = written.and_then(|()| std::fs::hard_link(&temporary, dir.join(epoch.to_string())));
                let _ = std::fs::remove_file(&temporary);
                match linked {
                    Ok(()) => {
                        let _ = std::fs::File::open(&dir).and_then(|dir| dir.sync_all());
                        Ok(true)
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                    Err(e) => Err(e),
                }
            }
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => objects.put(&format!("{prefix}db/{name}/{epoch}"), text.as_bytes(), true),
        }
    }

    fn unlink(&self, name: &str, epoch: u64) {
        match self {
            Shelf::Dir(dir) => drop(std::fs::remove_file(dir.join("db").join(name).join(epoch.to_string()))),
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => drop(objects.delete(&format!("{prefix}db/{name}/{epoch}"))),
        }
    }

    /// Every name that has, or had, a record.
    fn names(&self) -> io::Result<Vec<String>> {
        match self {
            Shelf::Dir(dir) => Ok(std::fs::read_dir(dir.join("db"))?.flatten().filter_map(|entry| entry.file_name().into_string().ok()).collect()),
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => Ok(objects.list(&format!("{prefix}db/"))?.1),
        }
    }
}

impl Catalog {
    /// The catalog in a directory.
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Catalog> {
        let dir = dir.into();
        std::fs::create_dir_all(dir.join("db"))?;
        std::fs::create_dir_all(dir.join("nodes"))?;
        Ok(Catalog { shelf: Shelf::Dir(dir) })
    }

    /// The catalog at `place`: a directory, or `s3://<bucket>/<prefix>`
    /// in the object store that `objects` says how to reach. A store is
    /// first seen to refuse a second record of one number, since a
    /// catalog in one that does not is no catalog.
    pub fn at(place: &Path, objects: Option<&crate::ObjectsConfig>) -> io::Result<Catalog> {
        #[cfg(feature = "objects")]
        if let Some((bucket, prefix)) = crate::objects::location_of(place) {
            let objects = Arc::new(crate::objects::Objects::open(&objects.cloned().unwrap_or_else(crate::ObjectsConfig::from_env), &bucket)?);
            let prefix = if prefix.is_empty() { prefix } else { format!("{prefix}/") };
            objects.check_conditional(&prefix)?;
            return Ok(Catalog { shelf: Shelf::Objects(objects, prefix) });
        }
        let _ = objects;
        crate::refuse_objects(place, "DATABASE_CLUSTER")?;
        Catalog::open(place)
    }

    /// The newest record of a database, whatever it says: also that the
    /// database was dropped. `None` if the name was never used.
    pub fn newest(&self, name: &str) -> io::Result<Option<Record>> {
        // A name that could not be a database's is no path to look at.
        if database_engine::engine::check_stored_name(name).is_err() {
            return Ok(None);
        }
        // Read again if the newest record went between the listing and
        // the read: it is removed only once many newer ones exist.
        for _ in 0..8 {
            let Some(epoch) = self.shelf.epochs(name)?.into_iter().max() else { return Ok(None) };
            match self.shelf.text(name, epoch)? {
                Some(text) => return Record::parse(epoch, &text).map(Some).ok_or_else(|| io::Error::other(format!("the cluster's record {epoch} of {name:?} cannot be read"))),
                None => continue,
            }
        }
        Err(io::Error::other(format!("the cluster's records of {name:?} change faster than they can be read")))
    }

    /// Where a database is, if it exists.
    pub fn read(&self, name: &str) -> io::Result<Option<Record>> {
        Ok(self.newest(name)?.filter(|record| !record.dropped))
    }

    /// `record`, read a moment ago, if it is still the newest of its
    /// database, and else the newest as `read` gives it. A record is
    /// only ever made as the one after the newest (`swap`), so where no
    /// record has the number after this one, this is the newest: one
    /// request to know that, where `read` makes two.
    pub fn still(&self, name: &str, record: &Record) -> io::Result<Option<Record>> {
        match self.shelf.text(name, record.epoch + 1)? {
            None if !record.dropped => Ok(Some(record.clone())),
            _ => self.read(name),
        }
    }

    /// Makes `to` the record after the one numbered `after` (0: the
    /// first of that name). False, with nothing changed, if a record
    /// after that one exists already: somebody else decided first.
    pub fn swap(&self, name: &str, after: u64, to: &Record) -> io::Result<bool> {
        #[cfg(test)]
        tests::about_to_swap(self, name);
        if !self.shelf.link(name, after + 1, &to.text())? {
            return Ok(false);
        }
        // A name is also free when its record was removed for its age,
        // and whoever links such a name has decided nothing: the cluster
        // is many records on. A record goes only when one `KEPT` after
        // it is there, and the newest never goes: so the newest record
        // tells the two apart, whatever was read before, also that the
        // name had no record at all.
        let epochs = self.shelf.epochs(name)?;
        if epochs.iter().max().is_some_and(|newest| *newest >= after + 1 + KEPT) {
            self.shelf.unlink(name, after + 1);
            return Ok(false);
        }
        // What is `KEPT` or more behind the record just made goes.
        if let Some(until) = (after + 1).checked_sub(KEPT) {
            for epoch in epochs.into_iter().filter(|epoch| *epoch <= until) {
                self.shelf.unlink(name, epoch);
            }
        }
        Ok(true)
    }

    /// Every database of the cluster, with where it is.
    pub fn all(&self) -> io::Result<Vec<(String, Record)>> {
        let mut all = Vec::new();
        for name in self.shelf.names()? {
            if let Some(record) = self.read(&name)? {
                all.push((name, record));
            }
        }
        all.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(all)
    }

    /// Says that a server takes databases, by the address it is reached
    /// at, and how many it has: what a router places a database by,
    /// without reading every database's record to count them. And how
    /// many requests a second it answers, which is what a server that
    /// answers many more gives it databases by (`to_give`).
    ///
    /// A server that does not look at what it answers says nothing of
    /// it (`rate` is `None`), and is neither given databases for having
    /// little to do nor counted in what the others answer on average.
    ///
    /// `shards` is what it says of each shard of a sharded database it
    /// has: its name, how many bytes it holds and how many transactions
    /// a second it commits (`ShardSaid`).
    ///
    /// `keeps_all` where none of what it is asked is its to give away
    /// now (`staying`): a server that is the busiest then leaves the
    /// giving to the next busiest (`to_give`).
    pub fn register(&self, node: &str, held: usize, rate: Option<u64>, zone: &str, shards: &[ShardSaid], keeps_all: bool) -> io::Result<()> {
        let mut text = match rate {
            Some(rate) => format!("{node}\n{held}\n{rate}\n"),
            None => format!("{node}\n{held}\n"),
        };
        // On a line of its own after those, which a build that reads no
        // zone takes for no rate where the rate is not said, and does
        // not read where it is.
        if !zone.is_empty() {
            text.push_str(&format!("zone {zone}\n"));
        }
        for said in shards {
            text.push_str(&format!("shard {} {} {}\n", said.name, said.bytes, said.commits));
        }
        if keeps_all {
            text.push_str("keeps all\n");
        }
        match &self.shelf {
            // Whole or not at all: a router that reads it while it is
            // written again must not find a server missing. A name that
            // begins with a dot is no server's.
            Shelf::Dir(dir) => {
                let (nodes, file) = (dir.join("nodes"), file_name_of(node));
                let temporary = nodes.join(format!(".new-{}-{}", std::process::id(), TEMPORARIES.fetch_add(1, Ordering::Relaxed)));
                std::fs::write(&temporary, text)?;
                std::fs::rename(&temporary, nodes.join(file)).inspect_err(|_| drop(std::fs::remove_file(&temporary)))
            }
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => objects.put(&format!("{prefix}nodes/{}", file_name_of(node)), text.as_bytes(), false).map(drop),
        }
    }

    pub fn unregister(&self, node: &str) {
        match &self.shelf {
            Shelf::Dir(dir) => drop(std::fs::remove_file(dir.join("nodes").join(file_name_of(node)))),
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => drop(objects.delete(&format!("{prefix}nodes/{}", file_name_of(node)))),
        }
    }

    /// The servers that take databases, and how many each said it has,
    /// in the order of their addresses.
    pub fn loads(&self) -> io::Result<Vec<(String, usize)>> {
        Ok(self.said()?.into_iter().map(|(node, held, _, _)| (node, held)).collect())
    }

    /// The servers that take databases, and the zone each said it is
    /// in (`DATABASE_ZONE`): empty for one that said none. In the order
    /// of their addresses.
    pub fn zones(&self) -> io::Result<Vec<(String, String)>> {
        Ok(self.said()?.into_iter().map(|(node, _, _, zone)| (node, zone)).collect())
    }

    /// The servers that say none of what they are asked is theirs to give
    /// away now (`register`'s `keeps_all`).
    pub fn keeping(&self) -> io::Result<std::collections::HashSet<String>> {
        Ok(self.texts()?.iter().filter(|text| text.lines().any(|line| line == "keeps all")).filter_map(|text| text.lines().next().filter(|node| !node.is_empty()).map(str::to_string)).collect())
    }

    /// The servers that take databases and say how many requests a
    /// second they answer, and how many each said, in the order of
    /// their addresses.
    pub fn rates(&self) -> io::Result<Vec<(String, u64)>> {
        Ok(self.said()?.into_iter().filter_map(|(node, _, rate, _)| Some((node, rate?))).collect())
    }

    /// What each server that takes databases says of the shards it has,
    /// with the server's address.
    pub fn shards(&self) -> io::Result<Vec<(String, ShardSaid)>> {
        Ok(self.texts()?.iter().filter_map(|text| {
            let node = text.lines().next().filter(|node| !node.is_empty())?.to_string();
            Some(text.lines().filter_map(|line| {
                let mut words = line.strip_prefix("shard ")?.split(' ');
                Some(ShardSaid { name: words.next()?.to_string(), bytes: words.next()?.parse().ok()?, commits: words.next()?.parse().ok()? })
            }).map(|said| (node.clone(), said)).collect::<Vec<_>>())
        }).flatten().collect())
    }

    /// What each server that takes databases said of itself: its
    /// address, how many it has, how many requests a second it answers
    /// where it says, and its zone. In the order of their addresses.
    fn said(&self) -> io::Result<Vec<Said>> {
        let texts = self.texts()?;
        let mut said: Vec<Said> = texts
            .iter()
            .filter_map(|text| {
                let mut lines = text.lines();
                let node = lines.next().filter(|node| !node.is_empty())?;
                let zone = text.lines().find_map(|line| line.strip_prefix("zone ")).unwrap_or("").to_string();
                Some((node.to_string(), lines.next().and_then(|held| held.parse().ok()).unwrap_or(0), lines.next().and_then(|rate| rate.parse().ok()), zone))
            })
            .collect();
        said.sort_unstable();
        Ok(said)
    }

    /// The file each server that takes databases keeps of itself.
    fn texts(&self) -> io::Result<Vec<String>> {
        Ok(match &self.shelf {
            Shelf::Dir(dir) => std::fs::read_dir(dir.join("nodes"))?.flatten().filter(|entry| !entry.file_name().to_string_lossy().starts_with('.')).filter_map(|entry| std::fs::read_to_string(entry.path()).ok()).collect(),
            // Each server's record read at once: a request each, which
            // made one after another would take as long as the servers
            // are many.
            #[cfg(feature = "objects")]
            Shelf::Objects(objects, prefix) => {
                let files = objects.list(&format!("{prefix}nodes/"))?.0;
                let get = |file: &String| objects.get(&format!("{prefix}nodes/{file}"), None);
                // On threads where the store's requests wait long: where it
                // answers at once, a thread costs more than the request.
                let read: Vec<io::Result<Option<Vec<u8>>>> = match objects.slow() {
                    false => files.iter().map(get).collect(),
                    true => std::thread::scope(|scope| {
                        let reading: Vec<_> = files.iter().map(|file| scope.spawn(move || get(file))).collect();
                        reading.into_iter().map(|read| read.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
                    }),
                };
                let mut texts = Vec::new();
                for text in read {
                    if let Some(text) = text? {
                        texts.push(String::from_utf8_lossy(&text).into_owned());
                    }
                }
                texts
            }
        })
    }

    /// The servers that take databases, in the order of their addresses.
    pub fn nodes(&self) -> io::Result<Vec<String>> {
        Ok(self.loads()?.into_iter().map(|(node, _)| node).collect())
    }
}

/// What a server says of a shard it has: its name, how many bytes it
/// holds and how many transactions a second it commits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShardSaid {
    pub name: String,
    pub bytes: u64,
    pub commits: u64,
}
/// What a server says of itself in its file in the catalog: its address,
/// how many databases it has, how many requests a second it answers
/// where it says, and its zone.
type Said = (String, usize, Option<u64>, String);

/// This server's part in a cluster.
pub(crate) struct Cluster {
    pub catalog: Catalog,
    pub node: String,
    pub(crate) idle: Duration,
    warm: u64,
    pub settle_after: Duration,
    /// On how many servers the log of a part of a sharded database
    /// made here is kept (`ClusterConfig::copies`).
    copies: u8,
    /// One attach or detach of a database at a time.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// The databases here that another server has taken over, until
    /// this one has handed its copy to the archive: nobody is
    /// answered from one, whoever asks.
    deposed: Mutex<std::collections::HashSet<String>>,
    /// The databases this server is taking up, counted by who is at
    /// it: here already perhaps, and not this server's until the
    /// record says so. Nobody is answered from one meanwhile, and it
    /// is promised to no other server (`arrive`).
    arriving: Mutex<HashMap<String, usize>>,
    /// The use made of each database this server has.
    uses: Mutex<HashMap<String, Arc<Activity>>>,
    /// The databases that are being read whole for a connection that is
    /// on none of them, counted by how many read each (`reading`).
    read_whole: Mutex<HashMap<String, usize>>,
    /// The databases another server gave this one (`give`), and when it
    /// took each up: none of them is given away again for `WAIT_MOST`,
    /// so that what the servers say they answer, which lags, does not
    /// have a database given back.
    came: Mutex<HashMap<String, std::time::Instant>>,
    /// The shards here that are one of two to be merged, quiet for long
    /// enough: placement leaves them, as a merge is to come (`grow`).
    to_be_merged: Mutex<std::collections::HashSet<String>>,
    /// None of what it is asked is its to give away now: said in its
    /// file, for the next busiest to give in its place (`to_give`).
    keeps_all: AtomicBool,
    stopping: AtomicBool,
    /// Told when this server has one database more or fewer: what it
    /// says of itself in the catalog is then written again (`begin`).
    changed: Arc<tokio::sync::Notify>,
    /// Told when an order this server has is asked something: what
    /// wakes the task that finishes the transactions left in orders.
    pub(crate) orders: Arc<tokio::sync::Notify>,
    /// The task that writes it, to be waited for when the server stops.
    saying: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// How often this server looks at what it answers, and whether
    /// another has far less to do (`balancing`). Zero: never.
    balance: Duration,
    /// How many requests a second this server answers, as it last said.
    rate: AtomicU64,
    /// What it last said of each shard it has.
    shards_said: Mutex<Vec<ShardSaid>>,
    /// When a shard is split, and two are merged (`ClusterConfig`).
    split_bytes: u64,
    split_commits: u64,
    /// Under how many requests a second it gives nothing away
    /// (`ClusterConfig::worth_balancing`).
    worth_balancing: u64,
    /// `ClusterConfig::hold_take_up`.
    hold_take_up: Duration,
    /// The task that looks.
    balancing: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The task that finishes what is left in the orders this server
    /// has (`order::sweeping`).
    sweeping: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// This server's connections to the cluster's other databases.
    pub peers: Arc<crate::order::Peers>,
    /// Its connections for telling shards the outcome of an entry of
    /// their order (`Shard::Decide`), and for bringing them the entries
    /// they missed (`order::bring_missed`). Each apart from the others:
    /// what waits at a shard holds its connection meanwhile, and waits
    /// for one of these.
    pub deciding: Arc<crate::order::Peers>,
    pub missed: Arc<crate::order::Peers>,
    /// For each shard this server has that an entry of its database's
    /// order has touched: what its waiters are told by.
    pub turned: Mutex<HashMap<String, Arc<Turns>>>,
    /// The optimistic transactions sealed on this server's shards, each
    /// waiting for its entry of the order.
    pub sealed: Mutex<crate::session::KeptSealed>,
    /// The shard maps of the sharded databases this server answers
    /// for, as it last read them: for each database, as its owner
    /// knows it (under no name) and as each role does.
    pub maps: Mutex<HashMap<String, HashMap<String, Arc<crate::shards::Sharded>>>>,
    /// The copies of logs this server keeps for others, and the logs it
    /// has kept by others (`follow.rs`).
    pub following: Arc<crate::follow::Following>,
    /// The zone this server says it is in (`ClusterConfig::zone`).
    pub zone: String,
}

/// How long after an entry came to a shard this server finishes it itself
/// for whoever waits for its outcome there, once the shard has voted on
/// it: longer than its author takes to when nothing has failed, so that
/// the entry of a server that is only slow is seldom carried twice.
/// Counted from when it came, since several of one server that is gone
/// may wait there for one another, and vote only as each is finished.
const FINISH_AFTER: Duration = Duration::from_secs(1);

/// What those who wait on a shard's part in its database's order are
/// told by.
#[derive(Default)]
pub(crate) struct Turns {
    /// Told at each of the shard's votes and outcomes, and whenever
    /// `alone` falls.
    pub told: tokio::sync::watch::Sender<u64>,
    /// How many writers wait to have the shard with no transaction
    /// across shards holding rows of it (`Session::turn_alone`). While
    /// any does, the shard votes on no further entry.
    pub alone: std::sync::atomic::AtomicUsize,
    /// How many changes of the shard's tables or roles have committed
    /// here, counted in the turn each was made in.
    pub changed: AtomicU64,
    /// Up to which of them the catalog has the roles (`note_shard`).
    noted: AtomicU64,
    /// When this server finishes an entry the shard has voted on for
    /// whoever waits for it (`order::finish`), by the entry's position:
    /// none while it does.
    due: Mutex<HashMap<u64, Option<Instant>>>,
    /// The entries that have been brought to the shard to be run and wait
    /// there, by their positions, and how often each is there.
    waiting: Mutex<std::collections::BTreeMap<u64, usize>>,
}

/// An entry's place among those that wait at a shard, until dropped.
pub(crate) struct AtShard {
    turns: Arc<Turns>,
    position: u64,
}

impl Drop for AtShard {
    fn drop(&mut self) {
        let mut waiting = self.turns.waiting.lock().unwrap();
        if let Some(times) = waiting.get_mut(&self.position) {
            *times -= 1;
            if *times == 0 {
                waiting.remove(&self.position);
            }
        }
    }
}

impl Turns {
    /// Whether the catalog may lack a change of the shard's roles.
    pub fn unnoted(&self) -> bool {
        self.noted.load(Ordering::SeqCst) < self.changed.load(Ordering::SeqCst)
    }

    pub fn tell(&self) {
        self.told.send_modify(|turns| *turns += 1);
    }

    /// The entry at `position` has come to the shard to be run, and waits
    /// there until what this returns is dropped.
    pub fn at_shard(self: &Arc<Turns>, position: u64) -> AtShard {
        *self.waiting.lock().unwrap().entry(position).or_default() += 1;
        AtShard { turns: self.clone(), position }
    }

    /// Whether no entry before the one at `position` waits at the shard to
    /// be run. If one does, that one has the shard brought what it misses
    /// before it, and those after it only wait.
    pub fn is_first(&self, position: u64) -> bool {
        self.waiting.lock().unwrap().keys().next().is_none_or(|first| *first >= position)
    }

    /// The shard has voted on the entry at `position`, which `came` to it
    /// then. What is kept of others goes with their outcomes: `waits`
    /// says which have none.
    pub fn voted(&self, position: u64, came: Instant, waits: impl Fn(u64) -> bool) {
        let mut due = self.due.lock().unwrap();
        due.entry(position).or_insert(Some(came + FINISH_AFTER));
        due.retain(|position, _| waits(*position));
    }

    /// How long until this server finishes the entry at `position` for
    /// one who waits for it: zero to the one who is to have it finished
    /// now, and none to others while it is. A vote this server found in
    /// the shard's log counts from when it is first waited for.
    pub fn due(&self, position: u64) -> Option<Duration> {
        let (mut due, now) = (self.due.lock().unwrap(), Instant::now());
        let at = due.entry(position).or_insert(Some(now + FINISH_AFTER));
        let left = (*at)?.saturating_duration_since(now);
        if left.is_zero() {
            *at = None;
        }
        Some(left)
    }

    /// The entry at `position` was tried: it has its outcome, or is due
    /// again.
    pub fn tried(&self, position: u64) {
        self.due.lock().unwrap().insert(position, Some(Instant::now() + FINISH_AFTER));
        self.tell();
    }
}

pub(crate) fn io_error(e: io::Error) -> DbError {
    DbError::new(ErrorCode::Io, format!("the cluster's catalog: {e}"))
}

fn elsewhere(name: &str, node: &str) -> DbError {
    DbError::new(ErrorCode::Unavailable, format!("database {name:?} is at another server of the cluster ({node}); reconnect"))
}

pub(crate) async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> DbResult<T> {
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
    /// For the order of a sharded database: who is told of each
    /// request to it (`Cluster::orders`).
    pub order: Option<Arc<tokio::sync::Notify>>,
}

impl Activity {
    /// Told when the database has gone from this server: a connection
    /// that waits for its next request closes then, so that its client
    /// connects again, to wherever the database wakes.
    pub fn gone(&self) -> tokio::sync::watch::Receiver<bool> {
        self.gone.subscribe()
    }
}

/// `Cluster::turn`, waited for on this thread, which may be kept: for
/// work on a thread of its own, or in place. None for a server that is
/// in no cluster.
pub(crate) fn turn_of<'a>(state: &'a State, name: &str) -> Option<Turn<'a>> {
    state.cluster.as_ref().map(|cluster| tokio::runtime::Handle::current().block_on(cluster.turn(name)))
}

/// The turn to attach or detach one database, or to change what is kept
/// of it beside its files, given up when dropped.
pub(crate) struct Turn<'a> {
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
    #[cfg(test)]
    pub fn open(config: &ClusterConfig, objects: Option<&crate::ObjectsConfig>) -> io::Result<Cluster> {
        Self::open_in(config, objects, &std::env::temp_dir().join(format!("database-cluster-test-{}", std::process::id())))
    }

    /// A server's part in the cluster of `config`, whose own files are
    /// in `data`.
    pub fn open_in(config: &ClusterConfig, objects: Option<&crate::ObjectsConfig>, data: &Path) -> io::Result<Cluster> {
        Ok(Cluster {
            catalog: Catalog::at(&config.dir, objects)?,
            node: config.node.clone(),
            idle: config.idle,
            warm: config.warm,
            settle_after: config.settle_after,
            copies: config.copies,
            turns: Mutex::new(HashMap::new()),
            deposed: Mutex::default(),
            arriving: Mutex::default(),
            uses: Mutex::new(HashMap::new()),
            read_whole: Mutex::default(),
            came: Mutex::new(HashMap::new()),
            to_be_merged: Mutex::new(std::collections::HashSet::new()),
            keeps_all: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            changed: Arc::new(tokio::sync::Notify::new()),
            orders: Arc::new(tokio::sync::Notify::new()),
            saying: Mutex::new(None),
            balance: config.balance,
            rate: AtomicU64::new(0),
            shards_said: Mutex::default(),
            split_bytes: config.split_bytes,
            split_commits: config.split_commits,
            worth_balancing: config.worth_balancing,
            hold_take_up: config.hold_take_up,
            balancing: Mutex::new(None),
            sweeping: Mutex::new(None),
            peers: Default::default(),
            deciding: Default::default(),
            missed: Default::default(),
            turned: Mutex::new(HashMap::new()),
            sealed: Mutex::default(),
            maps: Mutex::new(HashMap::new()),
            following: Arc::new(crate::follow::Following::new(data, config.lead_after, config.replace_after)?),
            zone: config.zone.clone(),
        })
    }

    /// Notes that this server is taking `name` up, until what is
    /// returned is dropped.
    ///
    /// A database is in the engine from when its files are made here,
    /// which is before the record gives it to this server for good: the
    /// record may give it to another yet (a server that asked the
    /// cluster for it at the same moment, or took it by force), and the
    /// copy made here then goes. A commit answered from it meanwhile
    /// would go with it, and one read from it may be one the database
    /// never has. So a greeting for it waits for whoever is taking it
    /// up (`admit`), and nothing left in an order is finished from it
    /// (`order::sweeping`). And it is promised to no other server that
    /// would take it over (`Following::answer`): the server that has
    /// the record is there and at work, as a primary that is heard from.
    pub(crate) fn arrive(state: &Arc<State>, name: &str) -> Arriving {
        let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
        *cluster.arriving.lock().unwrap().entry(name.to_string()).or_default() += 1;
        Arriving { state: state.clone(), name: name.to_string() }
    }

    /// Answers nobody from `name` from here on, as if it were taken over,
    /// and closes its connections: a shard of this server's that was
    /// split.
    pub(crate) fn depose(&self, name: &str) {
        self.deposed.lock().unwrap().insert(name.to_string());
        self.gone(name);
    }

    /// Says that `name`, taken up here, was not given by another server
    /// (`came`): a shard this server made by a split or a merge, which
    /// it may give away at once.
    pub(crate) fn made_here(&self, name: &str) {
        self.came.lock().unwrap().remove(name);
    }

    /// `depose` given up.
    pub(crate) fn undepose(&self, name: &str) {
        self.deposed.lock().unwrap().remove(name);
    }

    /// Whether this server is taking `name` up: see `arrive`.
    pub(crate) fn is_arriving(&self, name: &str) -> bool {
        self.arriving.lock().unwrap().contains_key(name)
    }

    /// Waits for the turn to attach or detach `name`. An entry is kept
    /// for a name only while somebody has its turn or waits for it.
    pub(crate) async fn turn(&self, name: &str) -> Turn<'_> {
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
        // An order's requests are also told to whoever finishes the
        // transactions left in it (`order::sweeping`).
        let order = database_engine::engine::sharded_of(name).is_some_and(|database| name == database_engine::engine::order_name(database)).then(|| self.orders.clone());
        if let Some(order) = &order {
            order.notify_one();
        }
        let activity = Arc::new(Activity { requests: AtomicU64::new(1), busy: AtomicU64::new(0), gone: tokio::sync::watch::channel(false).0, order });
        uses.insert(name.to_string(), activity.clone());
        drop(uses);
        self.changed.notify_one();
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
                    if watched.requests.load(Ordering::Relaxed) != seen || watched.busy.load(Ordering::Relaxed) > 0 || cluster.is_read_whole(&name) {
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

    /// Counts whoever reads all of the databases `names`, for as long as
    /// what is returned is kept: a dump or a check, which may take longer
    /// than a database may sit idle and need not be asked for on a
    /// connection to the database. Counted before the databases are
    /// looked up: see `Engine::detach_database_with`.
    pub(crate) fn reading(state: &Arc<State>, names: &[String]) -> Option<Reading> {
        let mut read = state.cluster.as_ref()?.read_whole.lock().unwrap();
        for name in names {
            *read.entry(name.clone()).or_default() += 1;
        }
        Some(Reading { state: state.clone(), names: names.to_vec() })
    }

    /// Whether somebody reads the database `name` now, or a request of a
    /// connection to it is being answered.
    fn is_read(&self, name: &str) -> bool {
        self.is_read_whole(name) || self.uses.lock().unwrap().get(name).is_some_and(|activity| activity.busy.load(Ordering::Relaxed) > 0)
    }

    fn is_read_whole(&self, name: &str) -> bool {
        self.read_whole.lock().unwrap().contains_key(name)
    }

    /// What the waiters of the shard `name` are told by.
    pub fn turns_of(&self, name: &str) -> Arc<Turns> {
        self.turned.lock().unwrap().entry(name.to_string()).or_default().clone()
    }

    /// A database has gone from this server: its connections are told.
    fn gone(&self, name: &str) {
        self.turned.lock().unwrap().remove(name);
        if let Some(activity) = self.uses.lock().unwrap().remove(name) {
            activity.gone.send_replace(true);
            self.changed.notify_one();
        }
    }
}

/// Held by whoever reads databases whole: `Cluster::reading`.
pub(crate) struct Reading {
    state: Arc<State>,
    names: Vec<String>,
}

impl Drop for Reading {
    fn drop(&mut self) {
        let Some(cluster) = &self.state.cluster else { return };
        let mut read = cluster.read_whole.lock().unwrap();
        for name in &self.names {
            if let Some(count) = read.get_mut(name) {
                *count -= 1;
                if *count == 0 {
                    read.remove(name);
                }
            }
        }
    }
}

/// Held by whoever is taking a database up: `Cluster::arrive`.
pub(crate) struct Arriving {
    state: Arc<State>,
    name: String,
}

impl Drop for Arriving {
    fn drop(&mut self) {
        let Some(cluster) = &self.state.cluster else { return };
        let mut arriving = cluster.arriving.lock().unwrap();
        if let Some(count) = arriving.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                arriving.remove(&self.name);
            }
        }
    }
}

/// Before a greeting is answered: has the database it names here, if it
/// is this server's to have. `password` is checked against the
/// cluster's record before anything is restored, so that a database is
/// not woken by whoever does not hold its password: the database's own,
/// or a role's, which the record holds as the database does.
///
/// What a greeting is for, once its password is checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admitted {
    /// A database as on any server: here, or none of the cluster's.
    Here,
    /// A sharded database, which the password opens: no server has
    /// one, and any answers for it.
    Sharded,
    /// A shard of a sharded database that its map no longer has: one a
    /// merge made one with its sibling. Any server answers it, and
    /// refuses every statement as a shard refuses a row that is not its
    /// own (`ErrorCode::WrongShard`), so that a client whose map is from
    /// before the merge reads the map again.
    Gone,
}

/// Returns what the greeting is for (`Admitted`).
pub(crate) async fn admit(state: &Arc<State>, database: &str, password: &str) -> DbResult<Admitted> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    let (name, role) = match database.split_once(database_protocol::message::ROLE_SEPARATOR) {
        Some((name, role)) => (name, Some(role)),
        None => (database, None),
    };
    // One that is here and is another server's now: what this server
    // has of it is what it was when it was taken over.
    if cluster.deposed.lock().unwrap().contains(name) {
        return Err(taken_over());
    }
    // A name that could be no database's, or the name of one that is
    // here: the greeting is answered as on any server. Nothing is kept
    // or waited for on the word of a peer that has proved nothing.
    // One that is being taken up is not here yet: its greeting waits,
    // below, for whoever is taking it up.
    if name.is_empty() || database_engine::engine::check_stored_name(name).is_err() || (state.engine.database(name).is_ok() && !cluster.is_arriving(name)) {
        return Ok(Admitted::Here);
    }
    let (work, known) = (state.clone(), name.to_string());
    let record = blocking(move || {
        let cluster = work.cluster.as_ref().expect("a server of a cluster");
        let record = cluster.catalog.read(&known).map_err(io_error)?;
        // A half of a shard that was split by a server that stopped
        // before it gave the half its record: given it now, as `attach`
        // would give it (`split::finish_split`).
        match (&record, database_engine::engine::sharded_of(&known)) {
            (None, Some(database)) => {
                crate::split::finish_split(cluster, database)?;
                cluster.catalog.read(&known).map_err(io_error)
            }
            _ => Ok(record),
        }
    })
    .await??;
    // A shard that a merge made one with its sibling: the database's
    // record says the password, and the map that it is no shard of it.
    let record = match record {
        Some(record) => record,
        None => match gone_shard(state, name).await? {
            Some(record) => {
                check_password(state, &record, role, password)?;
                return Ok(Admitted::Gone);
            }
            None => return Ok(Admitted::Here),
        },
    };
    // Before a turn is taken, a record written or anything read from
    // the archive: the password, against what the record holds of it.
    check_password(state, &record, role, password)?;
    // A sharded database has no files to take up.
    if record.sharded() {
        return Ok(Admitted::Sharded);
    }
    attach_known(state, name, true, false, Some(record)).await?;
    Ok(Admitted::Here)
}

/// Fails unless `password` is the administrator's, or that of the
/// database whose record is `record` (of its role `role`, if one).
fn check_password(state: &Arc<State>, record: &Record, role: Option<&str>, password: &str) -> DbResult<()> {
    let admin = crate::access::same(&crate::access::sha256(password.as_bytes()), &crate::access::sha256(state.config.admin_password.as_bytes()));
    let proved = match role {
        None => crate::access::matches(Some(&record.note), password),
        Some(role) => crate::access::matches(record.roles.iter().find(|(name, _)| name == role).map(|(_, secret)| secret.as_slice()), password),
    };
    if !admin && !proved {
        return Err(denied());
    }
    Ok(())
}

/// The record of the sharded database whose shard `name` would be, if
/// its map has no such shard: `name` is then a shard a merge made one
/// with its sibling, or a number no shard ever had.
pub(crate) async fn gone_shard(state: &Arc<State>, name: &str) -> DbResult<Option<Record>> {
    let Some(database) = database_engine::engine::sharded_of(name) else { return Ok(None) };
    let Some(number) = name.rsplit_once(database_engine::engine::SHARD_SEPARATOR).and_then(|(_, number)| number.parse::<u32>().ok()) else { return Ok(None) };
    if database_engine::engine::shard_name(database, number) != name {
        return Ok(None);
    }
    let (work, database) = (state.clone(), database.to_string());
    blocking(move || {
        let cluster = work.cluster.as_ref().expect("a server of a cluster");
        let record = crate::split::finish_split(cluster, &database)?;
        Ok(record.filter(|record| record.sharded() && !crate::split::exists(&record.shards, number)))
    })
    .await?
}

/// What whoever asks a server to take up a sharded database's own name
/// is told: it has no files, and each of its shards is taken up alone.
fn sharded(name: &str) -> DbError {
    DbError::invalid(format!("{name:?} is a sharded database: it is its shards ({:?} and on), each of which is taken up and let go of alone", database_engine::engine::shard_name(name, 0)))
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
    attach_known(state, name, greeting, force, None).await
}

/// `attach`, by whoever has just read the database's record: it is
/// read again only if a newer one has been made since.
async fn attach_known(state: &Arc<State>, name: &str, greeting: bool, force: bool, known: Option<Record>) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    if database_engine::engine::check_stored_name(name).is_err() {
        return Err(DbError::not_found(format!("no database {name:?}")));
    }
    let _turn = cluster.turn(name).await;
    // Still here, though taken over: its copy could not be handed to
    // the archive, and is not what the database is.
    if cluster.deposed.lock().unwrap().contains(name) {
        return Err(taken_over());
    }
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
        // A half of a shard that was split, whose record the database's
        // has yet to give the history it is now.
        if let Some(database) = database_engine::engine::sharded_of(&name) {
            crate::split::finish_split(cluster, database)?;
        }
        // Until the record gives the database to this server.
        let (mut record, mut known) = (None, known);
        for _ in 0..16 {
            let now = match known.take() {
                Some(known) => cluster.catalog.still(&name, &known),
                None => cluster.catalog.read(&name),
            };
            let Some(now) = now.map_err(io_error)? else { return Err(unknown()) };
            // A sharded database has no files of its own to take up.
            if now.sharded() {
                return Err(sharded(&name));
            }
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
        // From here until the record says it is here, and its log is
        // kept where the record says: nobody is answered from it.
        let _arriving = Cluster::arrive(&state, &name);
        // If this server let it go and kept its file, and no server has
        // had it since, the file is the database: the archive is not read.
        let warm = kept_history(&state, &name).is_some_and(|kept| kept == record.history) && state.engine.resume_database(&name).map_err(|e| e.into_db())?;
        forget_kept(&state, &name);
        // From the archive: its pages as they are asked for, where the
        // archive has them so and the log holds nothing after them;
        // otherwise all of it, with the log applied.
        // And the log after them, where this server kept a copy of it:
        // what the server that had the database committed last.
        let copy = cluster.following.copy_of(&name, &record.history);
        if copy.is_some() && !cluster.hold_take_up.is_zero() {
            std::thread::sleep(cluster.hold_take_up);
        }
        let carried = !warm && !force && state.engine.take_up_with(&record.history, &name, copy.as_deref()).map_err(|e| e.into_db())?;
        if !warm && !carried {
            state.engine.recover_database(&record.history, Moment::End, &name, false).map_err(|e| e.into_db())?;
        }
        state.access.lock().unwrap().set_note(&name, &record.note).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
        let history = state.engine.history_of(&name).unwrap_or_default();
        // The servers that keep its log beside this one: those that did,
        // as far as they are still there, and then any others.
        let followers = match record.copies {
            0 | 1 => Vec::new(),
            copies => {
                let nodes: Vec<(String, String)> = cluster.catalog.zones().map_err(io_error)?.into_iter().filter(|(node, _)| *node != cluster.node).collect();
                followers_for(&cluster.zone, usize::from(copies) - 1, &record.followers, &nodes)
            }
        };
        // Its roles as it has them: the record's are as they were noted
        // last, by a server that may have gone before it noted a change,
        // or for the shard this one is a half of.
        let roles = state.engine.database(&name).map(|db| roles_of(&db)).map_err(|e| e.into_db())?;
        let loaded = Record { epoch: record.epoch + 1, loaded: true, history, followers, roles, ..record.clone() };
        let given = record.node == cluster.node && !record.loaded;
        if !cluster.catalog.swap(&name, record.epoch, &loaded).map_err(io_error)? {
            // Taken away meanwhile, which only force does: the copy made
            // here was written to by nobody, and read by nobody. Only
            // the files go. One resumed carries on the history the
            // record names, which is the database's still, wherever it
            // is now. One taken up from the archive has a history of
            // its own, which ends with it, and that alone: the history
            // it carried on is the one the database is taken up from
            // by the server that has it now, which reads its pages.
            if let Ok(db) = state.engine.database(&name) {
                let _ = state.engine.abandon_database(&db);
            }
            if !warm {
                let _ = state.engine.end_history_named(&loaded.history);
            }
            let _ = state.access.lock().unwrap().remove(&name);
            return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} was given to another server meanwhile; reconnect")));
        }
        if given {
            cluster.came.lock().unwrap().insert(name.clone(), std::time::Instant::now());
        }
        // What it was restored from is carried on under the new history.
        // Taken by force, the old one is another server's still, to be
        // looked at when that server is back.
        // One whose pages the new history still reads is ended when
        // that one has a base of its own.
        if !force && !warm && !carried {
            let _ = state.engine.end_history_named(&record.history);
        }
        cluster.activity(&state, &name);
        // From here on its log is kept on its followers too.
        cluster.following.lead(&state, &name, &loaded);
        note_taken_up(&state, &name);
        // What taking it up ran is run again when the next is.
        crate::memory::settle_again();
        Ok(())
    })
    .await?
}

/// Lets the named database go from this server: all of it is then in
/// the archive, and the record says no server has it. Its connections
/// are answered `Unavailable` at their next request, and connect again.
pub(crate) async fn detach(state: &Arc<State>, name: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    if database_engine::engine::check_stored_name(name).is_err() {
        return Err(DbError::not_found(format!("no database {name:?}")));
    }
    let _turn = cluster.turn(name).await;
    let (work, name) = (state.clone(), name.to_string());
    blocking(move || {
        let gone = let_go(&work, &name, true, true);
        // What letting it go ran is run again when the next goes.
        crate::memory::settle_again();
        gone
    })
    .await?
}

/// How long a database that is being given to another server waits for
/// a writer in the middle of a transaction.
const GIVE_WAIT: Duration = Duration::from_millis(200);
/// Fewer requests a second than this are said as none: a server that is
/// asked something now and then writes nothing to the catalog for it.
const WORTH_SAYING: u64 = 10;
/// A server that answers fewer requests a second than this gives no
/// database away for having more to do than another, unless its
/// configuration says another (`ClusterConfig::worth_balancing`).
#[cfg(test)]
const WORTH_BALANCING: u64 = 200;
/// How many databases a server gives away at one look, at the most.
const GIVEN_AT_ONCE: usize = 4;

/// Which of its databases the server `me` gives away, and to which
/// server, if any: `rates` is how many requests a second each server
/// of the cluster answers, this one among them, and `mine` how many
/// each of this server's databases is asked.
///
/// The server that answers the most gives, of those that have anything
/// to give (`keeping` names those that say they have not), where that is a tenth more
/// than the servers do on average, to the one that answers the fewest:
/// one at a time, so that no two give to the same server at once and
/// take it past the average between them. What it should give is what
/// takes it down to the average and the other no further up than that.
/// It gives its busiest databases first, each one that leaves what it
/// has given nearer to that than it was.
///
/// Where none does, it gives one all the same: the one that leaves the
/// busier of the two servers the least busy. A few busy databases among
/// many servers are each asked far more than the servers are on average,
/// and would else stay together, with servers beside them that are asked
/// nothing.
///
/// Whatever is given, the other server is then to be asked a sixth less
/// at least than this one was (`betters`). What a server says it is asked
/// may be an eighth off (`to_say`), and what a database is asked varies:
/// two servers that change places for less would give the same databases
/// back and forth.
pub(crate) fn to_give(me: &str, rates: &[(String, u64)], mine: &[(String, u64)], worth: u64, keeping: &std::collections::HashSet<String>) -> Option<(String, Vec<String>)> {
    // The busiest of those that have something to give: one busier that
    // keeps all it has (`register`) gives nothing, and would else keep
    // every other from giving, the least asked server given none.
    let (busiest, own) = rates.iter().filter(|(node, _)| node == me || !keeping.contains(node)).max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))?;
    let mean = rates.iter().map(|(_, rate)| rate).sum::<u64>() / rates.len() as u64;
    if busiest != me || *own < worth || *own * 10 <= mean * 11 {
        return None;
    }
    let (least, has) = rates.iter().filter(|(node, _)| node != me).min_by_key(|(node, rate)| (*rate, node.as_str()))?;
    let most = (own - mean).min(mean.saturating_sub(*has));
    let mut asked: Vec<&(String, u64)> = mine.iter().filter(|(_, rate)| *rate > 0).collect();
    asked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let betters = |given: u64| (has + given) * 6 <= own * 5;
    let (mut given, mut names) = (0, Vec::new());
    for (name, rate) in &asked {
        // Past what it should give by less than half of this one.
        if 2 * (given + rate).saturating_sub(most) < *rate && betters(given + rate) && names.len() < GIVEN_AT_ONCE {
            given += rate;
            names.push(name.clone());
        }
    }
    if names.is_empty() {
        names.extend(asked.iter().filter(|(_, rate)| betters(*rate)).min_by_key(|(_, rate)| (has + rate).max(own - rate)).map(|(name, _)| name.clone()));
    }
    (!names.is_empty()).then(|| (least.clone(), names))
}

/// What a server that answers `rate` requests a second says of it, where
/// it last said `said`: nothing, unless that is an eighth more or less.
/// Under `WORTH_SAYING` it is none.
pub(crate) fn to_say(rate: u64, said: u64) -> Option<u64> {
    let rate = if rate < WORTH_SAYING { 0 } else { rate };
    (rate.abs_diff(said) * 8 >= rate.max(said) && rate != said).then_some(rate)
}

/// How long a server that gave databases waits at the most for the one
/// it gave them to to say what it answers since: one that says nothing
/// for so long is stopped or cut off, and is passed over while it does
/// not take a connection.
const WAIT_MOST: Duration = Duration::from_secs(60);

/// The databases of `mine` that may be given away: not an order, which
/// is asked by its shards' servers and little, and not one this server
/// was given within `WAIT_MOST` (`came`).
fn staying(mine: Vec<(String, u64)>, came: &HashMap<String, std::time::Instant>) -> Vec<(String, u64)> {
    mine.into_iter().filter(|(name, _)| !database_engine::engine::sharded_of(name).is_some_and(|database| *name == database_engine::engine::order_name(database)) && !came.get(name).is_some_and(|at| at.elapsed() < WAIT_MOST)).collect()
}

/// The server a database was last given to, what it had said it answers
/// then, and when.
#[derive(Clone)]
pub(crate) struct Given {
    to: String,
    said: u64,
    at: std::time::Instant,
}

/// Whether a server that was given databases has yet to say what it
/// answers since: it is listed in `rates`, says what it said then, and
/// has not been waited for longer than `WAIT_MOST`.
pub(crate) fn waits(given: &Option<Given>, rates: &[(String, u64)]) -> bool {
    given.as_ref().is_some_and(|given| given.at.elapsed() < WAIT_MOST && rates.iter().any(|(node, rate)| *node == given.to && *rate == given.said))
}

/// What each server this one gave databases to within `WAIT_MOST`
/// had said it answers before the first of them, how many requests a
/// second it gave it, and when it last gave.
pub(crate) type Gave = HashMap<String, (u64, u64, std::time::Instant)>;

/// `rates` with each server this one gave databases to (`gave`) as busy
/// as it was before them and they together, at the least: what it says
/// it answers is over the moments before it said so, and one that has
/// just taken a database up, from a store above all, has answered little
/// of it yet. Without this, it says so, is given more, and then has more
/// than the other had.
///
/// But not as busier than `own`, what this server answers now: it gave
/// no further than the average, and a server counted busier than the
/// giver would keep it from giving to any other. What a database was
/// asked when it was given can be more than it is asked since, when it
/// was split meanwhile, and its halves are asked as one was before.
pub(crate) fn with_given(rates: &mut [(String, u64)], gave: &Gave, own: u64) {
    for (node, rate) in rates.iter_mut() {
        if let Some((before, given, at)) = gave.get(node) {
            if at.elapsed() < WAIT_MOST {
                *rate = (*rate).max((before + given).min(own));
            }
        }
    }
}

/// What a server that answers `rate` requests a second, of which
/// `mine` are each of its databases', gives now, and to which server,
/// as the catalog has the others: nothing while it waits for the last
/// it gave to (`waits`), which it stops waiting for once that one has
/// said; and the servers it gave to as busy as what it gave them made
/// them (`with_given`). A server that does not take a connection is
/// passed over: one that was killed is listed still.
fn choose(catalog: &Catalog, me: &str, rate: u64, mine: &[(String, u64)], given: &mut Option<Given>, gave: &Gave, worth: u64) -> Option<(String, Vec<String>, u64)> {
    let mut rates = catalog.rates().ok()?;
    let keeping = catalog.keeping().ok()?;
    if waits(given, &rates) {
        return None;
    }
    *given = None;
    with_given(&mut rates, gave, rate);
    // This server as it is now, whatever it last said.
    rates.iter_mut().find(|(node, _)| node == me)?.1 = rate;
    for _ in 0..3 {
        let (to, names) = to_give(me, &rates, mine, worth, &keeping)?;
        let said = rates.iter().find(|(node, _)| *node == to).map_or(0, |(_, rate)| *rate);
        if reachable(&to) {
            return Some((to, names, said));
        }
        rates.retain(|(node, _)| *node != to);
    }
    None
}

/// Whether a server of the cluster takes a connection now: a database
/// given to one that does not is served by nobody until a router has
/// seen as much and given it to another.
pub(crate) fn reachable(node: &str) -> bool {
    use std::net::ToSocketAddrs;
    node.to_socket_addrs().ok().and_then(|mut addresses| addresses.next()).is_some_and(|address| std::net::TcpStream::connect_timeout(&address, Duration::from_secs(1)).is_ok())
}

/// `database last-copy`: for a part of a sharded database (or each part
/// of one, given its name) whose log is left on one follower only, the
/// two other servers that kept it lost, says what taking the part up
/// from that copy alone risks, and with `yes` says so in the part's
/// record, for that follower to do (`Following::take_over`). Nothing
/// does this on its own: whether the others are lost for good is the
/// operator's to know. Returns what it found, a line for each part.
pub fn last_copy(catalog: &Catalog, name: &str, yes: bool) -> io::Result<String> {
    let Some(record) = catalog.read(name)?.filter(|record| !record.dropped) else {
        return Err(io::Error::new(io::ErrorKind::NotFound, format!("the cluster has no database {name:?}")));
    };
    let parts: Vec<String> = match record.sharded() {
        true => catalog.all()?.into_iter().map(|(part, _)| part).filter(|part| database_engine::engine::sharded_of(part) == Some(name)).collect(),
        false => vec![name.to_string()],
    };
    let mut said = String::new();
    let mut left = false;
    for part in parts {
        let Some(record) = catalog.read(&part)?.filter(|record| !record.dropped) else { continue };
        if record.copies <= 1 || record.followers.is_empty() || record.node.is_empty() {
            said.push_str(&format!("{part}: its log is on no server but the one that has it, or it is in the archive: nothing to do\n"));
            continue;
        }
        let copies: Vec<&String> = std::iter::once(&record.node).chain(&record.followers).collect();
        let all = copies.iter().map(|node| node.as_str()).collect::<Vec<_>>().join(", ");
        let answering: Vec<&String> = copies.iter().copied().filter(|node| reachable(node)).collect();
        match answering[..] {
            [] => said.push_str(&format!("{part}: none of the servers that keep its log ({all}) takes a connection: bring one of them back, or take it from the archive with `database attach --force {part}`, which loses what was committed since its last log file went there\n")),
            [only] if *only == record.node => said.push_str(&format!("{part}: of the servers that keep its log ({all}), only {only} takes a connection, which has it: it holds every answered commit, and gives the lost copies to other servers itself\n")),
            [only] => {
                let lost: Vec<&str> = copies.iter().copied().filter(|node| *node != only).map(String::as_str).collect();
                said.push_str(&format!(
                    "{part}: of the servers that keep its log ({all}), only {only} takes a connection. Taken up from {only}'s copy alone, it keeps every commit that copy has, and loses any that was answered once {} had it and {only} did not yet. If {} is not lost but only cut off from here, what it answered meanwhile is lost too, and it serves the part no more once it hears of this.\n",
                    lost.join(" and "),
                    lost.join(" or "),
                ));
                if !yes {
                    left = true;
                    continue;
                }
                let marked = Record { epoch: record.epoch + 1, alone: record.epoch + 1, ..record.clone() };
                if catalog.swap(&part, record.epoch, &marked)? {
                    said.push_str(&format!("{part}: said: {only} takes it up from its copy within a few seconds\n"));
                } else {
                    said.push_str(&format!("{part}: its record changed as this was said, and nothing was: run this again\n"));
                }
            }
            _ => said.push_str(&format!("{part}: {} of the servers that keep its log take a connection ({}): it is taken over, or its lost copy given to another server, with nobody acting\n", answering.len(), answering.iter().map(|node| node.as_str()).collect::<Vec<_>>().join(", "))),
        }
    }
    if left {
        said.push_str("Nothing was changed. Run again with --yes to take each such part up from its last copy.\n");
    }
    Ok(said)
}

/// At each look, for as long as the server runs: how many requests a
/// second each of its databases was asked since the last, and so how
/// many the server answers, which it says to the cluster where that
/// has changed by an eighth or more. And where it answers far more
/// than the others, some of its databases are given to the server
/// that answers the fewest (`to_give`, `give`).
///
/// A server that has little to do reads nothing of the others for
/// this, and writes nothing: a cluster nobody uses costs nothing.
fn balancing(state: &Arc<State>) -> tokio::task::JoinHandle<()> {
    let every = state.cluster.as_ref().expect("a server in a cluster").balance;
    let state = Arc::downgrade(state);
    tokio::spawn(async move {
        // How many requests each database had had at the last look.
        let mut seen: HashMap<String, u64> = HashMap::new();
        let mut looked = std::time::Instant::now();
        // The server last given a database: nothing more is given
        // until it has said what it answers since, or it was given
        // more than it should have.
        let mut given: Option<Given> = None;
        let mut gave: Gave = HashMap::new();
        let mut growing = Growing::default();
        loop {
            tokio::time::sleep(every).await;
            let Some(state) = state.upgrade() else { return };
            let Some(cluster) = &state.cluster else { return };
            if cluster.stopping.load(Ordering::Relaxed) {
                return;
            }
            let took = (looked.elapsed().as_millis() as u64).max(1);
            looked = std::time::Instant::now();
            let now: HashMap<String, u64> = cluster.uses.lock().unwrap().iter().map(|(name, activity)| (name.clone(), activity.requests.load(Ordering::Relaxed))).collect();
            // One that was not here at the last look is asked nothing
            // yet, as far as this knows.
            let mine: Vec<(String, u64)> = now.iter().map(|(name, had)| (name.clone(), seen.get(name).map_or(0, |before| had.saturating_sub(*before) * 1000 / took))).collect();
            seen = now;
            let rate = mine.iter().map(|(_, rate)| rate).sum::<u64>();
            if let Some(rate) = to_say(rate, cluster.rate.load(Ordering::Relaxed)) {
                cluster.rate.store(rate, Ordering::Relaxed);
                cluster.changed.notify_one();
            }
            // What each shard here holds and commits, said where that
            // changed; and a shard split, or two merged, for it.
            if cluster.split_bytes > 0 || cluster.split_commits > 0 {
                grow(&state, &mut growing, took).await;
            }
            let rate = cluster.rate.load(Ordering::Relaxed);
            // An order stays where it is: it is asked by its shards'
            // servers, and little. So does a database given to this
            // server a moment ago.
            let movable = {
                let mut came = cluster.came.lock().unwrap();
                came.retain(|_, at| at.elapsed() < WAIT_MOST);
                let merging = cluster.to_be_merged.lock().unwrap();
                staying(mine, &came).into_iter().filter(|(name, _)| !merging.contains(name)).collect::<Vec<_>>()
            };
            // Said, where it changed: a busiest server with nothing to
            // give would else keep every other from giving.
            let keeps_all = !movable.iter().any(|(_, asked)| *asked > 0);
            if cluster.keeps_all.swap(keeps_all, Ordering::Relaxed) != keeps_all {
                cluster.changed.notify_one();
            }
            if rate < cluster.worth_balancing {
                continue;
            }
            gave.retain(|_, (_, _, at)| at.elapsed() < WAIT_MOST);
            let asked: HashMap<String, u64> = movable.iter().cloned().collect();
            let (catalog, me, counted, worth) = (cluster.catalog.clone(), cluster.node.clone(), gave.clone(), cluster.worth_balancing);
            let Ok((waiting, chosen)) = blocking(move || {
                let chosen = choose(&catalog, &me, rate, &movable, &mut given, &counted, worth);
                (given, chosen)
            })
            .await
            else {
                given = None;
                continue;
            };
            given = waiting;
            let Some((to, names, said)) = chosen else { continue };
            for name in names {
                match give(&state, &name, &to).await {
                    Ok(()) => {
                        eprintln!("database: cluster: {name:?} is given to {to}, which has less to do");
                        let at = std::time::Instant::now();
                        given = Some(Given { to: to.clone(), said, at });
                        let counted = gave.entry(to.clone()).or_insert((said, 0, at));
                        counted.1 += asked.get(&name).copied().unwrap_or(0);
                        counted.2 = at;
                    }
                    // In the middle of a transaction, or gone meanwhile:
                    // it stays, and is looked at again.
                    Err(e) if matches!(e.code, ErrorCode::LockTimeout | ErrorCode::NotFound) => {}
                    Err(e) => eprintln!("database: cluster: {name:?} could not be given to {to}: {}", e.message),
                }
            }
        }
    })
}

/// How many looks in a row a shard is past what splits it before it
/// is split: one look can be a burst.
const HOT_LOOKS: u32 = 2;
/// How many looks in a row two shards are under what merges them
/// before they are merged: a minute, at five seconds a look. With the
/// quarter of `split_bytes` and `split_commits` that merges them, the
/// margin that keeps shards from being split and merged back and forth.
const QUIET_LOOKS: u32 = 12;

/// What a server keeps between its looks of what its shards hold and
/// commit.
#[derive(Default)]
pub(crate) struct Growing {
    /// How many transactions each shard had committed at the last look.
    commits: HashMap<String, u64>,
    /// For each shard, how many looks in a row it was past what splits
    /// it, and under what merges it.
    hot: HashMap<String, u32>,
    quiet: HashMap<String, u32>,
    /// For each sharded database, the version of its map at the last
    /// look that read it, since when this server has seen it so, and
    /// the bits of its shards by it.
    maps: HashMap<String, (u64, std::time::Instant, Vec<u8>)>,
}

/// Whether a shard that holds `bytes` and commits `commits` a second is
/// past what splits it.
fn past(bytes: u64, commits: u64, split_bytes: u64, split_commits: u64) -> bool {
    (split_bytes > 0 && bytes >= split_bytes) || (split_commits > 0 && commits >= split_commits)
}

/// Whether it is under what merges it: a quarter of both, of those
/// that are set.
fn under(bytes: u64, commits: u64, split_bytes: u64, split_commits: u64) -> bool {
    (split_bytes > 0 || split_commits > 0) && (split_bytes == 0 || bytes <= split_bytes / 4) && (split_commits == 0 || commits <= split_commits / 4)
}

/// Which shard of a sharded database whose shards hold `bits` is split,
/// where the shards numbered `hot` are past what splits them: the next
/// in the order its shards are split in, the one of fewest bits and of
/// these the lowest number, where a shard of those fewest bits is hot.
///
/// Shards are split in that order alone, as `database shard` splits
/// them, so that every number below the count is a shard: the maps
/// every client reads have no other shape. A key's hash spreads rows
/// over the shards in proportion to the keys each holds, so the shards
/// of fewest bits, which hold the most, are the first to be hot.
pub(crate) fn to_split(bits: &[u8], hot: &[u32]) -> Option<(u32, u8)> {
    let fewest = *bits.iter().min()?;
    if bits.len() >= MOST_SHARDS as usize || fewest >= 31 || !hot.iter().any(|n| bits.get(*n as usize) == Some(&fewest)) {
        return None;
    }
    let next = bits.iter().position(|b| *b == fewest)? as u32;
    Some((next, fewest))
}

/// Which two shards of a sharded database whose shards hold `bits` are
/// merged, if they are quiet: the last, and the one it was split from,
/// whose number differs from it in its highest bit. Returns the last,
/// its sibling and their bits. The reverse of `to_split`, so that the
/// map keeps its shape.
pub(crate) fn to_merge(bits: &[u8]) -> Option<(u32, u32, u8)> {
    let last = bits.len().checked_sub(1)? as u32;
    let b = bits[last as usize];
    if last == 0 || b == 0 || last >> (b - 1) != 1 {
        return None;
    }
    let sibling = last - (1 << (b - 1));
    (bits[sibling as usize] == b).then_some((last, sibling, b))
}

/// What a server's look does of the shards it has (`balancing`): says
/// what each holds and commits where that has changed by an eighth,
/// splits a shard past what splits one (`to_split`), and merges two
/// that are quiet (`to_merge`), giving the last of them to the server
/// that has the other where that is not this one.
async fn grow(state: &Arc<State>, growing: &mut Growing, took: u64) {
    let cluster = state.cluster.as_ref().expect("a server in a cluster");
    let (split_bytes, split_commits) = (cluster.split_bytes, cluster.split_commits);
    let shards: Vec<(String, Arc<database_engine::db::Database>)> = state
        .engine
        .names()
        .into_iter()
        .filter(|name| database_engine::engine::sharded_of(name).is_some_and(|database| *name != database_engine::engine::order_name(database)))
        .filter(|name| !cluster.deposed.lock().unwrap().contains(name) && !cluster.is_arriving(name))
        .filter_map(|name| Some((name.clone(), state.engine.database(&name).ok()?)))
        .collect();
    let mut figures = Vec::new();
    let mut commits = HashMap::new();
    for (name, db) in &shards {
        let now = db.commits();
        let rate = growing.commits.get(name).map_or(0, |before| now.saturating_sub(*before) * 1000 / took);
        commits.insert(name.clone(), now);
        figures.push(ShardSaid { name: name.clone(), bytes: db.size(), commits: rate });
    }
    growing.commits = commits;
    growing.hot.retain(|name, _| figures.iter().any(|said| said.name == *name));
    growing.quiet.retain(|name, _| figures.iter().any(|said| said.name == *name));
    growing.maps.retain(|database, _| figures.iter().any(|said| database_engine::engine::sharded_of(&said.name) == Some(database.as_str())));
    // A last shard given here to be merged, arriving or come a moment
    // ago, beside its sibling: the sibling stays here meanwhile, which
    // placement would otherwise give away for this server having both.
    // From when the last begins to arrive, which from a store can take
    // longer than a look.
    // And either of two to be merged, quiet here for `QUIET_LOOKS`, is
    // not given away by placement: its pair is given to its server, or
    // it to the pair's, to be merged, and a server given the one would
    // otherwise give away the other it had, for the giver having none.
    let mut to_be_merged = std::collections::HashSet::new();
    for (database, (_, _, bits)) in &growing.maps {
        let Some((last, sibling, _)) = to_merge(bits) else { continue };
        let (last, sibling) = (database_engine::engine::shard_name(database, last), database_engine::engine::shard_name(database, sibling));
        for name in [&last, &sibling] {
            if growing.quiet.get(name).is_some_and(|looks| *looks >= QUIET_LOOKS) {
                to_be_merged.insert(name.clone());
            }
        }
        let mut came = cluster.came.lock().unwrap();
        let coming = cluster.is_arriving(&last) || came.get(&last).is_some_and(|at| at.elapsed() < WAIT_MOST);
        if coming && figures.iter().any(|said| said.name == sibling) {
            let at = came.get(&last).copied().unwrap_or_else(std::time::Instant::now);
            came.entry(sibling).or_insert(at);
        }
    }
    *cluster.to_be_merged.lock().unwrap() = to_be_merged;
    for said in &figures {
        let (hot, quiet) = (past(said.bytes, said.commits, split_bytes, split_commits), under(said.bytes, said.commits, split_bytes, split_commits));
        *growing.hot.entry(said.name.clone()).or_default() = if hot { growing.hot.get(&said.name).copied().unwrap_or(0) + 1 } else { 0 };
        *growing.quiet.entry(said.name.clone()).or_default() = if quiet { growing.quiet.get(&said.name).copied().unwrap_or(0) + 1 } else { 0 };
    }
    // Said, rounded so that what barely moves is not written again.
    let rounded: Vec<ShardSaid> = figures.iter().map(|said| ShardSaid { name: said.name.clone(), bytes: if said.bytes < 1 << 20 { 0 } else { said.bytes }, commits: if said.commits < WORTH_SAYING { 0 } else { said.commits } }).collect();
    {
        let mut kept = cluster.shards_said.lock().unwrap();
        let moved = |a: u64, b: u64| a.abs_diff(b) * 8 >= a.max(b) && a != b;
        let changed = kept.len() != rounded.len() || kept.iter().zip(&rounded).any(|(was, now)| was.name != now.name || moved(was.bytes, now.bytes) || moved(was.commits, now.commits));
        if changed {
            *kept = rounded;
            cluster.changed.notify_one();
        }
    }
    // The sharded databases this server has a shard of that is hot, or
    // has been quiet for long enough: only those are looked at further.
    let mut databases: Vec<&str> = figures
        .iter()
        .filter(|said| growing.hot.get(&said.name).is_some_and(|looks| *looks >= HOT_LOOKS) || growing.quiet.get(&said.name).is_some_and(|looks| *looks >= QUIET_LOOKS))
        .filter_map(|said| database_engine::engine::sharded_of(&said.name))
        .collect();
    databases.sort_unstable();
    databases.dedup();
    let number_of = |name: &str| name.rsplit_once(database_engine::engine::SHARD_SEPARATOR).and_then(|(_, number)| number.parse::<u32>().ok());
    for database in databases.into_iter().map(str::to_string).collect::<Vec<_>>() {
        let (catalog, asked) = (cluster.catalog.clone(), database.clone());
        let Ok(Ok(Some(record))) = blocking(move || catalog.read(&asked)).await else { continue };
        if !record.sharded() {
            continue;
        }
        let seen = growing.maps.entry(database.clone()).or_insert((record.map, std::time::Instant::now(), record.shards.clone()));
        if seen.0 != record.map {
            *seen = (record.map, std::time::Instant::now(), record.shards.clone());
        }
        let settled = seen.1.elapsed() >= WAIT_MOST;
        let here: Vec<(u32, &ShardSaid)> = figures.iter().filter(|said| database_engine::engine::sharded_of(&said.name) == Some(database.as_str())).filter_map(|said| Some((number_of(&said.name)?, said))).collect();
        let hot: Vec<u32> = here.iter().filter(|(_, said)| growing.hot.get(&said.name).is_some_and(|looks| *looks >= HOT_LOOKS)).map(|(n, _)| *n).collect();
        let forget = |growing: &mut Growing| {
            for (_, said) in &here {
                growing.hot.remove(&said.name);
                growing.quiet.remove(&said.name);
            }
        };
        if let Some((next, bits)) = to_split(&record.shards, &hot) {
            let name = database_engine::engine::shard_name(&database, next);
            let split = if here.iter().any(|(n, _)| *n == next) {
                crate::split::split(state, &database, next, bits).await
            } else {
                // Its server splits it: the next is not hot itself there.
                cluster.peers.forget(&name);
                cluster.peers.ask_once(state, &name, &database_protocol::message::Request::Shard(database_protocol::message::Shard::Split { number: next, bits }), 1).await.map(drop)
            };
            let why = here.iter().filter(|(n, _)| hot.contains(n) && record.shards.get(*n as usize) == Some(&bits)).map(|(_, said)| format!("{:?} holds {} MB and commits {} a second", said.name, said.bytes >> 20, said.commits)).next().unwrap_or_default();
            match split {
                Ok(()) => eprintln!("database: cluster: {name:?} is split, as {why}"),
                Err(e) => eprintln!("database: cluster: {name:?} could not be split: {}", e.message),
            }
            // Its halves are counted afresh; the other shards as they
            // were, so that the next in order, hot too, is split at the
            // next look.
            growing.hot.remove(&name);
            growing.quiet.remove(&name);
            continue;
        }
        // Nothing is merged within a minute of its map changing, as this
        // server saw it: shards just split are quiet while their writers
        // wait on a split or a move of another, and are not merged back.
        if !settled {
            continue;
        }
        let Some((last, sibling, bits)) = to_merge(&record.shards) else { continue };
        let Some((_, last_said)) = here.iter().find(|(n, _)| *n == last) else { continue };
        let sibling_here = here.iter().find(|(n, _)| *n == sibling).map(|(_, said)| said.name.clone());
        // The last given to this server a moment ago, beside its sibling,
        // quiet here too: its giver found it quiet for `QUIET_LOOKS`, and
        // gave it here to be merged. It waits a look of its own (the
        // first counts no commits), and its sibling stays here meanwhile.
        let came = cluster.came.lock().unwrap().get(&last_said.name).copied().filter(|at| at.elapsed() < WAIT_MOST);
        let given_to_merge = matches!((came, &sibling_here), (Some(_), Some(sibling)) if growing.quiet.get(sibling).is_some_and(|looks| *looks >= QUIET_LOOKS));
        if !growing.quiet.get(&last_said.name).is_some_and(|looks| *looks >= if given_to_merge { 2 } else { QUIET_LOOKS }) {
            continue;
        }
        let sibling_name = database_engine::engine::shard_name(&database, sibling);
        if sibling_here.as_ref().is_some_and(|name| growing.quiet.get(name).is_some_and(|looks| *looks > 0)) {
            match crate::split::merge(state, &database, last, bits).await {
                Ok(true) => eprintln!("database: cluster: {:?} is merged into {sibling_name:?}, both holding and committing little", last_said.name),
                Ok(false) => {}
                Err(e) => eprintln!("database: cluster: {:?} could not be merged into {sibling_name:?}: {}", last_said.name, e.message),
            }
            forget(growing);
            continue;
        }
        // The sibling on another server, quiet by what that one says:
        // the last is given to it, which merges them at its own looks.
        let (catalog, asked) = (cluster.catalog.clone(), sibling_name.clone());
        let Ok(Ok((Some(at), said))) = blocking(move || Ok::<_, io::Error>((catalog.read(&asked)?.filter(|record| record.loaded && !record.node.is_empty()), catalog.shards()?))).await else { continue };
        let quiet = said.iter().any(|(node, said)| *node == at.node && said.name == sibling_name && under(said.bytes, said.commits, split_bytes, split_commits));
        if quiet && at.node != cluster.node {
            match give(state, &last_said.name, &at.node).await {
                Ok(()) => eprintln!("database: cluster: {:?} is given to {}, to be merged into {sibling_name:?} there", last_said.name, at.node),
                Err(e) => eprintln!("database: cluster: {:?} could not be given to {} to be merged: {}", last_said.name, at.node, e.message),
            }
            forget(growing);
        }
    }
}

/// Gives the named database to the server `to`: it is let go as
/// `detach` lets it go, with a record that gives it to `to`, and is
/// asked for there at once, so that it is awake when its clients come
/// to it.
///
/// Its pages go to the archive first, while it still answers. What is
/// left for when it does not is what was written meanwhile, and it
/// refuses writes for as long as that and the other server's taking it
/// up take.
pub(crate) async fn give(state: &Arc<State>, name: &str, to: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    // One whose log other servers keep goes by having `to` keep it too,
    // and take it over: nothing goes to the archive while it is held.
    if let Some(leading) = cluster.following.leading_of(name) {
        match hand_over(state, name, to, &leading).await {
            Ok(()) => return Ok(()),
            // Nothing was given: through the archive, as any other.
            Err(e) if e.code != ErrorCode::LockTimeout => eprintln!("database: cluster: {name:?} is not handed to {to} by its log ({}): it is given through the archive", e.message),
            Err(e) => return Err(e),
        }
    }
    {
        let _turn = cluster.turn(name).await;
        let (work, asked, target) = (state.clone(), name.to_string(), to.to_string());
        blocking(move || {
            work.engine.database(&asked).and_then(|db| db.checkpoint().map(drop)).map_err(|e| e.into_db())?;
            let gone = let_go_to(&work, &asked, true, false, Some(&target));
            crate::memory::settle_again();
            gone
        })
        .await??;
    }
    cluster.peers.forget(name);
    let _ = cluster.peers.ask(state, name, &database_protocol::message::Request::Ping, 1).await;
    Ok(())
}

/// How long a database that is handed to another server by its log
/// waits, held, for that server to say it has the last of it.
const HANDED_WAIT: Duration = Duration::from_secs(2);

/// Gives the database `name`, whose log this server keeps on followers
/// (`leading`), to the server `to` by its log (`docs/SCALING.md`,
/// section 7): `to` is made one of its followers, if it is not, while
/// the database answers (`Following::replace`); then the database is
/// held, `to` is waited for until it has every commit, and one write of
/// the record gives it the database in the next term, with this server
/// among its followers in place of `to`. `to` takes it up as a server
/// that takes a database over does, from the archive's pages and the
/// copy of the log it keeps; nothing of the log goes to the archive
/// while writes wait. Writes wait for the hold, the last commits to
/// reach `to`, the record and `to` taking it up.
///
/// An error before the record is written leaves the database here,
/// answering as before.
async fn hand_over(state: &Arc<State>, name: &str, to: &str, leading: &Arc<crate::follow::Leading>) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    let followers = leading.followers();
    if !followers.iter().any(|node| node == to) {
        // In place of a follower that is not `to`: the last named, as
        // the copies stay three.
        let out: Vec<String> = followers.iter().rev().take(1).cloned().collect();
        if !cluster.following.replace(state, leading, &out, Some(vec![to.to_string()]), false).await? {
            return Err(DbError::new(ErrorCode::Unavailable, format!("the record of {name:?} changed while {to} was given its log")));
        }
    }
    let _turn = cluster.turn(name).await;
    let db = state.engine.database(name).map_err(|e| e.into_db())?;
    let wait = GIVE_WAIT.min(state.config.lock_wait);
    let version = {
        let db = db.clone();
        blocking(move || db.hold(wait)).await?.map_err(|e| e.into_db())?
    };
    let made = async {
        {
            let db = db.clone();
            blocking(move || db.settle(version)).await?.map_err(|e| e.into_db())?;
        }
        if !cluster.following.until_kept_by(leading, to, HANDED_WAIT).await {
            return Err(DbError::new(ErrorCode::Unavailable, format!("{to} did not have the last of the log of {name:?} within {HANDED_WAIT:?}")));
        }
        let (catalog, asked, me, to, history) = (cluster.catalog.clone(), name.to_string(), cluster.node.clone(), to.to_string(), leading.history().to_string());
        let roles = roles_of(&db);
        blocking(move || {
            let Some(now) = catalog.read(&asked).map_err(io_error)?.filter(|now| now.node == me && now.loaded && now.history == history && now.followers.contains(&to)) else {
                return Err(DbError::new(ErrorCode::Unavailable, format!("the record of {asked:?} changed while it was handed to {to}")));
            };
            let followers: Vec<String> = now.followers.iter().filter(|node| **node != to).cloned().chain([me.clone()]).collect();
            let next = Record { epoch: now.epoch + 1, node: to.clone(), loaded: false, term: now.term + 1, followers, last: String::new(), roles, ..now.clone() };
            match catalog.swap(&asked, now.epoch, &next).map_err(io_error)? {
                true => Ok(()),
                false => Err(DbError::new(ErrorCode::Unavailable, format!("the record of {asked:?} changed while it was handed to {to}"))),
            }
        })
        .await?
    }
    .await;
    if let Err(e) = made {
        db.release();
        return Err(e);
    }
    // Another's from here on: nobody is answered from this copy, its
    // commits wait for no follower, and `to` is asked for it at once.
    cluster.depose(name);
    cluster.following.hand_over(name, true);
    cluster.peers.forget(name);
    {
        let (state, name) = (state.clone(), name.to_string());
        tokio::spawn(async move {
            let Some(cluster) = &state.cluster else { return };
            let _ = cluster.peers.ask(&state, &name, &database_protocol::message::Request::Ping, 1).await;
        });
    }
    // What this server has of it goes to the archive, as the history it
    // was, which the server it went to carries on.
    let (work, asked) = (state.clone(), name.to_string());
    blocking(move || {
        let cluster = work.cluster.as_ref().unwrap();
        if let Err(e) = work.engine.detach_database(&db, false) {
            eprintln!("database: cluster: {asked:?} was handed over by its log, and its file here could not be let go: {e}");
        }
        let _ = work.access.lock().unwrap().remove(&asked);
        work.gates.lock().unwrap().remove(&asked);
        cluster.following.stop(&asked);
        cluster.gone(&asked);
        cluster.undepose(&asked);
        crate::memory::settle_again();
    })
    .await?;
    eprintln!("database: cluster: {name:?} is handed to {to} by its log");
    Ok(())
}

/// `detach`, by whoever has the database's turn. With `record` false
/// the cluster's record is left as it is: for a copy that the record
/// does not give to this server. With `warm` false its file is not kept
/// here, and whichever server has the fewest databases is given it
/// when it is next asked for.
pub(crate) fn let_go(state: &Arc<State>, name: &str, record: bool, warm: bool) -> DbResult<()> {
    let_go_to(state, name, record, warm, None)
}

/// `let_go`, and with `to` the record gives the database to that server,
/// to be taken up there when it is next asked for. A writer
/// in the middle of a transaction is then waited for no longer than a
/// moment, since the database refuses every other write meanwhile: it
/// stays here, to be given another time.
fn let_go_to(state: &Arc<State>, name: &str, record: bool, warm: bool, to: Option<&str>) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    let db = state.engine.database(name).map_err(|e| e.into_db())?;
    // No write from here on: what the archive is handed is all of it.
    let version = db.hold(if to.is_some() { GIVE_WAIT.min(state.config.lock_wait) } else { state.config.lock_wait }).map_err(|e| e.into_db())?;
    // One that another server took over is handed over as it is,
    // without the servers that kept its log, which keep another's now.
    // Not with a commit on its way to them, though: its client would
    // be answered that it is made, in a database that never had it.
    // That commit fails, and stops the database (`deposed`).
    let handing = cluster.deposed.lock().unwrap().contains(name);
    if handing {
        if !db.is_settled(version) {
            db.release();
            return Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} was taken over in the middle of a commit")));
        }
        cluster.following.hand_over(name, true);
    }
    let size = std::fs::metadata(state.config.data_dir.join(format!("{name}.db"))).map_or(u64::MAX, |file| file.len());
    // Kept, if it is this server's to keep, not more than it keeps, and
    // read by nobody now: a file that is kept may be opened and written
    // again, and a request still reading it must find it as it was. A
    // file that is not kept is read on by whoever has it open.
    // A request that was just answered is counted until its task has
    // let go of it, a moment after its client read the answer and may
    // have asked for this: so a moment is waited before a file is given
    // up for being read. Not for a dump, which takes as long as its
    // client does.
    let keep = record && warm && size <= cluster.warm;
    let waited = std::time::Instant::now();
    while keep && cluster.is_read(name) && !cluster.is_read_whole(name) && waited.elapsed() < Duration::from_millis(250) {
        std::thread::sleep(Duration::from_millis(1));
    }
    // What each role's password is known by, for the record: read while
    // the database is here and takes no more changes, and once every
    // commit is there to be read. The last may be a change of the roles.
    let gone = db.settle(version).and_then(|()| {
        let roles = roles_of(&db);
        let (history, keep) = state.engine.detach_database_with(&db, || keep && !cluster.is_read(name))?;
        Ok((history, keep, roles))
    });
    let (history, keep, roles) = match gone {
        Ok(gone) => gone,
        Err(e) => {
            // Written to again, a commit waits for its followers again.
            if handing {
                cluster.following.hand_over(name, false);
            }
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
    cluster.following.stop(name);
    if !record {
        return Ok(());
    }
    for _ in 0..64 {
        // Another's, if it was taken by force meanwhile: the record is
        // then the taker's.
        let Some(now) = cluster.catalog.read(name).map_err(io_error)?.filter(|now| now.node == cluster.node) else { return Ok(()) };
        // Given to a server, it is that one's from here on: one that
        // greets this server for it meanwhile is sent there, and
        // does not have it taken up here again. As a router gives a
        // database (`route::placed`): if that server does not take
        // it up, a router gives it to another.
        let last = if keep { cluster.node.clone() } else { String::new() };
        let free = Record { epoch: now.epoch + 1, node: to.unwrap_or_default().to_string(), loaded: false, history: history.clone(), note: note.clone(), dropped: false, roles: roles.clone(), last, shards: Vec::new(), map: 0, copies: now.copies, followers: now.followers.clone(), term: now.term, split: Vec::new(), alone: 0 };
        if cluster.catalog.swap(name, now.epoch, &free).map_err(io_error)? {
            return Ok(());
        }
        // Written meanwhile, by a change of its followers, or by one who
        // noted what the database was (`noted`): read again.
    }
    Err(DbError::new(ErrorCode::Unavailable, format!("the cluster's record of {name:?} changes faster than it can be brought up to date")))
}

/// Lets the held shard `name` go from this server once it was split: its
/// last commits to the archive, under its own history, which its halves
/// carry on, and its files from here. Nobody was answered from it since
/// the split (`Cluster::depose`); from here on its name is the half's.
pub(crate) fn let_go_held(state: &Arc<State>, name: &str) {
    let cluster = state.cluster.as_ref().unwrap();
    if let Ok(db) = state.engine.database(name) {
        if let Err(e) = state.engine.detach_database(&db, false) {
            eprintln!("database: cluster: the shard {name:?} was split, and its file could not be let go: {e}");
        }
        // What a database lets go of when it is dropped grows with its
        // size: not while the halves wait to be taken up.
        std::thread::spawn(move || drop(db));
    }
    state.gates.lock().unwrap().remove(name);
    cluster.following.stop(name);
    cluster.undepose(name);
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
    kept.sort_unstable();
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

/// `note_local` of one database.
pub(crate) fn note(state: &Arc<State>, name: &str) -> DbResult<()> {
    // Again if another noted the same database meanwhile, with what it
    // read before this one's change: the record ends as the database is.
    for _ in 0..64 {
        if noted(state, name, true)? {
            // A database was made, or what the cluster knows of one
            // changed: what that ran is run again at the next.
            crate::memory::settle_again();
            return Ok(());
        }
    }
    Err(DbError::new(ErrorCode::Unavailable, format!("the cluster's record of {name:?} changes faster than it can be brought up to date")))
}

/// `note` of a database whose roles changed, which the record holds so
/// that a role's password is checked before the database is woken, or
/// said to be elsewhere, for it.
///
/// Whoever lets a database go reads its roles once it takes no more
/// changes, so a change made before is in the record they write: a
/// database that has gone from here, or is going, is left to them. The
/// database's turn is not waited for: a merge has it while it waits for
/// the order to be rid of the very change that is noted here.
pub(crate) fn note_change(state: &Arc<State>, name: &str) -> DbResult<()> {
    let Some(cluster) = &state.cluster else { return Ok(()) };
    for _ in 0..64 {
        if noted(state, name, false)? || cluster.catalog.read(name).map_err(io_error)?.is_none_or(|now| now.node != cluster.node) {
            return Ok(());
        }
    }
    Err(DbError::new(ErrorCode::Unavailable, format!("the cluster's record of {name:?} changes faster than it can be brought up to date")))
}

/// Brings the catalog up to the roles the shard `name`, which this
/// server has, was given by the order: its own record, and for the first
/// shard, which every sharded database has, the database's too, which a
/// connection to the database is checked against.
///
/// By whoever has the shard, from what the shard has: so the record
/// follows the order of the changes, however many servers ask for them,
/// and also where the one that asked is gone, since whoever finishes the
/// change has the shard record its outcome. That is not answered before
/// this is done (`Turns::unnoted`).
pub(crate) fn note_shard(state: &Arc<State>, name: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("a shard is in a cluster");
    let turns = cluster.turns_of(name);
    let changed = turns.changed.load(Ordering::SeqCst);
    // One that was counted may be on its way to the disk still, and is
    // read only once it is there.
    if let Ok(db) = state.engine.database(name) {
        db.settle(db.latest_version()).map_err(|e| e.into_db())?;
    }
    note_change(state, name)?;
    if let Some(database) = database_engine::engine::sharded_of(name).filter(|database| name == database_engine::engine::shard_name(database, 0)) {
        note_first_shard(state, name, database)?;
    }
    turns.noted.fetch_max(changed, Ordering::SeqCst);
    Ok(())
}

/// Writes the roles of `name`, the first shard of `database`, to the
/// database's record.
fn note_first_shard(state: &Arc<State>, name: &str, database: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("a shard is in a cluster");
    for _ in 0..64 {
        // The database's record, then that the shard is this server's,
        // then its roles: they hold every change that was in the record
        // when it was read, and one noted since has it refused.
        let Some(now) = cluster.catalog.read(database).map_err(io_error)?.filter(Record::sharded) else { return Ok(()) };
        let here = cluster.catalog.read(name).map_err(io_error)?.is_some_and(|shard| shard.node == cluster.node && shard.loaded);
        // Else whoever has it notes them, as it takes it up.
        let Some(db) = state.engine.database(name).ok().filter(|_| here) else {
            return Err(DbError::new(ErrorCode::Unavailable, format!("{name:?} went from this server before a change of its roles was noted; reconnect")));
        };
        let roles = roles_of(&db);
        if roles == now.roles || cluster.catalog.swap(database, now.epoch, &Record { epoch: 0, roles, ..now }).map_err(io_error)? {
            return Ok(());
        }
    }
    Err(DbError::new(ErrorCode::Unavailable, format!("the cluster's record of {database:?} changes faster than it can be brought up to date")))
}

/// `note_shard`, for the first shard of a sharded database as this
/// server takes it up: the one that had it may have been lost between a
/// change and the note of it. Where it fails, it is done before the
/// shard next answers for an outcome.
fn note_taken_up(state: &Arc<State>, name: &str) {
    if database_engine::engine::sharded_of(name).is_none_or(|database| name != database_engine::engine::shard_name(database, 0)) {
        return;
    }
    state.cluster.as_ref().expect("a shard is in a cluster").turns_of(name).changed.fetch_add(1, Ordering::SeqCst);
    if let Err(e) = note_shard(state, name) {
        eprintln!("database: cluster: the roles of {name:?} are not in its database's record yet: {e}");
    }
}

/// One try of `note`: false if the record was replaced by another
/// between its being read and its being written, or the database changed
/// before it was written. With `remove_here` false,
/// also where the record is another server's or nobody's: the copy here
/// is left for the caller, who reads the record again.
fn noted(state: &Arc<State>, name: &str, remove_here: bool) -> DbResult<bool> {
    let Some(cluster) = &state.cluster else { return Ok(true) };
    // The record first, and then what the database is: a change made
    // since the record was read has it written after this one read it, and
    // what is written here, as it was before that change, is refused.
    let now = cluster.catalog.newest(name).map_err(io_error)?;
    // Taken over, or being dropped: no longer this server's to enter in
    // the catalog, nor to remove here, which whoever found it so does.
    if cluster.deposed.lock().unwrap().contains(name) {
        return Ok(true);
    }
    let Ok(db) = state.engine.database(name) else { return Ok(true) };
    let history = state.engine.history_of(name).unwrap_or_default();
    let note = state.access.lock().unwrap().note(name);
    let roles = roles_of(&db);
    // What the record says of where its log is kept stays as it is.
    let (copies, followers, term) = now.as_ref().filter(|now| !now.dropped).map_or((0, Vec::new(), 0), |now| (now.copies, now.followers.clone(), now.term));
    let mine = Record { epoch: 0, node: cluster.node.clone(), loaded: true, history: history.clone(), note: note.clone(), dropped: false, roles: roles.clone(), last: String::new(), shards: Vec::new(), map: 0, copies, followers, term, split: Vec::new(), alone: 0 };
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
    let written = match now {
        Some(now) if !now.dropped && now.node == cluster.node && now.history == history && now.note == note && now.roles == roles && now.loaded => {
            cluster.activity(state, name);
            return Ok(true);
        }
        Some(now) if !now.dropped && now.node == cluster.node => cluster.catalog.swap(name, now.epoch, &mine).map_err(io_error)?,
        Some(now) if !now.dropped => {
            if !remove_here {
                return Ok(false);
            }
            remove(Some(&now));
            return Err(DbError::new(ErrorCode::AlreadyExists, format!("the cluster already has a database {name:?}, {}: the one made here was removed", if now.node.is_empty() { "in its archive".to_string() } else { format!("at {}", now.node) })));
        }
        other => {
            let after = other.map_or(0, |dropped| dropped.epoch);
            if !cluster.catalog.swap(name, after, &mine).map_err(io_error)? {
                if !remove_here {
                    return Ok(false);
                }
                remove(cluster.catalog.read(name).ok().flatten().as_ref());
                return Err(DbError::new(ErrorCode::AlreadyExists, format!("the cluster already has a database {name:?}: the one made here was removed")));
            }
            true
        }
    };
    // Watched for whether it is used from here on, and not from when
    // it was first here: a database is the cluster's once its record
    // is written, which takes what the catalog's store takes, and one
    // that is not yet the cluster's is not let go for having had no
    // request meanwhile.
    if written {
        cluster.activity(state, name);
    }
    // A change that put back what the record held, as the dropping of a
    // role that was being noted here does, found nothing to write.
    Ok(written && state.access.lock().unwrap().note(name) == note && roles_of(&db) == roles)
}

/// The roles of a database and what each one's password is known by,
/// as a record holds them.
pub(crate) fn roles_of(db: &Arc<database_engine::db::Database>) -> Vec<(String, Vec<u8>)> {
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
    // The log of a part of a sharded database is kept on three servers,
    // where the cluster has that many when the part is made.
    // The log of a sharded database's part is kept on three servers,
    // where there are three and this server was not told otherwise.
    let copies = if database_engine::engine::sharded_of(name).is_some() && copies_for(cluster)? { 3 } else { 0 };
    let mine = Record { epoch: 0, node: cluster.node.clone(), loaded: false, history: String::new(), note: Vec::new(), dropped: false, roles: Vec::new(), last: String::new(), shards: Vec::new(), map: 0, copies, followers: Vec::new(), term: 0, split: Vec::new(), alone: 0 };
    cluster.catalog.swap(name, now.map_or(0, |dropped| dropped.epoch), &mine).map_err(io_error)
}

/// The most shards a sharded database is made with.
pub const MOST_SHARDS: u32 = 1024;

/// Whether a part of a sharded database made now has its log on three
/// servers: where this server is told so, and the cluster has three.
/// The servers to keep a database's log beside one in zone `zone`,
/// `count` of them, from `nodes` and the zone each is in: at each pick,
/// one in a zone that none of the copies is in yet where there is one,
/// so that the three are in three zones where the cluster has three;
/// among those, one that `kept` names, which holds the log already, in
/// its order there; and then by the order of `nodes`.
pub(crate) fn followers_for(zone: &str, count: usize, kept: &[String], nodes: &[(String, String)]) -> Vec<String> {
    let mut zones = vec![zone];
    let mut left: Vec<&(String, String)> = nodes.iter().collect();
    let mut chosen = Vec::new();
    while chosen.len() < count {
        let pick = left.iter().enumerate().min_by_key(|(at, (node, zone))| (zones.contains(&zone.as_str()), kept.iter().position(|kept| kept == node).unwrap_or(usize::MAX), *at)).map(|(at, _)| at);
        let Some(pick) = pick else { break };
        let (node, zone) = left.remove(pick);
        zones.push(zone);
        chosen.push(node.clone());
    }
    chosen
}

/// Of the followers of a database whose server is in zone `zone`, one
/// to give its copy to a server in a zone none of the copies is in,
/// where there is such a server among `nodes` and the follower shares
/// its zone with the server or with the other follower: the copies are
/// then in one zone more. None where they are in as many zones as they
/// can be.
pub(crate) fn out_of_place(zone: &str, followers: &[String], nodes: &[(String, String)]) -> Option<String> {
    let zone_of = |node: &String| nodes.iter().find(|(named, _)| named == node).map_or("", |(_, zone)| zone.as_str());
    let mut held = vec![zone];
    held.extend(followers.iter().map(zone_of));
    let elsewhere = nodes.iter().any(|(node, zone)| !followers.contains(node) && !held.contains(&zone.as_str()));
    if !elsewhere {
        return None;
    }
    // The last of those that share a zone: the first of two in one
    // zone stays.
    followers.iter().enumerate().rev().find(|(at, follower)| held[..*at + 1].contains(&zone_of(follower))).map(|(_, follower)| follower.clone())
}

/// Whether the copies of a log, one on a server in zone `zone` and the
/// others on `after`, are in more zones than with the others on
/// `before`; `nodes` gives each server's zone.
pub(crate) fn in_more_zones(zone: &str, before: &[String], after: &[String], nodes: &[(String, String)]) -> bool {
    let zones = |followers: &[String]| {
        let mut held: Vec<&str> = followers.iter().map(|follower| nodes.iter().find(|(node, _)| node == follower).map_or("", |(_, zone)| zone.as_str())).collect();
        held.push(zone);
        held.sort_unstable();
        held.dedup();
        held.len()
    };
    zones(after) > zones(before)
}

pub(crate) fn copies_for(cluster: &Cluster) -> DbResult<bool> {
    Ok(cluster.copies >= 3 && cluster.catalog.nodes().map_err(io_error)?.len() >= 3)
}

/// Makes the sharded database `name` of `shards` shards on this server:
/// its record, which holds the shard map, then each shard and the order,
/// databases under names no client can give, with the database's
/// password. False if a database of that name exists. What was made is
/// undone if any of it cannot be.
pub(crate) async fn create_sharded(state: &Arc<State>, name: &str, password: &str, shards: u32) -> DbResult<bool> {
    use database_engine::engine::{order_name, shard_name};
    if !shards.is_power_of_two() || shards > MOST_SHARDS {
        return Err(DbError::invalid(format!("a sharded database has a power of two of shards, from 1 to {MOST_SHARDS}: not {shards}")));
    }
    let Some(note) = crate::access::secret(password) else { return Err(DbError::invalid("a database's password must not be empty")) };
    let cluster = state.cluster.as_ref().unwrap();
    let now = crate::session::in_place(|| cluster.catalog.newest(name)).map_err(io_error)?;
    if now.as_ref().is_some_and(|now| !now.dropped) {
        return Ok(false);
    }
    let bits = shards.trailing_zeros() as u8;
    let record = Record { note, shards: vec![bits; shards as usize], map: 1, ..Record::default() };
    let parts: Vec<String> = (0..shards).map(|n| shard_name(name, n)).chain([order_name(name)]).collect();
    // Every part's turn, until all are let go or what was made is undone:
    // a part is watched for being idle from when it is noted, and making
    // the rest may take longer than a database may sit idle. Taken before
    // anything is written, so that nothing is left half made if whoever
    // asked goes away while they are waited for.
    let mut turns = Vec::new();
    for part in &parts {
        turns.push(cluster.turn(part).await);
    }
    crate::session::in_place(|| make_sharded(state, name, password, now.map_or(0, |dropped| dropped.epoch), &record, &parts))
}

/// `create_sharded`, by whoever has the turn of each of `parts`, which
/// are the shards and then the order: `record` is to be the database's,
/// after the one of `epoch`.
fn make_sharded(state: &Arc<State>, name: &str, password: &str, epoch: u64, record: &Record, parts: &[String]) -> DbResult<bool> {
    let cluster = state.cluster.as_ref().unwrap();
    if !cluster.catalog.swap(name, epoch, record).map_err(io_error)? {
        return Ok(false);
    }
    let (shards, order) = (record.shards.len() as u32, database_engine::engine::order_name(name));
    let mut made: Vec<String> = Vec::new();
    let outcome = (|| {
        for part in parts {
            if !claim(state, part)? {
                return Err(DbError::new(ErrorCode::AlreadyExists, format!("{part:?} is taken: a sharded database of this name was not wholly dropped")));
            }
            made.push(part.clone());
            let db = state.engine.create_shard(part, shards).map_err(|e| e.into_db())?;
            // The order is a database with two tables (`order.rs`).
            if *part == order {
                let mut txn = db.begin_write(state.config.lock_wait, false).map_err(|e| e.into_db())?;
                for def in crate::order::order_tables() {
                    txn.ddl(&database_protocol::message::Ddl::CreateTable { def, if_not_exists: false }, None).map_err(|e| e.into_db())?;
                }
                txn.commit().map_err(|e| e.into_db())?;
            }
            state.access.lock().unwrap().set(part, password).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
        }
        note_local(state)?;
        // Made here, they are not this server's to keep: each goes to
        // the archive, and is taken up by whichever server has the
        // fewest databases when it is first asked for. So the shards of
        // a database are spread over the servers there are.
        for part in parts {
            let_go(state, part, true, false)?;
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        // The database's record goes last, and only if every part went:
        // one that was let go of may be another server's by now, and a
        // drop of the database then finds it.
        let mut left = false;
        for part in made.iter().rev() {
            left |= !matches!(drop_held(state, part), Ok(Dropped::Gone | Dropped::Unknown));
        }
        if !left {
            let _ = cluster.catalog.swap(name, epoch + 1, &gone_record());
        }
        return Err(e);
    }
    Ok(true)
}

/// The record of `name` if it is a sharded database's.
pub(crate) fn sharded_record(state: &Arc<State>, name: &str) -> DbResult<Option<Record>> {
    let cluster = state.cluster.as_ref().unwrap();
    Ok(cluster.catalog.read(name).map_err(io_error)?.filter(Record::sharded))
}

/// Drops a sharded database: each of its shards and its order where
/// they are, on this server, on another or in the archive, then its
/// record. What was dropped of the parts stays dropped if one cannot
/// be, so that asking again finishes it.
async fn drop_sharded(state: &Arc<State>, name: &str, record: &Record) -> DbResult<()> {
    use database_engine::engine::{order_name, shard_name};
    use database_protocol::message::{Admin, Request};
    let cluster = state.cluster.as_ref().unwrap();
    let parts: Vec<String> = (0..record.shards.len() as u32).map(|n| shard_name(name, n)).chain([order_name(name)]).collect();
    for part in parts {
        let at = {
            let _turn = cluster.turn(&part).await;
            let (work, asked) = (state.clone(), part.clone());
            blocking(move || drop_held(&work, &asked)).await??
        };
        // Another server has it: that server drops it.
        if let Dropped::At(_) = at {
            cluster.peers.ask(state, &part, &Request::Admin(Admin::DropDatabase { name: part.clone(), if_exists: true }), 1).await?;
        }
    }
    cluster.maps.lock().unwrap().remove(name);
    let (catalog, name, epoch) = (cluster.catalog.clone(), name.to_string(), record.epoch);
    blocking(move || match catalog.swap(&name, epoch, &gone_record()).map_err(io_error)? {
        true => Ok(()),
        false => Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is changing: try again"))),
    })
    .await?
}

/// Gives a database another password: one of this server's, a sharded
/// one, or one that no server has.
///
/// In the database's turn: what a server says of a database's password
/// goes from it with the database (`let_go`), and one set as it goes
/// would be in neither.
pub(crate) async fn set_password(state: &Arc<State>, name: &str, password: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    let _turn = cluster.turn(name).await;
    if cluster.deposed.lock().unwrap().contains(name) {
        return Err(taken_over());
    }
    let (work, asked, given) = (state.clone(), name.to_string(), password.to_string());
    let sharded = blocking(move || {
        if work.engine.database(&asked).is_ok() {
            work.access.lock().unwrap().set(&asked, &given).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()))?;
            return note(&work, &asked).map(|()| false);
        }
        if sharded_record(&work, &asked)?.is_some() {
            return Ok(true);
        }
        set_password_elsewhere(&work, &asked, &given).map(|()| false)
    })
    .await??;
    match sharded {
        true => set_sharded_password(state, name, password).await,
        false => Ok(()),
    }
}

/// Gives a sharded database another password: its record, which a
/// connection to the database itself is checked against, and then each
/// of its shards and its order, wherever they are.
///
/// The record first: a shard that is split or merged has its password
/// from there, and one made of a record from before finds that record
/// replaced. So the shards of the record written here are all there are
/// with another password.
async fn set_sharded_password(state: &Arc<State>, name: &str, password: &str) -> DbResult<()> {
    use database_engine::engine::{order_name, shard_name};
    use database_protocol::message::{Admin, Request};
    let cluster = state.cluster.as_ref().unwrap();
    let Some(note) = crate::access::secret(password) else { return Err(DbError::invalid("a database's password must not be empty")) };
    let (catalog, asked) = (cluster.catalog.clone(), name.to_string());
    let shards = blocking(move || {
        for _ in 0..64 {
            let Some(now) = catalog.read(&asked).map_err(io_error)?.filter(Record::sharded) else { return Err(DbError::not_found(format!("no database {asked:?}"))) };
            if catalog.swap(&asked, now.epoch, &Record { epoch: 0, note: note.clone(), ..now.clone() }).map_err(io_error)? {
                return Ok(now.shards.len() as u32);
            }
        }
        Err(DbError::new(ErrorCode::Unavailable, format!("the cluster's record of {asked:?} changes faster than it can be brought up to date")))
    })
    .await??;
    for part in (0..shards).map(|n| shard_name(name, n)).chain([order_name(name)]) {
        // Whichever server has it sets it, and one is given it if none has.
        cluster.peers.ask(state, &part, &Request::Admin(Admin::SetPassword { name: part.clone(), password: password.to_string() }), 1).await?;
    }
    Ok(())
}

/// The record of a name whose database was dropped.
fn gone_record() -> Record {
    Record { epoch: 0, dropped: true, ..Record::default() }
}

/// Makes the database `name` on this server. `Ok(false)`: the cluster
/// has a database of that name.
pub(crate) async fn create_database(state: &Arc<State>, name: &str, password: &str) -> DbResult<bool> {
    database_engine::engine::check_database_name(name).map_err(|e| e.into_db())?;
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    let _turn = cluster.turn(name).await;
    let (work, name, password) = (state.clone(), name.to_string(), password.to_string());
    blocking(move || {
        // The name is taken for all the cluster's servers before
        // anything is made under it here.
        if work.engine.database(&name).is_ok() || !claim(&work, &name)? {
            return Ok(false);
        }
        let made = work.engine.create_database(&name).map_err(|e| e.into_db()).and_then(|_| work.access.lock().unwrap().set(&name, &password).map_err(|e| DbError::new(ErrorCode::Io, e.to_string())));
        if let Err(e) = made {
            let _ = drop_held(&work, &name);
            return Err(e);
        }
        note(&work, &name)?;
        Ok(true)
    })
    .await?
}

/// What came of dropping a database on the server asked (`drop_held`).
enum Dropped {
    /// It is dropped.
    Gone,
    /// The cluster has no database of that name.
    Unknown,
    /// It is this other server's, and that server's to drop; or none's
    /// (empty), and this server had a copy that is not what it is.
    At(String),
    /// It is a sharded database, whose record this is: its parts are
    /// dropped one by one.
    Sharded(Box<Record>),
}

/// Drops the database `name`: one that is on this server, one that no
/// server has, or a sharded one, wherever its parts are. False if the
/// cluster has none of that name.
pub(crate) async fn drop_database(state: &Arc<State>, name: &str) -> DbResult<bool> {
    let cluster = state.cluster.as_ref().expect("asked only of a server in a cluster");
    let _turn = cluster.turn(name).await;
    let (work, asked) = (state.clone(), name.to_string());
    match blocking(move || drop_held(&work, &asked)).await?? {
        Dropped::Gone => Ok(true),
        Dropped::Unknown => Ok(false),
        Dropped::At(node) if node.is_empty() => Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is in the cluster's archive, and the copy this server had is not what it is: try again"))),
        Dropped::At(node) => Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is at another server of the cluster ({node}): drop it there"))),
        Dropped::Sharded(record) => drop_sharded(state, name, &record).await.map(|()| true),
    }
}

/// `drop_database` of what is not sharded, by whoever has the database's
/// turn.
///
/// The record first, and by one swap of it: while it gives the database
/// to this server, the database is this server's to drop, and nothing
/// of it here or in the archive goes before the record says that it was
/// dropped. What another server has taken over is that server's, and it
/// may be reading what this one left in the archive.
fn drop_held(state: &Arc<State>, name: &str) -> DbResult<Dropped> {
    let cluster = state.cluster.as_ref().unwrap();
    let here = state.engine.database(name).is_ok();
    // Nobody new is answered from it from here on, and nobody enters it
    // in the catalog again (`noted`), until it is gone or stays.
    if here && !cluster.deposed.lock().unwrap().insert(name.to_string()) {
        return Err(taken_over());
    }
    let dropped = (|| {
        for _ in 0..64 {
            let Some(now) = cluster.catalog.read(name).map_err(io_error)? else { return Ok((Dropped::Unknown, None)) };
            if now.sharded() {
                return Ok((Dropped::Sharded(Box::new(now)), None));
            }
            if now.node != cluster.node && (here || !now.node.is_empty()) {
                return Ok((Dropped::At(now.node), None));
            }
            if cluster.catalog.swap(name, now.epoch, &gone_record()).map_err(io_error)? {
                return Ok((Dropped::Gone, Some(now)));
            }
        }
        Err(DbError::new(ErrorCode::Unavailable, format!("database {name:?} is changing hands: try again")))
    })();
    let (dropped, was) = match dropped {
        Ok(dropped) => dropped,
        Err(e) => {
            if here {
                cluster.undepose(name);
            }
            return Err(e);
        }
    };
    if !here {
        if let Some(was) = &was {
            if !was.history.is_empty() {
                let _ = state.engine.end_history_named(&was.history);
            }
            forget_kept(state, name);
        }
        return Ok(dropped);
    }
    // The copy here is not the cluster's: it goes to the archive.
    if let Dropped::At(_) | Dropped::Sharded(_) = dropped {
        deposed(state, name);
        return Ok(dropped);
    }
    let gone = state.engine.drop_database(name).map_err(|e| e.into_db());
    if gone.is_err() && state.engine.database(name).is_ok() {
        // The archive did not take the last of its log: it stays, as it
        // was, unless its name was given to another meanwhile.
        match &was {
            Some(was) if !cluster.catalog.swap(name, was.epoch + 1, was).unwrap_or(false) => deposed(state, name),
            _ => cluster.undepose(name),
        }
        return gone.map(|()| dropped);
    }
    let unlisted = state.access.lock().unwrap().remove(name).map_err(|e| DbError::new(ErrorCode::Io, e.to_string()));
    cluster.gone(name);
    cluster.following.stop(name);
    forget_kept(state, name);
    cluster.undepose(name);
    gone.and(unlisted).map(|()| Dropped::Gone)
}

/// Says that the order `name` is no more, whichever server the record
/// gives it to: one left by a making of a sharded database that was
/// given up (`split::make`), by whoever has that database and makes it
/// again.
pub(crate) fn forget_left(state: &Arc<State>, name: &str) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    let Some(left) = cluster.catalog.read(name).map_err(io_error)? else { return Ok(()) };
    if !cluster.catalog.swap(name, left.epoch, &gone_record()).map_err(io_error)? {
        return Err(DbError::new(ErrorCode::Unavailable, format!("{name:?} is changing hands: try again")));
    }
    cluster.gone(name);
    forget_kept(state, name);
    Ok(())
}

/// Gives a database that no server has another password.
fn set_password_elsewhere(state: &Arc<State>, name: &str, password: &str) -> DbResult<()> {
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
/// none of that name (a server on its own that joins a cluster with
/// its directory as it is), or else is a copy the cluster has moved on
/// from (taken by force while this server was away), or one of a name
/// the cluster had before this server joined. Such a copy is not
/// served. Its log goes to the archive, where its history stays, to be
/// looked at and restored from by hand, and its files go from here.
pub(crate) fn begin(state: &Arc<State>) -> DbResult<()> {
    let cluster = state.cluster.as_ref().unwrap();
    for name in state.engine.names() {
        // What a split this server was making when it stopped left: a
        // half its database's map has no shard for.
        if crate::split::leftover(cluster, &name)? {
            if let Ok(db) = state.engine.database(&name) {
                state.engine.abandon_database(&db).map_err(|e| e.into_db())?;
            }
            continue;
        }
        // Read again until what is done with the file is what the record
        // says when it is done: another server may finish a split or take
        // a shard over meanwhile.
        let mut done = false;
        for _ in 0..64 {
            let history = state.engine.history_of(&name).unwrap_or_default();
            let now = cluster.catalog.read(&name).map_err(io_error)?;
            // Given to this one to be taken up from a history that is not
            // the file's, from which nothing was answered: a split's half,
            // given here while this server had the shard it was split from.
            let given_here = now.as_ref().is_some_and(|now| now.node == cluster.node && !now.loaded && !now.history.is_empty() && now.history != history);
            // Or another server's, or nobody's.
            let stale = given_here || now.as_ref().is_some_and(|now| now.node != cluster.node);
            if stale {
                // Whoever has the database now may be reading what the
                // archive held of this history: nothing of it is removed.
                if let Ok(db) = state.engine.database(&name) {
                    db.tidy_archive_if(Arc::new(|| false));
                }
                let whose = if given_here { "given to this server to be taken up from a history that is not the copy's (as a split's half is, under the name of the shard this one was splitting when it stopped)" } else { "on another server, given to it while this one was away or there before this one joined" };
                match let_go(state, &name, false, true) {
                    Ok(()) => eprintln!("database: cluster: the cluster has, or had, a database {name:?} {whose}, and the copy here is not served: it is in the archive as {history}, with every commit this server made (`database recover {history} --as <name>`)"),
                    Err(e) => return Err(DbError::new(e.code, format!("the cluster has, or had, a database {name:?} {whose}, and the copy here could not be handed to the archive: {}", e.message))),
                }
                done = true;
                break;
            }
            if noted(state, &name, false)? {
                note_taken_up(state, &name);
                done = true;
                break;
            }
        }
        if !done {
            return Err(DbError::new(ErrorCode::Unavailable, format!("the cluster's record of {name:?} changes faster than it can be brought up to date")));
        }
    }
    let rate = || Some(cluster.rate.load(Ordering::Relaxed)).filter(|_| !cluster.balance.is_zero());
    cluster.catalog.register(&cluster.node, cluster.uses.lock().unwrap().len(), rate(), &cluster.zone, &[], false).map_err(io_error)?;
    // From here on, how many it has is said again whenever that changes,
    // and how much it answers: by one task, so that what is written
    // last is what is true last.
    let held = state.clone();
    let (changed, state) = (cluster.changed.clone(), Arc::downgrade(state));
    let saying = tokio::spawn(async move {
        loop {
            // A change that came while the last was written is kept for
            // this wait, which then ends at once.
            changed.notified().await;
            let Some(held) = state.upgrade() else { return };
            let Some(cluster) = &held.cluster else { return };
            if cluster.stopping.load(Ordering::Relaxed) {
                return;
            }
            let rate = Some(cluster.rate.load(Ordering::Relaxed)).filter(|_| !cluster.balance.is_zero());
            let (catalog, node, has, zone) = (cluster.catalog.clone(), cluster.node.clone(), cluster.uses.lock().unwrap().len(), cluster.zone.clone());
            let (shards, keeps_all) = (cluster.shards_said.lock().unwrap().clone(), cluster.keeps_all.load(Ordering::Relaxed));
            let _ = blocking(move || catalog.register(&node, has, rate, &zone, &shards, keeps_all)).await;
        }
    });
    *cluster.saying.lock().unwrap() = Some(saying);
    if !cluster.balance.is_zero() {
        *cluster.balancing.lock().unwrap() = Some(balancing(&held));
    }
    *cluster.sweeping.lock().unwrap() = Some(crate::order::sweeping(&held));
    // The databases it has whose log others keep too, and the copies
    // it keeps for others.
    let mut led = Vec::new();
    for name in held.engine.names() {
        // An order that was here when the server stopped may hold
        // transactions nobody finished.
        if database_engine::engine::sharded_of(&name).is_some_and(|database| name == database_engine::engine::order_name(database)) {
            cluster.orders.notify_one();
        }
        if let Some(record) = cluster.catalog.read(&name).map_err(io_error)?.filter(|record| record.node == cluster.node) {
            cluster.following.lead(&held, &name, &record);
            led.push(name);
        }
    }
    // What this server's logs held when it stopped may be more than its
    // followers have: a commit it was never answered for. It serves
    // once they have it too, so that nobody reads here what a follower
    // that takes the database over would not have; and after a while
    // without them, since nothing can be written without them either.
    let until = std::time::Instant::now() + cluster.following.lead_after();
    while !led.iter().all(|name| cluster.following.caught_up(name)) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    cluster.following.watch(&held, tokio::runtime::Handle::current());
    Ok(())
}

fn taken_over() -> DbError {
    DbError::new(ErrorCode::Unavailable, "another server of the cluster has taken this database over; reconnect")
}

/// Stops serving a database that another server has taken over. Its
/// connections are answered `Unavailable`, nobody new is answered from
/// it, and what this server has of it is handed to the archive as the
/// history it was, as a server that starts hands over one given away
/// while it was away: then it is here no more, and this server may be
/// given the database again like any other.
pub(crate) fn deposed(state: &Arc<State>, name: &str) {
    let Some(cluster) = &state.cluster else { return };
    cluster.deposed.lock().unwrap().insert(name.to_string());
    let _ = state.access.lock().unwrap().remove(name);
    state.gates.lock().unwrap().remove(name);
    cluster.gone(name);
    // Whoever has the database now may be reading what the archive
    // held of this history: nothing of it is removed.
    if let Ok(db) = state.engine.database(name) {
        db.tidy_archive_if(Arc::new(|| false));
    }
    let (state, name) = (state.clone(), name.to_string());
    tokio::spawn(async move {
        let Some(cluster) = &state.cluster else { return };
        // A writer may have its turn for a while yet: tried again. Not
        // one that was committing, whose commit is not made and stops
        // the database, nor a checkpoint that was on its way to the
        // log: such a copy is handed over as a stopped one is, by the
        // server when it next starts. Why it was not handed over says
        // which: stopped before anything was tried here, or by what.
        let (mut why, mut tried) = (String::new(), false);
        for _ in 0..20 {
            let turn = cluster.turn(&name).await;
            let (work, named) = (state.clone(), name.clone());
            let handed = blocking(move || match work.engine.database(&named) {
                Ok(db) if db.has_failed() => Ok(false),
                Ok(_) => let_go(&work, &named, false, false).map(|()| true),
                Err(_) => Ok(true),
            })
            .await;
            drop(turn);
            match handed {
                Ok(Ok(true)) => {
                    cluster.deposed.lock().unwrap().remove(&name);
                    eprintln!("database: cluster: what this server had of {name:?} is in the archive, with every commit it made");
                    return;
                }
                Ok(Ok(false)) => {
                    why = match tried {
                        false => "it had stopped when it was taken over, in the middle of a commit or of a checkpoint".to_string(),
                        true => format!("it stopped as it was being handed over: {why}"),
                    };
                    break;
                }
                Ok(Err(e)) | Err(e) => (why, tried) = (e.message, true),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        eprintln!("database: cluster: what this server has of {name:?} could not be handed to the archive ({why}): it is not served, and is handed over when the server next starts");
    });
}

/// When the server stops: it takes no more databases, and lets go of
/// those it has, so that the others take them up at once. One that
/// cannot be let go stays this server's, on its volume.
pub(crate) async fn end(state: &Arc<State>) {
    let Some(cluster) = &state.cluster else { return };
    cluster.stopping.store(true, Ordering::Relaxed);
    // Nothing more is said of this server from here on: the task that
    // says how many databases it has is woken to see that it stops, and
    // waited for, since what it was writing would otherwise be written
    // after the server took itself off, and leave it listed for good.
    cluster.changed.notify_one();
    let saying = cluster.saying.lock().unwrap().take();
    if let Some(saying) = saying {
        let _ = saying.await;
    }
    // Nor does it give anything to another server from here on: what
    // it has is let go below, to whoever is asked for it next.
    let balancing = cluster.balancing.lock().unwrap().take();
    if let Some(balancing) = balancing {
        balancing.abort();
        let _ = balancing.await;
    }
    // Nor does it carry on with other servers' transactions.
    let sweeping = cluster.sweeping.lock().unwrap().take();
    if let Some(sweeping) = sweeping {
        sweeping.abort();
        let _ = sweeping.await;
    }
    let (catalog, node) = (cluster.catalog.clone(), cluster.node.clone());
    let _ = blocking(move || catalog.unregister(&node)).await;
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

    // R-O22. An entry is finished for one who waits for it a while after
    // it came to the shard, however late the shard voted and that one
    // comes; by one at a time; and again after as long, if it still has
    // no outcome.
    #[test]
    fn an_entry_is_due_a_while_after_it_came_and_for_one_of_those_who_wait() {
        let turns = Turns::default();
        let came = Instant::now();
        std::thread::sleep(FINISH_AFTER);
        turns.voted(7, came, |position| position == 7);
        assert_eq!(turns.due(7), Some(Duration::ZERO));
        assert_eq!(turns.due(7), None, "it is being finished");
        // A vote that was in the log counts from when it is waited for.
        assert_eq!(turns.due(8), Some(FINISH_AFTER));
        turns.tried(7);
        assert!(turns.due(7).is_some());
        std::thread::sleep(FINISH_AFTER);
        assert_eq!(turns.due(7), Some(Duration::ZERO));
        // Those with an outcome are not kept.
        turns.voted(9, came, |position| position == 9);
        assert_eq!(turns.due.lock().unwrap().keys().copied().collect::<Vec<_>>(), [9]);
    }

    // R-O22. Of the entries that wait at a shard one is the first, as long
    // as it is there, however often it was brought.
    #[test]
    fn one_of_the_entries_that_wait_at_a_shard_is_the_first() {
        let turns = Arc::new(Turns::default());
        let later = turns.at_shard(9);
        assert!(turns.is_first(9));
        let (first, again) = (turns.at_shard(7), turns.at_shard(7));
        assert!(turns.is_first(7) && !turns.is_first(9));
        drop(first);
        assert!(turns.is_first(7) && !turns.is_first(9));
        drop(again);
        assert!(turns.is_first(9) && !turns.is_first(10));
        drop(later);
        assert!(turns.waiting.lock().unwrap().is_empty());
    }

    // A record read a moment ago is taken as it is while no record has
    // been made after it, and the newest is read where one has: also
    // one that says the database was dropped.
    #[test]
    fn a_record_read_a_moment_ago_is_known_for_the_newest_by_the_one_after_it() {
        let (catalog, dir) = catalog();
        let first = Record { node: "a:1".into(), history: "shop.00".into(), note: vec![7; 48], ..Record::default() };
        assert!(catalog.swap("shop", 0, &first).unwrap());
        let read = catalog.read("shop").unwrap().unwrap();
        assert_eq!(catalog.still("shop", &read).unwrap(), Some(read.clone()));
        let second = Record { node: "b:1".into(), ..read.clone() };
        assert!(catalog.swap("shop", read.epoch, &second).unwrap());
        let newest = catalog.still("shop", &read).unwrap().unwrap();
        assert_eq!((newest.epoch, newest.node.as_str()), (read.epoch + 1, "b:1"));
        assert!(catalog.swap("shop", newest.epoch, &Record { dropped: true, ..newest.clone() }).unwrap());
        assert_eq!(catalog.still("shop", &newest).unwrap(), None, "dropped since");
        let _ = std::fs::remove_dir_all(dir);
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

    /// Where a test's servers keep what they have, and what they share.
    fn place() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("database-cluster-{}-{}", std::process::id(), TEMPORARIES.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// How a server of the cluster under `dir` is set up, at `node`:
    /// one that lets nothing go for being idle, keeps no file of what
    /// it lets go, and asks for a database a third of a second after
    /// the server that has it was last heard from.
    fn config(dir: &Path, node: &str) -> crate::ServerConfig {
        let mut config = crate::ServerConfig::new(dir.join(node.replace(':', "-")), "the-administrator");
        config.archive = Some(dir.join("archive"));
        config.listen = node.parse().unwrap_or(config.listen);
        config.cluster = Some(ClusterConfig { idle: Duration::ZERO, warm: 0, lead_after: Duration::from_millis(300), settle_after: Duration::from_millis(400), ..ClusterConfig::new(dir.join("cluster"), node) });
        config
    }

    /// An address on this machine that nobody listens at, and that was
    /// not given before: the system may name a port again as soon as it
    /// is let go of, and two servers of one address are one directory.
    fn free() -> String {
        static GIVEN: Mutex<std::collections::BTreeSet<u16>> = Mutex::new(std::collections::BTreeSet::new());
        loop {
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            if GIVEN.lock().unwrap().insert(port) {
                return format!("127.0.0.1:{port}");
            }
        }
    }

    /// Waits up to ten seconds for `holds`.
    async fn until(what: &str, mut holds: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if holds() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("waited ten seconds for {what}");
    }

    // R-O24, R-O18. A database is in the engine from when its files
    // are made on a server, and is that server's only when the record
    // says so. Until then nobody is answered from it: a greeting waits.
    // And if the record gives it to another server meanwhile, the copy
    // made here goes, and of the archive's histories only its own ends:
    // the one it carried on is the database's, wherever that is now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_being_taken_up_is_served_to_nobody_until_the_record_gives_it_to_this_server() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        // A database that was let go: all of it is in the archive.
        assert!(claim(&state, "shop").unwrap());
        state.engine.create_database("shop").unwrap();
        state.access.lock().unwrap().set("shop", "a-password").unwrap();
        note_local(&state).unwrap();
        detach(&state, "shop").await.unwrap();
        let asleep = cluster.catalog.read("shop").unwrap().unwrap();
        assert!(asleep.node.is_empty() && !asleep.history.is_empty());

        // Taken up again, and held between the making of its files and
        // the record that says it is here: where its password is noted.
        let held = state.access.lock().unwrap();
        let taking = tokio::spawn({
            let state = state.clone();
            async move { attach(&state, "shop", false, false).await }
        });
        until("the database's files to be made", || state.engine.database("shop").is_ok()).await;
        let claimed = cluster.catalog.read("shop").unwrap().unwrap();
        assert!(claimed.node == "a:1" && !claimed.loaded, "{claimed:?}");
        assert!(cluster.is_arriving("shop"));
        let greeting = tokio::spawn({
            let state = state.clone();
            async move { admit(&state, "shop", "a-password").await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!greeting.is_finished(), "a greeting was answered from a database that was not yet this server's");

        // The record gives it to another server meanwhile.
        assert!(cluster.catalog.swap("shop", claimed.epoch, &Record { epoch: claimed.epoch + 1, node: "b:1".into(), ..claimed.clone() }).unwrap());
        drop(held);
        assert_eq!(taking.await.unwrap().unwrap_err().code, ErrorCode::Unavailable);
        let told = greeting.await.unwrap().unwrap_err();
        assert!(told.code == ErrorCode::Unavailable && told.message.contains("b:1"), "{told:?}");
        assert!(state.engine.database("shop").is_err() && !cluster.is_arriving("shop"));
        assert!(!state.config.data_dir.join("shop.db").exists());
        let archive = database_engine::archive::Archive::new(Arc::new(database_engine::vfs::DiskVfs), &dir.join("archive"));
        assert_eq!(archive.ended(&asleep.history).unwrap(), None, "the history the database is taken up from was ended by a server that did not get it");
        let own: Vec<String> = archive.histories().unwrap().into_iter().filter(|history| *history != asleep.history).collect();
        assert_eq!(own.len(), 1, "{own:?}");
        assert!(archive.ended(&own[0]).unwrap().is_some(), "the history of a copy nobody has was left as one that goes on");
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O18, R-A4. What the record holds of a database's roles is what
    // the database has: a change on its way to the disk as the database
    // is let go is in it, and a record that lacks one has it once the
    // database is taken up again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_role_changed_as_its_database_is_let_go_is_in_the_record_as_it_was_changed() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        assert!(claim(&state, "shop").unwrap());
        let db = state.engine.create_database("shop").unwrap();
        state.access.lock().unwrap().set("shop", "a-password").unwrap();
        let mut txn = db.begin_write(state.config.lock_wait, false).unwrap();
        txn.change_roles(|tx| tx.create_role("left", &[1; 48], false).and_then(|()| tx.create_role("stays", &[2; 48], false))).unwrap();
        txn.commit().unwrap();
        note_local(&state).unwrap();
        assert_eq!(cluster.catalog.read("shop").unwrap().unwrap().roles.len(), 2);

        // Committed, and not yet on the disk: nobody reads it yet.
        let mut txn = db.begin_write(state.config.lock_wait, false).unwrap();
        txn.change_roles(|tx| tx.drop_role("left", false).and_then(|()| tx.set_role_secret("stays", &[3; 48]))).unwrap();
        let version = txn.commit_start().unwrap().unwrap().version();
        assert!(!db.is_settled(version) && roles_of(&db).len() == 2);
        detach(&state, "shop").await.unwrap();
        let asleep = cluster.catalog.read("shop").unwrap().unwrap();
        assert_eq!((asleep.node.as_str(), &asleep.roles), ("", &vec![("stays".to_string(), vec![3; 48])]));

        let before = Record { roles: vec![("left".into(), vec![1; 48])], ..asleep.clone() };
        assert!(cluster.catalog.swap("shop", asleep.epoch, &before).unwrap());
        attach(&state, "shop", false, false).await.unwrap();
        assert_eq!(cluster.catalog.read("shop").unwrap().unwrap().roles, asleep.roles);
        drop((db, state));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O18, R-A4. Many note what a database is at once, some of them
    // with what they read of it before another's change; and one lets
    // it go. The record has each change once whoever made it has noted
    // it, and says that no server has the database once it was let go.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_noted_of_a_database_is_not_what_it_was_before_a_change_noted_already() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        assert!(claim(&state, "shop").unwrap());
        state.engine.create_database("shop").unwrap();
        state.access.lock().unwrap().set("shop", "a-password").unwrap();
        note_local(&state).unwrap();
        for round in 0..20 {
            std::thread::scope(|scope| {
                for n in 0..8u8 {
                    let state = &state;
                    scope.spawn(move || {
                        let cluster = state.cluster.as_ref().unwrap();
                        let db = state.engine.database("shop").unwrap();
                        let role = format!("role_{n}");
                        for secret in 1..6u8 {
                            let mut txn = db.begin_write(state.config.lock_wait, false).unwrap();
                            txn.change_roles(|tx| if secret == 1 { tx.create_role(&role, &[1; 48], false) } else { tx.set_role_secret(&role, &[secret; 48]) }).unwrap();
                            txn.commit().unwrap();
                            note_change(state, "shop").unwrap();
                            let noted = cluster.catalog.read("shop").unwrap().unwrap().roles;
                            assert_eq!(noted.iter().find(|(name, _)| *name == role).map(|(_, secret)| secret[0]), Some(secret), "{role} in round {round}");
                        }
                        let mut txn = db.begin_write(state.config.lock_wait, false).unwrap();
                        txn.change_roles(|tx| tx.drop_role(&role, false)).unwrap();
                        txn.commit().unwrap();
                        note_change(state, "shop").unwrap();
                    });
                }
            });
            assert!(state.cluster.as_ref().unwrap().catalog.read("shop").unwrap().unwrap().roles.is_empty());
            // Its record written by others, as for a change of the
            // servers that keep its log, for as long as it is being let go.
            let stop = Arc::new(AtomicBool::new(false));
            let writing = tokio::task::spawn_blocking({
                let (state, stop) = (state.clone(), stop.clone());
                move || {
                    let catalog = &state.cluster.as_ref().unwrap().catalog;
                    while !stop.load(Ordering::Relaxed) {
                        if let Some(now) = catalog.read("shop").unwrap().filter(|now| now.node == "a:1") {
                            let _ = catalog.swap("shop", now.epoch, &Record { term: now.term + 1, ..now }).unwrap();
                        }
                        std::thread::sleep(Duration::from_micros(100));
                    }
                }
            });
            detach(&state, "shop").await.unwrap();
            stop.store(true, Ordering::Relaxed);
            writing.await.unwrap();
            let asleep = state.cluster.as_ref().unwrap().catalog.read("shop").unwrap().unwrap();
            assert!(asleep.node.is_empty() && !asleep.loaded && crate::access::matches(Some(&asleep.note), "a-password"), "round {round}: {asleep:?}");
            attach(&state, "shop", false, false).await.unwrap();
        }
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O18. A database that is being let go is given no password until
    // it has gone: it is then given one where it is, in the record, and
    // nothing of it is left on the server it went from.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_password_given_while_a_database_is_let_go_is_the_one_in_its_record() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        assert!(claim(&state, "shop").unwrap());
        state.engine.create_database("shop").unwrap();
        state.access.lock().unwrap().set("shop", "a-password").unwrap();
        note_local(&state).unwrap();

        let turn = cluster.turn("shop").await;
        let giving = tokio::spawn({
            let state = state.clone();
            async move { set_password(&state, "shop", "another").await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!giving.is_finished() && state.access.lock().unwrap().check("shop", "a-password"), "a password was set on a database that another has the turn of");
        let_go(&state, "shop", true, false).unwrap();
        drop(turn);
        giving.await.unwrap().unwrap();
        let asleep = cluster.catalog.read("shop").unwrap().unwrap();
        assert!(asleep.node.is_empty() && crate::access::matches(Some(&asleep.note), "another"), "{asleep:?}");
        assert!(state.access.lock().unwrap().note("shop").is_empty(), "a password is kept for a database that is not here");
        assert_eq!(admit(&state, "shop", "a-password").await.unwrap_err().code, ErrorCode::AccessDenied);
        admit(&state, "shop", "another").await.unwrap();
        assert!(state.access.lock().unwrap().check("shop", "another"));
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O29. A server starts with a file of a database that the record
    // gives it to take up from another history, from which nothing was
    // answered: so is a split's half given to it while it was away, under
    // the name of the shard it was splitting when it stopped. The file is
    // not that database: it is handed to the archive, and the record is
    // left as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_that_is_not_what_the_record_gives_this_server_is_not_served() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        assert!(claim(&state, "shop").unwrap());
        state.engine.create_database("shop").unwrap();
        state.access.lock().unwrap().set("shop", "a-password").unwrap();
        note_local(&state).unwrap();
        let file = cluster.catalog.read("shop").unwrap().unwrap();
        let given = Record { epoch: file.epoch + 1, loaded: false, history: "shop.00000000000000000000000000000000".into(), ..file.clone() };
        assert!(cluster.catalog.swap("shop", file.epoch, &given).unwrap());
        let starting = state.clone();
        crate::spawn_blocking(move || begin(&starting)).await.unwrap().unwrap();
        assert!(state.engine.database("shop").is_err(), "the file is served as what the record gives this server");
        let now = cluster.catalog.read("shop").unwrap().unwrap();
        assert!(now.history == given.history && now.node == "a:1" && !now.loaded, "{now:?}");
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    type BeforeSwap = Box<dyn FnMut(&Catalog, &str)>;

    thread_local! {
        static BEFORE_SWAP: std::cell::RefCell<Option<BeforeSwap>> = const { std::cell::RefCell::new(None) };
    }

    pub(super) fn about_to_swap(catalog: &Catalog, name: &str) {
        // Not in place meanwhile, for what it swaps itself.
        if let Some(mut before) = BEFORE_SWAP.take() {
            before(catalog, name);
            BEFORE_SWAP.set(Some(before));
        }
    }

    /// Runs `work` on this thread, and `before` each time it is about to
    /// replace a record it has read, given the record's name: what
    /// another server does just then.
    fn before_each_swap<T>(before: impl FnMut(&Catalog, &str) + 'static, work: impl FnOnce() -> T) -> T {
        BEFORE_SWAP.set(Some(Box::new(before)));
        let done = work();
        BEFORE_SWAP.set(None);
        done
    }

    /// Writes the record of `name` again and again for as long as
    /// `node` has it, as a change of its followers does, until dropped.
    struct Writing(Arc<AtomicBool>, Option<std::thread::JoinHandle<()>>);

    impl Writing {
        fn of(catalog: &Catalog, name: &'static str, node: &'static str) -> Writing {
            let stop = Arc::new(AtomicBool::new(false));
            let (written, stopped) = (catalog.clone(), stop.clone());
            let writing = std::thread::spawn(move || {
                while !stopped.load(Ordering::Relaxed) {
                    if let Some(now) = written.read(name).unwrap().filter(|now| now.node == node) {
                        let _ = written.swap(name, now.epoch, &Record { term: now.term + 1, ..now }).unwrap();
                    }
                    std::thread::sleep(Duration::from_micros(100));
                }
            });
            // At it already when this returns.
            let began = catalog.newest(name).unwrap().map_or(0, |now| now.epoch);
            while catalog.newest(name).unwrap().is_some_and(|now| now.node == node) && catalog.newest(name).unwrap().map_or(0, |now| now.epoch) < began + 2 {
                std::thread::yield_now();
            }
            Writing(stop, Some(writing))
        }
    }

    impl Drop for Writing {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            let _ = self.1.take().unwrap().join();
        }
    }

    // R-O16, R-O18. A database whose record is written as it is dropped
    // is dropped in the catalog too, and its name is free.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_whose_record_is_written_as_it_is_dropped_is_dropped_in_the_catalog() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let catalog = state.cluster.as_ref().unwrap().catalog.clone();
        for round in 0..20 {
            assert!(create_database(&state, "shop", "a-password").await.unwrap(), "round {round}: its name is not free");
            let writing = Writing::of(&catalog, "shop", "a:1");
            assert!(drop_database(&state, "shop").await.unwrap());
            drop(writing);
            assert_eq!(catalog.read("shop").unwrap(), None, "round {round}");
            assert!(state.engine.database("shop").is_err() && state.access.lock().unwrap().note("shop").is_empty());
        }
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O18, R-O24. A copy of a database that is another server's now,
    // or that is being dropped, is entered in the catalog by nobody, nor
    // removed for what the catalog says: its last commits are still to go
    // to the archive, whose files of it the other server may be reading.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_taken_over_is_neither_noted_nor_removed_by_whoever_notes_what_is_here() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        assert!(claim(&state, "shop").unwrap());
        state.engine.create_database("shop").unwrap();
        state.access.lock().unwrap().set("shop", "a-password").unwrap();
        note_local(&state).unwrap();
        let mine = cluster.catalog.read("shop").unwrap().unwrap();
        cluster.depose("shop");
        for record in [Record { node: "b:1".into(), history: "another".into(), ..mine.clone() }, Record { dropped: true, ..Record::default() }] {
            let newest = cluster.catalog.newest("shop").unwrap().unwrap();
            assert!(cluster.catalog.swap("shop", newest.epoch, &record).unwrap());
            note_local(&state).unwrap();
            assert!(state.engine.database("shop").is_ok(), "the copy here was removed");
            assert_eq!(cluster.catalog.newest("shop").unwrap().unwrap().epoch, newest.epoch + 1, "it was entered in the catalog again");
        }
        let archive = database_engine::archive::Archive::new(Arc::new(database_engine::vfs::DiskVfs), &dir.join("archive"));
        assert_eq!(archive.ended(&mine.history).unwrap(), None);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O18. A server asked to drop a database that was taken from it,
    // and let go of since, has a copy that is not the database: the copy
    // goes to the archive, its history not ended, and then the database
    // is dropped where it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_let_go_of_by_the_server_that_took_it_is_dropped_once_the_old_copy_is_gone() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        assert!(create_database(&state, "shop", "a-password").await.unwrap());
        let mine = cluster.catalog.read("shop").unwrap().unwrap();
        assert!(cluster.catalog.swap("shop", mine.epoch, &Record { node: String::new(), loaded: false, history: "shop.another".into(), ..mine.clone() }).unwrap());
        assert_eq!(drop_database(&state, "shop").await.unwrap_err().code, ErrorCode::Unavailable);
        assert!(cluster.catalog.read("shop").unwrap().is_some());
        until("the old copy to go", || state.engine.database("shop").is_err() && !cluster.deposed.lock().unwrap().contains("shop")).await;
        let archive = database_engine::archive::Archive::new(Arc::new(database_engine::vfs::DiskVfs), &dir.join("archive"));
        assert_eq!(archive.ended(&mine.history).unwrap(), None);
        assert!(drop_database(&state, "shop").await.unwrap());
        assert!(!drop_database(&state, "shop").await.unwrap());
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O18. A database that cannot be made or cannot be dropped leaves
    // the catalog as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_could_not_be_made_or_dropped_leaves_the_catalog_as_it_was() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let catalog = state.cluster.as_ref().unwrap().catalog.clone();
        // The passwords cannot be written.
        let blocked = state.config.data_dir.join("ACCESS.new");
        std::fs::create_dir(&blocked).unwrap();
        for round in 0..20 {
            let writing = Writing::of(&catalog, "shop", "a:1");
            assert_eq!(create_database(&state, "shop", "a-password").await.unwrap_err().code, ErrorCode::Io);
            drop(writing);
            assert_eq!(catalog.read("shop").unwrap(), None, "round {round}");
            assert!(state.engine.database("shop").is_err());
        }
        std::fs::remove_dir(&blocked).unwrap();
        assert!(create_database(&state, "shop", "a-password").await.unwrap());

        // The archive takes nothing: the database stays, and is served.
        let (archive, away) = (dir.join("archive"), dir.join("archive-away"));
        std::fs::rename(&archive, &away).unwrap();
        std::fs::write(&archive, "").unwrap();
        let before = catalog.read("shop").unwrap().unwrap();
        assert!(drop_database(&state, "shop").await.is_err());
        let after = catalog.read("shop").unwrap().unwrap();
        assert_eq!(Record { epoch: before.epoch, ..after }, before);
        assert_eq!(admit(&state, "shop", "a-password").await.unwrap(), Admitted::Here);
        assert!(state.engine.database("shop").is_ok());
        std::fs::remove_file(&archive).unwrap();
        std::fs::rename(&away, &archive).unwrap();
        assert!(drop_database(&state, "shop").await.unwrap());
        assert_eq!(catalog.read("shop").unwrap(), None);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O29. The record of a shard that was split is written, by the
    // server that has it, as the split is finished: each half's record
    // names the half's history all the same. Written each time between
    // its being read and its being replaced, up to the last time that
    // is tried.
    #[test]
    fn a_split_is_finished_however_often_the_record_of_a_half_is_written_meanwhile() {
        let dir = place();
        let cluster = Cluster::open_in(config(&dir, "a:1").cluster.as_ref().unwrap(), None, &dir).unwrap();
        for times in 0..16 {
            let (database, shard) = (format!("shop{times}"), format!("shop{times}--0"));
            assert!(cluster.catalog.swap(&shard, 0, &Record { node: "a:1".into(), loaded: true, history: "whole".into(), ..Record::default() }).unwrap());
            let split = vec![(0, "low".to_string()), (1, "high".to_string())];
            assert!(cluster.catalog.swap(&database, 0, &Record { shards: vec![1, 1], map: 2, split, ..Record::default() }).unwrap());
            let written = Arc::new(AtomicU64::new(0));
            let writing = {
                let written = written.clone();
                move |catalog: &Catalog, name: &str| {
                    if name == shard && written.load(Ordering::Relaxed) < times {
                        let now = catalog.read(name).unwrap().unwrap();
                        assert!(catalog.swap(name, now.epoch, &Record { term: now.term + 1, ..now }).unwrap());
                        written.fetch_add(1, Ordering::Relaxed);
                    }
                }
            };
            let finished = before_each_swap(writing, || crate::split::finish_split(&cluster, &database));
            assert!(finished.unwrap().unwrap().split.is_empty());
            assert_eq!(written.load(Ordering::Relaxed), times);
            for (n, history) in ["low", "high"].into_iter().enumerate() {
                let half = cluster.catalog.read(&format!("{database}--{n}")).unwrap().unwrap();
                assert_eq!((half.history.as_str(), half.node.as_str()), (history, ""), "written {times} times");
            }
        }
        drop(cluster);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The first shard of a sharded database `shop`, on the server of
    /// `state`, with the role `clerk`: made without the order.
    fn first_shard(state: &Arc<State>) -> Arc<database_engine::db::Database> {
        assert!(claim(state, "shop--0").unwrap());
        let db = state.engine.create_shard("shop--0", 1).unwrap();
        state.access.lock().unwrap().set("shop--0", "a-password").unwrap();
        change(&db, |tx| tx.create_role("clerk", &[1; 48], false));
        note_local(state).unwrap();
        assert!(state.cluster.as_ref().unwrap().catalog.swap("shop", 0, &Record { shards: vec![0], map: 1, ..Record::default() }).unwrap());
        db
    }

    fn change(db: &Arc<database_engine::db::Database>, change: impl FnOnce(&mut database_engine::write::Tx) -> database_engine::error::Result<()>) {
        let mut txn = db.begin_write(Duration::from_secs(5), false).unwrap();
        txn.change_roles(change).unwrap();
        txn.commit().unwrap();
    }

    // R-O21, R-A4. The record of a sharded database is written, and a
    // role changed once more, between the reading of the two and the
    // writing: the record keeps what was written, and has the role as it
    // is. A shard that is another server's by now says nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_roles_of_a_sharded_database_are_noted_as_its_first_shard_has_them() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let catalog = &state.cluster.as_ref().unwrap().catalog;
        let db = first_shard(&state);
        let mut meanwhile = {
            let db = db.clone();
            Some(move |catalog: &Catalog| {
                change(&db, |tx| tx.set_role_secret("clerk", &[2; 48]));
                let now = catalog.read("shop").unwrap().unwrap();
                assert!(catalog.swap("shop", now.epoch, &Record { note: vec![9; 48], ..now }).unwrap());
            })
        };
        let writing = move |catalog: &Catalog, name: &str| {
            if name == "shop" {
                meanwhile.take().into_iter().for_each(|write| write(catalog));
            }
        };
        before_each_swap(writing, || note_shard(&state, "shop--0")).unwrap();
        let noted = catalog.read("shop").unwrap().unwrap();
        assert_eq!((noted.roles, noted.note), (vec![("clerk".to_string(), vec![2; 48])], vec![9; 48]));

        // Taken over, and the role changed there.
        let shard = catalog.read("shop--0").unwrap().unwrap();
        assert!(catalog.swap("shop--0", shard.epoch, &Record { node: "b:1".into(), ..shard }).unwrap());
        let now = catalog.read("shop").unwrap().unwrap();
        let there = Record { roles: vec![("clerk".into(), vec![3; 48])], ..now.clone() };
        assert!(catalog.swap("shop", now.epoch, &there).unwrap());
        assert_eq!(note_shard(&state, "shop--0").unwrap_err().code, ErrorCode::Unavailable);
        assert_eq!(catalog.read("shop").unwrap().unwrap().roles, there.roles);
        drop((db, state));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O21, R-A4. A server lost between a change of the roles and the
    // note of it leaves the record of the sharded database as it was
    // before: whoever has the first shard next puts it right, that
    // server as it starts again or another as it takes the shard up. A
    // role that was dropped is then gone from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_roles_that_was_not_noted_is_noted_by_whoever_has_the_first_shard_next() {
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let catalog = &state.cluster.as_ref().unwrap().catalog;
        let db = first_shard(&state);
        note_shard(&state, "shop--0").unwrap();
        let roles = || catalog.read("shop").unwrap().unwrap().roles;
        assert_eq!(roles(), [("clerk".to_string(), vec![1; 48])]);

        change(&db, |tx| tx.set_role_secret("clerk", &[2; 48]));
        let starting = state.clone();
        crate::spawn_blocking(move || begin(&starting)).await.unwrap().unwrap();
        assert_eq!(roles(), [("clerk".to_string(), vec![2; 48])]);

        change(&db, |tx| tx.drop_role("clerk", false));
        detach(&state, "shop--0").await.unwrap();
        assert_eq!(roles().len(), 1);
        attach(&state, "shop--0", false, false).await.unwrap();
        assert!(roles().is_empty());
        drop((db, state));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O24. A server that is taking a database up gives no other
    // server its word for it, though it keeps a copy of the log whose
    // primary is silent: it is the one the record names, or about to be.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_is_taking_a_database_up_promises_it_to_no_other() {
        use database_protocol::message::Follow;
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        let promise = |term: u64| cluster.following.answer(&state, "shop--0", term, "h", Follow::Promise);
        cluster.following.answer(&state, "shop--0", 1, "h", Follow::Append { generation: 2, offset: 0, bytes: b"a log".to_vec() }).unwrap();
        std::thread::sleep(cluster.following.lead_after());
        let taking = Cluster::arrive(&state, "shop--0");
        // Counted, by whoever is at it.
        let again = Cluster::arrive(&state, "shop--0");
        drop(again);
        assert_eq!(promise(2).unwrap_err().code, ErrorCode::Unavailable);
        // A primary that still sends to its copy is told where the
        // copy stands, as ever: only a promise is refused.
        let told = cluster.following.answer(&state, "shop--0", 1, "h", Follow::Lead);
        assert!(matches!(told, Ok(database_protocol::message::Response::Chunk(_))), "{told:?}");
        drop(taking);
        // Its primary was heard from just now, and is silent again.
        std::thread::sleep(cluster.following.lead_after());
        let database_protocol::message::Response::Chunk(position) = promise(2).unwrap() else { panic!("where a copy stands") };
        assert_eq!(crate::follow::Position::decode(&position).unwrap().promised, 2);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O24. The server the record gives a database to is taking it
    // up, and that takes a while. The servers that keep its log hear
    // from nobody meanwhile, and could give one another their word: it
    // is not taken over while that server says it is at work.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_is_not_taken_over_from_the_server_that_is_taking_it_up() {
        use database_protocol::message::Follow;
        let dir = place();
        let nodes = [free(), free(), free()];
        let mut servers = Vec::new();
        for node in &nodes {
            servers.push(crate::Server::start(config(&dir, node)).await.unwrap());
        }
        let (name, history) = ("shop--0", format!("shop--0.{}", "5f".repeat(16)));
        let catalog = servers[0].state.cluster.as_ref().unwrap().catalog.clone();
        let claim = Record { node: nodes[0].clone(), loaded: false, history: history.clone(), copies: 3, followers: vec![nodes[1].clone(), nodes[2].clone()], term: 1, ..Record::default() };
        assert!(catalog.swap(name, 0, &claim).unwrap());
        let taking = Cluster::arrive(&servers[0].state, name);
        for server in &servers[1..] {
            let state = &server.state;
            state.cluster.as_ref().unwrap().following.answer(state, name, 1, &history, Follow::Append { generation: 2, offset: 0, bytes: b"a log".to_vec() }).unwrap();
        }
        // Several times as long as a copy waits before its server asks.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(catalog.read(name).unwrap(), Some(Record { epoch: 1, ..claim.clone() }), "it was taken from a server that was taking it up");
        // And once that server is at it no more, one of them asks and
        // is given the other's word, as for any server that is silent.
        drop(taking);
        until("one of the servers that keep the log to ask for the database", || catalog.read(name).unwrap().is_some_and(|now| now.node != nodes[0])).await;
        for server in servers {
            server.stop().await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O24. A server that takes a database over says it is taking it
    // up from before it writes the record that gives it the database:
    // whoever reads that record and asks finds it at work.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_takes_a_database_over_is_taking_it_up_from_before_the_record_says_so() {
        use database_protocol::message::Follow;
        let dir = place();
        let nodes = [free(), free()];
        let lost = free();
        let mut servers = Vec::new();
        for node in &nodes {
            servers.push(crate::Server::start(config(&dir, node)).await.unwrap());
        }
        let (name, history) = ("shop--0", format!("shop--0.{}", "5f".repeat(16)));
        let catalog = servers[0].state.cluster.as_ref().unwrap().catalog.clone();
        let had = Record { node: lost, loaded: true, history: history.clone(), copies: 3, followers: nodes.to_vec(), term: 1, ..Record::default() };
        assert!(catalog.swap(name, 0, &had).unwrap());
        // Whichever of them is given it gets no further than its turn
        // to take it up, which this test has.
        let clusters: Vec<&Cluster> = servers.iter().map(|server| server.state.cluster.as_ref().unwrap()).collect();
        let turns = [clusters[0].turn(name).await, clusters[1].turn(name).await];
        for server in &servers {
            let state = &server.state;
            state.cluster.as_ref().unwrap().following.answer(state, name, 1, &history, Follow::Append { generation: 2, offset: 0, bytes: b"a log".to_vec() }).unwrap();
        }
        until("one of the servers that keep the log to be given the database", || catalog.read(name).unwrap().is_some_and(|now| nodes.contains(&now.node))).await;
        let claimed = catalog.read(name).unwrap().unwrap();
        let claimant = nodes.iter().position(|node| *node == claimed.node).unwrap();
        assert!(!claimed.loaded && claimed.term > 1, "{claimed:?}");
        assert!(clusters[claimant].is_arriving(name), "the server the record names is not taking the database up by its own account");
        assert_eq!(clusters[claimant].following.answer(&servers[claimant].state, name, claimed.term + 9, &history, Follow::Promise).unwrap_err().code, ErrorCode::Unavailable);
        // And the other, which hears from nobody, takes nothing from it.
        tokio::time::sleep(Duration::from_millis(2000)).await;
        assert_eq!(catalog.read(name).unwrap(), Some(claimed));
        drop(turns);
        drop(clusters);
        for server in servers {
            server.stop().await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O21, R-O24. What is left in an order is finished by the server
    // that has the order, and an order that is being taken up is not
    // yet here: nothing is read from it, and nothing done on its word.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_order_that_is_being_taken_up_is_not_looked_at_for_what_is_left_in_it() {
        use database_protocol::query::Insert;
        use database_protocol::value::Value;
        let dir = place();
        let state = State::open(config(&dir, "a:1")).await.unwrap();
        let cluster = state.cluster.as_ref().unwrap();
        let order = state.engine.create_shard("shop--order", 2).unwrap();
        let mut txn = order.begin_write(state.config.lock_wait, false).unwrap();
        for def in crate::order::order_tables() {
            txn.ddl(&database_protocol::message::Ddl::CreateTable { def, if_not_exists: false }, None).unwrap();
        }
        txn.insert(&Insert::into("entries").set("role", "").set("body", Value::Bytes(Vec::new())), None).unwrap();
        txn.commit().unwrap();
        let looked = || cluster.uses.lock().unwrap().contains_key("shop--order");
        let taking = Cluster::arrive(&state, "shop--order");
        let sweeping = crate::order::sweeping(&state);
        cluster.orders.notify_one();
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(!looked(), "an order that was not yet this server's was read for what is left in it");
        drop(taking);
        cluster.orders.notify_one();
        until("the order to be looked at", looked).await;
        sweeping.abort();
        drop(order);
        drop(state);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server of a cluster of its own, with a database `shop` of two
    /// shards that holds a row of each in its table `t`, by their ids;
    /// and a transaction across the shards that adds one to both.
    async fn across_two_shards(dir: &Path) -> (crate::Server, database_client::Client, [i64; 2], Vec<(u32, crate::order::Part)>) {
        use database_client::Db;
        use database_protocol::expr::col;
        use database_protocol::message::Request;
        use database_protocol::query::{Insert, Update};
        use database_protocol::schema::{ColumnDef, TableDef};
        use database_protocol::value::{Type, Value};
        let mut config = config(dir, &free());
        // Whoever began a transaction finishes it, or the test does.
        config.cluster.as_mut().unwrap().settle_after = Duration::from_secs(600);
        let node = config.listen;
        let server = crate::Server::start(config).await.unwrap();
        let admin = database_client::Client::connect_url(&format!("database://the-administrator@{node}")).await.unwrap();
        admin.admin().create_sharded_database("shop", "a-password", 2).await.unwrap();
        let shop = database_client::Client::connect_url(&format!("database://shop:a-password@{node}")).await.unwrap();
        shop.create_sharded_table(TableDef::new("t").column(ColumnDef::new("id", Type::Int)).column(ColumnDef::new("n", Type::Int)).primary_key(["id"]), ["id"]).await.unwrap();
        let ids = [0, 1].map(|shard| (1i64..).find(|id| database_client::shard_of(&[Value::Int(*id)], 2) == shard).unwrap());
        for id in ids {
            shop.insert(Insert::into("t").set("id", id).set("n", 0)).await.unwrap();
        }
        let step = |n: u32, id: i64| crate::order::Step { n, statement: Request::Update(Update::table("t").key([id]).set("n", col("n") + 1)), expect: Some(1), summed: false, seeded: false };
        let parts = vec![(0, crate::order::Part::Statements(vec![step(0, ids[0])])), (1, crate::order::Part::Statements(vec![step(1, ids[1])]))];
        (server, shop, ids, parts)
    }

    /// Takes every connection this server's requests to `name` go over,
    /// as those do that wait there for one another.
    async fn all_connections(state: &Arc<State>, name: &str) -> Vec<database_client::Kept> {
        let every = database_client::Config::new("", 0, "", "").pool_size;
        let mut held = Vec::new();
        for _ in 0..every {
            held.push(state.cluster.as_ref().unwrap().peers.keep(state, name).await.unwrap());
        }
        held
    }

    async fn counted(shop: &database_client::Client, ids: [i64; 2]) -> [i64; 2] {
        use database_client::Db;
        use database_protocol::query::Query;
        let mut counted = [0; 2];
        for (n, id) in ids.into_iter().enumerate() {
            counted[n] = shop.query(Query::table("t").key([id])).await.unwrap().iter().next().unwrap().get("n").unwrap();
        }
        counted
    }

    // R-O22. The outcome of a transaction across shards is told to a shard
    // though requests that wait there, which may be for this very
    // outcome, hold every connection this server brings them over.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_outcome_is_told_though_those_who_wait_hold_every_connection() {
        let dir = place();
        let (server, shop, ids, parts) = across_two_shards(&dir).await;
        let state = server.state.clone();
        // Shard 1 gives its turn to nobody, so that the transaction has
        // the vote of shard 0 and waits for the other.
        let node = state.config.listen;
        let alone = database_client::Client::connect_url(&format!("database://shop--1:a-password@{node}")).await.unwrap();
        let alone = alone.begin().await.unwrap();
        let across = tokio::spawn({
            let state = state.clone();
            async move { crate::order::across(&state, "shop", "", parts).await }
        });
        let first = state.engine.database("shop--0").unwrap();
        until("shard 0 to vote", || !first.shard().votes.is_empty()).await;
        let held = all_connections(&state, "shop--0").await;
        alone.commit().await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(20), across).await.expect("the outcome waits behind those who wait for it").unwrap().unwrap();
        assert!(matches!(outcome, crate::order::Outcome::Committed(_)));
        assert_eq!(counted(&shop, ids).await, [1, 1]);
        drop((held, first));
        server.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O22. So is a transaction a shard has missed brought to it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_missed_transaction_is_brought_though_those_who_wait_hold_every_connection() {
        let dir = place();
        let (server, shop, ids, parts) = across_two_shards(&dir).await;
        let state = server.state.clone();
        // It has its place in the order, and its server is gone.
        let entry = crate::order::append(&state, "shop", "", parts.iter().map(|(shard, part)| (*shard, part.encode())).collect()).await.unwrap();
        let held = [all_connections(&state, "shop--0").await, all_connections(&state, "shop--1").await];
        let ran = state.engine.database("shop--0").unwrap().shard().ran;
        assert!(ran < entry.position);
        tokio::time::timeout(Duration::from_secs(20), crate::order::bring_missed(&state, "shop", 0, ran, entry.position)).await.expect("it waits behind those who wait for it").unwrap();
        assert_eq!(counted(&shop, ids).await, [1, 1]);
        drop(held);
        server.stop().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O22. A shard says which entry it is behind with though a writer has
    // its turn: it is asked by every server that waits to go on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shard_says_it_is_behind_without_its_turn() {
        use database_protocol::message::{Request, Response, Shard};
        let dir = place();
        let (server, _shop, _, parts) = across_two_shards(&dir).await;
        let state = server.state.clone();
        let node = state.config.listen;
        let alone = database_client::Client::connect_url(&format!("database://shop--0:a-password@{node}")).await.unwrap();
        let alone = alone.begin().await.unwrap();
        let ran = state.engine.database("shop--0").unwrap().shard().ran;
        let run = Request::Shard(Shard::Run { position: ran + 2, prev: ran + 1, settled: 0, time: 0, role: String::new(), part: parts[0].1.encode() });
        let word = tokio::time::timeout(Duration::from_secs(20), state.cluster.as_ref().unwrap().peers.ask(&state, "shop--0", &run, 1)).await.expect("it waits for the turn").unwrap();
        assert_eq!(word, [Response::Chunk(crate::order::Word::Behind(ran).encode())]);
        drop(alone);
        server.stop().await;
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
        let (_, dir) = catalog();
        let cluster = Cluster::open(&ClusterConfig::new(&dir, "a:1"), None).unwrap();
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

    // R-O27: the server that answers the most, where that is far more
    // than the others do on average, gives the one that answers the
    // fewest what brings them both nearest to the average; and nothing
    // where it is not the busiest, or not far above, or has little to do.
    #[test]
    fn the_busiest_server_gives_what_brings_it_and_the_other_nearest_to_the_average() {
        let of = |list: &[(&str, u64)]| list.iter().map(|(name, rate)| (name.to_string(), *rate)).collect::<Vec<_>>();
        let given = |rates: &[(&str, u64)], mine: &[(&str, u64)]| to_give("x", &of(rates), &of(mine), WORTH_BALANCING, &Default::default()).map(|(to, names)| (to, names.join(" ")));
        let to = |node: &str, names: &str| Some((node.to_string(), names.to_string()));
        let mine = [("a", 400), ("b", 300), ("c", 200), ("d", 100), ("idle", 0)];
        // Alone, or not a tenth above the average, or not listed.
        assert_eq!(given(&[("x", 1_000)], &mine), None);
        assert_eq!(given(&[("x", 1_000), ("y", 820)], &mine), None);
        assert_eq!(given(&[("w", 1_000), ("y", 0)], &mine), None);
        // A tenth above it, but the one that is asked 100 would leave
        // the other asked 919, less than a sixth under what this one
        // is: the two would soon change places again.
        assert_eq!(given(&[("x", 1_000), ("y", 819)], &mine), None);
        assert_eq!(given(&[("x", 1_100), ("y", 900)], &mine), None);
        // What it should give is 150, which 200 is as near to as 100,
        // and leaves the other asked 900: 100 is given. And 200, which
        // 200 makes, and leaves it asked 800.
        assert_eq!(given(&[("x", 1_000), ("y", 700)], &mine), to("y", "d"));
        assert_eq!(given(&[("x", 1_000), ("y", 600)], &mine), to("y", "c"));
        assert_eq!(given(&[("x", 1_000), ("y", 733)], &mine), to("y", "d"));
        assert_eq!(given(&[("x", 1_000), ("y", 734)], &mine), None, "a sixth less, and not nearly");
        // The busiest first, each that leaves what is given nearer to
        // what should be: 500 here, which the first and the last make.
        assert_eq!(given(&[("x", 1_000), ("y", 0)], &mine), to("y", "a d"));
        // One that takes it past by less than half of itself is given,
        // and one that takes it past by half is not.
        assert_eq!(given(&[("x", 1_000), ("y", 200)], &[("a", 600), ("b", 400)]), to("y", "a"));
        assert_eq!(given(&[("x", 1_000), ("y", 200)], &[("a", 800), ("b", 200)]), to("y", "b"));
        // To the one that answers the fewest, and of two that do, the
        // first by its address.
        assert_eq!(given(&[("w", 500), ("x", 1_000), ("y", 100), ("z", 300)], &mine), to("y", "a"));
        assert_eq!(given(&[("w", 0), ("x", 1_000), ("y", 0)], &mine), to("w", "a"));
        // Not the busiest, however far above: the busiest gives first,
        // and this one at a later look if it still should. Of two as
        // busy, the first by its address.
        assert_eq!(given(&[("w", 1_200), ("x", 1_000), ("y", 0)], &mine), None);
        assert_eq!(given(&[("w", 1_000), ("x", 1_000), ("y", 0)], &mine), None);
        assert_eq!(given(&[("x", 1_000), ("y", 0), ("z", 1_000)], &mine), to("y", "a"));
        // Several far above, and shards as coarse as the share each is
        // short of: the busiest gives all it should, alone.
        assert_eq!(given(&[("v", 2_000), ("w", 2_000), ("x", 2_800), ("y", 0)], &[("a", 700), ("b", 700), ("c", 700), ("d", 700)]), to("y", "a b"));
        // What leaves this one at the average, where the other could
        // take more: 500 here, though the other is short of 800. And
        // what takes the other to it, where this one could give more:
        // 300, which the busiest takes it nearest to.
        assert_eq!(given(&[("x", 1_500), ("y", 200), ("z", 1_300)], &mine), to("y", "a d"));
        assert_eq!(given(&[("w", 1_000), ("x", 1_500), ("y", 800)], &mine), to("y", "a"));
        // A server that has little to do gives nothing, however much
        // less another has.
        assert_eq!(given(&[("x", 199), ("y", 0)], &[("a", 100), ("b", 99)]), None);
        assert_eq!(given(&[("x", 200), ("y", 0)], &[("a", 100), ("b", 100)]), to("y", "a"));
        // No more than four at one look.
        let many: Vec<(String, u64)> = (0..40).map(|n| (format!("d{n:02}"), 10)).collect();
        assert_eq!(to_give("x", &of(&[("x", 400), ("y", 0)]), &many, WORTH_BALANCING, &Default::default()), Some(("y".to_string(), vec!["d00".to_string(), "d01".to_string(), "d02".to_string(), "d03".to_string()])));
    }

    /// What each server is asked, by the databases it has.
    fn asked_of(servers: &[Vec<(String, u64)>]) -> Vec<(String, u64)> {
        servers.iter().enumerate().map(|(n, mine)| (format!("s{n:02}"), mine.iter().map(|(_, rate)| rate).sum())).collect()
    }

    // R-O27: a few databases that are each asked far more than the
    // servers are on average are spread too, one to a server while there
    // are servers, and as evenly as their number allows past that: over
    // 3 to 12 servers, of which one has them all at first.
    #[test]
    fn databases_asked_the_same_are_spread_as_evenly_as_their_number_allows() {
        for count in 3..=12usize {
            for databases in 2..=16usize {
                let mut servers = vec![Vec::new(); count];
                servers[0] = (0..databases).map(|n| (format!("d{n:02}"), 300)).collect();
                let mut looks = 0;
                while let Some((from, to, names)) = {
                    let rates = asked_of(&servers);
                    (0..count).find_map(|n| to_give(&rates[n].0, &rates, &servers[n], WORTH_BALANCING, &Default::default()).map(|(to, names)| (n, to, names)))
                } {
                    let to: usize = to[1..].parse().unwrap();
                    let before = servers[from].len();
                    let (gone, left): (Vec<_>, Vec<_>) = std::mem::take(&mut servers[from]).into_iter().partition(|(name, _)| names.contains(name));
                    servers[from] = left;
                    servers[to].extend(gone);
                    assert!(servers[to].len() < before, "{databases} on {count}: a server was given as many as the giver had");
                    looks += 1;
                    assert!(looks <= databases, "{databases} on {count}: databases go round");
                }
                let have: Vec<usize> = servers.iter().map(Vec::len).collect();
                assert!(have.iter().max().unwrap() - have.iter().min().unwrap() <= 1, "{databases} on {count}: {have:?}");
            }
        }
    }

    // R-O27: what databases are asked varies, and what a server says of
    // itself is behind it by up to an eighth. Half an hour of that, a
    // look every five seconds, over clusters of 3 to 12 servers: a server
    // gives as `choose` has it, and databases that vary by a twentieth
    // stay where they were spread to. (Without the sixth that `betters`
    // asks for, 51 of the 483 given here went to a server that had had
    // them, and 28 were given after the first ten minutes.)
    #[test]
    fn databases_whose_load_varies_do_not_go_back_and_forth() {
        const LOOKS: usize = 360;
        let mut rng = database_engine::vfs::Rng::new(144);
        let (mut all, mut late, mut back) = (0, 0, 0);
        for run in 0..60 {
            let (count, databases) = (3 + run % 10, 2 + (run * 7) % 15);
            let mut at = vec![0usize; databases];
            let mut came = vec![0usize; databases];
            let mut been: Vec<Vec<usize>> = vec![vec![0]; databases];
            let mut said = vec![0u64; count];
            // To whom each last gave, what that said then, and when; and
            // what was counted to it since (`Gave`).
            let mut gave: Vec<Option<(usize, u64, u64, usize)>> = vec![None; count];
            const MINUTE: usize = 12;
            for look in 1..=LOOKS {
                for me in 0..count {
                    let load: Vec<u64> = (0..databases).map(|_| 285 + rng.below(31)).collect();
                    let mine: Vec<(String, u64)> = (0..databases).filter(|d| at[*d] == me && (came[*d] == 0 || look > came[*d] + 1)).map(|d| (d.to_string(), load[d])).collect();
                    if let Some(rate) = to_say(mine.iter().map(|(_, rate)| rate).sum(), said[me]) {
                        said[me] = rate;
                    }
                    let movable: Vec<(String, u64)> = mine.into_iter().filter(|(d, _)| came[d.parse::<usize>().unwrap()] == 0 || look >= came[d.parse::<usize>().unwrap()] + MINUTE).collect();
                    let mut rates: Vec<(String, u64)> = said.iter().enumerate().map(|(n, rate)| (n.to_string(), *rate)).collect();
                    if let Some((to, then, given, when)) = gave[me] {
                        if look < when + MINUTE {
                            if said[to] == then {
                                continue;
                            }
                            rates[to].1 = rates[to].1.max((then + given).min(said[me]));
                        }
                    }
                    let Some((to, names)) = to_give(&me.to_string(), &rates, &movable, WORTH_BALANCING, &Default::default()) else { continue };
                    let to: usize = to.parse().unwrap();
                    let mut given = 0;
                    for name in names {
                        let d: usize = name.parse().unwrap();
                        given += load[d];
                        (at[d], came[d]) = (to, look);
                        all += 1;
                        late += usize::from(look > LOOKS / 3);
                        back += usize::from(been[d].contains(&to));
                        been[d].push(to);
                    }
                    gave[me] = Some((to, said[to], given, look));
                }
            }
            let have: Vec<usize> = (0..count).map(|n| at.iter().filter(|at| **at == n).count()).collect();
            assert!(have.iter().max().unwrap() - have.iter().min().unwrap() <= 1, "{databases} on {count}: {have:?}");
        }
        println!("{all} given in all, {late} of them after ten minutes, {back} to a server that had had it");
        assert!(all > 300 && late * 50 <= all && back * 50 <= all, "{all} given, {late} after ten minutes, {back} back to where they had been");
    }

    // R-O27: a server that gave databases gives none until the one it
    // gave them to has said what it answers since.
    #[test]
    fn nothing_more_is_given_until_the_server_given_to_has_said_what_it_answers() {
        let rates = |list: &[(&str, u64)]| list.iter().map(|(name, rate)| (name.to_string(), *rate)).collect::<Vec<_>>();
        let given = Some(Given { to: "y".to_string(), said: 40, at: std::time::Instant::now() });
        assert!(!waits(&None, &rates(&[("x", 900), ("y", 40)])));
        assert!(waits(&given, &rates(&[("x", 900), ("y", 40)])));
        assert!(!waits(&given, &rates(&[("x", 900), ("y", 400)])));
        assert!(!waits(&given, &rates(&[("x", 900), ("y", 0)])));
        // Gone from the cluster, or no longer saying.
        assert!(!waits(&given, &rates(&[("x", 900)])));
        // Saying nothing for a minute, as one that was killed does.
        let long = std::time::Instant::now().checked_sub(WAIT_MOST + Duration::from_millis(10));
        assert!(!waits(&long.map(|at| Given { at, ..given.clone().unwrap() }), &rates(&[("x", 900), ("y", 40)])));
        let nearly = std::time::Instant::now().checked_sub(WAIT_MOST - Duration::from_secs(1));
        assert!(waits(&nearly.map(|at| Given { at, ..given.clone().unwrap() }), &rates(&[("x", 900), ("y", 40)])));
    }

    // R-O27: a server that gave databases counts what they were asked as
    // the other's for a minute, whatever that says it answers meanwhile:
    // one that has just taken them up says less than it will. So it does
    // not give more than it should have.
    #[test]
    fn what_a_server_gave_is_counted_as_the_other_s_while_it_says_less() {
        let of = |list: &[(&str, u64)]| list.iter().map(|(name, rate)| (name.to_string(), *rate)).collect::<Vec<_>>();
        let mine = of(&[("a", 200), ("b", 200)]);
        // Given two of four at 200 a second, it says 100: counted 400,
        // and the two are even.
        let gave: Gave = HashMap::from([("y".to_string(), (0, 400, std::time::Instant::now()))]);
        let mut rates = of(&[("x", 400), ("y", 100)]);
        assert!(to_give("x", &rates, &mine, WORTH_BALANCING, &Default::default()).is_some(), "as it says, it would be given another");
        with_given(&mut rates, &gave, 400);
        assert_eq!(rates, of(&[("x", 400), ("y", 400)]));
        assert_eq!(to_give("x", &rates, &mine, WORTH_BALANCING, &Default::default()), None);
        // What it says once it says more is what it is.
        let mut rates = of(&[("x", 400), ("y", 500)]);
        with_given(&mut rates, &gave, 400);
        assert_eq!(rates, of(&[("x", 400), ("y", 500)]));
        // A minute on, what it says is all there is.
        let long = std::time::Instant::now().checked_sub(WAIT_MOST + Duration::from_millis(10)).unwrap();
        let mut rates = of(&[("x", 400), ("y", 100)]);
        with_given(&mut rates, &HashMap::from([("y".to_string(), (0, 400, long))]), 400);
        assert_eq!(rates, of(&[("x", 400), ("y", 100)]));
        // Given what was asked more before it was split, it is counted
        // no busier than the giver, which goes on giving to another.
        let mut rates = of(&[("x", 600), ("y", 200), ("z", 0)]);
        with_given(&mut rates, &HashMap::from([("y".to_string(), (0, 1_500, std::time::Instant::now()))]), 600);
        assert_eq!(rates, of(&[("x", 600), ("y", 600), ("z", 0)]));
        assert_eq!(to_give("x", &rates, &of(&[("a", 150), ("b", 150), ("c", 150), ("d", 150)]), WORTH_BALANCING, &Default::default()).map(|(to, _)| to), Some("z".to_string()));
        // The busiest keeps all it has (just given it, or to be merged):
        // the next busiest gives in its place, and the least asked is
        // given something.
        let rates = of(&[("w", 340), ("x", 300), ("y", 110), ("z", 0)]);
        let mine = of(&[("a", 150), ("b", 150)]);
        assert_eq!(to_give("x", &rates, &mine, WORTH_BALANCING, &Default::default()), None, "not the busiest");
        let keeping: std::collections::HashSet<String> = ["w".to_string()].into();
        assert_eq!(to_give("x", &rates, &mine, WORTH_BALANCING, &keeping).map(|(to, _)| to), Some("z".to_string()));
    }

    // R-O27: a server that does not take a connection, as one that was
    // killed and is listed still, is passed over for the next that
    // answers fewest; and one that gave waits for its word.
    #[test]
    fn a_database_given_to_a_server_a_moment_ago_is_not_given_again() {
        let mine = vec![("one".to_string(), 300), ("shop--order".to_string(), 50), ("two".to_string(), 200)];
        let mut came = HashMap::new();
        let all = [("one".to_string(), 300), ("two".to_string(), 200)];
        assert_eq!(staying(mine.clone(), &came), all, "an order stays");
        came.insert("one".to_string(), std::time::Instant::now());
        assert_eq!(staying(mine.clone(), &came), [("two".to_string(), 200)]);
        came.insert("one".to_string(), std::time::Instant::now().checked_sub(WAIT_MOST + Duration::from_secs(1)).expect("a clock that has run a minute"));
        assert_eq!(staying(mine, &came), all, "and is given again a minute on");
    }

    #[test]
    fn a_server_that_takes_no_connection_is_given_nothing() {
        let dir = place();
        let catalog = Catalog::open(dir.join("cluster")).unwrap();
        let listening = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (dead, alive) = (free(), listening.local_addr().unwrap().to_string());
        catalog.register("me:1", 4, Some(1_000), "", &[], false).unwrap();
        catalog.register(&dead, 0, Some(0), "", &[], false).unwrap();
        catalog.register(&alive, 0, Some(10), "", &[], false).unwrap();
        let mine = [("a".to_string(), 300), ("b".to_string(), 300)];
        let mut given = None;
        let (to, names, said) = choose(&catalog, "me:1", 1_000, &mine, &mut given, &Gave::new(), WORTH_BALANCING).unwrap();
        // Worked out again without it: half of what is between the two.
        assert_eq!((to.as_str(), names, said), (alive.as_str(), vec!["a".to_string(), "b".to_string()], 10));
        // Waited for, until it says; and then given more, if that is
        // still due.
        given = Some(Given { to: alive.clone(), said: 10, at: std::time::Instant::now() });
        assert_eq!(choose(&catalog, "me:1", 1_000, &mine, &mut given, &Gave::new(), WORTH_BALANCING), None);
        assert!(given.is_some());
        catalog.register(&alive, 1, Some(20), "", &[], false).unwrap();
        assert!(choose(&catalog, "me:1", 1_000, &mine, &mut given, &Gave::new(), WORTH_BALANCING).is_some());
        assert!(given.is_none());
        // None that answers: nothing given.
        drop(listening);
        assert_eq!(choose(&catalog, "me:1", 1_000, &mine, &mut None, &Gave::new(), WORTH_BALANCING), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O27, R-O17: a server says what it answers only where that has
    // changed by an eighth, and a server that is asked little says
    // nothing: a cluster nobody uses writes nothing to its catalog.
    #[test]
    fn a_server_says_what_it_answers_only_where_that_has_changed_by_an_eighth() {
        assert_eq!(to_say(0, 0), None);
        assert_eq!(to_say(9, 0), None);
        assert_eq!(to_say(10, 0), Some(10));
        assert_eq!(to_say(9, 40), Some(0));
        assert_eq!(to_say(800, 800), None);
        assert_eq!(to_say(800, 701), None);
        assert_eq!(to_say(800, 700), Some(800));
        assert_eq!(to_say(700, 800), Some(700));
        assert_eq!(to_say(701, 800), None);
    }

    #[test]
    fn the_shard_split_is_the_next_in_order_and_only_for_a_hot_one_of_fewest_bits() {
        // One shard, hot: it is split.
        assert_eq!(to_split(&[0], &[0]), Some((0, 0)));
        assert_eq!(to_split(&[0], &[]), None);
        // Of two, the hot one is 1: 0 is split first, which holds as many.
        assert_eq!(to_split(&[1, 1], &[1]), Some((0, 1)));
        // 0 split: 1 holds twice the keys of each of the others, and is next.
        assert_eq!(to_split(&[2, 1, 2], &[0]), None);
        assert_eq!(to_split(&[2, 1, 2], &[1]), Some((1, 1)));
        // A hot shard of more bits than the fewest splits nothing: a key's
        // load that no split spreads stops the splits there.
        assert_eq!(to_split(&[2, 1, 2], &[2]), None);
        // No more than the most a database has.
        assert_eq!(to_split(&vec![10; MOST_SHARDS as usize], &[0]), None);
    }

    #[test]
    fn the_shards_merged_are_the_last_and_the_one_it_was_split_from() {
        assert_eq!(to_merge(&[0]), None);
        assert_eq!(to_merge(&[1, 1]), Some((1, 0, 1)));
        assert_eq!(to_merge(&[2, 1, 2]), Some((2, 0, 2)));
        assert_eq!(to_merge(&[2, 2, 2, 2]), Some((3, 1, 2)));
        assert_eq!(to_merge(&[3, 2, 2, 2, 3]), Some((4, 0, 3)));
    }

    #[test]
    fn splits_and_merges_by_themselves_leave_every_number_below_the_count_a_shard() {
        // Whatever is hot, every map they make is one a client reads: each
        // number below the count a shard, each key in one shard. And every
        // merge undoes the split before it.
        let mut bits = vec![0u8];
        let mut seen = vec![bits.clone()];
        for round in 0u32..200 {
            if round % 3 == 2 {
                let (last, sibling, b) = to_merge(&bits).unwrap();
                bits.truncate(last as usize);
                bits[sibling as usize] = b - 1;
                seen.pop();
                assert_eq!(seen.last(), Some(&bits));
            } else {
                let hot: Vec<u32> = (0..bits.len() as u32).filter(|n| (n * 7 + round) % 3 == 0).chain([bits.iter().position(|b| *b == *bits.iter().min().unwrap()).unwrap() as u32]).collect();
                let (next, b) = to_split(&bits, &hot).unwrap();
                bits[next as usize] = b + 1;
                bits.push(b + 1);
                assert_eq!(bits.len() as u32 - 1, next + (1 << b));
                seen.push(bits.clone());
            }
            for n in 0..bits.len() as u32 {
                assert!(crate::split::exists(&bits, n), "{n} of {bits:?}");
            }
            for hash in 0..4096u32 {
                assert_eq!((0..bits.len() as u32).filter(|n| database_protocol::shard::holds(*n, bits[*n as usize], hash)).count(), 1, "{hash} in {bits:?}");
            }
        }
    }

    #[test]
    fn a_shard_is_split_past_either_figure_and_merged_under_a_quarter_of_both() {
        let (bytes, commits) = (1 << 30, 2_000);
        assert!(past(bytes, 0, bytes, commits) && past(0, commits, bytes, commits) && !past(bytes - 1, commits - 1, bytes, commits));
        assert!(!past(u64::MAX, 0, 0, commits) && !past(0, u64::MAX, bytes, 0));
        assert!(under(bytes / 4, commits / 4, bytes, commits) && !under(bytes / 4 + 1, 0, bytes, commits) && !under(0, commits / 4 + 1, bytes, commits));
        // Merged, two such make one at half of what splits it: it must
        // double before it is split again.
        assert!(!past(2 * (bytes / 4), 2 * (commits / 4), bytes, commits));
        assert!(under(u64::MAX, 0, 0, commits) && !under(0, 0, 0, 0));
    }

    #[test]
    fn a_server_says_what_its_shards_hold_and_commit() {
        let (catalog, _dir) = catalog();
        let said = [ShardSaid { name: "shop--0".into(), bytes: 5 << 20, commits: 300 }, ShardSaid { name: "shop--1".into(), bytes: 0, commits: 0 }];
        catalog.register("a:1", 2, Some(400), "", &said, false).unwrap();
        catalog.register("b:1", 0, None, "", &[ShardSaid { name: "shop--2".into(), bytes: 7, commits: 9 }], false).unwrap();
        let mut shards = catalog.shards().unwrap();
        shards.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        assert_eq!(shards, vec![("a:1".into(), said[0].clone()), ("a:1".into(), said[1].clone()), ("b:1".into(), ShardSaid { name: "shop--2".into(), bytes: 7, commits: 9 })]);
        // What a server says of itself is read as it was.
        assert_eq!(catalog.rates().unwrap(), vec![("a:1".to_string(), 400)]);
        assert_eq!(catalog.loads().unwrap(), vec![("a:1".to_string(), 2), ("b:1".to_string(), 0)]);
    }

    #[test]
    fn servers_are_listed_by_the_address_they_gave() {
        let (catalog, dir) = catalog();
        catalog.register("database-1.nodes:5454", 0, Some(0), "", &[], false).unwrap();
        catalog.register("[::1]:5454", 3, Some(1_250), "", &[], false).unwrap();
        assert_eq!(catalog.nodes().unwrap(), ["[::1]:5454", "database-1.nodes:5454"]);
        assert_eq!(catalog.loads().unwrap(), [("[::1]:5454".to_string(), 3), ("database-1.nodes:5454".to_string(), 0)]);
        assert_eq!(catalog.rates().unwrap(), [("[::1]:5454".to_string(), 1_250), ("database-1.nodes:5454".to_string(), 0)]);
        catalog.register("[::1]:5454", 4, Some(70), "", &[], false).unwrap();
        assert_eq!(catalog.loads().unwrap()[0].1, 4);
        assert_eq!(catalog.rates().unwrap()[0].1, 70);
        // One that says nothing of what it answers is listed, and not
        // among those that say.
        catalog.register("[::1]:5454", 4, None, "", &[], false).unwrap();
        assert_eq!(catalog.loads().unwrap()[0], ("[::1]:5454".to_string(), 4));
        assert_eq!(catalog.rates().unwrap(), [("database-1.nodes:5454".to_string(), 0)]);
        catalog.unregister("[::1]:5454");
        assert_eq!(catalog.nodes().unwrap(), ["database-1.nodes:5454"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R-O30. A server says its zone, with what it answers or without, and
    // a build that reads no zone reads the rest as it did.
    #[test]
    fn a_server_says_its_zone_beside_what_it_answers() {
        let (catalog, dir) = catalog();
        catalog.register("a:1", 2, Some(300), "east", &[], false).unwrap();
        catalog.register("b:1", 0, None, "west", &[], false).unwrap();
        catalog.register("c:1", 1, None, "", &[], false).unwrap();
        let zone = |zone: &str| zone.to_string();
        assert_eq!(catalog.zones().unwrap(), [("a:1".to_string(), zone("east")), ("b:1".to_string(), zone("west")), ("c:1".to_string(), zone(""))]);
        assert_eq!(catalog.rates().unwrap(), [("a:1".to_string(), 300)], "a zone is not taken for a rate");
        assert_eq!(catalog.loads().unwrap(), [("a:1".to_string(), 2), ("b:1".to_string(), 0), ("c:1".to_string(), 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn zoned(nodes: &[(&str, &str)]) -> Vec<(String, String)> {
        nodes.iter().map(|(node, zone)| (node.to_string(), zone.to_string())).collect()
    }

    // R-O30. The copies of a part's log go to three zones where the
    // cluster has three, whichever zone the server that has it is in;
    // to those that kept it before, where their zones allow; and where
    // nobody says a zone, as they did before zones were said.
    #[test]
    fn followers_are_chosen_in_zones_the_copies_are_not_in() {
        let nodes = zoned(&[("a2", "a"), ("a3", "a"), ("b1", "b"), ("b2", "b"), ("c1", "c")]);
        assert_eq!(followers_for("a", 2, &[], &nodes), ["b1", "c1"]);
        assert_eq!(followers_for("b", 2, &[], &nodes), ["a2", "c1"]);
        assert_eq!(followers_for("c", 2, &[], &nodes), ["a2", "b1"]);
        // Those that kept it, first among the servers of a zone it
        // needs, and kept in their order.
        assert_eq!(followers_for("a", 2, &["b2".to_string()], &nodes), ["b2", "c1"]);
        assert_eq!(followers_for("a", 2, &["c1".to_string(), "b2".to_string()], &nodes), ["c1", "b2"]);
        // But not one in a zone that has a copy, while another zone has
        // none.
        assert_eq!(followers_for("a", 2, &["a2".to_string(), "b2".to_string()], &nodes), ["b2", "c1"]);
        // Two zones: two copies in one of them.
        let two = zoned(&[("a2", "a"), ("b1", "b"), ("b2", "b")]);
        assert_eq!(followers_for("a", 2, &[], &two), ["b1", "a2"]);
        // No zones said: those that kept it, then by address.
        let none = zoned(&[("n1", ""), ("n2", ""), ("n3", "")]);
        assert_eq!(followers_for("", 2, &[], &none), ["n1", "n2"]);
        assert_eq!(followers_for("", 2, &["n3".to_string()], &none), ["n3", "n1"]);
        // Fewer servers than copies: as many as there are.
        assert_eq!(followers_for("a", 2, &[], &zoned(&[("b1", "b")])), ["b1"]);
    }

    // R-O30. A follower that shares a zone with another copy is to give
    // its copy to a server of a zone the copies are not in, where there
    // is one; and none is, where the copies are in all the zones they
    // can be.
    #[test]
    fn a_copy_in_a_zone_another_copy_is_in_is_moved_where_a_zone_has_none() {
        let followers = |nodes: &[&str]| nodes.iter().map(|node| node.to_string()).collect::<Vec<String>>();
        let nodes = zoned(&[("a2", "a"), ("b1", "b"), ("b2", "b"), ("c1", "c")]);
        assert_eq!(out_of_place("a", &followers(&["a2", "b1"]), &nodes), Some("a2".to_string()));
        assert_eq!(out_of_place("a", &followers(&["b1", "b2"]), &nodes), Some("b2".to_string()));
        assert_eq!(out_of_place("a", &followers(&["b1", "c1"]), &nodes), None);
        // No server in a zone the copies are not in.
        let two = zoned(&[("a2", "a"), ("b1", "b"), ("b2", "b")]);
        assert_eq!(out_of_place("a", &followers(&["b1", "b2"]), &two), None);
        // Nobody says a zone.
        assert_eq!(out_of_place("", &followers(&["n1", "n2"]), &zoned(&[("n1", ""), ("n2", ""), ("n3", "")])), None);
        // A copy is moved for its zone only into more zones: not to
        // another server of a zone the copies are in, as when the
        // server of the missing zone takes no connection.
        assert!(in_more_zones("a", &followers(&["a2", "b1"]), &followers(&["c1", "b1"]), &nodes));
        assert!(!in_more_zones("a", &followers(&["b1", "b2"]), &followers(&["b1", "a2"]), &nodes));
        assert!(!in_more_zones("a", &followers(&["a2", "b1"]), &followers(&["a2", "b1"]), &nodes));
    }

    // R-O31. What an operator says of a record, that the one copy of
    // its log left may take it up alone, is said of that record only:
    // a record written after it, from its fields, does not say it.
    #[test]
    fn a_record_says_it_may_be_taken_up_alone_only_of_itself() {
        let (catalog, dir) = catalog();
        let first = Record { node: "a:1".into(), loaded: true, history: "h".into(), copies: 3, followers: vec!["b:1".into(), "c:1".into()], term: 2, ..Record::default() };
        assert!(catalog.swap("shop--0", 0, &first).unwrap());
        let read = catalog.read("shop--0").unwrap().unwrap();
        assert!(!read.alone());
        let marked = Record { epoch: read.epoch + 1, alone: read.epoch + 1, ..read.clone() };
        assert!(catalog.swap("shop--0", read.epoch, &marked).unwrap());
        let read = catalog.read("shop--0").unwrap().unwrap();
        assert!(read.alone());
        assert_eq!((read.followers.len(), read.term), (2, 2), "{read:?}");
        let next = Record { epoch: read.epoch + 1, node: "c:1".into(), ..read.clone() };
        assert!(catalog.swap("shop--0", read.epoch, &next).unwrap());
        assert!(!catalog.read("shop--0").unwrap().unwrap().alone());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
