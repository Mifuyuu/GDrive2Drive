use std::cell::{Cell, RefCell};
use std::io::Read;

use super::*;
use crate::fake::{FOLDER as FOLDER_TYPE, Fake, How, ROOT};

fn drive(fake: &Fake) -> Drive {
    Drive::new(fake.google.clone(), fake.account(), Arc::default()).unwrap()
}

fn new_file<'a>(id: &'a str, data: &[u8]) -> Sending<'a> {
    let size = data.len() as u64;
    let modified = file_time("2020-02-29T12:30:45.678Z");
    Sending { id, create: Some(ROOT), name: Some("a"), folders: None, modified, size }
}

fn send(drive: &Drive, file: &Sending, data: &[u8]) -> Result<Entry, Error> {
    let read = |at: u64, piece: &mut [u8]| {
        piece.copy_from_slice(&data[at as usize..][..piece.len()]);
        Ok(())
    };
    drive.upload(file, &mut None, &read, &|_| {})
}

/// Bytes in which every place can be told from its neighbors.
fn bytes(count: usize) -> Vec<u8> {
    (0..count as u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect()
}

#[test]
fn times_are_read_and_written_as_google_does() {
    // From Windows' own documentation: the Unix epoch is 11644473600 s after 1601.
    assert_eq!(file_time("1970-01-01T00:00:00.000Z"), 11_644_473_600 * 10_000_000);
    assert_eq!(file_time("1601-01-01T00:00:00Z"), 0);
    for text in [
        "2026-12-20T10:00:00.123Z",
        "2024-02-29T23:59:59.999Z",
        "2000-02-29T00:00:00.000Z",
        "1900-03-01T00:00:00.000Z",
        "1601-01-01T00:00:00.000Z",
        "2100-12-31T12:00:00.001Z",
    ] {
        assert_eq!(text_time(file_time(text)), text);
    }
    for day in 0..200_000 {
        assert_eq!(file_time(&text_time(day * DAY)), day * DAY);
    }
    for bad in ["", "soon", "2026-13-01T00:00:00Z", "0000-00-00T00:00:00Z", "ก026-12-20T10:00:00"] {
        assert_eq!(file_time(bad), 0);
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
fn storage_counts_what_other_google_services_use() {
    let quota = json!({ "limit": "15", "usage": "13", "usageInDrive": "5" });
    assert_eq!(storage(&quota), Storage { drive: 5, other: 8, free: Some((2, 15)) });
    let over = storage(&json!({ "limit": "15", "usage": "17", "usageInDrive": "5" }));
    assert_eq!(over.free, Some((0, 15)));
    assert_eq!(storage(&json!({ "usage": "13", "usageInDrive": "5" })).free, None);
}

#[test]
fn what_google_refuses_is_told_apart() {
    let fake = Fake::start();
    let drive = drive(&fake);
    let page = "https://console.cloud.google.com/apis/library/drive.googleapis.com?project=123";
    for (status, reason, error) in [
        (403, "storageQuotaExceeded", Error::Full),
        (403, "insufficientFilePermissions", Error::Denied("insufficientFilePermissions".into())),
        (403, "accessNotConfigured", Error::Disabled(page.into())),
        (404, "notFound", Error::NotFound),
        (409, "fileIdInUse", Error::Exists),
    ] {
        fake.fail("/about", 1, How::Refuse(status, reason));
        let before = fake.asked("/about");
        assert_eq!(drive.about().unwrap_err(), error);
        assert_eq!(fake.asked("/about"), before + 1, "{reason} is not tried again");
    }
    // These pass, so it is tried again.
    for (status, reason) in
        [(403, "userRateLimitExceeded"), (403, "rateLimitExceeded"), (429, ""), (500, ""), (503, "")]
    {
        fake.fail("/about", 2, How::Refuse(status, reason));
        assert_eq!(drive.about().unwrap().1, "som•••@example.com");
        assert!(drive.reached());
    }
    fake.fail("/about", 1, How::LoseAnswer);
    drive.about().unwrap();
}

#[test]
fn a_token_is_renewed_and_a_refused_sign_in_is_not_tried_again() {
    let fake = Fake::start();
    let drive = drive(&fake);
    drive.about().unwrap();
    drive.about().unwrap();
    assert_eq!(fake.asked("/token"), 1);
    fake.fail("/about", 1, How::Refuse(401, "authError"));
    drive.about().unwrap();
    assert_eq!(fake.asked("/token"), 2);
    fake.state().refuse_token = Some("invalid_grant");
    fake.fail("/about", 1, How::Refuse(401, "authError"));
    assert_eq!(drive.about(), Err(Error::SignIn));
    assert_eq!(fake.asked("/token"), 3);
}

#[test]
fn being_offline_is_told_and_stopping_does_not_wait() {
    let fake = Fake::start();
    let drive = drive(&fake);
    fake.state().offline = true;
    std::thread::scope(|threads| {
        let call = threads.spawn(|| (drive.about(), Instant::now()));
        std::thread::sleep(Duration::from_millis(100));
        let stopped = Instant::now();
        drive.stop();
        let (answer, at) = call.join().unwrap();
        assert_eq!(answer, Err(Error::Stopped));
        assert!(at - stopped < Duration::from_secs(1));
    });
    let drive = self::drive(&fake);
    assert!(matches!(drive.about(), Err(Error::Offline(_))));
    assert!(!drive.reached());
    fake.state().offline = false;
    drive.about().unwrap();
    assert!(drive.reached());
}

#[test]
fn lists_and_changes_come_in_pages() {
    let fake = Fake::start();
    let drive = drive(&fake);
    assert_eq!(drive.root().unwrap(), ROOT);
    let mut token = drive.changes_start().unwrap();
    {
        let mut state = fake.state();
        state.page = 2;
        state.folder("f", "Folder", ROOT);
        state.put("doc", "Plan", "application/vnd.google-apps.document", ROOT, b"");
        for i in 0..5 {
            state.file(&format!("a{i}"), "It's ก", ROOT, &bytes(i));
        }
        state.file("inside", "x", "f", b"");
    }
    let entries = drive.list(ROOT).unwrap();
    let kinds = |kind| entries.iter().filter(|e| e.kind == kind).count();
    let kinds = (kinds(Type::Folder), kinds(Type::Link), kinds(Type::File));
    assert_eq!(kinds, (1, 1, 5));
    let last = entries.iter().find(|e| e.id == "a4").unwrap();
    assert_eq!((last.name.as_str(), last.size, last.parent.as_str()), ("It's ก", 4, ROOT));
    assert!(last.modified > 0 && last.md5.len() == 32);

    assert_eq!(drive.changes(&mut token).unwrap().len(), 8);
    assert_eq!(drive.changes(&mut token).unwrap(), []);
    fake.state().erase("a0");
    fake.state().change("a1", |file| file.trashed = true);
    fake.state().change("a2", |file| file.name = "new".into());
    let changes = drive.changes(&mut token).unwrap();
    assert!(changes[0] == ("a0".into(), None) && changes[1] == ("a1".into(), None));
    assert_eq!(changes[2].1.as_ref().unwrap().name, "new");
}

#[test]
fn files_go_up_and_come_down_the_same() {
    let fake = Fake::start();
    let drive = drive(&fake);
    let ids = drive.new_ids(10).unwrap();
    for (id, size) in ids.iter().zip([0, 1, 1000, 300_000, 3_000_000]) {
        let data = bytes(size);
        let entry = send(&drive, &new_file(id, &data), &data).unwrap();
        assert_eq!((entry.size, entry.name.as_str()), (size as u64, "a"));
        assert_eq!(text_time(entry.modified), "2020-02-29T12:30:45.678Z");
        assert_eq!(fake.state().files[id].data, data);
        if size > 10 {
            let mut part = Vec::new();
            drive.download(id, 5, size as u64 - 2).unwrap().read_to_end(&mut part).unwrap();
            assert_eq!(part, data[5..size - 2]);
        }
    }
    // New content for a file that is there, and for one whose first upload seemed to fail.
    let update = Sending { create: None, name: None, ..new_file(&ids[1], b"new") };
    assert_eq!(send(&drive, &update, b"new").unwrap().name, "a");
    assert_eq!(fake.state().files[&ids[1]].data, b"new");
    send(&drive, &new_file(&ids[2], b"again"), b"again").unwrap();
    assert_eq!(fake.state().files[&ids[2]].data, b"again");
    assert_eq!(fake.state().files.len(), 6);
}

#[test]
fn an_upload_goes_on_where_it_was() {
    let fake = Fake::start();
    let drive = drive(&fake);
    let data = bytes(2_000_000);
    let ids = drive.new_ids(5).unwrap();
    let file = new_file(&ids[0], &data);
    let highest = Cell::new(0);
    let sent = RefCell::new(Vec::new());
    let read = |at: u64, piece: &mut [u8]| {
        piece.copy_from_slice(&data[at as usize..][..piece.len()]);
        sent.borrow_mut().push(at);
        Ok(())
    };
    fake.fail("PUT /session", 1, How::Cut(1_000_000));
    drive.upload(&file, &mut None, &read, &|at| highest.set(highest.get().max(at))).unwrap();
    assert_eq!(fake.state().files[&ids[0]].data, data);
    assert!(sent.borrow().contains(&1_000_000), "not from where it was cut");
    assert!(highest.get() > 1_500_000);
    assert_eq!(fake.asked("POST /upload"), 1);

    // The whole file arrived, only the answer was lost.
    fake.fail("PUT /session", 1, How::LoseAnswer);
    send(&drive, &new_file(&ids[1], &data), &data).unwrap();
    assert_eq!(fake.state().files[&ids[1]].data, data);

    // Offline for longer than the tries last: the session is kept for the next time.
    let mut session = None;
    fake.fail("PUT /session", 1, How::Cut(500_000));
    fake.fail("PUT /session", 9, How::Refuse(503, ""));
    let file = new_file(&ids[2], &data);
    let failed = drive.upload(&file, &mut session, &read, &|_| {});
    assert!(matches!(failed, Err(Error::Offline(_))) && session.is_some());
    fake.state().faults.clear();
    sent.borrow_mut().clear();
    drive.upload(&file, &mut session, &read, &|_| {}).unwrap();
    assert!(session.is_none());
    assert_eq!(sent.borrow()[0], 500_000);
    assert_eq!(fake.state().files[&ids[2]].data, data);

    // The session has ended at Google's side: it begins anew.
    let mut gone = Some(format!("{}/session/old", fake.google.api));
    drive.upload(&new_file(&ids[3], &data), &mut gone, &read, &|_| {}).unwrap();
    assert_eq!(fake.state().files[&ids[3]].data, data);
}

#[test]
fn an_upload_of_a_file_that_changes_ends_without_a_trace() {
    let fake = Fake::start();
    let drive = drive(&fake);
    let id = drive.new_ids(1).unwrap().remove(0);
    let data = bytes(1_000_000);
    let read = |at: u64, _: &mut [u8]| {
        if at > 500_000 { Err(std::io::Error::other("changed")) } else { Ok(()) }
    };
    let result = drive.upload(&new_file(&id, &data), &mut None, &read, &|_| {});
    assert_eq!(result, Err(Error::Changed));
    assert!(!fake.state().files.contains_key(&id));
    fake.state().quota = 10;
    assert_eq!(send(&drive, &new_file(&id, &data), &data), Err(Error::Full));
}

#[test]
fn folders_are_made_once_and_files_move() {
    let fake = Fake::start();
    let drive = drive(&fake);
    let ids = drive.new_ids(2).unwrap();
    fake.fail("POST /drive/v3/files", 1, How::LoseAnswer);
    let folder = drive.create_folder(&ids[0], "New", ROOT).unwrap();
    assert_eq!((folder.kind, folder.name.as_str()), (Type::Folder, "New"));
    assert_eq!(fake.state().named("New").len(), 1);
    assert_eq!(fake.state().files[&ids[0]].mime, FOLDER_TYPE);
    assert_eq!(drive.create_folder(&ids[1], "x", "nowhere"), Err(Error::NotFound));

    fake.state().file("a", "a", ROOT, b"1");
    drive.relocate("a", Some("b"), Some((ROOT, &ids[0]))).unwrap();
    drive.set_modified("a", file_time("2001-02-03T04:05:06.007Z")).unwrap();
    let file = fake.state().files["a"].clone();
    assert_eq!((file.name.as_str(), file.parent.as_str()), ("b", ids[0].as_str()));
    assert_eq!(file.modified, "2001-02-03T04:05:06.007Z");
    drive.trash("a").unwrap();
    drive.trash("nothing").unwrap();
    assert!(fake.state().files["a"].trashed);
}

#[test]
fn a_wrong_part_of_a_file_is_not_taken() {
    let fake = Fake::start();
    let drive = drive(&fake);
    fake.state().file("a", "a", ROOT, &bytes(100));
    // The file became shorter: Google gives less than what was asked for.
    assert!(drive.download("a", 50, 200).is_err());
    assert!(drive.download("a", 100, 200).is_err());
    assert!(matches!(drive.download("none", 0, 1), Err(Error::NotFound)));
}
