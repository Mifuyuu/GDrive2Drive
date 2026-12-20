use std::path::PathBuf;

use super::*;
use crate::rclone::{create_encrypted_config, start};

struct Sandbox(Paths);

impl Sandbox {
    fn new(name: &str) -> Sandbox {
        let id = format!("GDrive2Drive-test-{name}-{}", std::process::id());
        let dir = std::env::temp_dir().join(&id);
        fs::create_dir_all(&dir).unwrap();
        let rclone = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"vendor\rclone.exe");
        assert!(rclone.exists(), "run scripts\\build-rclone.ps1 first");
        Sandbox(Paths { dir, rclone, credential: id })
    }

    /// Writes a config through rclone's remote control, as signing in does.
    fn configure(&self, request: &Value) -> String {
        let config = self.0.config();
        create_encrypted_config(&self.0, &config).unwrap();
        let rcd = start(&self.0, &config, &["rcd".into()], |_| {}, || {}).unwrap();
        wait("rclone's remote control", || {
            rcd.remote.call("rc/noop", &json!({}), RC_TIMEOUT).is_ok()
        });
        rcd.remote.call("config/create", request, Duration::from_secs(60)).unwrap();
        fs::read_to_string(config).unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = win::delete_secret(&self.0.credential);
        let _ = fs::remove_dir_all(&self.0.dir);
    }
}

