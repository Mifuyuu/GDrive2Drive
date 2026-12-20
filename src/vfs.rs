//! The files of the drive: folders as Google lists them, content that is fetched as it is read, and
//! changes that are kept on this PC until Google has them.
//!
//! Locks are taken in this order: the streams of a content, the tree, the data of a content. Nothing
//! waits for the network with the tree or a data locked.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::drive::{Drive, Entry, Error, Sending, Storage, Type};
use crate::http::Response;
use crate::win;

/// Others wait in a queue. One at a time would make many small files slow.
const UPLOADS_AT_ONCE: usize = 2;
const ACCOUNT_CHECK_EVERY: Duration = Duration::from_secs(300);
const PIECE: usize = 256 << 10;
/// A read a little further on takes what is between too, rather than asking anew.
const SKIP: u64 = 1 << 20;
const FIRST_FETCH: u64 = 1 << 20;
const LONGEST_FETCH: u64 = 256 << 20;
const ROOT: u64 = 1;

/// What Windows is told when something fails.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Code(pub i32);

macro_rules! codes {
    ($($name:ident = $code:literal),* $(,)?) => {
        $(pub const $name: Code = Code($code as u32 as i32);)*
    };
}

codes! {
    INVALID = 0xC000_000D,
    END_OF_FILE = 0xC000_0011,
    ACCESS_DENIED = 0xC000_0022,
    NOT_FOUND = 0xC000_0034,
    COLLISION = 0xC000_0035,
    PATH_NOT_FOUND = 0xC000_003A,
    DISK_FULL = 0xC000_007F,
    IS_A_FOLDER = 0xC000_00BA,
    NOT_EMPTY = 0xC000_0101,
    NOT_A_FOLDER = 0xC000_0103,
    REPARSE = 0x0000_0104,
    DELETED = 0xC000_0123,
    IO_ERROR = 0xC000_0185,
    UNREACHABLE = 0xC000_023C,
    NOT_A_LINK = 0xC000_0275,
}

impl From<Error> for Code {
    fn from(error: Error) -> Code {
        match error {
            Error::Offline(_) | Error::Stopped | Error::SignIn => UNREACHABLE,
            Error::NotFound => NOT_FOUND,
            Error::Denied(_) => ACCESS_DENIED,
            Error::Full => DISK_FULL,
            _ => IO_ERROR,
        }
    }
}

impl From<io::Error> for Code {
    fn from(error: io::Error) -> Code {
        if error.kind() == io::ErrorKind::StorageFull { DISK_FULL } else { IO_ERROR }
    }
}

type Result<T> = std::result::Result<T, Code>;

/// What the mount tells its owner.
pub enum News {
    Log(String),
    /// A file of this size has arrived at Google.
    Uploaded(u64),
    /// Something the user should know.
    Problem(String),
    Account(Storage, String),
    /// Whether Google answered, about once a minute.
    Google(std::result::Result<(), Error>),
}

pub struct Options {
    /// The cache: content, with a note beside each file that Google does not have yet, or a record
    /// of which parts are there.
    pub dir: PathBuf,
    /// How large the cache may grow. Files that wait for upload can take more.
    pub limit: u64,
    /// How much of the disk is left to others.
    pub spare: u64,
    /// From closing a file to its upload, as programs often write one in several goes.
    pub delay: Duration,
    /// How often Google is asked what changed elsewhere.
    pub poll: Duration,
}

/// A file in the upload queue.
#[derive(Clone, PartialEq, Debug)]
pub struct Upload {
    pub name: String,
    pub size: u64,
    pub uploading: bool,
    /// From 0 to 1, once it has begun.
    pub done: Option<f64>,
    /// Bytes a second, once it is steady enough to tell.
    pub speed: Option<f64>,
    /// How often it has failed.
    pub failed: u32,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Info {
    pub number: u64,
    pub folder: bool,
    /// A shortcut to a folder.
    pub link: bool,
    pub size: u64,
    pub created: u64,
    pub modified: u64,
}

/// The parts of a file that the cache holds, in order and apart.
#[derive(Default, Clone, PartialEq, Debug)]
struct Parts(Vec<(u64, u64)>);

impl Parts {
    fn add(&mut self, mut from: u64, mut to: u64) {
        self.0.retain(|&(start, end)| {
            let apart = end < from || start > to;
            if !apart {
                (from, to) = (from.min(start), to.max(end));
            }
            apart
        });
        let at = self.0.partition_point(|&(start, _)| start < from);
        self.0.insert(at, (from, to));
    }

    /// The first place from `from` up to `to` that is not there.
    fn missing(&self, from: u64, to: u64) -> Option<u64> {
        let part = self.0.iter().find(|&&(start, end)| start <= from && from < end);
        let at = part.map_or(from, |&(_, end)| end);
        (at < to).then_some(at)
    }

