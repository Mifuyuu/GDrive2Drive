//! The calls of the Drive API that a drive needs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::http::{Answer, Body, Http, Response};
use crate::sign_in::{Account, Google, ask_token};
use crate::win;

const FOLDER: &str = "application/vnd.google-apps.folder";
const GOOGLE_APPS: &str = "application/vnd.google-apps.";
const FIELDS: &str = "id,name,mimeType,size,md5Checksum,createdTime,modifiedTime,parents,trashed,\
                      webViewLink,capabilities/canEdit,shortcutDetails/targetId";
const JSON: &str = "Content-Type: application/json; charset=UTF-8";

#[derive(Clone, PartialEq, Debug)]
pub enum Error {
    /// Google was not reached, or cannot answer now.
    Offline(String),
    /// Google does not accept the sign-in any more.
    SignIn,
    /// The Drive API is off; the page turns it on.
    Disabled(String),
    NotFound,
    Exists,
    Denied(String),
    /// The account has no space left.
    Full,
    /// The file could not be read as it was when its upload began.
    Changed,
    Stopped,
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Offline(why) => write!(f, "Google Drive cannot be reached: {why}"),
            Error::SignIn => f.write_str("Google no longer accepts the saved sign-in"),
            Error::Disabled(_) => f.write_str("the Google Drive API is off"),
            Error::NotFound => f.write_str("it is not in Google Drive any more"),
            Error::Exists => f.write_str("it exists already"),
            Error::Denied(why) => write!(f, "Google does not allow it: {why}"),
            Error::Full => f.write_str("the Google account has no space left"),
            Error::Changed => f.write_str("the file changed meanwhile"),
            Error::Stopped => f.write_str("the drive is being unmounted"),
            Error::Other(why) => f.write_str(why),
        }
    }
}

/// One failed try, and whether another may help.
pub struct Failed {
    pub error: Error,
    pub again: bool,
}

impl Failed {
    pub fn lost(e: std::io::Error) -> Failed {
        Failed { error: Error::Offline(e.to_string()), again: true }
    }

    pub fn for_good(error: Error) -> Failed {
        Failed { error, again: false }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Type {
    Folder,
    File,
    /// A document of Google's own: it has no content, only a page in the browser.
    Link,
}

/// A file or folder as Google describes it. Times are Windows' file times.
#[derive(Clone, PartialEq, Debug)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub kind: Type,
    pub size: u64,
    pub md5: String,
    pub created: u64,
    pub modified: u64,
    pub parent: String,
    pub trashed: bool,
    pub link: String,
    pub read_only: bool,
    /// What a shortcut leads to. The kind and the content are then of that one.
    pub target: Option<String>,
    /// The content cannot be changed.
    pub fixed: bool,
}

impl Entry {
    fn from(file: &Value) -> Option<Entry> {
        let text = |name: &str| file[name].as_str().unwrap_or_default().to_string();
        let mime = text("mimeType");
        let kind = match mime.as_str() {
            FOLDER => Type::Folder,
            _ if mime.starts_with(GOOGLE_APPS) => Type::Link,
            _ => Type::File,
        };
        let target = file["shortcutDetails"]["targetId"].as_str().filter(|id| !id.is_empty());
        let read_only = file["capabilities"]["canEdit"] == false;
        Some(Entry {
            id: file["id"].as_str()?.into(),
            name: text("name"),
            kind,
            size: text("size").parse().unwrap_or(0),
            md5: text("md5Checksum"),
            created: file_time(&text("createdTime")),
            modified: file_time(&text("modifiedTime")),
            parent: file["parents"][0].as_str().unwrap_or_default().into(),
            trashed: file["trashed"] == true,
            link: text("webViewLink"),
            // A shortcut has nothing to edit. Google refuses what is not allowed.
            read_only: read_only && target.is_none(),
            target: target.map(String::from),
            fixed: read_only,
        })
    }

    fn answered(answer: &Value) -> Result<Entry, Error> {
        Entry::from(answer).ok_or_else(|| Error::Other("Google's answer is incomplete".into()))
    }
}

/// The storage of the Google account, which Drive shares with Photos and Gmail.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Storage {
    pub drive: u64,
    /// Photos and Gmail; Google gives them only together.
    pub other: u64,
    /// What is left for all of them, and the limit, if there is one.
    pub free: Option<(u64, u64)>,
}

