//! Starts rclone and talks to its remote control on loopback.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::win::{self, Job};

pub const REMOTE: &str = "gdrive:";

/// The others wait in a queue. Each upload takes 8 MB of memory, and one at a time would make
/// many small files slow.
const UPLOADS_AT_ONCE: u32 = 2;

/// Where everything lives. Tests point it at a folder of their own.
#[derive(Clone)]
pub struct Paths {
    pub dir: PathBuf,
    pub rclone: PathBuf,
    /// The Credential Manager entry that holds the password of rclone's config file.
    pub credential: String,
}

impl Paths {
    pub fn config(&self) -> PathBuf {
        self.dir.join("rclone.conf")
    }

    pub fn cache(&self) -> PathBuf {
        self.dir.join("cache")
    }

    pub fn signed_in(&self) -> bool {
        self.config().is_file()
    }
}

/// What Google calls an OAuth client: it names the app that asks for access.
#[derive(Clone)]
pub struct Client {
    pub id: String,
    pub secret: String,
}

impl Client {
    fn from(value: &Value) -> Option<Client> {
        let text = |name: &str| value[name].as_str().filter(|t| !t.is_empty()).map(String::from);
        Some(Client { id: text("client_id")?, secret: text("client_secret")? })
    }

    /// Reads the file that Google's "Download JSON" gives.
    pub fn from_download(json: &str) -> Result<Client, &'static str> {
        let file: Value = serde_json::from_str(json).unwrap_or(Value::Null);
        if file["web"].is_object() {
            return Err("This key is for a website. Create one of the type Desktop app.");
        }
        Client::from(&file["installed"])
            .ok_or("This is not the file Google gives for a Desktop app.")
    }

    /// The client of the present sign-in, to sign in again with.
    pub fn saved(paths: &Paths) -> Result<Client, String> {
        let password = saved_password(paths)?;
        let output = command(paths, &paths.config(), &password)
            .args(["config", "dump"])
            .stdout(Stdio::piped())
            .output()
            .map_err(|e| format!("Cannot start {}: {e}", paths.rclone.display()))?;
        let config: Value = serde_json::from_slice(&output.stdout).unwrap_or(Value::Null);
        Client::from(&config[REMOTE.trim_end_matches(':')])
            .ok_or_else(|| "The saved sign-in cannot be read. Use another key.".into())
    }
}

/// Where to reach one rclone process. Anyone who has this can run commands as the user, so the
/// password is new for each process and is passed in the environment, not on the command line.
#[derive(Clone)]
pub struct Remote {
    port: u16,
    password: String,
}

impl Remote {
    #[cfg(test)]
    pub fn with_password(&self, password: &str) -> Remote {
        Remote { port: self.port, password: password.into() }
    }

    pub fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<Value, String> {
        let body = body.to_string();
        let send = || -> std::io::Result<String> {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port))?;
            stream.set_read_timeout(Some(timeout))?;
            // HTTP/1.0: the answer is never chunked and ends with the connection.
            write!(
                stream,
                "POST /{method} HTTP/1.0\r\nAuthorization: Basic {}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                base64(format!("app:{}", self.password).as_bytes()),
                body.len(),
            )?;
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer)?;
            Ok(String::from_utf8_lossy(&answer).into_owned())
        };
        let answer = send().map_err(|e| format!("rclone does not answer: {e}"))?;
        let (head, body) = answer.split_once("\r\n\r\n").ok_or("rclone gave no answer")?;
        let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        if head.split(' ').nth(1) == Some("200") {
            Ok(value)
        } else {
            Err(value["error"].as_str().unwrap_or("rclone refused the request").to_string())
        }
    }
}

/// A file in the upload queue.
#[derive(Clone, PartialEq, Debug)]
pub struct Upload {
    pub name: String,
    pub size: u64,
    pub uploading: bool,
    /// From 0 to 1, if it was asked for and has begun.
    pub done: Option<f64>,
    /// How often it was tried; more than once means that it failed before.
    pub tries: u64,
}

