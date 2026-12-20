//! A stand-in for Google on this PC, for the tests. It keeps files in memory, follows the rules of
//! the Drive API that the app relies on, and fails in the ways a test asks for.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Result, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use crate::drive::{encode, text_time};
use crate::sign_in::{Account, Client, Google, decode};
use crate::win;

pub const ROOT: &str = "root-id";
pub const FOLDER: &str = "application/vnd.google-apps.folder";
/// Its data is the ID of what it leads to.
pub const SHORTCUT: &str = "application/vnd.google-apps.shortcut";

#[derive(Clone, Debug)]
pub struct File {
    pub name: String,
    pub mime: String,
    pub parent: String,
    pub data: Vec<u8>,
    pub created: String,
    pub modified: String,
    pub trashed: bool,
    pub read_only: bool,
}

struct Session {
    id: String,
    about: Value,
    /// From the address: the folder to leave and the one to enter.
    folders: Option<(String, String)>,
    size: usize,
    data: Vec<u8>,
}

#[derive(Clone, Debug)]
pub enum How {
    /// Refuse with this status and reason.
    Refuse(u16, &'static str),
    /// Do it, but lose the answer.
    LoseAnswer,
    /// Lose the connection after this many bytes of the file, up or down.
    Cut(usize),
}

/// Goes wrong `times` times, for requests that contain `on`, such as "PATCH /drive".
pub struct Fault {
    pub on: &'static str,
    pub times: u32,
    pub how: How,
}

pub struct State {
    pub files: BTreeMap<String, File>,
    changes: Vec<String>,
    sessions: HashMap<String, Session>,
    /// Number of the next ID to give out.
    pub next: u64,
    pub faults: Vec<Fault>,
    /// Every request so far, as its method and address.
    pub log: Vec<String>,
    pub offline: bool,
    pub delay: Duration,
    pub page: usize,
    pub quota: u64,
    pub refuse_sign_in: Option<String>,
    pub scope: String,
    /// What the token endpoint says instead of giving one.
    pub refuse_token: Option<&'static str>,
    tokens: u64,
    challenge: String,
}

pub struct Fake {
    state: Arc<Mutex<State>>,
    pub google: Google,
}

struct Request {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    length: usize,
}

type Answer = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Fake {
    pub fn start() -> Fake {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mut state = State {
            files: BTreeMap::new(),
            changes: Vec::new(),
            sessions: HashMap::new(),
            next: 0,
            faults: Vec::new(),
            log: Vec::new(),
            offline: false,
            delay: Duration::ZERO,
            page: 1000,
            quota: 15 << 30,
            refuse_sign_in: None,
            scope: "https://www.googleapis.com/auth/drive".into(),
            refuse_token: None,
            tokens: 0,
            challenge: String::new(),
        };
        state.put(ROOT, "My Drive", FOLDER, "", b"");
        let state = Arc::new(Mutex::new(state));
        let (shared, base) = (state.clone(), url.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (state, base) = (shared.clone(), base.clone());
                std::thread::spawn(move || {
                    let _ = serve(stream, &state, &base);
                });
            }
        });
        let google = Google {
            sign_in: format!("{url}/auth"),
            token: format!("{url}/token"),
            api: url,
        };
        Fake { state, google }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub fn account(&self) -> Account {
        let client = Client { id: "id".into(), secret: "secret".into() };
        Account { client, refresh_token: "refresh".into() }
    }

    pub fn fail(&self, on: &'static str, times: u32, how: How) {
        self.state().faults.push(Fault { on, times, how });
    }

    /// How many requests so far contain `what`.
    pub fn asked(&self, what: &str) -> usize {
        self.state().log.iter().filter(|line| line.contains(what)).count()
    }

    /// Every file and folder that is not in the trash, by path, with its content.
    pub fn tree(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        self.tree_of(ROOT)
    }

