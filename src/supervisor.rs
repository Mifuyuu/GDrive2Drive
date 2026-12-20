//! Keeps the mount as the user wants it: one thread owns rclone and reports its real state.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rclone::{self, Client, Paths, REMOTE, Rclone, Remote, Upload};
use crate::win;

const READY_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(20);
const RC_TIMEOUT: Duration = Duration::from_secs(5);
const ACCOUNT_CHECK_EVERY: Duration = Duration::from_secs(300);
const LOG_LINES: usize = 200;

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub letter: char,
    pub mount_on_start: bool,
    pub cache_gb: u32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { letter: 'G', mount_on_start: true, cache_gb: 5 }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Settings {
        let settings: Settings = fs::read_to_string(dir.join("settings.json"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        // The file can be edited by hand; the letter ends up in a command and a bit mask.
        if settings.letter.is_ascii_uppercase() && settings.cache_gb > 0 {
            settings
        } else {
            Settings::default()
        }
    }

    fn save(&self, dir: &Path) -> std::io::Result<()> {
        fs::write(dir.join("settings.json"), serde_json::to_string_pretty(self)?)
    }
}

/// What was uploaded on one day.
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
pub struct Uploaded {
    pub files: u64,
    pub bytes: u64,
}

/// By date, for the days that had uploads.
pub type Days = BTreeMap<String, Uploaded>;

/// The weeks that the window can show.
const DAYS_KEPT: usize = 53 * 7;

fn load_days(dir: &Path) -> Days {
    let text = fs::read_to_string(dir.join("uploaded.json")).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// By way of another file, so that a crash cannot leave half of it.
fn save_days(dir: &Path, days: &Days) -> std::io::Result<()> {
    let new = dir.join("uploaded.json.new");
    fs::write(&new, serde_json::to_string(days)?)?;
    fs::rename(new, dir.join("uploaded.json"))
}

/// Adds the finished uploads that were not `counted` yet.
fn add_uploads(days: &mut Days, finished: &[(String, u64)], counted: &[(String, u64)]) {
    for upload in finished.iter().filter(|u| !counted.contains(u)) {
        // rclone gives local times, which start with the date.
        let Some(day) = upload.0.get(..10) else { continue };
        let day = days.entry(day.into()).or_default();
        day.files += 1;
        day.bytes += upload.1;
    }
    while days.len() > DAYS_KEPT {
        days.pop_first();
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Status {
    #[default]
    Stopped,
    SigningIn,
    Starting,
    /// rclone runs, its file system answers and the drive letter is there.
    Mounted,
    Retrying,
    Stopping,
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

impl Storage {
    fn from(about: &Value) -> Option<Storage> {
        // Nothing is free, rather than less, when the account is over its limit.
        let size = |name: &str| about[name].as_i64().map(|size| size.max(0) as u64);
        Some(Storage {
            drive: size("used")?,
            other: size("other").unwrap_or(0),
            free: size("free").zip(size("total")),
        })
    }
}

#[derive(Clone, Default)]
pub struct State {
    pub status: Status,
    /// What went wrong last, or what the user should know.
    pub message: Option<String>,
    pub signed_in: bool,
    /// Part of the email address, once Google told it.
    pub account: Option<String>,
    /// Google refused the saved sign-in.
    pub sign_in_expired: bool,
    /// The page that turns on the Drive API, when the user's Google project has it off.
    pub enable_drive: Option<String>,
    /// The last time Google was asked: `Some(true)` if it answered.
    pub online: Option<bool>,
    pub storage: Option<Storage>,
    /// The upload queue while mounted.
    pub uploads: Vec<Upload>,
    pub uploaded: Days,
    /// Files left to upload by a mount that has ended.
    pub not_uploaded: usize,
    pub log: VecDeque<String>,
    /// The mount is down and the app may exit.
    pub finished: bool,
}

pub enum Command {
    Mount,
    Unmount,
    /// With `None`, as the client of the present sign-in.
    SignIn(Option<Client>),
    CancelSignIn,
    SignOut,
    Configure(Settings),
    /// Whether a window shows the state, which is then kept up to date.
    Watch(bool),
    Quit,
}

enum Event {
    Command(Command),
    Exited(u64),
    Account(u64, Result<Value, String>),
    SignedIn(u64, Result<Value, String>),
}

/// What other threads use to reach the supervisor.
#[derive(Clone)]
pub struct Handle {
    events: Sender<Event>,
    shared: Arc<Shared>,
}

struct Shared {
    state: Mutex<State>,
    log_file: Mutex<Option<fs::File>>,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn log(&self, line: &str) {
        let line = format!("{}  {line}", win::clock());
        if let Some(file) = self.log_file.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            let _ = writeln!(file, "{line}");
        }
        let mut state = self.state();
        if state.log.len() == LOG_LINES {
            state.log.pop_front();
        }
        state.log.push_back(line);
        drop(state);
        (self.changed)();
    }
}

impl Handle {
    pub fn send(&self, command: Command) {
        let _ = self.events.send(Event::Command(command));
    }

    pub fn state(&self) -> State {
        self.shared.state().clone()
    }

    /// Starts the supervisor. `changed` runs whenever [`Handle::state`] has news.
    pub fn start(paths: Paths, changed: impl Fn() + Send + Sync + 'static) -> Handle {
        let _ = fs::create_dir_all(&paths.dir);
        let log_path = paths.dir.join("app.log");
        // Bounded: the log starts over once it is past 1 MB.
        let fresh = fs::metadata(&log_path).is_ok_and(|m| m.len() > 1_000_000);
        let log_file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .append(!fresh)
            .truncate(fresh)
            .open(log_path)
            .ok();
        let state = State {
            signed_in: paths.signed_in(),
            uploaded: load_days(&paths.dir),
            ..State::default()
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(state),
            log_file: Mutex::new(log_file),
            changed: Box::new(changed),
        });
        let (events, inbox) = channel();
        let handle = Handle { events: events.clone(), shared: shared.clone() };
        let settings = Settings::load(&paths.dir);
        let supervisor = Supervisor {
            paths,
            settings,
            shared,
            events,
            process: None,
            run: 0,
            output: Arc::default(),
            wanted: false,
            quitting: false,
            sign_in: None,
            signing_out: false,
            counted: Vec::new(),
            failures: 0,
            missed: 0,
            watched: false,
            started: Instant::now(),
            next: None,
            account_checked: None,
        };
        std::thread::spawn(move || supervisor.run(&inbox));
        handle
    }
}

struct Supervisor {
    paths: Paths,
    settings: Settings,
    shared: Arc<Shared>,
    events: Sender<Event>,
    process: Option<Rclone>,
    /// Counts the processes started, so that news of an earlier one is told apart.
    run: u64,
    /// The end of what the process logged.
    output: Arc<Mutex<String>>,
    /// Whether the user wants the drive mounted.
    wanted: bool,
    quitting: bool,
    /// A sign-in that waits for the mount to stop.
    sign_in: Option<Client>,
    /// A sign-out waits for the mount to stop.
    signing_out: bool,
    /// The finished uploads that rclone told of last time.
    counted: Vec<(String, u64)>,
    failures: u32,
    /// Checks in a row that a working mount did not pass.
    missed: u32,
    watched: bool,
    started: Instant,
    /// When to act without an event.
    next: Option<Instant>,
    account_checked: Option<Instant>,
}

impl Supervisor {
    fn run(mut self, inbox: &Receiver<Event>) {
        if self.settings.mount_on_start && self.paths.signed_in() {
            self.wanted = true;
            self.mount();
        }
        loop {
            let event = match self.next {
                Some(at) => inbox.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match event {
                Ok(Event::Command(command)) => self.command(command),
                Ok(Event::Exited(run)) if run == self.run => self.exited(),
                Ok(Event::Account(run, answer)) if run == self.run => self.account(answer),
                Ok(Event::SignedIn(run, answer)) if run == self.run => self.signed_in(answer),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    self.next = None;
                    self.due();
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.quitting && self.process.is_none() {
                self.update(|s| s.finished = true);
                return;
            }
        }
    }

    fn status(&self) -> Status {
        self.shared.state().status
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.shared.state());
        (self.shared.changed)();
    }

    fn after(&mut self, delay: Duration) {
        self.next = Some(Instant::now() + delay);
    }

    /// Stops with a problem that trying again would not solve.
    fn give_up(&mut self, message: String) {
        self.shared.log(&message);
        self.wanted = false;
        self.next = None;
        self.update(|s| {
            s.status = Status::Stopped;
            s.message = Some(message);
        });
    }

    fn command(&mut self, command: Command) {
        match command {
            Command::Mount => {
                self.wanted = true;
                self.failures = 0;
                if self.process.is_none() {
                    self.mount();
                }
            }
            Command::Unmount => {
                self.wanted = false;
                self.stop();
            }
            Command::SignIn(client) => {
                match client.map_or_else(|| Client::saved(&self.paths), Ok) {
                    Ok(client) => {
                        self.sign_in = Some(client);
                        self.stop();
                    }
                    Err(message) => self.update(|s| s.message = Some(message)),
                }
            }
            Command::CancelSignIn if self.status() == Status::SigningIn => self.stop(),
            Command::CancelSignIn => {}
            Command::SignOut => self.sign_out(),
            Command::Configure(settings) => {
                if let Err(e) = settings.save(&self.paths.dir) {
                    self.shared.log(&format!("Cannot save the settings: {e}"));
                }
                self.settings = settings;
            }
            Command::Watch(watched) => {
                self.watched = watched;
                if watched && self.status() == Status::Mounted {
                    self.check();
                }
            }
            Command::Quit => {
                self.quitting = true;
                self.wanted = false;
                self.sign_in = None;
                self.stop();
            }
        }
    }

    fn start(&mut self, config: &Path, args: &[String]) -> Result<(), String> {
        self.run += 1;
        let (run, events, shared) = (self.run, self.events.clone(), self.shared.clone());
        self.output = Arc::default();
        let output = self.output.clone();
        let line = move |text: &str| {
            // The sign-in address carries a one-time code; it does not belong in a log.
            if text.is_empty() || text.contains("state=") {
                return;
            }
            let mut output = output.lock().unwrap_or_else(|e| e.into_inner());
            if output.len() > 10_000 {
                output.clear();
            }
            output.push_str(text);
            output.push('\n');
            drop(output);
            shared.log(&format!("[rclone] {}", without_date(text)));
        };
        let exited = move || {
            let _ = events.send(Event::Exited(run));
        };
        self.process = Some(rclone::start(&self.paths, config, args, line, exited)?);
        self.started = Instant::now();
        Ok(())
    }

    fn mount(&mut self) {
        if !self.paths.signed_in() {
            return self.give_up("Sign in to Google first.".into());
        }
        if !winfsp_installed() {
            return self.give_up("WinFsp is not installed. The drive needs it.".into());
        }
        let letter = self.settings.letter;
        if win::drive_exists(letter) {
            return self.retry(format!("Drive {letter}: is already in use."));
        }
        let args = rclone::mount_args(&self.paths, letter, self.settings.cache_gb);
        self.shared.log(&format!("Mounting {letter}:"));
        match self.start(&self.paths.config(), &args) {
            Ok(()) => {
                self.update(|s| {
                    s.status = Status::Starting;
                    s.enable_drive = None;
                });
                self.after(Duration::from_millis(250));
            }
            Err(message) => self.give_up(message),
        }
    }

    fn retry(&mut self, message: String) {
        let delay = backoff(self.failures);
        self.failures += 1;
        self.shared.log(&format!("{message} Trying again in {} s.", delay.as_secs()));
        self.update(|s| {
            s.status = Status::Retrying;
            s.message = Some(message);
        });
        self.after(delay);
    }

    /// Asks rclone to unmount and leave; [`Self::due`] ends it if it does not.
    fn stop(&mut self) {
        let Some(process) = &self.process else {
            return self.stopped();
        };
        if self.status() == Status::Stopping {
            return;
        }
        let remote = process.remote.clone();
        self.count_uploads(&remote);
        let _ = remote.call("core/quit", &json!({}), RC_TIMEOUT);
        self.update(|s| s.status = Status::Stopping);
        self.after(STOP_TIMEOUT);
    }

    /// What to do once no process runs.
    fn stopped(&mut self) {
        self.next = None;
        if std::mem::take(&mut self.signing_out) {
            return self.sign_out();
        }
        if let Some(client) = self.sign_in.take() {
            return self.begin_sign_in(&client);
        }
        if self.wanted {
            return self.mount();
        }
        let waiting = rclone::files_not_uploaded(&self.paths.cache());
        self.update(|s| {
            s.status = Status::Stopped;
            s.online = None;
            s.uploads.clear();
            s.not_uploaded = waiting;
            s.message = (waiting > 0).then(|| {
                format!(
                    "{waiting} file(s) are not uploaded yet. They are safe on this PC and upload \
                     the next time the drive is mounted."
                )
            });
        });
        self.shared.log("Stopped");
    }

    fn exited(&mut self) {
        let before = self.status();
        self.process = None;
        if before == Status::Stopping {
            return self.stopped();
        }
        let output = self.output.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let words = last_words(&output);
        let first = words.lines().next().unwrap_or_default();
        let reason = format!("rclone ended unexpectedly. {first}");
        if before == Status::SigningIn {
            return self.give_up(reason);
        }
        self.update(|s| {
            s.online = None;
            s.uploads.clear();
        });
        if sign_in_refused(words) {
            self.update(|s| s.sign_in_expired = true);
            return self.give_up(SIGN_IN_AGAIN.into());
        }
        if let Some(page) = drive_is_off(words) {
            self.give_up("The Google Drive API is off in your Google project.".into());
            return self.update(|s| s.enable_drive = Some(page));
        }
        self.retry(reason);
    }

    /// A moment set with [`Self::after`] has come.
    fn due(&mut self) {
        match self.status() {
            Status::Retrying => self.mount(),
            Status::Starting | Status::Mounted => self.check(),
            Status::Stopping => {
                self.shared.log("rclone did not stop in time and was ended");
                // Dropping it kills it; what it had not uploaded is in the cache.
                self.process = None;
                self.run += 1;
                self.stopped();
            }
            Status::Stopped | Status::SigningIn => {}
        }
    }

    /// Adds what was uploaded since the last time to the totals of the days.
    fn count_uploads(&mut self, remote: &Remote) {
        let Ok(finished) = rclone::finished_uploads(remote, RC_TIMEOUT) else { return };
        let before = self.shared.state().uploaded.clone();
        let mut uploaded = before.clone();
        add_uploads(&mut uploaded, &finished, &self.counted);
        self.counted = finished;
        if uploaded == before {
            return;
        }
        if let Err(e) = save_days(&self.paths.dir, &uploaded) {
            self.shared.log(&format!("Cannot save the uploads per day: {e}"));
        }
        self.update(|s| s.uploaded = uploaded);
    }

    /// Finds out whether the mount works, and how many files wait for upload.
    fn check(&mut self) {
        let Some(process) = &self.process else { return };
        let remote = process.remote.clone();
        let letter = self.settings.letter;
        // The letter comes last, and asking before that only fills the log.
        let uploads = if win::drive_exists(letter) {
            rclone::uploads(&remote, self.watched, RC_TIMEOUT)
        } else {
            Err(format!("Drive {letter}: is gone."))
        };
        let was_mounted = self.status() == Status::Mounted;
        if let Err(reason) = &uploads {
            if !was_mounted && self.started.elapsed() < READY_TIMEOUT {
                return self.after(Duration::from_millis(250));
            }
            // A busy rclone may miss one answer; ending it then would break transfers.
            self.missed += 1;
            if was_mounted && self.missed < 3 {
                return self.after(Duration::from_secs(5));
            }
            self.process = None;
            self.run += 1;
            return self.retry(if was_mounted {
                format!("The drive does not respond. {reason}")
            } else {
                // Without a network rclone waits for Google instead of ending.
                "The drive did not appear in time. Is this PC online?".into()
            });
        }
        self.missed = 0;
        self.count_uploads(&remote);
        let uploads = uploads.unwrap_or_default();
        let uploading = !uploads.is_empty();
        if !was_mounted || self.shared.state().uploads != uploads {
            self.update(|s| {
                s.status = Status::Mounted;
                s.uploads = uploads;
                s.not_uploaded = 0;
                if !was_mounted {
                    s.message = None;
                }
            });
        }
        if !was_mounted {
            self.failures = 0;
            self.account_checked = None;
            self.shared.log(&format!("{letter}: is mounted"));
        }
        if self.account_checked.is_none_or(|at| at.elapsed() >= ACCOUNT_CHECK_EVERY) {
            self.account_checked = Some(Instant::now());
            let (run, events) = (self.run, self.events.clone());
            let shared = self.shared.state().account.is_none().then(|| self.shared.clone());
            // On its own thread: without a network it takes a while to fail.
            std::thread::spawn(move || {
                let body = json!({ "fs": REMOTE });
                let mut answer = remote.call("operations/about", &body, Duration::from_secs(120));
                if let (Ok(about), Some(shared)) = (&mut answer, shared) {
                    match rclone::account(&remote, Duration::from_secs(60)) {
                        Ok(account) => about["account"] = account.into(),
                        Err(e) => shared.log(&format!("Cannot tell which account it is: {e}")),
                    }
                }
                let _ = events.send(Event::Account(run, answer));
            });
        }
        self.after(Duration::from_secs(match (self.watched, uploading) {
            (true, _) => 1,
            (false, true) => 5,
            (false, false) => 60,
        }));
    }

    fn account(&mut self, answer: Result<Value, String>) {
        match answer {
            Ok(about) => self.update(|s| {
                if s.online == Some(false) {
                    s.message = None;
                }
                s.online = Some(true);
                s.sign_in_expired = false;
                s.storage = Storage::from(&about);
                if let Some(account) = about["account"].as_str() {
                    s.account = Some(account.into());
                }
            }),
            Err(error) => {
                let refused = sign_in_refused(&error);
                self.shared.log(&format!("Google Drive does not answer: {error}"));
                self.update(|s| {
                    s.online = Some(false);
                    s.sign_in_expired = refused;
                    s.message = Some(if refused {
                        SIGN_IN_AGAIN.into()
                    } else {
                        "Google Drive cannot be reached. Changes are kept on this PC and upload \
                         when it is back."
                            .into()
                    });
                });
                // Sooner than usual, to notice that the network is back.
                self.account_checked = Instant::now()
                    .checked_sub(ACCOUNT_CHECK_EVERY - Duration::from_secs(50))
                    .or(self.account_checked);
            }
        }
    }

    fn begin_sign_in(&mut self, client: &Client) {
        // Written beside the old one, which stays in use if this does not succeed.
        let config = self.paths.dir.join("rclone.conf.new");
        let ready = rclone::create_encrypted_config(&self.paths, &config)
            .and_then(|()| self.start(&config, &["rcd".into()]));
        if let Err(message) = ready {
            return self.give_up(message);
        }
        self.update(|s| {
            s.status = Status::SigningIn;
            s.message = None;
            s.enable_drive = None;
        });
        self.shared.log("Waiting for the sign-in in the browser");
        let Some(process) = &self.process else { return };
        let (remote, run, events) = (process.remote.clone(), self.run, self.events.clone());
        let request = rclone::sign_in_request(client);
        std::thread::spawn(move || {
            let up = (0..40).any(|_| {
                std::thread::sleep(Duration::from_millis(250));
                remote.call("rc/noop", &json!({}), RC_TIMEOUT).is_ok()
            });
            let answer = if up {
                remote.call("config/create", &request, Duration::from_secs(900))
            } else {
                Err("rclone did not start in time.".into())
            };
            let _ = events.send(Event::SignedIn(run, answer));
        });
    }

    fn signed_in(&mut self, answer: Result<Value, String>) {
        if self.status() != Status::SigningIn {
            return;
        }
        // It has nothing more to do, and holds no mount.
        self.process = None;
        self.run += 1;
        let new = self.paths.dir.join("rclone.conf.new");
        let saved = answer.and_then(|_| {
            fs::rename(&new, self.paths.config()).map_err(|e| format!("Cannot save it: {e}"))
        });
        match saved {
            Ok(()) => {
                self.shared.log("Signed in");
                self.update(|s| {
                    s.signed_in = true;
                    s.account = None;
                    s.sign_in_expired = false;
                });
                self.wanted = true;
                self.failures = 0;
                self.mount();
            }
            Err(error) => self.give_up(format!("The sign-in did not succeed. {error}")),
        }
    }

    fn sign_out(&mut self) {
        let waiting = rclone::files_not_uploaded(&self.paths.cache());
        if waiting > 0 {
            let message = format!(
                "Not signed out: {waiting} file(s) are not uploaded yet and would be lost. Keep \
                 the drive mounted until they are done."
            );
            if self.process.is_none() {
                return self.give_up(message);
            }
            // The mount goes on, as it is what uploads them.
            return self.update(|s| s.message = Some(message));
        }
        if self.process.is_some() {
            self.signing_out = true;
            return self.stop();
        }
        let mut problems = Vec::new();
        let cache = self.paths.cache();
        if cache.exists() {
            problems.extend(fs::remove_dir_all(cache).err());
        }
        if self.paths.signed_in() {
            problems.extend(fs::remove_file(self.paths.config()).err());
        }
        problems.extend(win::delete_secret(&self.paths.credential).err());
        let signed_in = self.paths.signed_in();
        self.give_up(match problems.first() {
            Some(e) => format!("Signing out left something behind: {e}"),
            None => "Signed out.".into(),
        });
        self.update(|s| {
            s.signed_in = signed_in;
            s.account = None;
            s.sign_in_expired = false;
            s.enable_drive = None;
            s.storage = None;
        });
    }
}

const SIGN_IN_AGAIN: &str =
    "Google no longer accepts the saved sign-in. Sign in again with the same account.";

fn sign_in_refused(error: &str) -> bool {
    ["invalid_grant", "invalid_client", "unauthorized_client", "empty token found"]
        .iter()
        .any(|sign| error.contains(sign))
}

/// The page that turns on the Drive API, if `error` says that it is off.
fn drive_is_off(error: &str) -> Option<String> {
    if !error.contains("accessNotConfigured") && !error.contains("has not been used in project") {
        return None;
    }
    let mut page = "https://console.cloud.google.com/apis/library/drive.googleapis.com".to_string();
    // Only the digits: the rest of the message does not belong in an address to open.
    let project = error.split("project=").nth(1).unwrap_or_default();
    let project: String = project.chars().take_while(char::is_ascii_digit).collect();
    if !project.is_empty() {
        page += &format!("?project={project}");
    }
    Some(page)
}

/// Why rclone ended: its fatal error, which can have several lines, or else its last line other
/// than the refusal of a remote control call, which does not end it.
fn last_words(output: &str) -> &str {
    const FATAL: &str = "CRITICAL: ";
    match output.rfind(FATAL) {
        Some(at) => output[at + FATAL.len()..].trim_end(),
        None => {
            let mut lines = output.trim_end().rsplit('\n');
            without_date(lines.find(|line| !line.contains("ERROR : rc: ")).unwrap_or_default())
        }
    }
}

/// 5 s, 10 s, 20 s… up to 5 minutes.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs((5 << failures.min(6)).min(300))
}

/// rclone's line without its "2026/01/31 12:00:00 " and level, as the log has its own clock.
fn without_date(line: &str) -> &str {
    let rest = line.get(20..).filter(|_| line.as_bytes().get(4) == Some(&b'/'));
    rest.unwrap_or(line).trim_start()
}

pub fn winfsp_installed() -> bool {
    std::env::var_os("ProgramFiles(x86)")
        .is_some_and(|p| Path::new(&p).join(r"WinFsp\bin\winfsp-x64.dll").is_file())
}

#[cfg(test)]
mod tests;