/// The upload queue of a mount, those being uploaded first. It answers only while the mount works.
pub fn uploads(remote: &Remote, progress: bool, timeout: Duration) -> Result<Vec<Upload>, String> {
    let answer = remote.call("vfs/queue", &json!({}), timeout)?;
    let mut uploads: Vec<Upload> = (answer["queue"].as_array().into_iter().flatten())
        .map(|file| Upload {
            name: file["name"].as_str().unwrap_or_default().to_string(),
            size: file["size"].as_u64().unwrap_or(0),
            uploading: file["uploading"] == true,
            done: None,
            tries: file["tries"].as_u64().unwrap_or(0),
        })
        .collect();
    if progress && uploads.iter().any(|u| u.uploading) {
        let stats = remote.call("core/stats", &json!({}), timeout)?;
        for active in stats["transferring"].as_array().into_iter().flatten() {
            let bytes = active["bytes"].as_f64().unwrap_or(0.0);
            for upload in uploads.iter_mut().filter(|u| u.uploading && active["name"] == u.name) {
                upload.done = Some((bytes / upload.size.max(1) as f64).min(1.0));
            }
        }
    }
    Ok(uploads)
}

/// Part of the email address that is signed in, enough to know it by.
pub fn account(remote: &Remote, timeout: Duration) -> Result<String, String> {
    let body = json!({ "name": REMOTE.trim_end_matches(':') });
    let answer = remote.call("gdrive2drive/account", &body, timeout)?;
    Ok(partly(answer["email"].as_str().unwrap_or_default()))
}

/// Hides all but the first characters of the name in an email address: at most three, and at
/// most half of it.
fn partly(email: &str) -> String {
    let (name, domain) = email.rsplit_once('@').unwrap_or((email, ""));
    let shown: String = name.chars().take((name.chars().count() / 2).min(3)).collect();
    format!("{shown}•••@{domain}")
}

/// The uploads that a mount finished, each as its local time and name, and its size.
///
/// shortcut: rclone remembers about 100 transfers, reads included; if more finish between two
/// looks, some are missed. Look more often if that shows.
pub fn finished_uploads(remote: &Remote, timeout: Duration) -> Result<Vec<(String, u64)>, String> {
    let answer = remote.call("core/transferred", &json!({}), timeout)?;
    Ok(uploads_among(&answer["transferred"]))
}

fn uploads_among(transfers: &Value) -> Vec<(String, u64)> {
    (transfers.as_array().into_iter().flatten())
        // A read has no destination, and a move has both ends on the drive.
        .filter(|t| t["dstFs"].is_string() && t["srcFs"] != t["dstFs"] && t["error"] == "")
        .filter_map(|t| {
            let id = format!("{} {}", t["completed_at"].as_str()?, t["name"].as_str()?);
            Some((id, t["size"].as_u64()?))
        })
        .collect()
}

pub struct Rclone {
    pub remote: Remote,
    /// Kills the process when dropped.
    _job: Job,
}

fn command(paths: &Paths, config: &Path, password: &str) -> Command {
    let mut command = Command::new(&paths.rclone);
    // The user's own rclone settings must not change what this one does.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().to_ascii_uppercase().starts_with("RCLONE_") {
            command.env_remove(name);
        }
    }
    command
        .arg("--config")
        .arg(config)
        .arg("--ask-password=false")
        .env("RCLONE_CONFIG_PASS", password)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    command
}

fn saved_password(paths: &Paths) -> Result<String, String> {
    win::read_secret(&paths.credential)
        .map_err(|e| format!("Windows Credential Manager: {e}"))?
        .ok_or_else(|| "The saved sign-in is incomplete. Sign in again.".into())
}