    pub fn tree_of(&self, folder: &str) -> BTreeMap<String, Option<Vec<u8>>> {
        let state = self.state();
        let mut tree = BTreeMap::new();
        let mut folders = vec![(folder.to_string(), String::new())];
        while let Some((folder, path)) = folders.pop() {
            for (id, file) in &state.files {
                if file.parent != folder || file.trashed {
                    continue;
                }
                let mut path = format!("{path}/{}", file.name);
                if tree.contains_key(&path) {
                    path += &format!(" (again, {id})");
                }
                let is_folder = file.mime == FOLDER;
                let content = (!is_folder).then(|| file.data.clone());
                tree.insert(path.clone(), content);
                if is_folder {
                    folders.push((id.clone(), path));
                }
            }
        }
        tree
    }
}

impl State {
    /// Puts a file there as if someone did it elsewhere, or changes it.
    pub fn put(&mut self, id: &str, name: &str, mime: &str, parent: &str, data: &[u8]) {
        let now = text_time(win::now());
        let created = self.files.get(id).map_or(now.clone(), |file| file.created.clone());
        let file = File {
            name: name.into(),
            mime: mime.into(),
            parent: parent.into(),
            data: data.into(),
            created,
            modified: now,
            trashed: false,
            read_only: false,
        };
        self.files.insert(id.into(), file);
        self.changes.push(id.into());
    }

    pub fn file(&mut self, id: &str, name: &str, parent: &str, data: &[u8]) {
        self.put(id, name, "application/octet-stream", parent, data);
    }

    pub fn folder(&mut self, id: &str, name: &str, parent: &str) {
        self.put(id, name, FOLDER, parent, b"");
    }

    /// Changes a file as if someone did it elsewhere.
    pub fn change(&mut self, id: &str, change: impl FnOnce(&mut File)) {
        change(self.files.get_mut(id).unwrap());
        self.changes.push(id.into());
    }

    /// Deletes for good, as the trash does in the end.
    pub fn erase(&mut self, id: &str) {
        self.files.remove(id);
        self.changes.push(id.into());
    }

    pub fn named(&self, name: &str) -> Vec<(String, File)> {
        let found = self.files.iter().filter(|(_, file)| file.name == name);
        found.map(|(id, file)| (id.clone(), file.clone())).collect()
    }

    fn used(&self) -> u64 {
        self.files.values().map(|file| file.data.len() as u64).sum()
    }

    fn describe(&self, id: &str) -> Value {
        let Some(file) = self.files.get(id) else { return Value::Null };
        let mut value = json!({
            "id": id, "name": file.name, "mimeType": file.mime, "createdTime": file.created,
            "modifiedTime": file.modified, "trashed": file.trashed,
            "webViewLink": format!("https://docs.google.com/{id}"),
            "capabilities": { "canEdit": !file.read_only },
        });
        if !file.parent.is_empty() {
            value["parents"] = json!([file.parent]);
        }
        if file.mime == SHORTCUT {
            let target = String::from_utf8_lossy(&file.data);
            value["shortcutDetails"] = json!({ "targetId": target });
        }
        if !file.mime.starts_with("application/vnd.google-apps.") {
            let mut md5 = win::Md5::new();
            md5.add(&file.data);
            value["size"] = file.data.len().to_string().into();
            value["md5Checksum"] = md5.finish().into();
        }
        value
    }

    /// Applies the fields of a request to a file.
    fn apply(&mut self, id: &str, about: &Value, folders: Option<(String, String)>) -> Answer {
        if let Some((from, to)) = &folders
            && (!self.files.contains_key(to) || self.files.get(id).is_some_and(|f| f.parent != *from))
        {
            return refuse(404, "notFound");
        }
        let Some(file) = self.files.get_mut(id) else { return refuse(404, "notFound") };
        if file.read_only {
            return refuse(403, "insufficientFilePermissions");
        }
        if let Some(name) = about["name"].as_str() {
            file.name = name.into();
        }
        if let Some(time) = about["modifiedTime"].as_str() {
            file.modified = time.into();
        }
        if let Some(trashed) = about["trashed"].as_bool() {
            file.trashed = trashed;
        }
        if let Some((_, to)) = folders {
            file.parent = to;
        }
        self.changes.push(id.into());
        (200, Vec::new(), self.describe(id).to_string().into_bytes())
    }