fn client(secret: &str) -> Client {
    Client { id: "id.apps.googleusercontent.com".into(), secret: secret.into() }
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(60), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn settings_from_a_damaged_file_are_the_defaults() {
    let sandbox = Sandbox::new("settings");
    let dir = &sandbox.0.dir;
    let settings = Settings { letter: 'X', mount_on_start: false, cache_gb: 20 };
    settings.save(dir).unwrap();
    assert_eq!(Settings::load(dir), settings);
    for bad in ["{", r#"{"letter":"&"}"#, r#"{"cache_gb":0}"#] {
        fs::write(dir.join("settings.json"), bad).unwrap();
        assert_eq!(Settings::load(dir), Settings::default());
    }
}

#[test]
fn small_rules() {
    assert_eq!(backoff(0).as_secs(), 5);
    assert_eq!(backoff(2).as_secs(), 20);
    assert_eq!(backoff(u32::MAX).as_secs(), 300);
    assert_eq!(without_date("2026/12/20 13:41:18 NOTICE: hello"), "NOTICE: hello");
    assert_eq!(without_date("hello"), "hello");
    assert!(sign_in_refused(r#"oauth2: "invalid_grant" "Token has been expired""#));
    assert!(!sign_in_refused("dial tcp: lookup www.googleapis.com: no such host"));
}

#[test]
fn an_upload_counts_once_and_on_its_day() {
    let sandbox = Sandbox::new("uploaded");
    let at = |time: &str, size| (format!("{time} a"), size);
    let first = [at("2026-12-19T23:59:59", 1), at("2026-12-20T00:00:01", 2)];
    let mut days = Days::new();
    add_uploads(&mut days, &first, &[]);
    add_uploads(&mut days, &[first[1].clone(), at("2026-12-20T00:00:02", 2)], &first);
    assert_eq!(days["2026-12-19"], Uploaded { files: 1, bytes: 1 });
    assert_eq!(days["2026-12-20"], Uploaded { files: 2, bytes: 4 });
    save_days(&sandbox.0.dir, &days).unwrap();
    assert_eq!(load_days(&sandbox.0.dir), days);

    let many: Vec<_> = (0..DAYS_KEPT).map(|i| at(&format!("3000-{i:05}"), 1)).collect();
    add_uploads(&mut days, &many, &[]);
    assert!(days.len() <= DAYS_KEPT && !days.contains_key("2026-12-19"));
}

#[test]
fn storage_counts_what_other_google_services_use() {
    let about = json!({ "used": 5, "trashed": 1, "other": 8, "free": 2, "total": 15 });
    let storage = Storage { drive: 5, other: 8, free: Some((2, 15)) };
    assert_eq!(Storage::from(&about), Some(storage));
    let over = Storage::from(&json!({ "used": 5, "other": 12, "free": -2, "total": 15 }));
    assert_eq!(over.unwrap().free, Some((0, 15)));
    let unlimited = Storage::from(&json!({ "used": 5, "other": 8 }));
    assert_eq!(unlimited.unwrap().free, None);
}

#[test]
fn a_fatal_error_is_told_from_what_came_before() {
    let output = "2026/12/20 13:41:18 ERROR : invalid_grant\n2026/12/20 13:41:19 NOTICE: bye\n";
    assert_eq!(last_words(output), "NOTICE: bye");
    let call = "2026/12/20 13:41:20 ERROR : rc: \"operations/about\": error: invalid_grant\n";
    assert_eq!(last_words(&format!("{output}{call}")), "NOTICE: bye");
    let off = "2026/12/20 13:41:18 NOTICE: hello\n2026/12/20 13:41:19 CRITICAL: Failed to create \
               file system for \"gdrive:\": couldn't find root directory ID: googleapi: Error 403: \
               Google Drive API has not been used in project 123456 before or it is disabled. \
               Enable it by visiting https://console.developers.google.com/apis/api/\
               drive.googleapis.com/overview?project=123456 then retry.\nDetails:\n[\n]\n\
               , accessNotConfigured\n";
    let words = last_words(off);
    assert!(words.starts_with("Failed to create") && words.ends_with("accessNotConfigured"));
    assert!(drive_is_off(words).unwrap().ends_with("/drive.googleapis.com?project=123456"));
    assert_eq!(drive_is_off("no such host"), None);
}

#[test]
fn the_config_is_never_written_in_plain_text() {
    let sandbox = Sandbox::new("encrypted");
    let text = sandbox.configure(&json!({
        "name": "gdrive", "type": "alias", "parameters": { "remote": "C:/marker" },
    }));
    assert!(text.contains("RCLONE_ENCRYPT_V0:") && !text.contains("marker"), "{text}");
}

#[test]
fn rclone_dies_with_its_handle_and_refuses_strangers() {
    let sandbox = Sandbox::new("job");
    let config = sandbox.0.config();
    create_encrypted_config(&sandbox.0, &config).unwrap();
    let (sender, exited) = channel();
    let args = ["rcd".to_string()];
    let rcd = start(&sandbox.0, &config, &args, |_| {}, move || sender.send(()).unwrap()).unwrap();
    wait("rclone", || rcd.remote.call("config/listremotes", &json!({}), RC_TIMEOUT).is_ok());
    let stranger = rcd.remote.with_password("wrong");
    assert!(stranger.call("config/listremotes", &json!({}), RC_TIMEOUT).is_err());
    // Nobody is signed in, but this shows that rclone was built with the call.
    let refused = rclone::account(&rcd.remote, RC_TIMEOUT).unwrap_err();
    assert!(refused.contains("token"), "{refused}");
    assert!(exited.try_recv().is_err(), "it should still run");
    drop(rcd);
    exited.recv_timeout(Duration::from_secs(10)).expect("it should be gone");
}

#[test]
fn signing_out_keeps_files_that_are_not_uploaded() {
    let sandbox = Sandbox::new("sign-out");
    Settings { mount_on_start: false, ..Settings::default() }.save(&sandbox.0.dir).unwrap();
    fs::write(sandbox.0.config(), "x").unwrap();
    let meta = sandbox.0.cache().join(r"vfsMeta\gdrive");
    fs::create_dir_all(&meta).unwrap();
    fs::write(meta.join("a"), r#"{"Dirty":true}"#).unwrap();
    let handle = Handle::start(sandbox.0.clone(), || {});
    handle.send(Command::SignOut);
    wait("the refusal", || handle.state().message.is_some());
    assert!(handle.state().signed_in && meta.join("a").exists());

    fs::write(meta.join("a"), r#"{"Dirty":false}"#).unwrap();
    handle.send(Command::SignOut);
    wait("signing out", || !handle.state().signed_in);
    assert!(!sandbox.0.cache().exists() && !sandbox.0.signed_in());
}

/// Mounts a local folder in place of Google Drive: everything but Google is real.
#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn the_mount_works_and_recovers() {
    assert!(winfsp_installed(), "WinFsp is not installed");
    let sandbox = Sandbox::new("mount");
    let stored = sandbox.0.dir.join("stored");
    fs::create_dir_all(&stored).unwrap();
    sandbox.configure(&json!({
        "name": "gdrive", "type": "alias", "parameters": { "remote": stored },
    }));
    let letter = ('M'..='Z').find(|l| !win::drive_exists(*l)).unwrap();
    Settings { letter, mount_on_start: true, cache_gb: 1 }.save(&sandbox.0.dir).unwrap();
    let handle = Handle::start(sandbox.0.clone(), || {});
    let status = |wanted: Status| wait(&format!("{wanted:?}"), || handle.state().status == wanted);
    status(Status::Mounted);
    handle.send(Command::Watch(true));
    wait("the account check", || handle.state().online == Some(true));

    let drive = PathBuf::from(format!("{letter}:\\"));
    let big: Vec<u8> = (0..20_000_000u32).map(|i| (i % 251) as u8).collect();
    fs::create_dir(drive.join("folder")).unwrap();
    fs::write(drive.join(r"folder\big.bin"), &big).unwrap();
    assert!(fs::read(drive.join(r"folder\big.bin")).unwrap() == big);
    fs::rename(drive.join(r"folder\big.bin"), drive.join("moved.bin")).unwrap();
    fs::remove_dir(drive.join("folder")).unwrap();
    wait("the upload", || fs::read(stored.join("moved.bin")).is_ok_and(|b| b == big));
    fs::remove_file(drive.join("moved.bin")).unwrap();
    wait("the deletion", || !stored.join("moved.bin").exists());
    let uploaded = || {
        let days = handle.state().uploaded;
        days.values().fold((0, 0), |sum, day| (sum.0 + day.files, sum.1 + day.bytes))
    };
    wait("the count", || uploaded() == (1, 20_000_000));

    // Written right before a kill: the next mount uploads it.
    fs::write(drive.join("late.txt"), "late").unwrap();
    let ours = sandbox.0.dir.display().to_string();
    let kill = format!(
        "Get-CimInstance Win32_Process -Filter \"Name='rclone.exe'\" | \
         Where-Object {{ $_.CommandLine -like '*{ours}*' }} | \
         ForEach-Object {{ Stop-Process -Force -Id $_.ProcessId }}"
    );
    let mut killer = std::process::Command::new("powershell");
    assert!(killer.args(["-NoProfile", "-Command", &kill]).status().unwrap().success());
    status(Status::Retrying);
    status(Status::Mounted);
    wait("the late upload", || fs::read(stored.join("late.txt")).is_ok_and(|b| b == b"late"));

    handle.send(Command::Unmount);
    status(Status::Stopped);
    assert!(!win::drive_exists(letter));
    assert_eq!(uploaded(), (2, 20_000_004));

    // Signing out of a mounted drive: refused while a file waits, or else it unmounts first.
    handle.send(Command::Mount);
    status(Status::Mounted);
    wait("the cache", || rclone::files_not_uploaded(&sandbox.0.cache()) == 0);
    let waiting = sandbox.0.cache().join(r"vfsMeta\waiting");
    fs::write(&waiting, r#"{"Dirty":true}"#).unwrap();
    handle.send(Command::SignOut);
    let refused = |m: String| m.starts_with("Not signed out");
    wait("the refusal", || handle.state().message.is_some_and(refused));
    assert!(handle.state().status == Status::Mounted && win::drive_exists(letter));
    fs::remove_file(&waiting).unwrap();
    handle.send(Command::SignOut);
    wait("signing out", || !handle.state().signed_in);
    assert!(handle.state().status == Status::Stopped && !win::drive_exists(letter));
    assert!(!sandbox.0.cache().exists() && !sandbox.0.signed_in());
    assert_eq!(fs::read(stored.join("late.txt")).unwrap(), b"late");
    handle.send(Command::Quit);
    wait("the end", || handle.state().finished);
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn uploads_wait_in_a_queue() {
    let sandbox = Sandbox::new("queue");
    let stored = sandbox.0.dir.join("stored");
    fs::create_dir_all(&stored).unwrap();
    sandbox.configure(&json!({
        "name": "gdrive", "type": "alias", "parameters": { "remote": stored },
    }));
    let letter = ('D'..='H').find(|l| !win::drive_exists(*l)).unwrap();
    let mut args = rclone::mount_args(&sandbox.0, letter, 1);
    args.push("--bwlimit=4M".into());
    let mount = start(&sandbox.0, &sandbox.0.config(), &args, |_| {}, || {}).unwrap();
    wait("the drive", || win::drive_exists(letter));
    for i in 0..5 {
        fs::write(format!("{letter}:\\{i}.bin"), vec![i; 4_000_000]).unwrap();
    }
    let (mut together, mut waited, mut progress) = (0, 0, false);
    wait("the uploads", || {
        let uploads = rclone::uploads(&mount.remote, true, RC_TIMEOUT).unwrap();
        let active = uploads.iter().filter(|u| u.uploading).count();
        together = together.max(active);
        waited = waited.max(uploads.len() - active);
        progress |= uploads.iter().any(|u| u.done.is_some_and(|d| d > 0.0 && d < 1.0));
        uploads.is_empty() && fs::read_dir(&stored).unwrap().count() == 5
    });
    assert_eq!(together, 2, "uploads at once");
    assert!(waited >= 3 && progress, "waited {waited}, progress {progress}");
    for i in 0..5 {
        assert!(fs::read(stored.join(format!("{i}.bin"))).unwrap() == vec![i; 4_000_000]);
    }
}

#[test]
#[ignore = "needs WinFsp"]
fn a_refused_sign_in_is_not_tried_again() {
    use std::io::Read;
    let google = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let token_url = format!("http://{}/token", google.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in google.incoming() {
            let mut stream = stream.unwrap();
            let _ = stream.read(&mut [0; 8192]);
            let _ = stream.write_all(
                b"HTTP/1.0 400 Bad Request\r\nContent-Type: application/json\r\n\r\n\
                  {\"error\":\"invalid_grant\"}",
            );
        }
    });
    let sandbox = Sandbox::new("refused");
    let mut request = rclone::sign_in_request(&client("s"));
    request["parameters"]["token_url"] = json!(token_url);
    request["parameters"]["config_refresh_token"] = json!("false");
    request["parameters"]["token"] = json!(
        r#"{"access_token":"a","token_type":"Bearer","refresh_token":"b","expiry":"2020-01-01T00:00:00Z"}"#
    );
    sandbox.configure(&request);
    let letter = ('D'..='L').rev().find(|l| !win::drive_exists(*l)).unwrap();
    Settings { letter, ..Settings::default() }.save(&sandbox.0.dir).unwrap();
    let handle = Handle::start(sandbox.0.clone(), || {});
    wait("the refusal", || handle.state().sign_in_expired);
    wait("the stop", || handle.state().status == Status::Stopped);
    assert_eq!(handle.state().message.as_deref(), Some(SIGN_IN_AGAIN));
}

/// Signs in against a stand-in for Google on loopback, and finds the token only encrypted.
#[test]
#[ignore = "opens a page in the browser"]
fn signing_in_stores_the_token_encrypted() {
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};
    let google = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", google.local_addr().unwrap());
    let (pages, page) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in google.incoming() {
            let mut stream = stream.unwrap();
            let mut buffer = [0; 8192];
            let n = stream.read(&mut buffer).unwrap();
            let request = String::from_utf8_lossy(&buffer[..n]).into_owned();
            let answer = if let Some(query) = request.strip_prefix("GET /auth?") {
                let state = query.split(['&', ' ']).find(|p| p.starts_with("state=")).unwrap();
                // In place of the browser, to see the page that rclone answers with.
                let mut back = TcpStream::connect("127.0.0.1:53682").unwrap();
                write!(back, "GET /?code=c&{state} HTTP/1.0\r\n\r\n").unwrap();
                let mut answer = String::new();
                back.read_to_string(&mut answer).unwrap();
                pages.send(answer.clone()).unwrap();
                answer
            } else {
                let token = json!({
                    "access_token": "plain-a", "refresh_token": "plain-r",
                    "token_type": "Bearer", "expires_in": 3600,
                });
                format!("HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{token}")
            };
            let _ = stream.write_all(answer.as_bytes());
        }
    });
    let sandbox = Sandbox::new("sign-in");
    let mut request = rclone::sign_in_request(&client("plain-s"));
    request["parameters"]["auth_url"] = json!(format!("{base}/auth"));
    request["parameters"]["token_url"] = json!(format!("{base}/token"));
    let text = sandbox.configure(&request);
    let page = page.recv().unwrap();
    assert!(page.contains("text/html") && page.contains("You’re signed in"), "{page}");
    assert!(text.contains("RCLONE_ENCRYPT_V0:") && !text.contains("plain"), "{text}");
    let password = win::read_secret(&sandbox.0.credential).unwrap().unwrap();
    let shown = std::process::Command::new(&sandbox.0.rclone)
        .args(["config", "dump", "--config"])
        .arg(sandbox.0.config())
        .env("RCLONE_CONFIG_PASS", password)
        .output()
        .unwrap();
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert_eq!(Client::saved(&sandbox.0).unwrap().secret, "plain-s");
    assert!(shown.contains("plain-r") && shown.contains(r#""scope": "drive""#), "{shown}");
}