/// Starts rclone with `args`. `line` gets each line it logs; `exited` runs once, at its end.
pub fn start(
    paths: &Paths,
    config: &Path,
    args: &[String],
    line: impl Fn(&str) + Send + 'static,
    exited: impl FnOnce() + Send + 'static,
) -> Result<Rclone, String> {
    let password = saved_password(paths)?;
    // shortcut: the port is free now, not reserved; a clash fails the start, which is retried.
    let port = TcpListener::bind(("127.0.0.1", 0))
        .and_then(|l| l.local_addr())
        .map_err(|e| e.to_string())?
        .port();
    let remote = Remote { port, password: win::random_hex() };
    let mut child = command(paths, config, &password)
        .args(args)
        .arg(format!("--rc-addr=127.0.0.1:{port}"))
        .env("RCLONE_RC_USER", "app")
        .env("RCLONE_RC_PASS", &remote.password)
        .spawn()
        .map_err(|e| format!("Cannot start {}: {e}", paths.rclone.display()))?;
    let job = match Job::holding(&child) {
        Ok(job) => job,
        Err(e) => {
            let _ = child.kill();
            return Err(format!("Cannot supervise rclone: {e}"));
        }
    };
    let mut log = BufReader::new(child.stderr.take().expect("stderr is piped"));
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        while matches!(log.read_until(b'\n', &mut buffer), Ok(n) if n > 0) {
            line(String::from_utf8_lossy(&buffer).trim());
            buffer.clear();
        }
        let _ = child.wait();
        exited();
    });
    Ok(Rclone { remote, _job: job })
}

pub fn mount_args(paths: &Paths, letter: char, cache_gb: u32) -> Vec<String> {
    vec![
        "mount".into(),
        REMOTE.into(),
        format!("{letter}:"),
        "--rc".into(),
        "--volname=Google Drive".into(),
        // Full caching is what lets programs edit files in place, and what keeps a file that has
        // not been uploaded yet on disk until the next start.
        "--vfs-cache-mode=full".into(),
        format!("--vfs-cache-max-size={cache_gb}G"),
        "--vfs-cache-max-age=24h".into(),
        "--vfs-cache-min-free-space=1G".into(),
        // Drive reports changes made elsewhere, so listings can be kept for longer.
        "--dir-cache-time=1h".into(),
        "--buffer-size=4M".into(),
        format!("--transfers={UPLOADS_AT_ONCE}"),
        format!("--cache-dir={}", paths.cache().display()),
    ]
}

/// Makes the encrypted config file that the sign-in is then written to. rclone keeps a file it
/// finds encrypted that way, but writes a new one in plain text even when it has a password.
pub fn create_encrypted_config(paths: &Paths, config: &Path) -> Result<(), String> {
    let password = match win::read_secret(&paths.credential) {
        Ok(Some(password)) => password,
        Ok(None) => {
            let password = win::random_hex();
            win::write_secret(&paths.credential, &password)
                .map_err(|e| format!("Windows Credential Manager: {e}"))?;
            password
        }
        Err(e) => return Err(format!("Windows Credential Manager: {e}")),
    };
    fs::write(config, "").map_err(|e| format!("{}: {e}", config.display()))?;
    let output = command(paths, config, &password)
        .args(["config", "encryption", "set"])
        .arg("--password-command=cmd /d /c echo %RCLONE_CONFIG_PASS%")
        .output()
        .map_err(|e| format!("Cannot start {}: {e}", paths.rclone.display()))?;
    let encrypted = fs::read_to_string(config).is_ok_and(|t| t.contains("RCLONE_ENCRYPT_V0:"));
    if output.status.success() && encrypted {
        Ok(())
    } else {
        let log = String::from_utf8_lossy(&output.stderr);
        Err(format!("Cannot encrypt the sign-in file: {}", log.trim()))
    }
}