    /// Makes the file that a request describes, or says why not.
    fn may_create(&self, about: &Value) -> std::result::Result<(String, String), Answer> {
        let id = about["id"].as_str().unwrap_or_default().to_string();
        let parent = about["parents"][0].as_str().unwrap_or(ROOT).to_string();
        if !id.starts_with("new-") {
            return Err(refuse(400, "invalid"));
        }
        if self.files.contains_key(&id) {
            return Err(refuse(409, "fileIdInUse"));
        }
        if self.files.get(&parent).is_none_or(|f| f.mime != FOLDER) {
            return Err(refuse(404, "notFound"));
        }
        Ok((id, parent))
    }
}

fn refuse(status: u16, reason: &str) -> Answer {
    let message = if reason == "accessNotConfigured" {
        "Drive API has not been used in project 123 before. Visit ...?project=123 then retry."
    } else {
        reason
    };
    let body = json!({ "error": { "code": status, "message": message,
        "errors": [{ "reason": reason }] } });
    (status, Vec::new(), body.to_string().into_bytes())
}

fn answer(value: Value) -> Answer {
    (200, Vec::new(), value.to_string().into_bytes())
}

fn read_head(reader: &mut BufReader<TcpStream>) -> Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split(' ');
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim().split_once(": ") else { break };
        headers.insert(name.to_ascii_lowercase(), value.to_string());
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let pairs = query.split('&').filter_map(|pair| pair.split_once('='));
    let query = pairs.map(|(name, value)| (name.to_string(), decode(value))).collect();
    let length = headers.get("content-length").and_then(|l| l.parse().ok()).unwrap_or(0);
    Ok(Some(Request { method, path: path.into(), query, headers, length }))
}

fn serve(stream: TcpStream, state: &Mutex<State>, base: &str) -> Result<()> {
    stream.set_nodelay(true)?;
    let mut out = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    while let Some(request) = read_head(&mut reader)? {
        let (how, delay) = {
            let mut state = lock(state);
            if state.offline {
                return Ok(());
            }
            let line = format!("{} {}", request.method, request.path);
            let fault = state.faults.iter_mut().find(|f| f.times > 0 && line.contains(f.on));
            let how = fault.map(|fault| {
                fault.times -= 1;
                fault.how.clone()
            });
            let range = request.headers.get("range").cloned().unwrap_or_default();
            state.log.push(format!("{line} {range}"));
            (how, state.delay)
        };
        std::thread::sleep(delay);
        let upload = request.path.strip_prefix("/session/").map(String::from);
        let mut body = Vec::new();
        if let Some(session) = &upload {
            // What arrives counts, also when the connection is lost after it.
            let until = if let Some(How::Cut(bytes)) = how { bytes } else { request.length };
            let mut left = request.length.min(until);
            let mut buffer = vec![0; 64 << 10];
            while left > 0 {
                let read = reader.read(&mut buffer[..left.min(64 << 10)])?;
                if read == 0 {
                    return Ok(());
                }
                left -= read;
                if let Some(session) = lock(state).sessions.get_mut(session) {
                    session.data.extend(&buffer[..read]);
                }
            }
            if until < request.length {
                return Ok(());
            }
        } else {
            body = vec![0; request.length];
            reader.read_exact(&mut body)?;
        }
        let (status, headers, data) = match how {
            Some(How::Refuse(status, reason)) => refuse(status, reason),
            _ => handle(&mut lock(state), &request, &body, base),
        };
        if matches!(request.method.as_str(), "POST" | "PATCH" | "PUT") && request.path != "/token" {
            let (path, query) = (&request.path, &request.query);
            let place = ["removeParents", "addParents"].map(|name| query.get(name));
            let body = String::from_utf8_lossy(&body);
            let how = how.as_ref().map_or(String::new(), |how| format!("{how:?}"));
            let line = format!("  {status} {how} for {path} {place:?} {body}");
            lock(state).log.push(line);
        }
        if matches!(how, Some(How::LoseAnswer)) {
            return Ok(());
        }
        let mut head = format!("HTTP/1.1 {status} Status\r\nContent-Length: {}\r\n", data.len());
        for (name, value) in headers {
            head += &format!("{name}: {value}\r\n");
        }
        out.write_all(format!("{head}\r\n").as_bytes())?;
        if let Some(How::Cut(bytes)) = how {
            out.write_all(&data[..bytes.min(data.len())])?;
            return Ok(());
        }
        out.write_all(&data)?;
    }
    Ok(())
}