    fn size(&self) -> u64 {
        self.0.iter().map(|(from, to)| to - from).sum()
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Happened {
    Added,
    Removed,
    Modified,
}

/// Something that changed elsewhere, for the programs that show it.
#[derive(Clone, PartialEq, Debug)]
pub struct Notice {
    pub path: String,
    pub folder: bool,
    pub happened: Happened,
}

/// In it is every folder that a shortcut leads to, by its ID. Google's own program does the same.
const TARGETS: &str = r"\.shortcut-targets-by-id\";

/// What follows [`TARGETS`] in a path. Windows may give it in upper case.
fn below_targets(path: &str) -> Option<&str> {
    let (start, rest) = path.split_at_checked(TARGETS.len())?;
    start.eq_ignore_ascii_case(TARGETS).then_some(rest)
}

/// Whether a path is that of a folder as a shortcut leads to it. Who deletes or renames that would
/// mean the shortcut.
pub fn is_target(path: &str) -> bool {
    below_targets(path).is_some_and(|id| !id.contains('\\'))
}

/// The content of a file, shared by all who have it open.
/// How far an upload is, and how fast it goes.
#[derive(Default)]
struct Pace {
    sent: u64,
    /// When the speed was last measured, and how far it was then.
    from: Option<(Instant, u64)>,
    measured: u32,
    speed: f64,
}

impl Pace {
    fn reached(&mut self, sent: u64, now: Instant) {
        self.sent = sent;
        match self.from {
            Some((at, _)) if now - at < Duration::from_secs(1) => return,
            Some((at, before)) if sent >= before => {
                let speed = (sent - before) as f64 / (now - at).as_secs_f64();
                // The mean of the last 15 seconds or so, or the time left would jump about.
                self.measured += 1;
                self.speed += (speed - self.speed) / f64::from(self.measured.min(15));
            }
            // The beginning, or a part is sent again.
            _ => {}
        }
        self.from = Some((now, sent));
    }

    /// Not from the first moments, when Windows takes what is not sent yet, nor when it is stuck.
    fn speed(&self, now: Instant) -> Option<f64> {
        let lately = self.from.is_some_and(|(at, _)| now - at < Duration::from_secs(30));
        (lately && self.measured >= 3 && self.speed >= 1.0).then_some(self.speed)
    }
}

pub struct Content {
    path: PathBuf,
    data: Mutex<Data>,
    streams: Mutex<Streams>,
    pace: Mutex<Pace>,
}

struct Data {
    file: Option<File>,
    /// The file on Drive that the content comes from.
    id: String,
    size: u64,
    md5: String,
    modified: u64,
    parts: Parts,
    /// Grows when some of the parts go.
    losses: u64,
    /// A record of the parts is on the disk. It may lack some, but never has too many.
    recorded: bool,
    /// There is more to record.
    unrecorded: bool,
    /// The user may not change it.
    fixed: bool,
    /// Grows when the content on Drive is another one.
    source: u64,
    /// Google does not have this content yet, and `parts` does not count: all of it is here.
    dirty: Option<Dirty>,
    uploading: bool,
    /// Grows with every change made here.
    version: u64,
    open: u32,
    writers: u32,
    used: Instant,
}

struct Dirty {
    due: Instant,
    failed: u32,
    /// Where an upload that was cut off goes on, and the version it is of.
    session: Option<(String, u64)>,
}

impl Dirty {
    fn new(due: Instant) -> Dirty {
        Dirty { due, failed: 0, session: None }
    }

    /// Waits longer after each try that failed.
    fn postpone(&mut self, delay: Duration) {
        self.failed += 1;
        let wait = (delay * (1 << self.failed.min(10))).min(Duration::from_secs(300));
        self.due = Instant::now() + wait;
    }
}

#[derive(Default)]
struct Streams {
    open: Vec<Stream>,
    /// Where the last one ended, and its length: reading on from there gets a longer one.
    ended: (u64, u64),
}

struct Stream {
    answer: Response,
    source: u64,
    at: u64,
    end: u64,
    length: u64,
}

impl Content {
    fn pace(&self) -> MutexGuard<'_, Pace> {
        self.pace.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn new(dir: &Path, entry: Option<&Entry>) -> Content {
        let name = &win::random_hex()[..32];
        Content::at(dir.join(format!("{name}.data")), entry)
    }

    fn at(path: PathBuf, entry: Option<&Entry>) -> Content {
        let data = Data {
            file: None,
            id: entry.map_or(String::new(), |e| e.target.as_ref().unwrap_or(&e.id).clone()),
            size: entry.map_or(0, |e| e.size),
            md5: entry.map_or(String::new(), |e| e.md5.clone()),
            modified: entry.map_or_else(win::now, |e| e.modified),
            parts: Parts::default(),
            losses: 0,
            recorded: false,
            unrecorded: false,
            fixed: entry.is_some_and(|e| e.fixed),
            source: 0,
            dirty: None,
            uploading: false,
            version: 0,
            open: 0,
            writers: 0,
            used: Instant::now(),
        };
        Content {
            path,
            data: Mutex::new(data),
            streams: Mutex::default(),
            pace: Mutex::default(),
        }
    }

    fn data(&self) -> MutexGuard<'_, Data> {
        self.data.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn streams(&self) -> MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn note(&self) -> PathBuf {
        self.path.with_extension("json")
    }

    /// Notes which parts are here, once they are on the disk.
    fn record(&self) -> io::Result<()> {
        let (file, parts, losses) = {
            let mut data = self.data();
            let nothing = data.md5.is_empty() || data.parts.size() == 0 || data.dirty.is_some();
            if !data.unrecorded || nothing {
                return Ok(());
            }
            (data.file(&self.path)?.try_clone()?, data.parts.clone(), data.losses)
        };
        file.sync_data()?;
        let mut data = self.data();
        if data.losses != losses {
            return Ok(());
        }
        let unrecorded = data.parts != parts;
        let record = Record {
            id: data.id.clone(),
            size: data.size,
            md5: data.md5.clone(),
            parts: parts.0,
            used: win::now().saturating_sub(data.used.elapsed().as_nanos() as u64 / 100),
        };
        let new = self.path.with_extension("new");
        fs::write(&new, serde_json::to_string(&record)?)?;
        fs::rename(new, self.path.with_extension(RECORD))?;
        (data.recorded, data.unrecorded) = (true, unrecorded);
        Ok(())
    }

    /// The MD5 of what is here, unless it is changed meanwhile.
    fn md5(&self, version: u64) -> io::Result<Option<String>> {
        let (mut md5, mut at, mut buffer) = (win::Md5::new(), 0, vec![0; PIECE]);
        loop {
            let mut data = self.data();
            if data.version != version {
                return Ok(None);
            }
            let piece = (data.size - at).min(PIECE as u64) as usize;
            if piece == 0 {
                return Ok(Some(md5.finish()));
            }
            read_at(data.file(&self.path)?, at, &mut buffer[..piece])?;
            drop(data);
            md5.add(&buffer[..piece]);
            at += piece as u64;
        }
    }
}

impl Drop for Content {
    fn drop(&mut self) {
        let data = self.data.get_mut().unwrap_or_else(PoisonError::into_inner);
        if data.dirty.is_none() && !data.recorded {
            data.file = None;
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl Data {
    fn file(&mut self, path: &Path) -> io::Result<&File> {
        if self.file.is_none() {
            let file = File::options().read(true).write(true).create(true).truncate(false).open(path)?;
            win::make_sparse(&file)?;
            file.set_len(self.size)?;
            self.file = Some(file);
        }
        self.file.as_ref().ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    /// The first place up to `to` that has to be fetched.
    fn missing(&self, from: u64, to: u64) -> Option<u64> {
        if self.dirty.is_some() { None } else { self.parts.missing(from, to.min(self.size)) }
    }

    /// Before anything that makes the record wrong.
    fn drop_record(&mut self, path: &Path) -> io::Result<()> {
        self.losses += 1;
        if self.recorded {
            fs::remove_file(path.with_extension(RECORD))?;
            self.recorded = false;
        }
        Ok(())
    }

    /// Lets go of what is cached.
    fn forget(&mut self, path: &Path) -> io::Result<()> {
        self.drop_record(path)?;
        self.parts = Parts::default();
        let Some(file) = &self.file else { return fs::remove_file(path) };
        file.set_len(0)?;
        file.set_len(self.size)
    }

    /// Takes over what Google says about the content, and tells whether it is another one.
    fn take(&mut self, path: &Path, entry: &Entry) -> bool {
        self.fixed = entry.fixed;
        if self.dirty.is_some() {
            return false;
        }
        let other = self.md5 != entry.md5 || self.size != entry.size;
        if other {
            self.source += 1;
            self.size = entry.size;
            self.md5 = entry.md5.clone();
            // If it fails, nothing counts as cached all the same, and the record has another MD5.
            let _ = self.forget(path);
            self.parts = Parts::default();
        }
        self.modified = entry.modified;
        other
    }

    fn resize(&mut self, path: &Path, size: u64) -> io::Result<()> {
        self.file(path)?.set_len(size)?;
        self.size = size;
        Ok(())
    }
}

fn read_at(file: &File, mut at: u64, mut buffer: &mut [u8]) -> io::Result<()> {
    while !buffer.is_empty() {
        let read = file.seek_read(buffer, at)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        at += read as u64;
        buffer = &mut buffer[read..];
    }
    Ok(())
}

fn write_at(file: &File, mut at: u64, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = file.seek_write(bytes, at)?;
        at += written as u64;
        bytes = &bytes[written..];
    }
    Ok(())
}

/// The name and the folder that Google has for a file.
type Place = (String, String);

struct Node {
    /// Empty for a new file until its first upload.
    id: String,
    /// What a shortcut leads to. Its content is uploaded there.
    target: Option<String>,
    parent: u64,
    /// As Windows shows it.
    name: String,
    /// As Google has it, or is to have it.
    real: String,
    on_drive: Option<Place>,
    created: u64,
    modified: u64,
    read_only: bool,
    /// When this PC last changed it on Drive. What Google said before that is out of date.
    touched: Option<Instant>,
    kind: Kind,
}

enum Kind {
    Folder {
        /// By the name in lower case, as Windows does not tell cases apart.
        children: HashMap<String, u64>,
        /// All of them are known.
        read: bool,
    },
    File(Arc<Content>),
    /// What a `.url` file says.
    Link(Vec<u8>),
    /// To a folder, which has a node of its own.
    Shortcut,
}

impl Node {
    fn content(&self) -> Option<&Arc<Content>> {
        if let Kind::File(content) = &self.kind { Some(content) } else { None }
    }

    fn is_folder(&self) -> bool {
        matches!(self.kind, Kind::Folder { .. } | Kind::Shortcut)
    }

    fn fits(&self, entry: &Entry) -> bool {
        match self.kind {
            Kind::Folder { .. } => entry.kind == Type::Folder && entry.target.is_none(),
            Kind::Shortcut => entry.kind == Type::Folder && entry.target.is_some(),
            Kind::File(_) => entry.kind == Type::File,
            Kind::Link(_) => entry.kind == Type::Link,
        }
    }

    /// Whether what Google said at `time` is older than what this PC knows.
    fn newer_than(&self, time: Instant) -> bool {
        self.on_drive.is_none() || self.touched.is_some_and(|touched| touched >= time)
    }
}

/// What is kept beside a file that Google does not have yet, to upload it after a restart.
#[derive(Serialize, Deserialize)]
struct Note {
    id: String,
    #[serde(default)]
    target: Option<String>,
    on_drive: Option<Place>,
    name: String,
    parent: String,
    created: u64,
    modified: u64,
}

const RECORD: &str = "parts";

/// What is kept beside cached content, to use it again after a restart if Google still has the same.
#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    size: u64,
    md5: String,
    parts: Vec<(u64, u64)>,
    /// When it was last used, to let go of the oldest.
    used: u64,
}

struct Tree {
    nodes: HashMap<u64, Node>,
    by_id: HashMap<String, u64>,
    next: u64,
    /// The files that Google does not have yet.
    dirty: BTreeSet<u64>,
    /// Folders being listed, and whether something changed since that began.
    listing: HashMap<u64, bool>,
    /// What this PC deleted, as Google may still tell of it. In the future while it is at it.
    gone: HashMap<String, Instant>,
    cache: PathBuf,
    /// Content from before the start, by the ID of the file, until its file is seen.
    cached: HashMap<String, (PathBuf, Record)>,
    /// Files saved by [`Tree::put`], to be told.
    saved: Vec<String>,
}

impl Tree {
    fn node(&self, number: u64) -> Result<&Node> {
        self.nodes.get(&number).ok_or(DELETED)
    }

    fn id(&self, number: u64) -> String {
        self.nodes.get(&number).map_or(String::new(), |node| node.id.clone())
    }

    fn add(&mut self, node: Node) -> u64 {
        let number = self.next;
        self.next += 1;
        if !node.id.is_empty() {
            self.by_id.insert(node.id.clone(), number);
        }
        self.nodes.insert(number, node);
        self.attach(number);
        number
    }

    /// This PC is about to delete it. Neither news nor an upload is to bring it back.
    fn deleting(&mut self, id: &str) {
        self.gone.insert(id.into(), Instant::now() + Duration::from_secs(3600));
    }

    fn is_deleting(&self, id: &str) -> bool {
        self.gone.get(id).is_some_and(|gone| *gone > Instant::now())
    }

    /// The content of a file, from before the start if it is still the same.
    fn content(&mut self, entry: &Entry) -> Content {
        let id = entry.target.as_ref().unwrap_or(&entry.id);
        if let Some((path, record)) = self.cached.remove(id) {
            if !entry.md5.is_empty() && (&record.md5, record.size) == (&entry.md5, entry.size) {
                let content = Content::at(path, Some(entry));
                let mut data = content.data();
                (data.parts, data.recorded) = (Parts(record.parts), true);
                drop(data);
                return content;
            }
            discard_cached(&path);
        }
        Content::new(&self.cache, Some(entry))
    }

    /// The folder to look into: another one if this is a shortcut.
    fn follow(&mut self, number: u64) -> u64 {
        let Some(node) = self.nodes.get(&number) else { return number };
        match (&node.kind, node.target.clone()) {
            (Kind::Shortcut, Some(target)) => self.folder(&target),
            _ => number,
        }
    }

    fn children(&mut self, folder: u64) -> Option<&mut HashMap<String, u64>> {
        match &mut self.nodes.get_mut(&folder)?.kind {
            Kind::Folder { children, .. } => Some(children),
            _ => None,
        }
    }

    fn child(&self, folder: u64, name: &str) -> Option<u64> {
        match &self.nodes.get(&folder)?.kind {
            Kind::Folder { children, .. } => children.get(&name.to_lowercase()).copied(),
            _ => None,
        }
    }

    /// Puts a node into its folder under a name that no other has there.
    fn attach(&mut self, number: u64) {
        let Some(node) = self.nodes.get(&number) else { return };
        let (parent, name) = (node.parent, shown(&node.real, matches!(node.kind, Kind::Link(_))));
        let end: String = node.id.chars().rev().take(6).collect();
        let mark = if node.id.is_empty() { number.to_string() } else { end.chars().rev().collect() };
        let free = |name: &str| self.child(parent, name).is_none_or(|other| other == number);
        let name = [name.clone(), marked(&name, &mark), marked(&name, &number.to_string())]
            .into_iter()
            .find(|name| name.encode_utf16().count() <= 255 && free(name))
            .unwrap_or_else(|| format!("{number}"));
        if let Some(children) = self.children(parent) {
            children.insert(name.to_lowercase(), number);
        }
        if let Some(node) = self.nodes.get_mut(&number) {
            node.name = name;
        }
    }

    fn detach(&mut self, number: u64) {
        let Some(node) = self.nodes.get(&number) else { return };
        let (parent, key) = (node.parent, node.name.to_lowercase());
        if let Some(children) = self.children(parent)
            && children.get(&key) == Some(&number)
        {
            children.remove(&key);
        }
    }

    /// Takes over what Google says about a file or folder.
    fn put(&mut self, entry: &Entry, parent: u64) -> u64 {
        let place = Some((entry.name.clone(), entry.parent.clone()));
        let link = || format!("[InternetShortcut]\r\nURL={}\r\n", entry.link).into_bytes();
        let known = self.by_id.get(&entry.id).copied();
        let other = known.filter(|n| self.nodes.get(n).is_some_and(|node| !node.fits(entry)));
        if let Some(other) = other {
            // What a shortcut leads to is gone, or back.
            let saved = self.remove(other, true);
            self.saved.extend(saved);
        }
        if let (Type::Folder, Some(target)) = (entry.kind, &entry.target) {
            let folder = self.folder(target);
            if let Some(node) = self.nodes.get_mut(&folder).filter(|node| node.parent == 0) {
                node.read_only = entry.fixed && folder != ROOT;
            }
        }
        let Some(&number) = self.by_id.get(&entry.id) else {
            let kind = match entry.kind {
                Type::Folder if entry.target.is_some() => Kind::Shortcut,
                Type::Folder => Kind::Folder { children: HashMap::new(), read: false },
                Type::Link => Kind::Link(link()),
                Type::File => Kind::File(Arc::new(self.content(entry))),
            };
            return self.add(Node {
                id: entry.id.clone(),
                target: entry.target.clone(),
                parent,
                name: String::new(),
                real: entry.name.clone(),
                on_drive: place,
                created: entry.created,
                modified: entry.modified,
                read_only: entry.read_only,
                touched: None,
                kind,
            });
        };
        // A new name or folder that Google does not have yet stays.
        let moved = self.nodes.get(&number).is_some_and(|node| {
            let here = (&node.real, &self.id(node.parent));
            node.on_drive.as_ref().is_some_and(|there| (&there.0, &there.1) != here)
        });
        self.detach(number);
        if let Some(node) = self.nodes.get_mut(&number) {
            if !moved {
                node.parent = parent;
                node.real = entry.name.clone();
            }
            node.on_drive = place;
            node.read_only = entry.read_only;
            node.modified = entry.modified;
            node.created = entry.created;
            match &mut node.kind {
                Kind::Link(text) => *text = link(),
                Kind::File(content) => drop(content.data().take(&content.path, entry)),
                Kind::Folder { .. } | Kind::Shortcut => {}
            }
        }
        self.attach(number);
        number
    }

    /// Takes over the list of a folder that was asked for at `time`.
    fn fill(&mut self, folder: u64, mut entries: Vec<Entry>, time: Instant) -> Vec<String> {
        // Of two with one name, the older keeps it.
        entries.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
        let mut seen = HashSet::new();
        for entry in &entries {
            if self.gone.get(&entry.id).is_some_and(|gone| *gone >= time) {
                continue;
            }
            let known = self.by_id.get(&entry.id).copied();
            match known.filter(|n| self.nodes.get(n).is_some_and(|node| node.newer_than(time))) {
                Some(number) => seen.insert(number),
                None => seen.insert(self.put(entry, folder)),
            };
        }
        let before: Vec<u64> =
            self.children(folder).map_or(Vec::new(), |children| children.values().copied().collect());
        let mut saved = Vec::new();
        for number in before {
            let keep = seen.contains(&number)
                || self.dirty.contains(&number)
                || self.nodes.get(&number).is_some_and(|node| node.newer_than(time));
            if !keep {
                saved.extend(self.remove(number, true));
            }
        }
        if let Some(Node { kind: Kind::Folder { read, .. }, .. }) = self.nodes.get_mut(&folder) {
            *read = true;
        }
        saved
    }

    /// Takes a file or folder away, with all that is in it. With `save`, what Google does not have
    /// yet is put into the main folder instead, to be uploaded as new; their names are returned.
    fn remove(&mut self, number: u64, save: bool) -> Vec<String> {
        let mut saved = Vec::new();
        if number == ROOT {
            return saved;
        }
        let inside: Vec<u64> =
            self.children(number).map_or(Vec::new(), |children| children.values().copied().collect());
        for child in inside {
            saved.extend(self.remove(child, save));
        }
        self.detach(number);
        let Some(mut node) = self.nodes.remove(&number) else { return saved };
        self.by_id.remove(&node.id);
        if self.dirty.contains(&number) {
            if save {
                saved.push(node.real.clone());
                if let Some(content) = node.content()
                    && let Some(dirty) = &mut content.data().dirty
                {
                    // It would go on with the old file.
                    dirty.session = None;
                }
                node.target = None;
                node.id.clear();
                node.on_drive = None;
                node.parent = ROOT;
                self.nodes.insert(number, node);
                self.attach(number);
                let _ = self.write_note(number);
            } else if let Some(content) = node.content() {
                let mut data = content.data();
                data.dirty = None;
                data.version += 1;
                let _ = fs::remove_file(content.note());
                self.dirty.remove(&number);
            }
        } else if let Some(content) = node.content() {
            let _ = content.data().drop_record(&content.path);
        }
        saved
    }

    fn write_note(&self, number: u64) -> io::Result<()> {
        let Some(node) = self.nodes.get(&number) else { return Ok(()) };
        let Some(content) = node.content() else { return Ok(()) };
        let data = content.data();
        if data.dirty.is_none() {
            return Ok(());
        }
        let note = Note {
            id: node.id.clone(),
            target: node.target.clone(),
            on_drive: node.on_drive.clone(),
            name: node.real.clone(),
            parent: self.id(node.parent),
            created: node.created,
            modified: data.modified,
        };
        // By way of another file, so that a crash cannot leave half of it.
        let new = content.path.with_extension("new");
        fs::write(&new, serde_json::to_string(&note)?)?;
        fs::rename(new, content.note())
    }

    /// Every path by which Windows may know a file or folder. `targets` are the folders that
    /// shortcuts lead to.
    fn paths(&self, number: u64, targets: &HashSet<String>) -> Vec<String> {
        let (mut paths, mut below, mut at) = (Vec::new(), String::new(), number);
        while let Some(node) = self.nodes.get(&at) {
            if at != number && targets.contains(&node.id) {
                paths.push(format!("{TARGETS}{}{below}", node.id));
            }
            if at == ROOT {
                paths.push(below);
                break;
            }
            below = format!("\\{}{below}", node.name);
            at = node.parent;
        }
        paths
    }

    fn info(&self, number: u64) -> Result<Info> {
        let node = self.node(number)?;
        let (folder, size, modified) = match &node.kind {
            Kind::Folder { .. } | Kind::Shortcut => (true, 0, node.modified),
            Kind::Link(text) => (false, text.len() as u64, node.modified),
            Kind::File(content) => {
                let data = content.data();
                (false, data.size, data.modified)
            }
        };
        let link = matches!(node.kind, Kind::Shortcut);
        Ok(Info { number, folder, link, size, created: node.created, modified })
    }

    /// The node of a folder that may not have been seen yet.
    fn folder(&mut self, id: &str) -> u64 {
        if let Some(number) = self.by_id.get(id) {
            return *number;
        }
        self.add(Node {
            id: id.into(),
            target: None,
            parent: 0,
            name: String::new(),
            real: String::new(),
            on_drive: Some(Place::default()),
            created: 0,
            modified: 0,
            read_only: false,
            touched: None,
            kind: Kind::Folder { children: HashMap::new(), read: false },
        })
    }
}

/// A name of Google's as one that Windows allows.
fn shown(real: &str, link: bool) -> String {
    let mut name: String = real
        .chars()
        .map(|c| match c {
            // The wide forms of the same characters.
            '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|' => {
                char::from_u32(c as u32 + 0xFEE0).unwrap_or('_')
            }
            '\0'..='\x1f' => char::from_u32(c as u32 + 0x2400).unwrap_or('_'),
            '\x7f' => '␡',
            _ => c,
        })
        .collect();
    while name.encode_utf16().count() > 230 {
        // The end tells the type, so something before it goes.
        let middle = name.chars().count() / 2;
        name = name.chars().enumerate().filter(|(i, _)| *i != middle).map(|(_, c)| c).collect();
    }
    if link {
        return name + ".url";
    }
    match name.pop() {
        None => "_".into(),
        Some('.') => name + "．",
        Some(' ') => name + "␠",
        Some(last) => {
            name.push(last);
            name
        }
    }
}

/// The name with something before its extension that tells it from others.
fn marked(name: &str, mark: &str) -> String {
    match name.rfind('.').filter(|at| *at > 0) {
        Some(dot) => format!("{} [{mark}]{}", &name[..dot], &name[dot..]),
        None => format!("{name} [{mark}]"),
    }
}

/// An open file or folder.
pub struct Handle {
    pub number: u64,
    content: Option<Arc<Content>>,
    write: bool,
    closed: AtomicBool,
    /// The list of a folder, as of when its reading began.
    pub list: Mutex<Vec<(String, Info)>>,
}

type Watcher = Box<dyn Fn(&[Notice]) + Send + Sync>;

pub struct Vfs {
    drive: Drive,
    options: Options,
    tree: Mutex<Tree>,
    /// With the tree: a folder is listed, an upload is due, or it is time to stop.
    wake: Condvar,
    ids: Mutex<Vec<String>>,
    storage: Mutex<Option<Storage>>,
    fetched: AtomicU64,
    tell: Box<dyn Fn(News) + Send + Sync>,
    /// Who passes on to Windows what changed elsewhere.
    watcher: Mutex<Option<Watcher>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Vfs {
    /// Gets to know the drive, and goes on with uploads that were left.
    pub fn start(
        drive: Drive,
        options: Options,
        tell: impl Fn(News) + Send + Sync + 'static,
    ) -> std::result::Result<Arc<Vfs>, Error> {
        let local = |e: io::Error| Error::Other(format!("The cache cannot be used: {e}"));
        fs::create_dir_all(&options.dir).map_err(local)?;
        let root = drive.root()?;
        // Before anything is listed, so that no change falls between.
        let token = drive.changes_start()?;
        // Before the drive is there, so that Windows never sees a wrong size.
        let about = drive.about().ok();
        let mut tree = Tree {
            nodes: HashMap::new(),
            by_id: HashMap::new(),
            next: ROOT,
            dirty: BTreeSet::new(),
            listing: HashMap::new(),
            gone: HashMap::new(),
            cache: options.dir.clone(),
            cached: HashMap::new(),
            saved: Vec::new(),
        };
        tree.folder(&root);
        for problem in restore(&mut tree, &options.dir).map_err(local)? {
            tell(News::Log(problem));
        }
        let vfs = Arc::new(Vfs {
            drive,
            options,
            tree: Mutex::new(tree),
            wake: Condvar::new(),
            ids: Mutex::default(),
            storage: Mutex::new(about.as_ref().map(|(storage, _)| *storage)),
            fetched: AtomicU64::new(0),
            tell: Box::new(tell),
            watcher: Mutex::default(),
            threads: Mutex::default(),
        });
        let mut threads = Vec::new();
        for _ in 0..UPLOADS_AT_ONCE {
            let vfs = vfs.clone();
            threads.push(std::thread::spawn(move || {
                while let Some((number, content)) = vfs.next_upload() {
                    vfs.upload(number, &content);
                    let _tree = vfs.tree();
                    content.data().uploading = false;
                    vfs.wake.notify_all();
                }
            }));
        }
        let watcher = vfs.clone();
        threads.push(std::thread::spawn(move || watcher.watch(token, about)));
        *vfs.threads.lock().unwrap_or_else(PoisonError::into_inner) = threads;
        Ok(vfs)
    }

    /// Makes all that waits for the network end soon.
    pub fn stop(&self) {
        self.drive.stop();
        // With the lock, so that no thread misses it on its way to sleep.
        let _tree = self.tree();
        self.wake.notify_all();
    }

    /// Who hears of what changes elsewhere, if anyone.
    pub fn set_watcher(&self, watcher: Option<Watcher>) {
        *self.watcher.lock().unwrap_or_else(PoisonError::into_inner) = watcher;
    }

    /// Waits for the uploads to end where they are.
    pub fn join(&self) {
        self.stop();
        let threads =
            std::mem::take(&mut *self.threads.lock().unwrap_or_else(PoisonError::into_inner));
        for thread in threads {
            let _ = thread.join();
        }
        self.record();
    }

    fn tree(&self) -> MutexGuard<'_, Tree> {
        self.tree.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn log(&self, line: String) {
        (self.tell)(News::Log(line));
    }

    fn new_id(&self) -> std::result::Result<String, Error> {
        let mut ids = self.ids.lock().unwrap_or_else(PoisonError::into_inner);
        if ids.is_empty() {
            *ids = self.drive.new_ids(100)?;
        }
        ids.pop().ok_or_else(|| Error::Other("Google gave no ID for a new file".into()))
    }

    #[cfg(test)]
    pub fn fetched(&self) -> u64 {
        self.fetched.load(Ordering::Relaxed)
    }

    /// The size of the account and what is free, if it has a limit.
    pub fn volume(&self) -> (u64, u64) {
        let storage = *self.storage.lock().unwrap_or_else(PoisonError::into_inner);
        let (free, total) = storage.and_then(|s| s.free).unwrap_or((1 << 50, 1 << 50));
        (total, free)
    }

    /// The tree, once the folder's children are known.
    fn listed(&self, folder: u64) -> Result<MutexGuard<'_, Tree>> {
        let mut tree = self.tree();
        loop {
            match &tree.node(folder)?.kind {
                Kind::Folder { read: true, .. } => return Ok(tree),
                Kind::Folder { .. } => {}
                _ => return Err(NOT_A_FOLDER),
            }
            tree = self.list_folder(tree, folder)?;
        }
    }

    /// Asks Google for a folder's children, or waits for another thread that does.
    fn list_folder<'a>(
        &'a self,
        mut tree: MutexGuard<'a, Tree>,
        folder: u64,
    ) -> Result<MutexGuard<'a, Tree>> {
        if tree.listing.contains_key(&folder) {
            return Ok(self.wake.wait(tree).unwrap_or_else(PoisonError::into_inner));
        }
        tree.listing.insert(folder, false);
        let id = tree.id(folder);
        drop(tree);
        let time = Instant::now();
        let entries = self.drive.list(&id);
        let mut tree = self.tree();
        let changed = tree.listing.remove(&folder) == Some(true);
        self.wake.notify_all();
        let entries = entries?;
        // The list may be older than a change that was passed over, as the folder was not known.
        if !changed {
            let mut saved = tree.fill(folder, entries, time);
            saved.append(&mut tree.saved);
            self.tell_saved(saved);
        }
        Ok(tree)
    }

    fn tell_saved(&self, saved: Vec<String>) {
        for name in saved {
            self.log(format!(
                "{name} or its folder was deleted elsewhere before its changes were uploaded. It \
                 is uploaded as a new file in the main folder."
            ));
        }
    }

    pub fn resolve(&self, path: &str) -> Result<u64> {
        let (mut at, mut path) = (ROOT, path);
        if let Some(rest) = below_targets(path) {
            let (id, inside) = rest.split_once('\\').unwrap_or((rest, ""));
            let tree = self.tree();
            let number = tree.by_id.get(id).or_else(|| {
                // No two IDs differ in nothing but case, as they are long and random.
                tree.by_id.iter().find(|(known, _)| known.eq_ignore_ascii_case(id)).map(|(_, n)| n)
            });
            at = *number.ok_or(NOT_FOUND)?;
            path = inside;
        }
        let mut parts = path.split('\\').filter(|part| !part.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let missing = if parts.peek().is_none() { NOT_FOUND } else { PATH_NOT_FOUND };
            at = self.tree().follow(at);
            let tree = self.listed(at).map_err(|code| match code {
                NOT_A_FOLDER | DELETED | NOT_FOUND => PATH_NOT_FOUND,
                code => code,
            })?;
            at = tree.child(at, part).ok_or(missing)?;
        }
        Ok(at)
    }

    pub fn info(&self, number: u64) -> Result<Info> {
        self.tree().info(number)
    }

    /// The path of the folder that a shortcut leads to.
    pub fn target(&self, number: u64) -> Result<String> {
        match self.tree().node(number)? {
            Node { kind: Kind::Shortcut, target: Some(id), .. } => Ok(format!("{TARGETS}{id}")),
            _ => Err(NOT_A_LINK),
        }
    }

    /// The path with its first shortcut followed, if it has one. Without `last`, its end may be one.
    pub fn followed(&self, path: &str, last: bool) -> Option<String> {
        let inside = path.match_indices('\\').skip(1).map(|(at, _)| at);
        inside.chain(last.then_some(path.len())).find_map(|at| {
            let target = self.target(self.resolve(&path[..at]).ok()?).ok()?;
            Some(target + &path[at..])
        })
    }

    /// What is in a folder. A shortcut itself is empty: who deletes all that is in it, and means
    /// only the shortcut, must not find anything.
    pub fn list(&self, folder: u64) -> Result<Vec<(String, Info)>> {
        if self.info(folder)?.link {
            return Ok(Vec::new());
        }
        let tree = self.listed(folder)?;
        let Kind::Folder { children, .. } = &tree.node(folder)?.kind else {
            return Err(NOT_A_FOLDER);
        };
        let mut list = Vec::with_capacity(children.len());
        for number in children.values() {
            list.push((tree.node(*number)?.name.clone(), tree.info(*number)?));
        }
        list.sort_by(|(a, _), (b, _)| a.cmp(b));
        Ok(list)
    }

    /// The handle's file, also when it was deleted elsewhere while it is open.
    pub fn handle_info(&self, handle: &Handle) -> Result<Info> {
        match (self.info(handle.number), &handle.content) {
            (Err(DELETED), Some(content)) => {
                let (number, data) = (handle.number, content.data());
                let (size, modified) = (data.size, data.modified);
                Ok(Info { number, folder: false, link: false, size, created: modified, modified })
            }
            (info, _) => info,
        }
    }

    pub fn open(&self, number: u64, write: bool) -> Result<Handle> {
        let tree = self.tree();
        let node = tree.node(number)?;
        let content = node.content().cloned();
        if write && content.as_ref().is_none_or(|content| content.data().fixed) {
            return Err(ACCESS_DENIED);
        }
        if let Some(content) = &content {
            let mut data = content.data();
            data.open += 1;
            data.writers += u32::from(write);
        }
        Ok(Handle { number, content, write, closed: AtomicBool::new(false), list: Mutex::default() })
    }

    /// For when the program closes it. Windows itself may go on to write what was mapped into
    /// memory, and keep the handle for long. Only the first call counts.
    pub fn close(&self, handle: &Handle) {
        let Some(content) = &handle.content else { return };
        if handle.closed.swap(true, Ordering::Relaxed) {
            return;
        }
        let mut data = content.data();
        // On the disk before it counts as done: after a power cut the upload must not send zeros.
        let file = data.file.as_ref().filter(|_| handle.write && data.dirty.is_some());
        if let Some(Ok(file)) = file.map(File::try_clone) {
            drop(data);
            let _ = file.sync_data();
            data = content.data();
        }
        data.open -= 1;
        data.writers -= u32::from(handle.write);
        data.used = Instant::now();
        let idle = data.open == 0;
        // Also for when it was used.
        data.unrecorded |= data.recorded;
        let mut due = false;
        if data.writers == 0
            && let Some(dirty) = &mut data.dirty
        {
            dirty.due = Instant::now() + self.options.delay;
            due = true;
        }
        drop(data);
        if due {
            // For the time it was changed.
            if let Err(e) = self.tree().write_note(handle.number) {
                self.log(format!("Cannot note a file that waits for upload: {e}"));
            }
            self.wake.notify_all();
        }
        if idle {
            // Each holds a connection.
            content.streams().open.clear();
        }
    }

    pub fn read(&self, handle: &Handle, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let Some(content) = &handle.content else {
            let tree = self.tree();
            let Kind::Link(text) = &tree.node(handle.number)?.kind else { return Err(IS_A_FOLDER) };
            let rest = text.get(offset as usize..).filter(|rest| !rest.is_empty());
            let rest = rest.ok_or(END_OF_FILE)?;
            let length = rest.len().min(buffer.len());
            buffer[..length].copy_from_slice(&rest[..length]);
            return Ok(length);
        };
        loop {
            let mut data = content.data();
            if offset >= data.size {
                return Err(END_OF_FILE);
            }
            let length = (data.size - offset).min(buffer.len() as u64);
            let end = offset + length;
            if data.missing(offset, end).is_none() {
                data.used = Instant::now();
                read_at(data.file(&content.path)?, offset, &mut buffer[..length as usize])?;
                return Ok(length as usize);
            }
            drop(data);
            self.fetch(content, offset, end)?;
        }
    }

    /// Gets a part of a file from Google into the cache.
    fn fetch(&self, content: &Content, from: u64, to: u64) -> Result<()> {
        let mut streams = content.streams();
        let (mut buffer, mut failures) = (Vec::new(), 0);
        loop {
            let (at, source, size, id) = {
                let data = content.data();
                let Some(at) = data.missing(from, to) else { return Ok(()) };
                (at, data.source, data.size, data.id.clone())
            };
            streams.open.retain(|stream| stream.source == source);
            let near = |stream: &Stream| stream.at <= at && at - stream.at <= SKIP;
            let mut stream = match streams.open.iter().position(near) {
                Some(found) => streams.open.remove(found),
                None => {
                    let (end, last) = streams.ended;
                    let length = if at == end { last * 2 } else { FIRST_FETCH };
                    let length = length.clamp(FIRST_FETCH, LONGEST_FETCH).max(to - at);
                    let end = (at + length).min(size);
                    let answer = self.drive.download(&id, at, end)?;
                    Stream { answer, source, at, end, length }
                }
            };
            buffer.resize(PIECE, 0);
            let wanted = (stream.end - stream.at).min(PIECE as u64) as usize;
            let read = match stream.answer.read(&mut buffer[..wanted]) {
                Ok(read @ 1..) => read,
                _ => {
                    failures += 1;
                    if failures > 3 || self.drive.stopped() {
                        return Err(UNREACHABLE);
                    }
                    continue;
                }
            };
            let end = stream.at + read as u64;
            {
                let mut data = content.data();
                // Not over another version, nor over what was written here.
                if data.source == source && data.dirty.is_none() {
                    write_at(data.file(&content.path)?, stream.at, &buffer[..read])?;
                    data.parts.add(stream.at, end);
                    data.unrecorded = true;
                }
            }
            stream.at = end;
            if stream.at < stream.end {
                streams.open.insert(0, stream);
                streams.open.truncate(4);
            } else {
                streams.ended = (stream.end, stream.length);
            }
            let step = (self.options.limit / 4).clamp(1, 64 << 20);
            let before = self.fetched.fetch_add(read as u64, Ordering::Relaxed);
            if before / step != (before + read as u64) / step {
                self.tidy();
            }
        }
    }

    /// Gets all of a file, and makes sure that it is what Google has.
    fn fetch_all(&self, content: &Content) -> Result<()> {
        loop {
            let data = content.data();
            let (size, md5, source) = (data.size, data.md5.clone(), data.source);
            let Some(at) = data.missing(0, size) else {
                let version = data.version;
                drop(data);
                let right = content.md5(version)?.is_none_or(|here| md5.is_empty() || here == md5);
                let mut data = content.data();
                if data.source != source || (data.dirty.is_none() && data.missing(0, size).is_some()) {
                    continue;
                }
                if !right && data.dirty.is_none() {
                    data.forget(&content.path)?;
                    return Err(IO_ERROR);
                }
                return Ok(());
            };
            drop(data);
            self.fetch(content, at, (at + (8 << 20)).min(size))?;
        }
    }

    /// Changes a file's content here, to be uploaded later. Without `keep`, what it had is not
    /// needed.
    fn change<T>(
        &self,
        handle: &Handle,
        keep: bool,
        change: impl FnOnce(&mut Data, &Path) -> io::Result<T>,
    ) -> Result<T> {
        let content = handle.content.as_ref().ok_or(ACCESS_DENIED)?;
        loop {
            let mut data = content.data();
            let last = data.writers == 0;
            if let Some(dirty) = &mut data.dirty {
                if last {
                    // Written by Windows after the program closed it. More may follow.
                    dirty.due = Instant::now() + self.options.delay;
                }
                data.version += 1;
                data.modified = win::now();
                return Ok(change(&mut data, &content.path)?);
            }
            drop(data);
            if keep {
                // All of it, as all of it is uploaded.
                self.fetch_all(content)?;
            }
            let mut tree = self.tree();
            tree.node(handle.number)?;
            let mut data = content.data();
            if data.fixed {
                return Err(ACCESS_DENIED);
            }
            if data.dirty.is_some() || (keep && data.missing(0, data.size).is_some()) {
                continue;
            }
            data.file(&content.path)?;
            let recorded = data.recorded;
            data.drop_record(&content.path)?;
            let due = Instant::now() + self.options.delay;
            data.dirty = Some(Dirty::new(due));
            drop(data);
            let mut noted = tree.write_note(handle.number);
            if recorded && noted.is_ok() {
                // On the disk before the change: after a power cut the record must not be back.
                let note = File::options().write(true).open(content.note());
                noted = note.and_then(|note| note.sync_all());
            }
            let mut data = content.data();
            let ready = noted.and_then(|()| {
                if keep { Ok(()) } else { data.resize(&content.path, 0) }
            });
            if let Err(e) = ready {
                data.dirty = None;
                let _ = fs::remove_file(content.note());
                let _ = data.forget(&content.path);
                return Err(e.into());
            }
            tree.dirty.insert(handle.number);
            self.wake.notify_all();
        }
    }

    /// Writes at `offset`, or at the end without one. With `inside`, the file does not grow.
    pub fn write(
        &self,
        handle: &Handle,
        offset: Option<u64>,
        inside: bool,
        bytes: &[u8],
    ) -> Result<usize> {
        self.change(handle, true, |data, path| {
            let at = offset.unwrap_or(data.size);
            let room = if inside { data.size.saturating_sub(at) } else { u64::MAX };
            let bytes = &bytes[..room.min(bytes.len() as u64) as usize];
            if !bytes.is_empty() {
                write_at(data.file(path)?, at, bytes)?;
                data.size = data.size.max(at + bytes.len() as u64);
            }
            Ok(bytes.len())
        })
    }

    pub fn set_size(&self, handle: &Handle, size: u64) -> Result<()> {
        if handle.content.as_ref().is_some_and(|content| content.data().size == size) {
            return Ok(());
        }
        self.change(handle, size > 0, |data, path| data.resize(path, size))
    }

    /// Empties a file to write it anew.
    pub fn overwrite(&self, handle: &Handle) -> Result<()> {
        self.change(handle, false, |data, path| data.resize(path, 0))
    }

    pub fn set_modified(&self, handle: &Handle, modified: u64) -> Result<()> {
        let id = {
            let mut tree = self.tree();
            let node = tree.nodes.get_mut(&handle.number).ok_or(DELETED)?;
            if let Some(content) = node.content() {
                let mut data = content.data();
                if data.modified == modified {
                    return Ok(());
                }
                if data.dirty.is_some() {
                    data.modified = modified;
                    data.version += 1;
                    return Ok(());
                }
            } else if matches!(node.kind, Kind::Link(_)) {
                return Err(ACCESS_DENIED);
            }
            node.target.as_ref().unwrap_or(&node.id).clone()
        };
        self.drive.set_modified(&id, modified)?;
        let mut tree = self.tree();
        if let Some(node) = tree.nodes.get_mut(&handle.number) {
            node.touched = Some(Instant::now());
            node.modified = modified;
            if let Some(content) = node.content() {
                content.data().modified = modified;
            }
        }
        Ok(())
    }

    /// Puts what was written onto the disk of this PC.
    pub fn flush(&self, handle: &Handle) -> Result<()> {
        let file = handle.content.as_ref().and_then(|content| {
            content.data().file.as_ref().and_then(|file| file.try_clone().ok())
        });
        file.map_or(Ok(()), |file| Ok(file.sync_data()?))
    }

    /// Splits a path for something new into its folder and name.
    fn place(&self, path: &str) -> Result<(u64, String)> {
        let (folder, name) = path.rsplit_once('\\').ok_or(INVALID)?;
        if name.is_empty() {
            return Err(INVALID);
        }
        let folder = self.resolve(folder).map_err(|c| if c == NOT_FOUND { PATH_NOT_FOUND } else { c })?;
        let mut tree = self.tree();
        let folder = tree.follow(folder);
        if tree.node(folder)?.read_only {
            return Err(ACCESS_DENIED);
        }
        Ok((folder, name.into()))
    }

    pub fn create(&self, path: &str, is_folder: bool) -> Result<Handle> {
        let (folder, name) = self.place(path)?;
        let parent = {
            let tree = self.listed(folder)?;
            if tree.child(folder, &name).is_some() {
                return Err(COLLISION);
            }
            tree.id(folder)
        };
        if is_folder {
            let entry = self.drive.create_folder(&self.new_id()?, &name, &parent)?;
            let mut tree = self.tree();
            let number = tree.put(&entry, folder);
            if let Some(node) = tree.nodes.get_mut(&number) {
                node.touched = Some(Instant::now());
                // Nothing can be in it yet.
                if let Kind::Folder { read, .. } = &mut node.kind {
                    *read = true;
                }
            }
            drop(tree);
            return self.open(number, false);
        }
        let content = Content::new(&self.options.dir, None);
        {
            let mut data = content.data();
            data.file(&content.path)?;
            let due = Instant::now() + self.options.delay;
            data.dirty = Some(Dirty::new(due));
            (data.open, data.writers) = (1, 1);
        }
        let content = Arc::new(content);
        let mut tree = self.listed(folder)?;
        if tree.child(folder, &name).is_some() {
            content.data().dirty = None;
            return Err(COLLISION);
        }
        let number = tree.add(Node {
            id: String::new(),
            target: None,
            parent: folder,
            name: String::new(),
            real: name,
            on_drive: None,
            created: win::now(),
            modified: 0,
            read_only: false,
            touched: None,
            kind: Kind::File(content.clone()),
        });
        tree.dirty.insert(number);
        if let Err(e) = tree.write_note(number) {
            tree.remove(number, false);
            return Err(e.into());
        }
        let (closed, list) = (AtomicBool::new(false), Mutex::default());
        Ok(Handle { number, content: Some(content), write: true, closed, list })
    }

    pub fn can_delete(&self, handle: &Handle) -> Result<()> {
        let number = handle.number;
        let mut tree = self.tree();
        let node = tree.node(number)?;
        if number == ROOT || node.read_only {
            return Err(ACCESS_DENIED);
        }
        if !matches!(node.kind, Kind::Folder { .. }) {
            // Windows cannot be told later that it failed.
            let known = node.id.is_empty() || self.drive.reached();
            drop(tree);
            if !known {
                self.drive.root()?;
            }
            return Ok(());
        }
        // Asked anew: what someone else just put there would go with it.
        if tree.listing.contains_key(&number) {
            drop(tree);
            tree = self.listed(number)?;
        }
        let mut tree = self.list_folder(tree, number)?;
        match tree.children(number) {
            Some(children) if children.is_empty() => Ok(()),
            Some(_) => Err(NOT_EMPTY),
            None => Err(DELETED),
        }
    }

    /// Moves a file or folder to the trash of Google Drive.
    pub fn delete(&self, number: u64) {
        let (id, name, on_drive) = {
            let mut tree = self.tree();
            let Ok(node) = tree.node(number) else { return };
            let file = (node.id.clone(), node.name.clone(), node.on_drive.is_some());
            if file.2 {
                tree.deleting(&file.0);
            }
            file
        };
        if on_drive && let Err(e) = self.drive.trash(&id) {
            self.tree().gone.remove(&id);
            self.wake.notify_all();
            return self.log(format!("{name} could not be deleted: {e}"));
        }
        self.discard(self.tree(), number, on_drive);
    }

    /// Lets go of a file, also of one whose upload is under way or has arrived without the app
    /// knowing.
    fn discard(&self, mut tree: MutexGuard<Tree>, number: u64, trashed: bool) {
        let Some(node) = tree.nodes.get(&number) else { return };
        let (id, name, content) = (node.id.clone(), node.name.clone(), node.content().cloned());
        // This ends its upload too.
        tree.remove(number, false);
        if id.is_empty() {
            return;
        }
        tree.deleting(&id);
        while content.as_ref().is_some_and(|c| c.data().uploading) && !self.drive.stopped() {
            tree = self.wake.wait(tree).unwrap_or_else(PoisonError::into_inner);
        }
        drop(tree);
        let result = if trashed { Ok(()) } else { self.drive.trash(&id) };
        let mut tree = self.tree();
        if let Err(e) = result {
            tree.gone.remove(&id);
            self.log(format!("{name} could not be deleted: {e}"));
        } else {
            tree.gone.insert(id, Instant::now());
        }
    }

    pub fn rename(&self, handle: &Handle, path: &str, replace: bool) -> Result<()> {
        let number = handle.number;
        let (folder, name) = self.place(path)?;
        let mut tree = self.listed(folder)?;
        // A folder cannot go into itself.
        let mut above = folder;
        while let Some(node) = tree.nodes.get(&above) {
            if above == number {
                return Err(INVALID);
            }
            above = node.parent;
        }
        let other = tree.child(folder, &name).filter(|other| *other != number);
        if let Some(other) = other {
            let node = tree.node(other)?;
            if !replace {
                return Err(COLLISION);
            }
            if node.is_folder() || node.read_only {
                return Err(ACCESS_DENIED);
            }
        }
        let node = tree.node(number)?;
        if node.read_only {
            return Err(ACCESS_DENIED);
        }
        // Only moved: Google keeps the name it has, which Windows may not be able to show.
        let real = if name == node.name {
            node.real.clone()
        } else if matches!(node.kind, Kind::Link(_)) {
            name.strip_suffix(".url").unwrap_or(&name).to_string()
        } else {
            name
        };
        let (to, mut moved) = (tree.id(folder), None);
        if let Some((name, from)) = node.on_drive.clone() {
            let id = node.id.clone();
            drop(tree);
            let name = (name != real).then_some(real.as_str());
            let folders = (from != to).then_some((from.as_str(), to.as_str()));
            if name.is_some() || folders.is_some() {
                self.drive.relocate(&id, name, folders)?;
            }
            tree = self.tree();
            moved = Some((real.clone(), to));
        } else if let Some(other) = other
            && self.take_place(&mut tree, number, other)
        {
            return Ok(tree.write_note(number)?);
        }
        // All at once, so that an upload does not find it in between and move it back.
        if let Some(other) = other {
            tree.detach(other);
        }
        tree.detach(number);
        if let Some(node) = tree.nodes.get_mut(&number) {
            if moved.is_some() {
                node.on_drive = moved;
                node.touched = Some(Instant::now());
            }
            node.real = real;
            node.parent = folder;
        }
        tree.attach(number);
        let noted = tree.write_note(number);
        if let Some(other) = other {
            // After the move, so that there is always one of the two on Drive.
            self.discard(tree, other, false);
        }
        Ok(noted?)
    }

    /// Lets a new file become the next version of the one it replaces, as Google keeps that one's
    /// history and who it is shared with. Not possible while it is being uploaded.
    fn take_place(&self, tree: &mut Tree, number: u64, other: u64) -> bool {
        let uploading = |node: &Node| {
            node.content().map(|content| content.data()).is_none_or(|data| data.uploading || data.fixed)
        };
        let busy = [number, other].iter().any(|n| tree.nodes.get(n).is_none_or(uploading));
        // With an ID it may have arrived already, without the app knowing.
        let tried = !tree.id(number).is_empty();
        if busy || tried || tree.nodes.get(&other).is_none_or(|node| node.on_drive.is_none()) {
            return false;
        }
        tree.detach(other);
        let Some(old) = tree.nodes.get(&other) else { return false };
        let (id, parent, created) = (old.id.clone(), old.parent, old.created);
        let (real, on_drive, target) = (old.real.clone(), old.on_drive.clone(), old.target.clone());
        tree.remove(other, false);
        tree.detach(number);
        if let Some(node) = tree.nodes.get_mut(&number) {
            (node.id, node.target) = (id.clone(), target);
            (node.parent, node.created, node.real, node.on_drive) = (parent, created, real, on_drive);
            node.touched = Some(Instant::now());
        }
        tree.by_id.insert(id, number);
        tree.attach(number);
        true
    }

    /// How many files Google does not have yet.
    #[cfg(test)]
    pub fn waiting(&self) -> usize {
        self.tree().dirty.len()
    }

    /// The upload queue, those being uploaded first.
    pub fn uploads(&self) -> Vec<Upload> {
        let tree = self.tree();
        let mut uploads = Vec::new();
        for number in &tree.dirty {
            let Some(node) = tree.nodes.get(number) else { continue };
            let Some(content) = node.content() else { continue };
            let data = content.data();
            let Some(dirty) = &data.dirty else { continue };
            let pace = content.pace();
            let done = pace.sent as f64 / data.size.max(1) as f64;
            let upload = Upload {
                name: node.name.clone(),
                size: data.size,
                uploading: data.uploading,
                done: (data.uploading && done > 0.0).then_some(done.min(1.0)),
                speed: pace.speed(Instant::now()).filter(|_| data.uploading),
                failed: dirty.failed,
            };
            uploads.push((!data.uploading, dirty.due, upload));
        }
        uploads.sort_by_key(|(waits, due, _)| (*waits, *due));
        uploads.into_iter().map(|(.., upload)| upload).collect()
    }

    /// Waits until a file is to be uploaded, and takes it.
    fn next_upload(&self) -> Option<(u64, Arc<Content>)> {
        let mut tree = self.tree();
        loop {
            if self.drive.stopped() {
                return None;
            }
            let due = tree.dirty.iter().filter_map(|number| {
                let node = tree.nodes.get(number)?;
                let data = node.content()?.data();
                let dirty = data.dirty.as_ref()?;
                let ready = data.writers == 0 && !data.uploading && !tree.is_deleting(&node.id);
                ready.then_some((dirty.due, *number))
            });
            let now = Instant::now();
            match due.min() {
                Some((due, number)) if due <= now => {
                    let content = tree.nodes.get(&number)?.content()?.clone();
                    *content.pace() = Pace::default();
                    content.data().uploading = true;
                    return Some((number, content));
                }
                Some((due, _)) => {
                    let wait = self.wake.wait_timeout(tree, due - now);
                    tree = wait.unwrap_or_else(PoisonError::into_inner).0;
                }
                None => tree = self.wake.wait(tree).unwrap_or_else(PoisonError::into_inner),
            }
        }
    }

    fn upload(&self, number: u64, content: &Content) {
        let Err(error) = self.try_upload(number, content) else { return };
        // After a change it is already known when to go on.
        if matches!(error, Error::Stopped | Error::Changed) {
            return;
        }
        match &mut content.data().dirty {
            Some(dirty) => dirty.postpone(self.options.delay),
            None => return,
        }
        let Some(name) = self.tree().nodes.get(&number).map(|node| node.name.clone()) else { return };
        self.log(format!("{name} is not uploaded yet: {error}."));
        // The next try finds out what became of a file that is not found.
        if !matches!(error, Error::Offline(_) | Error::NotFound) {
            (self.tell)(News::Problem(format!(
                "{name} cannot be uploaded: {error}. It is safe on this PC and is tried again."
            )));
        }
    }

    /// Makes sure where a file is on Drive, as an earlier try may have arrived without the app
    /// knowing, or the file may be gone. False if there is nothing more to do in this try.
    fn find(&self, number: u64) -> std::result::Result<bool, Error> {
        let (id, target, on_drive, parent) = {
            let tree = self.tree();
            let Some(node) = tree.nodes.get(&number) else { return Ok(false) };
            let failed = node.content().is_some_and(|content| {
                content.data().dirty.as_ref().is_some_and(|dirty| dirty.failed > 0)
            });
            if node.id.is_empty() || (node.on_drive.is_some() && !failed) {
                return Ok(true);
            }
            (node.id.clone(), node.target.clone(), node.on_drive.clone(), tree.id(node.parent))
        };
        let there = |id: &str| match self.drive.entry(id) {
            Err(Error::NotFound) => Ok(None),
            entry => entry.map(Some),
        };
        let entry = there(&id)?;
        let target_gone = match target {
            Some(target) => there(&target)?.is_none_or(|target| target.trashed),
            None => false,
        };
        let folder_gone = entry.is_none() && there(&parent)?.is_none_or(|folder| folder.trashed);
        let mut tree = self.tree();
        let deleting = tree.is_deleting(&id);
        let Some(node) = tree.nodes.get_mut(&number) else { return Ok(false) };
        if deleting || node.id != id || node.on_drive != on_drive {
            // Moved or deleted here meanwhile, which knows better.
            return Ok(false);
        }
        match entry {
            Some(entry) if !entry.trashed && !target_gone => node.on_drive = Some((entry.name, entry.parent)),
            None if on_drive.is_none() && !folder_gone => {}
            // Deleted elsewhere, or the folder of a new file is.
            _ => {
                let saved = tree.remove(number, true);
                self.tell_saved(saved);
            }
        }
        Ok(true)
    }

    fn try_upload(&self, number: u64, content: &Content) -> std::result::Result<(), Error> {
        if !self.find(number)? {
            return Ok(());
        }
        let new = self.tree().nodes.get(&number).is_some_and(|node| node.id.is_empty());
        let new = if new { Some(self.new_id()?) } else { None };
        let mut tree = self.tree();
        if let Some(new) = new {
            // Noted before it is sent: a second try cannot make a second file.
            let Some(node) = tree.nodes.get_mut(&number) else { return Ok(()) };
            node.id = new.clone();
            tree.by_id.insert(new, number);
            tree.write_note(number).map_err(|e| Error::Other(e.to_string()))?;
        }
        let Some(node) = tree.nodes.get(&number) else { return Ok(()) };
        let (id, mut on_drive) = (node.id.clone(), node.on_drive.clone());
        // The name and the folder of a shortcut are its own, and do not go with the content.
        let mut sent: Place = match &on_drive {
            Some(place) if node.target.is_some() => place.clone(),
            _ => (node.real.clone(), tree.id(node.parent)),
        };
        let target = node.target.clone().unwrap_or_else(|| id.clone());
        let (version, size, modified, mut session) = {
            let mut data = content.data();
            data.id = target.clone();
            let (version, size, modified) = (data.version, data.size, data.modified);
            let session = data.dirty.as_mut().and_then(|dirty| dirty.session.take());
            (version, size, modified, session.filter(|(_, of)| *of == version).map(|(url, _)| url))
        };
        drop(tree);
        let file = Sending {
            id: &target,
            create: on_drive.is_none().then_some(sent.1.as_str()),
            name: on_drive.as_ref().is_none_or(|on| on.0 != sent.0).then_some(sent.0.as_str()),
            folders: on_drive.as_ref().filter(|on| on.1 != sent.1).map(|on| (&*on.1, &*sent.1)),
            modified,
            size,
        };
        let read = |at: u64, piece: &mut [u8]| {
            let mut data = content.data();
            if data.version != version {
                return Err(io::ErrorKind::Interrupted.into());
            }
            read_at(data.file(&content.path)?, at, piece)
        };
        let progress = |at: u64| content.pace().reached(at, Instant::now());
        let entry = match self.drive.upload(&file, &mut session, &read, &progress) {
            Ok(entry) => entry,
            Err(error) => {
                let mut data = content.data();
                let same = data.version == version;
                if let Some(dirty) = &mut data.dirty {
                    dirty.session = session.map(|url| (url, version));
                }
                let unreadable = same && error == Error::Changed;
                let why = "it cannot be read from the cache";
                return Err(if unreadable { Error::Other(why.into()) } else { error });
            }
        };
        if entry.trashed {
            return Err(Error::NotFound);
        }
        match content.md5(version) {
            Ok(Some(md5)) if md5 != entry.md5 => {
                return Err(Error::Other("it arrived damaged".into()));
            }
            Err(e) => return Err(Error::Other(e.to_string())),
            _ => {}
        }
        let mut movable = true;
        loop {
            let mut tree = self.tree();
            // Otherwise deleted here meanwhile, which takes care of what arrived.
            let Some(node) = tree.nodes.get_mut(&number) else { return Ok(()) };
            if node.on_drive == on_drive {
                node.on_drive = Some(sent.clone());
            } else if let Some(place) = &node.on_drive {
                // Moved on Drive meanwhile.
                sent = place.clone();
            }
            on_drive = node.on_drive.clone();
            node.touched = Some(Instant::now());
            let (real, parent) = (node.real.clone(), node.parent);
            let place = (real, tree.id(parent));
            if place != sent && movable {
                // Renamed or moved while it was sent.
                drop(tree);
                let name = (place.0 != sent.0).then_some(place.0.as_str());
                let folders = (place.1 != sent.1).then_some((sent.1.as_str(), place.1.as_str()));
                match self.drive.relocate(&id, name, folders) {
                    Ok(()) => sent = place,
                    Err(_) => movable = false,
                }
                continue;
            }
            let mut data = content.data();
            if data.version == version && place == sent {
                data.dirty = None;
                data.parts = Parts(Vec::from_iter((size > 0).then_some((0, size))));
                data.unrecorded = true;
                data.md5 = entry.md5;
                data.source += 1;
                let _ = fs::remove_file(content.note());
                drop(data);
                tree.dirty.remove(&number);
                drop(tree);
                (self.tell)(News::Uploaded(size));
                return Ok(());
            }
            if let Some(dirty) = &mut data.dirty {
                if place == sent {
                    dirty.failed = 0;
                } else {
                    dirty.postpone(self.options.delay);
                }
            }
            drop(data);
            return tree.write_note(number).map_err(|e| Error::Other(e.to_string()));
        }
    }

    /// Keeps the cache within its limit, by letting go of what was not used for longest.
    fn tidy(&self) {
        let contents: Vec<Arc<Content>> =
            self.tree().nodes.values().filter_map(|node| node.content().cloned()).collect();
        let mut total = 0;
        let mut clean = Vec::new();
        for content in contents {
            let data = content.data();
            if data.dirty.is_some() {
                total += data.size;
            } else if data.parts.size() > 0 {
                total += data.parts.size();
                clean.push((data.open > 0, data.used, content.clone()));
            }
        }
        let mut old: Vec<(u64, String, u64)> = Vec::new();
        for (id, (_, record)) in &self.tree().cached {
            let size = Parts(record.parts.clone()).size();
            total += size;
            old.push((record.used, id.clone(), size));
        }
        let free = win::disk_free(&self.options.dir).unwrap_or(u64::MAX);
        let limit = self.options.limit.min((total.saturating_add(free)).saturating_sub(self.options.spare));
        // What was not used since the start goes first.
        old.sort();
        for (_, id, size) in old {
            if total <= limit {
                return;
            }
            if let Some((path, _)) = self.tree().cached.remove(&id) {
                total = total.saturating_sub(size);
                discard_cached(&path);
            }
        }
        clean.sort_by_key(|(open, used, _)| (*open, *used));
        for (.., content) in clean {
            if total <= limit {
                return;
            }
            let mut data = content.data();
            if data.dirty.is_none() {
                total = total.saturating_sub(data.parts.size());
                if let Err(e) = data.forget(&content.path) {
                    self.log(format!("Cannot make room in the cache: {e}"));
                }
            }
        }
    }

    /// Notes which parts are cached, for after a restart.
    // shortcut: a small file for each cached one, use one index if 100,000 of them mount slowly.
    fn record(&self) {
        let contents: Vec<Arc<Content>> =
            self.tree().nodes.values().filter_map(|node| node.content().cloned()).collect();
        for content in contents {
            if let Err(e) = content.record() {
                self.log(format!("Cannot note what is cached: {e}"));
            }
        }
    }

    /// Follows what changes on Drive, until the end.
    fn watch(&self, mut token: String, about: Option<(Storage, String)>) {
        let mut account_at = about.is_some().then(Instant::now);
        if let Some((storage, account)) = about {
            (self.tell)(News::Account(storage, account));
        }
        let mut away = false;
        while !self.drive.stopped() {
            if account_at.is_none_or(|at| at.elapsed() >= ACCOUNT_CHECK_EVERY)
                && let Ok((storage, account)) = self.drive.about()
            {
                account_at = Some(Instant::now());
                *self.storage.lock().unwrap_or_else(PoisonError::into_inner) = Some(storage);
                (self.tell)(News::Account(storage, account));
            }
            let answer = self.take_changes(&mut token);
            if answer.is_err() {
                away = true;
            } else if std::mem::take(&mut away) {
                self.try_uploads_now();
            }
            if answer != Err(Error::Stopped) {
                (self.tell)(News::Google(answer));
            }
            self.tidy();
            self.record();
            let until = Instant::now() + self.options.poll;
            let mut tree = self.tree();
            tree.gone.retain(|_, gone| gone.elapsed() < Duration::from_secs(600));
            while !self.drive.stopped() && Instant::now() < until {
                let wait = self.wake.wait_timeout(tree, until - Instant::now());
                tree = wait.unwrap_or_else(PoisonError::into_inner).0;
            }
        }
    }

    /// Google is back: the uploads that failed need not wait any longer.
    fn try_uploads_now(&self) {
        let tree = self.tree();
        for content in tree.dirty.iter().filter_map(|number| tree.nodes.get(number)?.content()) {
            if let Some(dirty) = content.data().dirty.as_mut().filter(|dirty| dirty.failed > 0) {
                dirty.due = Instant::now();
            }
        }
        self.wake.notify_all();
    }

    fn take_changes(&self, token: &mut String) -> std::result::Result<(), Error> {
        let time = Instant::now();
        let changes = match self.drive.changes(token) {
            // Google does not know the place in the list any more: everything is listed anew.
            Err(Error::NotFound | Error::Other(_)) => {
                *token = self.drive.changes_start()?;
                // shortcut: windows that are open show this only after F5, compare the lists if
                // it ever happens often.
                for node in self.tree().nodes.values_mut() {
                    if let Kind::Folder { read, .. } = &mut node.kind {
                        *read = false;
                    }
                }
                return Ok(());
            }
            changes => changes?,
        };
        if changes.is_empty() {
            return Ok(());
        }
        let mut tree = self.tree();
        for changed in tree.listing.values_mut() {
            *changed = true;
        }
        // A file changes for the shortcuts to it too.
        let mut shortcuts: HashMap<String, Vec<u64>> = HashMap::new();
        for (number, node) in &tree.nodes {
            if let (Some(target), true) = (&node.target, node.content().is_some()) {
                shortcuts.entry(target.clone()).or_default().push(*number);
            }
        }
        let targets = tree.nodes.values().filter(|node| matches!(node.kind, Kind::Shortcut));
        let targets: HashSet<String> = targets.filter_map(|node| node.target.clone()).collect();
        let mut notices = Vec::new();
        for (id, entry) in changes {
            for number in shortcuts.get(&id).into_iter().flatten() {
                let Some(node) = tree.nodes.get(number).filter(|n| !n.newer_than(time)) else {
                    continue;
                };
                if let (Some(entry), Some(content)) = (&entry, node.content()) {
                    let other = content.data().take(&content.path, entry);
                    for path in tree.paths(*number, &targets).into_iter().filter(|_| other) {
                        notices.push(Notice { path, folder: false, happened: Happened::Modified });
                    }
                    continue;
                }
                // Listing its folder anew finds out what it is now.
                let parent = node.parent;
                if let Some(Node { kind: Kind::Folder { read, .. }, .. }) = tree.nodes.get_mut(&parent) {
                    *read = false;
                }
            }
            let known = tree.by_id.get(&id).copied();
            let old = known.and_then(|n| tree.nodes.get(&n)).is_some_and(|n| n.newer_than(time));
            if old || known == Some(ROOT) || tree.gone.get(&id).is_some_and(|gone| *gone >= time) {
                continue;
            }
            let parent = entry.as_ref().and_then(|entry| tree.by_id.get(&entry.parent).copied());
            let waits = known.is_some_and(|number| tree.dirty.contains(&number));
            let look = |tree: &Tree, number: Option<u64>| {
                let info = number.and_then(|number| tree.info(number).ok());
                (info, info.map_or(Vec::new(), |info| tree.paths(info.number, &targets)))
            };
            let source = |tree: &Tree| {
                let content = known.and_then(|number| tree.nodes.get(&number)?.content());
                content.map(|content| content.data().source)
            };
            let ((before, old_paths), old_source) = (look(&tree, known), source(&tree));
            match (entry, parent) {
                (Some(entry), Some(parent)) => {
                    let read = tree.nodes.get(&parent);
                    let read = read.is_some_and(|n| matches!(n.kind, Kind::Folder { read: true, .. }));
                    if read || known.is_some() {
                        tree.put(&entry, parent);
                    }
                }
                // Moved to where nobody has looked yet.
                (Some(entry), None) if known.is_some() && !entry.parent.is_empty() => {
                    let parent = tree.folder(&entry.parent);
                    tree.put(&entry, parent);
                }
                // Somebody else's folder that a shortcut leads to.
                (Some(_), None)
                    if known.and_then(|n| tree.nodes.get(&n)).is_some_and(|n| n.parent == 0) => {}
                (None, _) | (_, None) => {
                    if let Some(number) = known {
                        let saved = tree.remove(number, true);
                        self.tell_saved(saved);
                    }
                }
            }
            if let Some(number) = known.filter(|_| waits) {
                let _ = tree.write_note(number);
            }
            let (after, new_paths) = look(&tree, tree.by_id.get(&id).copied().or(known));
            let mut note = |info: Option<Info>, path: &String, happened| {
                let folder = info.is_some_and(|info| info.folder);
                notices.push(Notice { path: path.clone(), folder, happened });
            };
            for path in old_paths.iter().filter(|path| !new_paths.contains(path)) {
                note(before, path, Happened::Removed);
            }
            for path in &new_paths {
                if !old_paths.contains(path) {
                    note(after, path, Happened::Added);
                } else if source(&tree) != old_source {
                    // Not for other times alone: programs would think that someone else saved it.
                    note(after, path, Happened::Modified);
                }
            }
        }
        let saved = std::mem::take(&mut tree.saved);
        self.tell_saved(saved);
        drop(tree);
        self.wake.notify_all();
        let watcher = self.watcher.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(watcher) = watcher.as_ref().filter(|_| !notices.is_empty()) {
            watcher(&notices);
        }
        Ok(())
    }
}

/// Deletes cached content that is not in use. The record goes first, as it vouches for the rest.
fn discard_cached(path: &Path) {
    if fs::remove_file(path.with_extension(RECORD)).is_ok() {
        let _ = fs::remove_file(path);
    }
}

/// Cached content from before, if its record and its file belong together.
fn read_record(path: &Path) -> Option<(PathBuf, Record)> {
    let record: Record = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
    let mut end = 0;
    for (from, to) in &record.parts {
        if *from < end || to <= from {
            return None;
        }
        end = *to;
    }
    let data = path.with_extension("data");
    let whole = end <= record.size && fs::metadata(&data).ok()?.len() == record.size;
    (whole && !path.with_extension("json").exists()).then_some((data, record))
}

/// Brings back the files that were not uploaded, and finds what else is in the cache. Returns what
/// went wrong.
fn restore(tree: &mut Tree, dir: &Path) -> io::Result<Vec<String>> {
    let mut problems = Vec::new();
    let (mut notes, mut contents) = (Vec::new(), Vec::new());
    for entry in fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        match path.extension().and_then(|end| end.to_str()) {
            Some("json") => notes.push(path),
            Some(RECORD) => match read_record(&path) {
                Some((data, record)) => {
                    if let Some((twice, _)) = tree.cached.insert(record.id.clone(), (data, record)) {
                        discard_cached(&twice);
                    }
                }
                None => fs::remove_file(path)?,
            },
            Some("data") => contents.push(path),
            Some("new") => fs::remove_file(path)?,
            _ => {}
        }
    }
    for path in contents {
        if !path.with_extension("json").exists() && !path.with_extension(RECORD).exists() {
            // Already gone if it was a second one of the same file.
            let _ = fs::remove_file(path);
        }
    }
    for path in notes {
        let note = fs::read_to_string(&path).ok();
        let note: Option<Note> = note.and_then(|text| serde_json::from_str(&text).ok());
        let path = path.with_extension("data");
        let (Some(note), Ok(size)) = (note, fs::metadata(&path).map(|data| data.len())) else {
            // Both stay, for the user to look at.
            problems.push(format!("A file that was not uploaded cannot be read: {}", path.display()));
            continue;
        };
        let content = Content::at(path, None);
        {
            let mut data = content.data();
            data.size = size;
            data.modified = note.modified;
            data.id = note.target.as_ref().unwrap_or(&note.id).clone();
            data.dirty = Some(Dirty::new(Instant::now()));
        }
        let parent = tree.folder(&note.parent);
        let number = tree.add(Node {
            id: note.id,
            target: note.target,
            parent,
            name: String::new(),
            real: note.name,
            on_drive: note.on_drive,
            created: note.created,
            modified: note.modified,
            read_only: false,
            touched: None,
            kind: Kind::File(Arc::new(content)),
        });
        tree.dirty.insert(number);
    }
    Ok(problems)
}

/// How many files in a cache Google does not have yet.
pub fn not_uploaded(dir: &Path) -> usize {
    let entries = fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter(|entry| entry.path().extension().is_some_and(|end| end == "json")).count()
}

#[cfg(test)]
pub mod tests;