/// The request that signs in: rclone opens the browser, and answers once the user is done there.
pub fn sign_in_request(client: &Client) -> Value {
    // On one line, as rclone also saves it in the config, where a value is a line.
    let page = include_str!("../assets/signed-in.html").lines().collect::<Vec<_>>().join(" ");
    json!({
        "name": REMOTE.trim_end_matches(':'),
        "type": "drive",
        "parameters": {
            "client_id": client.id,
            "client_secret": client.secret,
            "scope": "drive",
            // Docs, Sheets and Slides have no size, so programs would see empty files. A link
            // opens them in the browser instead.
            "export_formats": "url",
            "config_template": page,
        },
    })
}

/// How many files in the cache have not been uploaded yet.
pub fn files_not_uploaded(cache: &Path) -> usize {
    let Ok(entries) = fs::read_dir(cache.join("vfsMeta")) else { return 0 };
    let mut folders = vec![entries];
    let mut count = 0;
    while let Some(entries) = folders.pop() {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.extend(fs::read_dir(path));
            } else if let Ok(text) = fs::read_to_string(&path) {
                // Unreadable counts as not uploaded: this guards against deleting data.
                let meta: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                count += usize::from(meta["Dirty"] != Value::Bool(false));
            } else {
                count += 1;
            }
        }
    }
    count
}

fn base64(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| n << 8 | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            let digit = SET[(n >> (18 - 6 * i) & 63) as usize] as char;
            text.push(if i <= chunk.len() { digit } else { '=' });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc_4648() {
        for (plain, coded) in
            [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")]
        {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
    }

    #[test]
    fn only_the_file_of_a_desktop_client_is_taken() {
        let good = r#"{"installed":{"client_id":"1-a","project_id":"p","client_secret":"s"}}"#;
        let client = Client::from_download(good).unwrap();
        assert_eq!((client.id.as_str(), client.secret.as_str()), ("1-a", "s"));
        let web = good.replace("installed", "web");
        for bad in [web.as_str(), "", "{}", r#"{"installed":{"client_id":"1-a"}}"#] {
            assert!(Client::from_download(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn an_address_is_shown_only_in_part() {
        for (email, shown) in [
            ("someone.long@gmail.com", "som•••@gmail.com"),
            ("abcd@x.co", "ab•••@x.co"),
            ("a@x.co", "•••@x.co"),
            ("ชื่อ@x.co", "ชื•••@x.co"),
        ] {
            assert_eq!(partly(email), shown);
        }
    }

    #[test]
    fn only_finished_uploads_are_counted() {
        let transfer = |src: &str, dst: Option<&str>, error: &str| {
            let mut t = json!({ "name": "a", "size": 5, "completed_at": "2026-12-20T10:00:00+07:00",
                "srcFs": src, "error": error });
            if let Some(dst) = dst {
                t["dstFs"] = json!(dst);
            }
            t
        };
        let transfers = json!([
            transfer("C:/cache", Some("gdrive:"), ""),
            transfer("C:/cache", Some("gdrive:"), "no network"),
            transfer("gdrive:", Some("gdrive:"), ""),
            transfer("gdrive:", None, ""),
        ]);
        let expected = ("2026-12-20T10:00:00+07:00 a".to_string(), 5);
        assert_eq!(uploads_among(&transfers), [expected]);
    }

    #[test]
    fn dirty_and_unreadable_cache_entries_count_as_not_uploaded() {
        let cache = std::env::temp_dir().join(format!("g2d-dirty-{}", std::process::id()));
        let meta = cache.join("vfsMeta/gdrive/folder");
        assert_eq!(files_not_uploaded(&cache), 0);
        fs::create_dir_all(&meta).unwrap();
        fs::write(meta.join("a"), r#"{"Dirty":false}"#).unwrap();
        assert_eq!(files_not_uploaded(&cache), 0);
        fs::write(meta.join("b"), r#"{"Dirty":true}"#).unwrap();
        fs::write(meta.join("c"), "{").unwrap();
        assert_eq!(files_not_uploaded(&cache), 2);
        fs::remove_dir_all(&cache).unwrap();
    }
}