fn handle(state: &mut State, request: &Request, body: &[u8], base: &str) -> Answer {
    let query = |name: &str| request.query.get(name).cloned().unwrap_or_default();
    let body_text = String::from_utf8_lossy(body);
    if request.path == "/auth" {
        assert_eq!(query("code_challenge_method"), "S256");
        state.challenge = query("code_challenge");
        let answer = match &state.refuse_sign_in {
            Some(error) => format!("error={}", encode(error)),
            None => "code=the%2Fcode".into(),
        };
        let back = format!("{}/?state={}&{answer}", query("redirect_uri"), query("state"));
        return (302, vec![("Location", back)], Vec::new());
    }
    if request.path == "/token" {
        let pairs = body_text.split('&').filter_map(|pair| pair.split_once('='));
        let form: HashMap<_, _> = pairs.map(|(name, value)| (name, decode(value))).collect();
        if let Some(error) = state.refuse_token {
            let body = json!({ "error": error }).to_string();
            return (400, Vec::new(), body.into_bytes());
        }
        let mut token = json!({ "expires_in": 3600, "scope": state.scope });
        if form["grant_type"] == "authorization_code" {
            let hash = win::sha256(form["code_verifier"].as_bytes());
            assert_eq!(form["code"], "the/code");
            assert_eq!(crate::sign_in::base64url(&hash), state.challenge);
            assert!(form["redirect_uri"].starts_with("http://127.0.0.1:"));
            token["refresh_token"] = "refresh".into();
        } else {
            assert_eq!(form["refresh_token"], "refresh");
        }
        state.tokens += 1;
        token["access_token"] = format!("token-{}", state.tokens).into();
        return answer(token);
    }
    let token = request.headers.get("authorization").cloned().unwrap_or_default();
    if token != format!("Bearer token-{}", state.tokens) {
        return refuse(401, "authError");
    }
    let about: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let folders = || {
        let (from, to) = (query("removeParents"), query("addParents"));
        (!to.is_empty()).then_some((from, to))
    };
    if let Some(name) = request.path.strip_prefix("/session/") {
        return upload(state, request, name);
    }
    if let Some(rest) = request.path.strip_prefix("/upload/drive/v3/files") {
        let id = match rest.strip_prefix('/') {
            Some(id) if state.files.get(id).is_some_and(|file| !file.read_only) => id.to_string(),
            Some(id) if state.files.contains_key(id) => return refuse(403, "insufficientFilePermissions"),
            Some(_) => return refuse(404, "notFound"),
            None => match state.may_create(&about) {
                Ok((id, _)) => id,
                Err(refusal) => return refusal,
            },
        };
        let size: usize = request.headers["x-upload-content-length"].parse().unwrap();
        if state.used() + size as u64 > state.quota {
            return refuse(403, "storageQuotaExceeded");
        }
        state.next += 1;
        let session = Session { id, about, folders: folders(), size, data: Vec::new() };
        let name = format!("s{}", state.next);
        state.sessions.insert(name.clone(), session);
        return (200, vec![("Location", format!("{base}/session/{name}"))], Vec::new());
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/drive/v3/files/root") => answer(json!({ "id": ROOT })),
        ("GET", "/drive/v3/files/generateIds") => {
            let count: u64 = query("count").parse().unwrap();
            let ids: Vec<String> =
                (0..count).map(|i| format!("new-{:06}", state.next + i)).collect();
            state.next += count;
            answer(json!({ "ids": ids }))
        }
        ("GET", "/drive/v3/about") => answer(json!({
            "user": { "emailAddress": "someone@example.com" },
            "storageQuota": {
                "limit": state.quota.to_string(),
                "usage": (state.used() + 1000).to_string(),
                "usageInDrive": state.used().to_string(),
            },
        })),
        ("GET", "/drive/v3/files") => {
            let q = query("q");
            let folder = q.split('\'').nth(1).unwrap_or_default();
            if !state.files.contains_key(folder) {
                return refuse(404, "notFound");
            }
            let inside = state.files.iter().filter(|(_, f)| f.parent == folder && !f.trashed);
            let ids: Vec<&String> = inside.map(|(id, _)| id).collect();
            let from: usize = query("pageToken").parse().unwrap_or(0);
            let page = ids.iter().skip(from).take(state.page);
            let files: Vec<Value> = page.map(|id| state.describe(id)).collect();
            let mut value = json!({ "files": files });
            if from + state.page < ids.len() {
                value["nextPageToken"] = (from + state.page).to_string().into();
            }
            answer(value)
        }
        ("GET", "/drive/v3/changes/startPageToken") => {
            answer(json!({ "startPageToken": state.changes.len().to_string() }))
        }
        ("GET", "/drive/v3/changes") => {
            let Ok(from) = query("pageToken").parse::<usize>() else {
                return refuse(400, "invalid");
            };
            let until = state.changes.len().min(from + state.page);
            let changes = state.changes[from.min(until)..until].iter().map(|id| {
                let file = state.describe(id);
                json!({ "fileId": id, "removed": file.is_null(), "file": file })
            });
            let mut value = json!({ "changes": changes.collect::<Vec<_>>() });
            let end = until == state.changes.len();
            let next = if end { "newStartPageToken" } else { "nextPageToken" };
            value[next] = until.to_string().into();
            answer(value)
        }
        ("POST", "/drive/v3/files") => match state.may_create(&about) {
            Ok((id, parent)) => {
                let name = about["name"].as_str().unwrap_or_default();
                let mime = about["mimeType"].as_str().unwrap_or_default();
                state.put(&id, name, mime, &parent, b"");
                answer(state.describe(&id))
            }
            Err(refusal) => refusal,
        },
        (method, path) => {
            let Some(id) = path.strip_prefix("/drive/v3/files/") else {
                return refuse(404, "notFound");
            };
            if method == "PATCH" {
                return state.apply(id, &about, folders());
            }
            let Some(file) = state.files.get(id) else { return refuse(404, "notFound") };
            if query("alt") != "media" {
                return answer(state.describe(id));
            }
            let size = file.data.len();
            let range = request.headers["range"].trim_start_matches("bytes=").to_string();
            let (from, to) = range.split_once('-').unwrap();
            let from: usize = from.parse().unwrap();
            let to = (to.parse::<usize>().unwrap() + 1).min(size);
            if from >= to {
                return refuse(416, "requestedRangeNotSatisfiable");
            }
            let given = format!("bytes {from}-{}/{size}", to - 1);
            (206, vec![("Content-Range", given)], file.data[from..to].to_vec())
        }
    }
}

fn upload(state: &mut State, request: &Request, name: &str) -> Answer {
    let Some(session) = state.sessions.get(name) else { return refuse(404, "notFound") };
    let (size, have) = (session.size, session.data.len());
    if let Some(range) = request.headers.get("content-range")
        && let Some((from, _)) = range.trim_start_matches("bytes ").split_once('-')
    {
        assert_eq!(from.parse::<usize>().unwrap() + request.length, have, "a gap in the upload");
    }
    if have < size {
        let range = (have > 0).then(|| ("Range", format!("bytes=0-{}", have - 1)));
        return (308, range.into_iter().collect(), Vec::new());
    }
    let session = state.sessions.remove(name).unwrap();
    assert_eq!(session.data.len(), size, "more than the file");
    if !state.files.contains_key(&session.id) {
        match state.may_create(&session.about) {
            Ok((id, parent)) => state.file(&id, "Untitled", &parent, b""),
            Err(refusal) => return refusal,
        }
    }
    state.files.get_mut(&session.id).unwrap().data = session.data;
    state.apply(&session.id, &session.about, session.folders)
}
