use super::*;
use crate::fake::{Fake, How};
use crate::http::{Answer, Body, Http};

struct Sandbox {
    fake: Fake,
    paths: Paths,
}

/// In place of the browser.
fn visit(address: &str) {
    let address = address.to_string();
    std::thread::spawn(move || {
        let http = Http::new().unwrap();
        let mut page = http.send("GET", &address, &[], Body::Empty, Answer::RawFollowed).unwrap();
        page.whole(1 << 20).unwrap();
    });
}

impl Sandbox {
    /// Signed in, with nothing mounted until it is asked for.
    fn new(name: &str) -> Sandbox {
        let id = format!("GDrive2Drive-test-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&id);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let fake = Fake::start();
        fake.account().save(&id).unwrap();
        let paths = Paths { dir, credential: id, google: fake.google.clone(), open: visit };
        // Other tests take letters from the other end.
        let letter = ('D'..='L').find(|letter| !win::drive_exists(*letter)).unwrap();
        let settings = Settings { letter, mount_on_start: false, ..Settings::default() };
        settings.save(&paths.dir).unwrap();
        Sandbox { fake, paths }
    }

    fn start(&self) -> Handle {
        Handle::start(self.paths.clone(), || {})
    }

    fn drive(&self) -> PathBuf {
        PathBuf::from(format!("{}:\\", Settings::load(&self.paths.dir).letter))
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = win::delete_secret(&self.paths.credential);
        let _ = fs::remove_dir_all(&self.paths.dir);
    }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn reaches(handle: &Handle, status: Status) {
    let state = || handle.state();
    let start = Instant::now();
    while state().status != status {
        let late = start.elapsed() > Duration::from_secs(60);
        assert!(!late, "{:?}, not {status:?}: {:#?}", state().status, state().log);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn quit(handle: &Handle) {
    handle.send(Command::Quit);
    wait("the end", || handle.state().finished);
}

#[test]
fn settings_from_a_damaged_file_are_the_defaults() {
    let sandbox = Sandbox::new("settings");
    let dir = &sandbox.paths.dir;
    let settings = Settings {
        letter: 'X',
        mount_on_start: false,
        cache_gb: 20,
        auto_update: false,
        dark: Some(true),
    };
    settings.save(dir).unwrap();
    assert_eq!(Settings::load(dir), settings);
    // As versions before the themes wrote it.
    fs::write(dir.join("settings.json"), r#"{"letter":"X"}"#).unwrap();
    assert_eq!(Settings::load(dir), Settings { letter: 'X', ..Settings::default() });
    for bad in ["{", r#"{"letter":"&"}"#, r#"{"cache_gb":0}"#] {
        fs::write(dir.join("settings.json"), bad).unwrap();
        assert_eq!(Settings::load(dir), Settings::default());
    }
}

#[test]
fn waiting_grows_up_to_five_minutes() {
    assert_eq!(backoff(0).as_secs(), 5);
    assert_eq!(backoff(2).as_secs(), 20);
    assert_eq!(backoff(u32::MAX).as_secs(), 300);
}

#[test]
fn uploads_are_kept_by_day() {
    let sandbox = Sandbox::new("uploaded");
    let mut days = Days::new();
    for (day, bytes) in [("2026-12-19", 1), ("2026-12-20", 2), ("2026-12-20", 2)] {
        add_upload(&mut days, day.into(), bytes);
    }
    assert_eq!(days["2026-12-19"], Uploaded { files: 1, bytes: 1 });
    assert_eq!(days["2026-12-20"], Uploaded { files: 2, bytes: 4 });
    save_days(&sandbox.paths.dir, &days).unwrap();
    assert_eq!(load_days(&sandbox.paths.dir), days);
    for i in 0..DAYS_KEPT {
        add_upload(&mut days, format!("3000-{i:05}"), 1);
    }
    assert!(days.len() <= DAYS_KEPT && !days.contains_key("2026-12-20"));
}

#[test]
fn signing_out_keeps_files_that_are_not_uploaded() {
    let sandbox = Sandbox::new("sign-out");
    let cache = sandbox.paths.cache();
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("a.json"), "{}").unwrap();
    fs::write(cache.join("a.data"), "x").unwrap();
    let handle = sandbox.start();
    handle.send(Command::SignOut);
    wait("the refusal", || handle.state().message.is_some());
    assert!(handle.state().signed_in && cache.join("a.data").exists());
    assert!(sandbox.paths.signed_in());

    fs::remove_file(cache.join("a.json")).unwrap();
    handle.send(Command::SignOut);
    wait("signing out", || !handle.state().signed_in);
    assert!(!cache.exists(), "{:?}", handle.state().log);
    assert_eq!(win::read_secret(&sandbox.paths.credential).unwrap(), None);
    quit(&handle);
}

#[test]
fn a_sign_in_that_fails_or_is_cancelled_keeps_the_old_one() {
    let sandbox = Sandbox::new("sign-in-fails");
    sandbox.fake.state().refuse_sign_in = Some("access_denied".into());
    let handle = sandbox.start();
    handle.send(Command::SignIn(None));
    wait("the failure", || handle.state().message.is_some_and(|m| m.contains("not allowed")));
    assert_eq!(handle.state().status, Status::Stopped);
    assert!(sandbox.paths.signed_in());
    quit(&handle);

    let paths = Paths { open: |_| {}, ..sandbox.paths.clone() };
    let handle = Handle::start(paths, || {});
    handle.send(Command::SignIn(None));
    reaches(&handle, Status::SigningIn);
    handle.send(Command::CancelSignIn);
    reaches(&handle, Status::Stopped);
    assert!(sandbox.paths.signed_in());
    handle.send(Command::SignIn(None));
    reaches(&handle, Status::SigningIn);
    quit(&handle);
}

#[test]
fn a_sign_in_that_windows_cannot_read_is_not_taken_for_none() {
    let sandbox = Sandbox::new("unreadable");
    // Windows refuses an entry without a name.
    let paths = Paths { credential: String::new(), ..sandbox.paths.clone() };
    let handle = Handle::start(paths, || {});
    handle.send(Command::Mount);
    reaches(&handle, Status::Retrying);
    assert!(handle.state().signed_in);
    assert!(handle.state().message.unwrap().contains("Credential Manager"));
    quit(&handle);
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn the_drive_comes_goes_and_recovers() {
    let sandbox = Sandbox::new("mount");
    let drive = sandbox.drive();
    let cache = sandbox.paths.cache();
    sandbox.fake.state().offline = true;
    let handle = sandbox.start();
    handle.send(Command::Watch(true));
    handle.send(Command::Mount);
    // Without a network it says so, and goes on trying.
    reaches(&handle, Status::Retrying);
    assert!(handle.state().message.unwrap().contains("cannot be reached"));
    assert!(!drive.exists());
    sandbox.fake.state().offline = false;
    reaches(&handle, Status::Mounted);
    wait("the account", || handle.state().account.as_deref() == Some("som•••@example.com"));
    wait("the storage", || handle.state().storage.is_some());
    assert_eq!(handle.state().online, Some(true));

    let uploaded = || {
        let days = handle.state().uploaded;
        days.values().fold((0, 0), |sum, day| (sum.0 + day.files, sum.1 + day.bytes))
    };
    fs::write(drive.join("a.txt"), "hello").unwrap();
    wait("the queue", || handle.state().uploads.iter().any(|upload| upload.name == "a.txt"));
    wait("the upload", || uploaded() == (1, 5));
    wait("the empty queue", || handle.state().uploads.is_empty());

    // A full account is told, and the message goes when there is room.
    sandbox.fake.state().quota = 6;
    fs::write(drive.join("b.txt"), "hello again").unwrap();
    let says = |what: &str| handle.state().message.is_some_and(|message| message.contains(what));
    wait("the problem", || says("no space left"));
    sandbox.fake.state().quota = 1 << 30;
    wait("the second upload", || uploaded() == (2, 16));
    wait("no message", || handle.state().message.is_none());

    // Offline in the middle of work, with a file that waits, also over an unmount.
    sandbox.fake.state().offline = true;
    fs::write(drive.join("late.txt"), "late").unwrap();
    wait("the bad news", || handle.state().online == Some(false) && says("cannot be reached"));
    assert_eq!(fs::read(drive.join("late.txt")).unwrap(), b"late");
    handle.send(Command::SignOut);
    wait("the refusal", || says("Not signed out"));
    assert!(drive.exists());
    handle.send(Command::Unmount);
    reaches(&handle, Status::Stopped);
    assert!(!drive.exists());
    assert_eq!((handle.state().not_uploaded, vfs::not_uploaded(&cache)), (1, 1));
    assert!(says("1 file(s) are not uploaded yet"));
    sandbox.fake.state().offline = false;
    handle.send(Command::Mount);
    reaches(&handle, Status::Mounted);
    wait("the late upload", || uploaded() == (3, 20));
    assert_eq!(sandbox.fake.tree()["/late.txt"].as_deref(), Some(&b"late"[..]));

    // Signing in again while mounted.
    handle.send(Command::SignIn(None));
    wait("the new sign-in", || handle.state().log.iter().any(|line| line.ends_with("Signed in")));
    reaches(&handle, Status::Mounted);
    handle.send(Command::SignOut);
    wait("signing out", || !handle.state().signed_in);
    assert!(handle.state().status == Status::Stopped && !drive.exists());
    assert!(!cache.exists(), "{:?}", handle.state().log);
    assert_eq!(win::read_secret(&sandbox.paths.credential).unwrap(), None);
    assert_eq!(sandbox.fake.tree().len(), 3, "what is on Drive stays there");
    handle.send(Command::Mount);
    wait("the hint", || says("Sign in to Google first"));
    quit(&handle);
    assert_eq!(load_days(&sandbox.paths.dir).values().map(|day| day.files).sum::<u64>(), 3);
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn what_google_refuses_is_told_and_not_tried_again() {
    let sandbox = Sandbox::new("refused");
    // Not the letter that the other test may have.
    let letter = ('D'..='L').rev().find(|letter| !win::drive_exists(*letter)).unwrap();
    let settings = Settings { letter, mount_on_start: true, ..Settings::default() };
    settings.save(&sandbox.paths.dir).unwrap();
    sandbox.fake.state().refuse_token = Some("invalid_grant");
    let handle = sandbox.start();
    wait("the refusal", || handle.state().sign_in_expired);
    reaches(&handle, Status::Stopped);
    assert_eq!(handle.state().message.as_deref(), Some(SIGN_IN_AGAIN));

    sandbox.fake.state().refuse_token = None;
    sandbox.fake.fail("GET /drive", 1, How::Refuse(403, "accessNotConfigured"));
    handle.send(Command::Mount);
    wait("the page", || handle.state().enable_drive.is_some());
    reaches(&handle, Status::Stopped);
    let page = handle.state().enable_drive.unwrap();
    assert!(page.starts_with("https://console.cloud.google.com/") && page.ends_with("=123"), "{page}");

    // Refused while it is mounted: the drive stays, for what is in the cache.
    handle.send(Command::Mount);
    reaches(&handle, Status::Mounted);
    wait("the good news", || handle.state().online == Some(true));
    sandbox.fake.fail("GET /drive/v3/changes", 2, How::Refuse(401, "authError"));
    sandbox.fake.state().refuse_token = Some("invalid_grant");
    wait("the refusal", || handle.state().sign_in_expired);
    assert_eq!(handle.state().status, Status::Mounted);
    quit(&handle);
}

/// The whole way through the real browser, with a stand-in for Google on this PC.
#[test]
#[ignore = "opens a page in the browser"]
fn signing_in_works_with_the_browser_of_this_pc() {
    let sandbox = Sandbox::new("browser");
    win::delete_secret(&sandbox.paths.credential).unwrap();
    let handle = Handle::start(Paths { open: win::open, ..sandbox.paths.clone() }, || {});
    handle.send(Command::SignIn(Some(sandbox.fake.account().client)));
    wait("the sign-in", || sandbox.paths.signed_in());
    assert_eq!(Account::saved(&sandbox.paths.credential).unwrap().refresh_token, "refresh");
    quit(&handle);
}
