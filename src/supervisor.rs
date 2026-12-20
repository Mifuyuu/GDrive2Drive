//! Keeps the mount as the user wants it: one thread decides, and reports the real state. What may
//! take long runs on threads of its own, which tell how it ended.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::drive::{Drive, Error, Storage};
use crate::sign_in::{Account, Client, Google, sign_in};
use crate::vfs::{self, News, Upload, Vfs};
use crate::win;
use crate::winfsp::{self, Mount};

const STOP_TIMEOUT: Duration = Duration::from_secs(20);
/// Programs often write a file in several goes.
const UPLOAD_DELAY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 5 });
/// How often Google is asked what changed elsewhere.
const POLL_EVERY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// Disk space that the cache leaves to others.
const SPARE: u64 = 1 << 30;
const LOG_LINES: usize = 200;

/// What the app uses on this PC and elsewhere. Tests have their own.
#[derive(Clone)]
pub struct Paths {
    pub dir: PathBuf,
    /// The Credential Manager entry that holds the sign-in.
    pub credential: String,
    pub google: Google,
    /// Shows a page in the browser.
    pub open: fn(&str),
}

impl Paths {
    pub fn cache(&self) -> PathBuf {
        self.dir.join("cache")
    }

    pub fn signed_in(&self) -> bool {
        // If Windows cannot tell, as may be right after a login, it counts as there.
        !matches!(win::read_secret(&self.credential), Ok(None))
    }
}

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub letter: char,
    pub mount_on_start: bool,
    pub cache_gb: u32,
    pub auto_update: bool,
    /// `None` follows Windows.
    pub dark: Option<bool>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings { letter: 'G', mount_on_start: true, cache_gb: 5, auto_update: true, dark: None }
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

fn add_upload(days: &mut Days, day: String, bytes: u64) {
    let day = days.entry(day).or_default();
    day.files += 1;
    day.bytes += bytes;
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
    /// Windows can list the drive.
    Mounted,
    Retrying,
    Stopping,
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
    Mounted(u64, Result<Mount, Error>),
    Unmounted(u64),
    SignedIn(u64, Result<Account, String>),
    News(u64, News),
}

