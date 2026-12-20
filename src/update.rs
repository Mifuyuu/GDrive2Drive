//! New versions of the app, from the releases of its GitHub project.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::{env, fs};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::http::{Answer, Body, Http};
use crate::win;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PAGE: &str = "https://github.com/Mifuyuu/GDrive2Drive/releases/latest";
const LATEST: &str = "https://api.github.com/repos/Mifuyuu/GDrive2Drive/releases/latest";
const DOWNLOADS: &str = "https://github.com/Mifuyuu/GDrive2Drive/releases/download/";
/// How cargo-packager ends the name of the installer.
const INSTALLER: &str = "_x64-setup.exe";
const HOUR: Duration = Duration::from_secs(60 * 60);

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    url: String,
    sha256: String,
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Update {
    #[default]
    Unchecked,
    Checking,
    Latest,
    Available(Release),
    Downloading(Release),
    /// Downloaded and checked; it only has to be installed.
    Ready(Release),
    Failed(String),
}

enum Order {
    Automatic(bool),
    Check,
    Download,
}

#[derive(Clone)]
pub struct Updater {
    orders: Sender<Order>,
    shared: Arc<Shared>,
}

struct Shared {
    update: Mutex<Update>,
    install: AtomicBool,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl Updater {
    /// With `automatic` it looks once a day and downloads by itself; without, only when asked.
    pub fn start(
        dir: PathBuf,
        automatic: bool,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Updater {
        let (orders, inbox) = channel();
        let shared = Arc::new(Shared {
            update: Mutex::default(),
            install: AtomicBool::new(false),
            changed: Box::new(changed),
        });
        let updater = Updater { orders, shared: shared.clone() };
        std::thread::spawn(move || run(&shared, &dir, &inbox, automatic));
        updater
    }

    pub fn update(&self) -> Update {
        self.shared.update()
    }

    pub fn automatic(&self, on: bool) {
        let _ = self.orders.send(Order::Automatic(on));
    }

    pub fn check(&self) {
        let _ = self.orders.send(Order::Check);
    }

    pub fn download(&self) {
        let _ = self.orders.send(Order::Download);
    }

    /// The update is to be installed once the app has ended, see [`install`].
    pub fn install_on_exit(&self) {
        self.shared.install.store(true, Ordering::Relaxed);
    }

    pub fn installs_on_exit(&self) -> bool {
        self.shared.install.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn set(&self, update: Update) {
        self.shared.set(update);
    }
}

impl Shared {
    fn update(&self) -> Update {
        self.update.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set(&self, update: Update) {
        *self.update.lock().unwrap_or_else(|e| e.into_inner()) = update;
        (self.changed)();
    }

    fn check(&self) {
        let before = self.update();
        self.set(Update::Checking);
        self.set(match latest() {
            Ok(None) => Update::Latest,
            Ok(Some(new)) if before == Update::Ready(new.clone()) => before,
            Ok(Some(new)) => Update::Available(new),
            Err(error) => Update::Failed(error),
        });
    }

    fn download(&self, dir: &Path) {
        let Update::Available(new) = self.update() else { return };
        self.set(Update::Downloading(new.clone()));
        self.set(match download(&new, dir) {
            Ok(()) => Update::Ready(new),
            Err(error) => Update::Failed(error),
        });
    }
}

fn run(shared: &Shared, dir: &Path, inbox: &Receiver<Order>, mut automatic: bool) {
    let mut order = Order::Automatic(automatic);
    loop {
        match order {
            Order::Automatic(on) => automatic = on,
            Order::Check => shared.check(),
            Order::Download => shared.download(dir),
        }
        if automatic {
            if !matches!(order, Order::Check) {
                shared.check();
            }
            if installed() {
                shared.download(dir);
            }
        }
        // Sooner after a failure: at login the network is often not there yet.
        let failed = matches!(shared.update(), Update::Failed(_));
        let wait = if failed { HOUR } else { 24 * HOUR };
        order = match inbox.recv_timeout(wait) {
            Ok(order) => order,
            Err(RecvTimeoutError::Timeout) => Order::Automatic(automatic),
            Err(RecvTimeoutError::Disconnected) => return,
        };
    }
}

/// Whether this is the copy that the installer made, which an update replaces.
pub fn installed() -> bool {
    env::current_exe().is_ok_and(|exe| exe.with_file_name("uninstall.exe").exists())
}

/// Starts the installer of a downloaded update, which starts the app again. The app must then end.
pub fn install(dir: &Path) -> bool {
    pending(dir).is_some_and(|setup| Command::new(setup).args(["/S", "/R"]).spawn().is_ok())
}

/// The installer of a downloaded update. It is given once, so that one that does not work cannot
/// keep the app from starting.
fn pending(dir: &Path) -> Option<PathBuf> {
    let (note, setup) = (dir.join("update.json"), dir.join("update-setup.exe"));
    let text = fs::read_to_string(&note).ok();
    let release: Option<Release> = text.and_then(|text| serde_json::from_str(&text).ok());
    let good = fs::remove_file(note).is_ok()
        && release.is_some_and(|new| {
            version(&new.version) > version(VERSION)
                && fs::read(&setup).is_ok_and(|bytes| win::hex(&win::sha256(&bytes)) == new.sha256)
        });
    if !good {
        let _ = fs::remove_file(&setup);
    }
    good.then_some(setup)
}

fn latest() -> Result<Option<Release>, String> {
    match get(LATEST, 10 << 20)? {
        (200, answer) => {
            let answer = serde_json::from_slice(&answer).map_err(|e| e.to_string())?;
            newer(&answer, VERSION)
        }
        // GitHub's answer while the project has no release.
        (404, _) => Ok(None),
        (status, _) => Err(format!("GitHub does not answer now ({status}).")),
    }
}

/// The release that GitHub tells of, if it is newer than `current`.
fn newer(answer: &Value, current: &str) -> Result<Option<Release>, String> {
    let tag = answer["tag_name"].as_str().unwrap_or_default();
    let name = tag.strip_prefix('v').unwrap_or(tag);
    let Some(new) = version(name) else {
        return Err("The latest release has no version number.".into());
    };
    if Some(new) <= version(current) {
        return Ok(None);
    }
    let assets = answer["assets"].as_array().into_iter().flatten();
    let installer = assets
        .filter(|asset| asset["name"].as_str().is_some_and(|name| name.ends_with(INSTALLER)))
        .find_map(|asset| {
            let url = asset["browser_download_url"].as_str()?;
            let sha256 = asset["digest"].as_str()?.strip_prefix("sha256:")?;
            url.starts_with(DOWNLOADS).then(|| (url.to_string(), sha256.to_string()))
        });
    let Some((url, sha256)) = installer else {
        return Err(format!("Version {name} has no installer yet."));
    };
    Ok(Some(Release { version: name.into(), url, sha256 }))
}

fn version(text: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = text.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

fn download(release: &Release, dir: &Path) -> Result<(), String> {
    // As `pending` needs it in memory too, to check it.
    let (status, setup) = get(&release.url, 200 << 20)?;
    if status != 200 || win::hex(&win::sha256(&setup)) != release.sha256 {
        return Err("The downloaded update is damaged.".into());
    }
    // The note last: without it the file does not count.
    let note = serde_json::to_string(release).map_err(|e| e.to_string())?;
    fs::write(dir.join("update-setup.exe"), setup)
        .and_then(|()| fs::write(dir.join("update.json"), note))
        .map_err(|e| format!("Cannot save the update: {e}"))
}

/// Gets a file or a text of at most `limit` bytes.
fn get(url: &str, limit: u64) -> Result<(u32, Vec<u8>), String> {
    let get = || {
        // It has to live until the answer is read.
        let http = Http::new()?;
        let mut answer = http.send("GET", url, &[], Body::Empty, Answer::RawFollowed)?;
        Ok((answer.status, answer.whole(limit)?))
    };
    get().map_err(|e: std::io::Error| format!("GitHub cannot be reached: {e}."))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn answer(tag: &str, name: &str, url: &str, digest: Value) -> Value {
        let asset = json!({ "name": name, "browser_download_url": url, "digest": digest });
        json!({ "tag_name": tag, "assets": [{ "name": "notes.txt" }, asset] })
    }

    fn folder(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("g2d-update-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_a_newer_release_with_our_installer_is_an_update() {
        let url = format!("{DOWNLOADS}v0.10.0/gdrive2drive_0.10.0_x64-setup.exe");
        let name = "gdrive2drive_0.10.0_x64-setup.exe";
        let good = answer("v0.10.0", name, &url, json!("sha256:ab"));
        let new = newer(&good, "0.9.1").unwrap().unwrap();
        assert_eq!((new.version.as_str(), new.sha256.as_str()), ("0.10.0", "ab"));
        for current in ["0.10.0", "0.10.1", "1.0.0"] {
            assert_eq!(newer(&good, current), Ok(None));
        }
        for bad in [
            answer("v0.10.0", name, &url, Value::Null),
            answer("v0.10.0", "other.exe", &url, json!("sha256:ab")),
            answer("v0.10.0", name, "https://example.com/a.exe", json!("sha256:ab")),
            answer("latest", name, &url, json!("sha256:ab")),
            answer("v0.10.0-beta", name, &url, json!("sha256:ab")),
            json!({}),
        ] {
            assert!(newer(&bad, "0.9.1").is_err(), "{bad}");
        }
    }

    #[test]
    fn a_downloaded_update_is_given_once_and_only_if_it_is_intact_and_newer() {
        let dir = folder("pending");
        let give = |version: &str, bytes: &[u8]| {
            let sha256 = win::hex(&win::sha256(b"setup"));
            let release = Release { version: version.into(), url: String::new(), sha256 };
            fs::write(dir.join("update.json"), serde_json::to_string(&release).unwrap()).unwrap();
            fs::write(dir.join("update-setup.exe"), bytes).unwrap();
            pending(&dir)
        };
        assert_eq!(pending(&dir), None);
        assert!(give("999.0.0", b"setup").is_some_and(|setup| setup.exists()));
        assert_eq!(pending(&dir), None);
        assert_eq!(give("999.0.0", b"damaged"), None);
        assert_eq!(give(VERSION, b"setup"), None);
        assert!(!dir.join("update-setup.exe").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_installer_has_the_version_of_the_app() {
        let packager = include_str!("../Packager.toml");
        assert!(packager.contains(&format!("\nversion = \"{VERSION}\"")));
    }

    #[test]
    #[ignore = "asks GitHub"]
    fn a_download_from_github_is_checked() {
        // A small file of another project, as ours may have no release.
        let api = "https://api.github.com/repos/cli/cli/releases/tags/v2.108.0";
        let release: Value = serde_json::from_slice(&get(api, 10 << 20).unwrap().1).unwrap();
        let mut assets = release["assets"].as_array().unwrap().iter();
        let file = assets.find(|a| a["name"] == "gh_2.108.0_checksums.txt").unwrap();
        let sha256 = file["digest"].as_str().unwrap().strip_prefix("sha256:").unwrap();
        let url = file["browser_download_url"].as_str().unwrap();
        let mut new = Release { version: "999.0.0".into(), url: url.into(), sha256: sha256.into() };
        let dir = folder("download");
        download(&new, &dir).unwrap();
        assert!(pending(&dir).is_some());
        new.sha256 = win::hex(&win::sha256(b""));
        assert!(download(&new, &dir).unwrap_err().contains("damaged"));
        assert_eq!(pending(&dir), None);
        fs::remove_dir_all(dir).unwrap();
        latest().unwrap();
    }
}