/// A file to upload. `name` and `folders` (from, to) are what is to change on Drive.
pub struct Sending<'a> {
    pub id: &'a str,
    /// It is not on Drive yet, and is made in this folder.
    pub create: Option<&'a str>,
    pub name: Option<&'a str>,
    pub folders: Option<(&'a str, &'a str)>,
    pub modified: u64,
    pub size: u64,
}

pub struct Drive {
    http: Http,
    google: Google,
    account: Account,
    token: Mutex<Option<(String, Instant)>>,
    /// Makes every call end soon.
    stop: Arc<AtomicBool>,
    reached: AtomicBool,
}

impl Drive {
    pub fn new(google: Google, account: Account, stop: Arc<AtomicBool>) -> Result<Drive, Error> {
        Ok(Drive {
            http: Http::new().map_err(|e| Error::Other(e.to_string()))?,
            google,
            account,
            token: Mutex::default(),
            stop,
            reached: AtomicBool::new(true),
        })
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Whether the last call reached Google.
    pub fn reached(&self) -> bool {
        self.reached.load(Ordering::Relaxed)
    }

    fn pause(&self, time: Duration) {
        let until = Instant::now() + time;
        while !self.stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn token(&self) -> Result<String, Failed> {
        // Held while asking, so that only one thread does.
        let mut token = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((token, _)) = token.as_ref().filter(|(_, until)| Instant::now() < *until) {
            return Ok(token.clone());
        }
        let Account { client, refresh_token } = &self.account;
        let fields = [("grant_type", "refresh_token"), ("refresh_token", refresh_token)];
        let answer = ask_token(&self.http, &self.google, client, &fields)?;
        let new = answer["access_token"].as_str().unwrap_or_default().to_string();
        let life = answer["expires_in"].as_u64().unwrap_or(0).saturating_sub(60);
        *token = Some((new.clone(), Instant::now() + Duration::from_secs(life)));
        Ok(new)
    }

    fn try_once(
        &self,
        method: &str,
        url: &str,
        headers: &[String],
        body: Body,
        answer: Answer,
    ) -> Result<Response, Failed> {
        let token = self.token()?;
        let mut headers = headers.to_vec();
        headers.push(format!("Authorization: Bearer {token}"));
        let sent = self.http.send(method, url, &headers, body, answer);
        let mut response = sent.map_err(Failed::lost)?;
        // 308 says how much of an upload has arrived.
        if matches!(response.status, 200..=299 | 308) {
            return Ok(response);
        }
        let body = response.whole(1 << 20).unwrap_or_default();
        if response.status == 401 {
            *self.token.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
        Err(refusal(response.status, &body))
    }

    /// Runs `one` until it works, fails for good, or has failed `tries` times.
    fn tries<T>(&self, tries: u32, mut one: impl FnMut() -> Result<T, Failed>) -> Result<T, Error> {
        let mut failures = 0;
        loop {
            if self.stopped() {
                return Err(Error::Stopped);
            }
            let failed = match one() {
                Ok(value) => {
                    self.reached.store(true, Ordering::Relaxed);
                    return Ok(value);
                }
                Err(failed) => failed,
            };
            failures += 1;
            let offline = matches!(failed.error, Error::Offline(_));
            self.reached.store(!offline, Ordering::Relaxed);
            if !failed.again || failures == tries {
                return Err(failed.error);
            }
            // The random part keeps the threads from trying again all at once.
            let random = u64::from(win::random_hex().as_bytes()[0]) * 4;
            self.pause(Duration::from_millis((250 << failures.min(6)) + random));
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Error> {
        let url = format!("{}{path}", self.google.api);
        let text = body.map(Value::to_string);
        self.tries(5, || {
            let (headers, body) = match &text {
                Some(text) => (vec![JSON.to_string()], Body::Bytes(text.as_bytes())),
                None => (Vec::new(), Body::Empty),
            };
            let mut answer = self.try_once(method, &url, &headers, body, Answer::Text)?;
            let bytes = answer.whole(64 << 20).map_err(Failed::lost)?;
            // What is no JSON was cut short.
            serde_json::from_slice(&bytes).map_err(|e| Failed::lost(e.into()))
        })
    }

    pub fn root(&self) -> Result<String, Error> {
        let root = self.call("GET", "/drive/v3/files/root?fields=id", None)?;
        root["id"].as_str().map(String::from).ok_or_else(|| Error::Other("no root folder".into()))
    }

    pub fn list(&self, folder: &str) -> Result<Vec<Entry>, Error> {
        let query = encode(&format!("'{folder}' in parents and trashed = false"));
        let fields = encode(&format!("nextPageToken,files({FIELDS})"));
        let mut path = format!("/drive/v3/files?pageSize=1000&q={query}&fields={fields}");
        let first = path.len();
        let mut entries = Vec::new();
        loop {
            let page = self.call("GET", &path, None)?;
            entries.extend(page["files"].as_array().into_iter().flatten().filter_map(Entry::from));
            let Some(next) = page["nextPageToken"].as_str() else {
                entries.iter_mut().try_for_each(|entry| self.follow(entry))?;
                return Ok(entries);
            };
            path.truncate(first);
            path += &format!("&pageToken={}", encode(next));
        }
    }

    /// Gives a shortcut the kind and the content of what it leads to. It stays a link if that is
    /// gone.
    // shortcut: one request for each shortcut, ask in batches if folders with hundreds are slow.
    fn follow(&self, entry: &mut Entry) -> Result<(), Error> {
        let Some(target) = &entry.target else { return Ok(()) };
        match self.entry(target) {
            Ok(target) if !target.trashed && target.target.is_none() => {
                (entry.kind, entry.size, entry.md5) = (target.kind, target.size, target.md5);
                (entry.modified, entry.link) = (target.modified, target.link);
                entry.fixed = target.read_only;
                Ok(())
            }
            Ok(_) | Err(Error::NotFound | Error::Denied(_)) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Where the list of changes is now.
    pub fn changes_start(&self) -> Result<String, Error> {
        let answer = self.call("GET", "/drive/v3/changes/startPageToken", None)?;
        let token = answer["startPageToken"].as_str().map(String::from);
        token.ok_or_else(|| Error::Other("no list of changes".into()))
    }

    /// What changed since `token`, as the ID and what it is now, if it is still there. Moves
    /// `token` on.
    pub fn changes(&self, token: &mut String) -> Result<Vec<(String, Option<Entry>)>, Error> {
        let fields =
            format!("nextPageToken,newStartPageToken,changes(fileId,removed,file({FIELDS}))");
        let fields = encode(&fields);
        let mut changes = Vec::new();
        let mut page = token.clone();
        loop {
            let at = encode(&page);
            let path = format!("/drive/v3/changes?pageSize=1000&pageToken={at}&fields={fields}");
            let answer = self.call("GET", &path, None)?;
            for change in answer["changes"].as_array().into_iter().flatten() {
                let Some(id) = change["fileId"].as_str() else { continue };
                let entry = Entry::from(&change["file"]);
                let entry = entry.filter(|e| change["removed"] != true && !e.trashed);
                changes.push((id.to_string(), entry));
            }
            match (answer["nextPageToken"].as_str(), answer["newStartPageToken"].as_str()) {
                (Some(next), _) => page = next.into(),
                (None, Some(start)) => {
                    for entry in changes.iter_mut().filter_map(|(_, entry)| entry.as_mut()) {
                        self.follow(entry)?;
                    }
                    *token = start.into();
                    return Ok(changes);
                }
                _ => return Err(Error::Other("the list of changes has no end".into())),
            }
        }
    }

    /// IDs for files yet to be made. With them, a try whose answer was lost makes no second file.
    pub fn new_ids(&self, count: usize) -> Result<Vec<String>, Error> {
        let path = format!("/drive/v3/files/generateIds?count={count}");
        let answer = self.call("GET", &path, None)?;
        let ids = answer["ids"].as_array().into_iter().flatten();
        Ok(ids.filter_map(|id| id.as_str().map(String::from)).collect())
    }

    pub fn create_folder(&self, id: &str, name: &str, parent: &str) -> Result<Entry, Error> {
        let body = json!({ "id": id, "name": name, "mimeType": FOLDER, "parents": [parent] });
        let fields = encode(FIELDS);
        let made = self.call("POST", &format!("/drive/v3/files?fields={fields}"), Some(&body));
        Entry::answered(&match made {
            // A try before this one did it.
            Err(Error::Exists) => return self.entry(id),
            made => made?,
        })
    }

    /// A file or folder as it is now, perhaps in the trash.
    pub fn entry(&self, id: &str) -> Result<Entry, Error> {
        let path = format!("/drive/v3/files/{id}?fields={}", encode(FIELDS));
        Entry::answered(&self.call("GET", &path, None)?)
    }

    fn patch(&self, id: &str, more: &str, body: &Value) -> Result<(), Error> {
        self.call("PATCH", &format!("/drive/v3/files/{id}?fields=id{more}"), Some(body)).map(drop)
    }

    /// Renames and moves (from, to), as far as each is given.
    pub fn relocate(
        &self,
        id: &str,
        name: Option<&str>,
        folders: Option<(&str, &str)>,
    ) -> Result<(), Error> {
        let body = name.map_or(json!({}), |name| json!({ "name": name }));
        match (self.patch(id, &moving(folders), &body), folders) {
            // Perhaps a try before this one did it: then it is not in the old folder any more.
            (Err(Error::NotFound), Some((_, to))) => {
                let now = self.entry(id)?;
                let done = now.parent == to && name.is_none_or(|name| now.name == name);
                if done && !now.trashed { Ok(()) } else { Err(Error::NotFound) }
            }
            (answer, _) => answer,
        }
    }

    pub fn set_modified(&self, id: &str, modified: u64) -> Result<(), Error> {
        self.patch(id, "", &json!({ "modifiedTime": text_time(modified) }))
    }

    #[cfg(test)]
    pub fn create_shortcut(&self, name: &str, parent: &str, target: &str) -> Result<(), Error> {
        let about = json!({ "name": name, "parents": [parent],
            "mimeType": "application/vnd.google-apps.shortcut",
            "shortcutDetails": { "targetId": target } });
        self.call("POST", "/drive/v3/files?fields=id", Some(&about)).map(drop)
    }

    pub fn trash(&self, id: &str) -> Result<(), Error> {
        match self.patch(id, "", &json!({ "trashed": true })) {
            Err(Error::NotFound) => Ok(()),
            answer => answer,
        }
    }

    /// The storage, and part of the email address, enough to know the account by.
    pub fn about(&self) -> Result<(Storage, String), Error> {
        let path = "/drive/v3/about?fields=storageQuota,user(emailAddress)";
        let answer = self.call("GET", path, None)?;
        let email = answer["user"]["emailAddress"].as_str().unwrap_or_default();
        Ok((storage(&answer["storageQuota"]), partly(email)))
    }

    /// The content from `start` up to `end`, which must not be the same.
    pub fn download(&self, id: &str, start: u64, end: u64) -> Result<Response, Error> {
        let url = format!("{}/drive/v3/files/{id}?alt=media", self.google.api);
        let range = [format!("Range: bytes={start}-{}", end - 1)];
        // A server that ignores the range would give the wrong bytes.
        let expected = format!("bytes {start}-{}/", end - 1);
        self.tries(4, || {
            let answer = self.try_once("GET", &url, &range, Body::Empty, Answer::Raw)?;
            let given = answer.header("Content-Range").unwrap_or_default();
            if answer.status == 206 && given.starts_with(&expected) {
                return Ok(answer);
            }
            Err(Failed::for_good(Error::Other("Google sent another part of the file".into())))
        })
    }

    /// Uploads a file. `read` fills a piece from an offset, and `sent` hears how far it is. The
    /// upload goes on where it was when the connection is lost, as long as `session` is kept.
    pub fn upload(
        &self,
        file: &Sending,
        session: &mut Option<String>,
        read: &dyn Fn(u64, &mut [u8]) -> std::io::Result<()>,
        sent: &dyn Fn(u64),
    ) -> Result<Entry, Error> {
        let result = self.tries(4, || self.upload_once(file, session, read, sent));
        if !matches!(result, Err(Error::Offline(_))) {
            *session = None;
        }
        result
    }

    fn upload_once(
        &self,
        file: &Sending,
        session: &mut Option<String>,
        read: &dyn Fn(u64, &mut [u8]) -> std::io::Result<()>,
        sent: &dyn Fn(u64),
    ) -> Result<Entry, Failed> {
        let mut at = 0;
        if let Some(url) = session.as_ref() {
            let state = [format!("Content-Range: bytes */{}", file.size)];
            let nothing = Body::Stream(0, &mut |_| Ok(()));
            match self.try_once("PUT", url, &state, nothing, Answer::Raw) {
                Ok(answer) if answer.status == 308 => {
                    // "bytes=0-99", or nothing while nothing has arrived.
                    let range = answer.header("Range").unwrap_or_default();
                    let last = range.rsplit('-').next().and_then(|last| last.parse::<u64>().ok());
                    at = last.map_or(0, |last| last + 1).min(file.size);
                }
                Ok(answer) => return finished(answer),
                Err(failed) if failed.again => return Err(failed),
                Err(_) => *session = None,
            }
        }
        if session.is_none() {
            *session = Some(self.begin(file)?);
        }
        let url = session.clone().unwrap_or_default();
        let range = format!("Content-Range: bytes {at}-{}/{}", file.size.max(1) - 1, file.size);
        let headers: &[String] = if at > 0 { &[range] } else { &[] };
        let left = file.size - at;
        let mut failed = None;
        let mut give = |piece: &mut [u8]| {
            sent(at);
            let given = match read(at, piece) {
                _ if self.stopped() => Err(Error::Stopped),
                Ok(()) => Ok(()),
                Err(_) => Err(Error::Changed),
            };
            at += piece.len() as u64;
            given.map_err(|e| {
                failed = Some(e);
                std::io::ErrorKind::Interrupted.into()
            })
        };
        let body = Body::Stream(left, &mut give);
        let answer = self.try_once("PUT", &url, headers, body, Answer::Raw);
        if let Some(error) = failed {
            return Err(Failed::for_good(error));
        }
        match answer {
            Ok(answer) if answer.status == 308 => {
                Err(Failed::lost(std::io::Error::other("the upload was cut short")))
            }
            Ok(answer) => finished(answer),
            // Not the file or its folder, but the address to upload to. Asking for another tells.
            Err(Failed { error: Error::NotFound, .. }) => {
                *session = None;
                Err(Failed::lost(std::io::Error::other("the upload expired")))
            }
            Err(failed) => Err(failed),
        }
    }

    /// Asks for an address to upload to.
    fn begin(&self, file: &Sending) -> Result<String, Failed> {
        let mut about = json!({ "modifiedTime": text_time(file.modified) });
        if let Some(name) = file.name {
            about["name"] = name.into();
        }
        let files = format!("{}/upload/drive/v3/files", self.google.api);
        let end = format!("uploadType=resumable&fields={}", encode(FIELDS));
        let headers = [JSON.to_string(), format!("X-Upload-Content-Length: {}", file.size)];
        let start = |method: &str, url: &str, about: &Value| {
            let about = about.to_string();
            let body = Body::Bytes(about.as_bytes());
            let mut answer = self.try_once(method, url, &headers, body, Answer::Raw)?;
            let _ = answer.whole(1 << 20);
            let none = || Failed::for_good(Error::Other("Google gave no upload address".into()));
            answer.header("Location").ok_or_else(none)
        };
        if let Some(parent) = file.create {
            let mut new = about.clone();
            new["id"] = file.id.into();
            new["parents"] = json!([parent]);
            match start("POST", &format!("{files}?{end}"), &new) {
                // An upload before this one arrived, only its answer did not.
                Err(Failed { error: Error::Exists, .. }) => {}
                answer => return answer,
            }
        }
        start("PATCH", &format!("{files}/{}?{end}{}", file.id, moving(file.folders)), &about)
    }
}

fn moving(folders: Option<(&str, &str)>) -> String {
    folders.map_or(String::new(), |(from, to)| format!("&removeParents={from}&addParents={to}"))
}

fn finished(mut answer: Response) -> Result<Entry, Failed> {
    let bytes = answer.whole(1 << 20).map_err(Failed::lost)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|e| Failed::lost(e.into()))?;
    Entry::answered(&value).map_err(Failed::for_good)
}

/// What Google means by a status that is no success.
fn refusal(status: u32, body: &[u8]) -> Failed {
    let body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let error = &body["error"];
    let reason = error["errors"][0]["reason"].as_str().unwrap_or_default();
    let message = error["message"].as_str().unwrap_or_default();
    Failed::for_good(match (status, reason) {
        (_, "rateLimitExceeded" | "userRateLimitExceeded") | (408 | 429 | 500..=599, _) => {
            return Failed::lost(std::io::Error::other(format!("it is busy ({status})")));
        }
        // The token is asked for anew.
        (401, _) => return Failed { error: Error::SignIn, again: true },
        (403, "storageQuotaExceeded") => Error::Full,
        (403, "accessNotConfigured") => Error::Disabled(enable_page(message)),
        (403, _) => Error::Denied(message.into()),
        (404 | 410, _) => Error::NotFound,
        (409, _) => Error::Exists,
        _ => Error::Other(format!("Google refused it ({status}). {message}")),
    })
}

/// The page that turns on the Drive API.
fn enable_page(message: &str) -> String {
    let mut page = "https://console.cloud.google.com/apis/library/drive.googleapis.com".to_string();
    // Only the digits: the rest of the message does not belong in an address to open.
    let project = message.split("project=").nth(1).unwrap_or_default();
    let project: String = project.chars().take_while(char::is_ascii_digit).collect();
    if !project.is_empty() {
        page += &format!("?project={project}");
    }
    page
}

fn storage(quota: &Value) -> Storage {
    let size = |name: &str| quota[name].as_str().and_then(|size| size.parse::<u64>().ok());
    let used = size("usage").unwrap_or(0);
    let drive = size("usageInDrive").unwrap_or(0);
    Storage {
        drive,
        other: used.saturating_sub(drive),
        // Nothing is free, rather than less, when the account is over its limit.
        free: size("limit").map(|limit| (limit.saturating_sub(used), limit)),
    }
}

/// Hides all but the first characters of the name in an email address: at most three, and at
/// most half of it.
fn partly(email: &str) -> String {
    let (name, domain) = email.rsplit_once('@').unwrap_or((email, ""));
    let shown: String = name.chars().take((name.chars().count() / 2).min(3)).collect();
    format!("{shown}•••@{domain}")
}

/// For a value in an address or a form.
pub fn encode(text: &str) -> String {
    let mut coded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            coded.push(byte as char);
        } else {
            coded += &format!("%{byte:02X}");
        }
    }
    coded
}

const DAY: u64 = 24 * 60 * 60 * 10_000_000;

/// Days from 1601-01-01, where file times begin, to a date.
fn days(year: u64, month: u64, day: u64) -> u64 {
    // A year counted from March has its odd day at the end.
    let (year, month) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 584_695
}

/// Reads "2026-12-20T10:00:00.123Z". Google always gives UTC.
fn file_time(text: &str) -> u64 {
    let part = |from: usize, to: usize| text.get(from..to)?.parse::<u64>().ok();
    let read = || {
        let (year, month, day) = (part(0, 4)?, part(5, 7)?, part(8, 10)?);
        let seconds = part(11, 13)? * 3600 + part(14, 16)? * 60 + part(17, 19)?;
        let thousandths = part(20, 23).unwrap_or(0);
        let valid = year >= 1601 && (1..=12).contains(&month) && (1..=31).contains(&day);
        valid.then(|| days(year, month, day) * DAY + seconds * 10_000_000 + thousandths * 10_000)
    };
    read().unwrap_or(0)
}

pub fn text_time(time: u64) -> String {
    let (date, left) = (time / DAY, time % DAY / 10_000);
    let mut year = 1601 + date / 366;
    while days(year + 1, 1, 1) <= date {
        year += 1;
    }
    let month = (1..=12).rev().find(|month| days(year, *month, 1) <= date).unwrap_or(1);
    let day = date - days(year, month, 1) + 1;
    let (seconds, thousandths) = (left / 1000, left % 1000);
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{thousandths:03}Z")
}

#[cfg(test)]
mod tests;