/// What there is at the moment.
enum Now {
    Nothing,
    /// A thread mounts or signs in, until it is done or this is set.
    Working(Arc<AtomicBool>),
    Mounted(Mount),
    /// A thread is ending one of the two.
    Ending,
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
            now: Now::Nothing,
            run: 0,
            wanted: false,
            quitting: false,
            sign_in: None,
            signing_out: false,
            failures: 0,
            problem: None,
            watched: false,
            next: None,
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
    now: Now,
    /// Counts the threads started, so that news of an earlier one is told apart.
    run: u64,
    /// Whether the user wants the drive mounted.
    wanted: bool,
    quitting: bool,
    /// A sign-in that waits for the mount to stop.
    sign_in: Option<Client>,
    /// A sign-out waits for the mount to stop.
    signing_out: bool,
    failures: u32,
    /// The message about an upload, which goes when no upload fails any more.
    problem: Option<String>,
    watched: bool,
    /// When to act without an event.
    next: Option<Instant>,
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
                Ok(Event::Mounted(run, result)) if run == self.run => self.mounted(result),
                Ok(Event::SignedIn(run, result)) if run == self.run => self.signed_in(result),
                Ok(Event::Unmounted(run)) if run == self.run => {
                    self.now = Now::Nothing;
                    self.stopped();
                }
                // Also from a mount that has ended, as it has arrived.
                Ok(Event::News(_, News::Uploaded(bytes))) => self.uploaded(bytes),
                Ok(Event::News(run, news)) if run == self.run => self.news(news),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    self.next = None;
                    self.due();
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
            if self.quitting && matches!(self.now, Now::Nothing) {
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
                if matches!(self.now, Now::Nothing) {
                    self.mount();
                }
            }
            Command::Unmount => {
                self.wanted = false;
                self.stop();
            }
            Command::SignIn(client) => {
                match client.map_or_else(|| self.saved().map(|account| account.client), Ok) {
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

    fn saved(&self) -> Result<Account, String> {
        Account::saved(&self.paths.credential)
    }

    /// Begins work on another thread. The flag, once set, ends it early.
    fn work(&mut self, status: Status) -> (u64, Sender<Event>, Arc<AtomicBool>) {
        self.run += 1;
        self.next = None;
        let stop = Arc::new(AtomicBool::new(false));
        self.now = Now::Working(stop.clone());
        self.update(|s| {
            s.status = status;
            s.enable_drive = None;
        });
        (self.run, self.events.clone(), stop)
    }

    fn mount(&mut self) {
        match win::read_secret(&self.paths.credential) {
            Ok(Some(_)) => {}
            Ok(None) => return self.give_up("Sign in to Google first.".into()),
            Err(e) => return self.retry(format!("Windows Credential Manager: {e}")),
        }
        if !winfsp::installed() {
            return self.give_up("WinFsp is not installed. The drive needs it.".into());
        }
        let letter = self.settings.letter;
        if win::drive_exists(letter) {
            return self.retry(format!("Drive {letter}: is already in use."));
        }
        let account = match self.saved() {
            Ok(account) => account,
            Err(message) => return self.give_up(message),
        };
        self.shared.log(&format!("Mounting {letter}:"));
        let options = vfs::Options {
            dir: self.paths.cache(),
            limit: u64::from(self.settings.cache_gb) << 30,
            spare: SPARE,
            delay: UPLOAD_DELAY,
            poll: POLL_EVERY,
        };
        let (run, events, stop) = self.work(Status::Starting);
        let (google, shared, sender) =
            (self.paths.google.clone(), self.shared.clone(), self.events.clone());
        let tell = move |news| match news {
            News::Log(line) => shared.log(&line),
            news => drop(sender.send(Event::News(run, news))),
        };
        let start = move || {
            let vfs = Vfs::start(Drive::new(google, account, stop)?, options, tell)?;
            let mount = Mount::new(vfs.clone(), letter).map_err(|message| {
                vfs.join();
                Error::Other(message)
            })?;
            // Through Windows, as any program would: only then it counts as mounted.
            fs::read_dir(format!("{letter}:\\"))
                .map_err(|e| Error::Other(format!("The drive does not open: {e}")))?;
            Ok(mount)
        };
        std::thread::spawn(move || events.send(Event::Mounted(run, start())));
    }

    fn mounted(&mut self, result: Result<Mount, Error>) {
        if matches!(self.now, Now::Ending) {
            return match result {
                Ok(mount) => self.unmount(mount),
                Err(_) => {
                    self.now = Now::Nothing;
                    self.stopped();
                }
            };
        }
        match result {
            Ok(mount) => {
                self.now = Now::Mounted(mount);
                self.failures = 0;
                self.shared.log(&format!("{}: is mounted", self.settings.letter));
                self.update(|s| {
                    s.status = Status::Mounted;
                    s.message = None;
                    s.not_uploaded = 0;
                });
                self.check();
            }
            Err(error) => {
                self.now = Now::Nothing;
                match error {
                    Error::SignIn => {
                        self.update(|s| s.sign_in_expired = true);
                        self.give_up(SIGN_IN_AGAIN.into());
                    }
                    Error::Disabled(page) => {
                        self.give_up(DRIVE_IS_OFF.into());
                        self.update(|s| s.enable_drive = Some(page));
                    }
                    error => self.retry(format!("{}.", error.to_string().trim_end_matches('.'))),
                }
            }
        }
    }

    fn unmount(&mut self, mount: Mount) {
        let (run, events) = (self.run, self.events.clone());
        std::thread::spawn(move || {
            drop(mount);
            events.send(Event::Unmounted(run))
        });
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

    /// Ends the mount, or what is under way; [`Self::stopped`] goes on from there.
    fn stop(&mut self) {
        match std::mem::replace(&mut self.now, Now::Ending) {
            Now::Nothing => {
                self.now = Now::Nothing;
                return self.stopped();
            }
            Now::Ending => return,
            Now::Working(stop) => stop.store(true, Ordering::Relaxed),
            Now::Mounted(mount) => self.unmount(mount),
        }
        self.update(|s| s.status = Status::Stopping);
        self.after(STOP_TIMEOUT);
    }

    /// What to do once nothing runs.
    fn stopped(&mut self) {
        self.next = None;
        if std::mem::take(&mut self.signing_out) {
            return self.sign_out();
        }
        if let Some(client) = self.sign_in.take() {
            return self.begin_sign_in(client);
        }
        if self.wanted {
            return self.mount();
        }
        let waiting = vfs::not_uploaded(&self.paths.cache());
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

    /// A moment set with [`Self::after`] has come.
    fn due(&mut self) {
        match self.status() {
            Status::Retrying => self.mount(),
            Status::Mounted => self.check(),
            Status::Stopping => {
                self.shared.log("The drive did not stop in time");
                // What it had not uploaded is in the cache.
                self.now = Now::Nothing;
                self.run += 1;
                self.stopped();
            }
            Status::Stopped | Status::SigningIn | Status::Starting => {}
        }
    }

    /// Adds a file to the total of today.
    fn uploaded(&mut self, bytes: u64) {
        let mut uploaded = self.shared.state().uploaded.clone();
        add_upload(&mut uploaded, win::date(0).0, bytes);
        if let Err(e) = save_days(&self.paths.dir, &uploaded) {
            self.shared.log(&format!("Cannot save the uploads per day: {e}"));
        }
        self.update(|s| s.uploaded = uploaded);
    }

    /// Finds out whether the drive is still there, and which files wait for upload.
    fn check(&mut self) {
        let Now::Mounted(mount) = &self.now else { return };
        let letter = self.settings.letter;
        if !win::drive_exists(letter) {
            self.shared.log(&format!("Drive {letter}: is gone. Mounting it again."));
            return self.stop();
        }
        let uploads = mount.vfs().uploads();
        let solved = uploads.iter().all(|upload| upload.failed == 0);
        let solved = if solved { self.problem.take() } else { None };
        if solved.is_some() || self.shared.state().uploads != uploads {
            self.update(|s| {
                s.uploads = uploads;
                if solved.is_some() && s.message == solved {
                    s.message = None;
                }
            });
        }
        // Often enough for a progress bar, while there is one to see.
        self.after(Duration::from_millis(match self.watched {
            true if !self.shared.state().uploads.is_empty() => 250,
            true => 1000,
            false => 60_000,
        }));
    }

    fn news(&mut self, news: News) {
        match news {
            News::Problem(message) => {
                self.problem = Some(message.clone());
                self.update(|s| s.message = Some(message));
            }
            News::Account(storage, account) => self.update(|s| {
                s.storage = Some(storage);
                s.account = Some(account).filter(|account| !account.is_empty());
            }),
            News::Google(Ok(())) if self.shared.state().online == Some(true) => {}
            News::Google(Ok(())) => self.update(|s| {
                if s.online == Some(false) {
                    s.message = None;
                }
                s.online = Some(true);
                s.sign_in_expired = false;
                s.enable_drive = None;
            }),
            News::Google(Err(error)) => {
                self.shared.log(&format!("Google Drive does not answer: {error}"));
                self.update(|s| {
                    s.online = Some(false);
                    s.sign_in_expired = error == Error::SignIn;
                    s.message = Some(match &error {
                        Error::SignIn => SIGN_IN_AGAIN.into(),
                        Error::Disabled(_) => DRIVE_IS_OFF.into(),
                        _ => OFFLINE.into(),
                    });
                    s.enable_drive =
                        if let Error::Disabled(page) = error { Some(page) } else { None };
                });
            }
            News::Log(_) | News::Uploaded(_) => {}
        }
    }

    fn begin_sign_in(&mut self, client: Client) {
        self.update(|s| s.message = None);
        let (run, events, cancel) = self.work(Status::SigningIn);
        self.shared.log("Waiting for the sign-in in the browser");
        let (google, open) = (self.paths.google.clone(), self.paths.open);
        std::thread::spawn(move || {
            events.send(Event::SignedIn(run, sign_in(&google, &client, &open, &cancel)))
        });
    }

    fn signed_in(&mut self, result: Result<Account, String>) {
        let cancelled = matches!(self.now, Now::Ending);
        self.now = Now::Nothing;
        if cancelled {
            return self.stopped();
        }
        match result.and_then(|account| account.save(&self.paths.credential)) {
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
        let waiting = vfs::not_uploaded(&self.paths.cache());
        if waiting > 0 {
            let message = format!(
                "Not signed out: {waiting} file(s) are not uploaded yet and would be lost. Keep \
                 the drive mounted until they are done."
            );
            if matches!(self.now, Now::Nothing) {
                return self.give_up(message);
            }
            // The mount goes on, as it is what uploads them.
            return self.update(|s| s.message = Some(message));
        }
        if !matches!(self.now, Now::Nothing) {
            self.signing_out = true;
            return self.stop();
        }
        let mut problems = Vec::new();
        let cache = self.paths.cache();
        if cache.exists() {
            problems.extend(fs::remove_dir_all(cache).err());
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

const DRIVE_IS_OFF: &str = "The Google Drive API is off in your Google project.";
const OFFLINE: &str = "Google Drive cannot be reached. Changes are kept on this PC and upload when \
                       it is back.";

/// 5 s, 10 s, 20 s… up to 5 minutes.
fn backoff(failures: u32) -> Duration {
    Duration::from_secs((5 << failures.min(6)).min(300))
}

#[cfg(test)]
mod tests;
