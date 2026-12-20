use std::collections::BTreeMap;

use super::*;
use crate::fake::{Fake, How, ROOT as TOP, SHORTCUT};

#[test]
fn the_speed_of_an_upload_is_steady_and_goes_when_it_is_stuck() {
    let start = Instant::now();
    let after = |ms: u64| start + Duration::from_millis(ms);
    let mut pace = Pace::default();
    // Goes on in the middle of a file, which is no speed. Then 4 MB/s in small pieces.
    for i in 0..=80 {
        pace.reached((5 << 30) + (i << 20), after(i * 250));
        assert_eq!(pace.speed(after(i * 250)).is_some(), i >= 12, "{i}");
    }
    let near = |speed: f64, mb: f64| (speed / f64::from(1 << 20) - mb).abs() < 0.01;
    assert!(near(pace.speed(after(20_000)).unwrap(), 4.0));
    // One second without anything changes it a little only.
    pace.reached(pace.sent, after(21_000));
    assert!(near(pace.speed(after(21_000)).unwrap(), 4.0 * 14.0 / 15.0));
    // A part is sent again.
    pace.reached(0, after(22_000));
    assert_eq!((pace.sent, pace.speed(after(22_000)).is_some()), (0, true));
    assert_eq!(pace.speed(after(60_000)), None);
}

/// A drive on a Google of its own, with a cache that outlives it.
pub struct Trial {
    pub fake: Fake,
    pub dir: PathBuf,
    pub news: Arc<Mutex<Vec<String>>>,
    pub limit: u64,
    pub poll: Duration,
}

impl Trial {
    pub fn new(name: &str) -> Trial {
        let dir = std::env::temp_dir().join(format!("g2d-vfs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let poll = Duration::from_millis(100);
        Trial { fake: Fake::start(), dir, news: Arc::default(), limit: 64 << 20, poll }
    }

    pub fn start(&self) -> Arc<Vfs> {
        let stop = Arc::default();
        let drive = Drive::new(self.fake.google.clone(), self.fake.account(), stop).unwrap();
        let options = Options {
            dir: self.dir.clone(),
            limit: self.limit,
            spare: 0,
            delay: Duration::from_millis(50),
            poll: self.poll,
        };
        let news = self.news.clone();
        let tell = move |new| {
            let line = match new {
                News::Log(line) => line,
                News::Problem(line) => format!("problem: {line}"),
                News::Uploaded(size) => format!("uploaded {size}"),
                News::Account(_, account) => account,
                News::Google(Ok(())) => return,
                News::Google(Err(e)) => format!("google: {e}"),
            };
            news.lock().unwrap().push(line);
        };
        Vfs::start(drive, options, tell).unwrap()
    }

    fn told(&self, what: &str) -> bool {
        self.news.lock().unwrap().iter().any(|line| line.contains(what))
    }

    /// How many contents and how many records the cache has.
    fn in_cache(&self) -> (usize, usize) {
        let count = |end: &str| {
            let files = fs::read_dir(&self.dir).unwrap().flatten();
            files.filter(|file| file.path().extension().is_some_and(|e| e == end)).count()
        };
        (count("data"), count(RECORD))
    }

    /// The content on Drive at a path.
    fn at(&self, path: &str) -> Option<Vec<u8>> {
        self.fake.tree().get(path).cloned().flatten()
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

pub fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn bytes(count: usize, seed: u32) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let next = |_| {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        state as u8
    };
    (0..count).map(next).collect()
}

impl Vfs {
    fn save(&self, path: &str, data: &[u8]) -> Result<()> {
        let handle = match self.resolve(path) {
            Ok(number) => {
                let handle = self.open(number, true)?;
                self.overwrite(&handle)?;
                handle
            }
            Err(_) => self.create(path, false)?,
        };
        let written = data.chunks(50_000).enumerate().try_for_each(|(i, piece)| {
            self.write(&handle, Some(i as u64 * 50_000), false, piece).map(drop)
        });
        self.close(&handle);
        written
    }

    fn load(&self, path: &str) -> Result<Vec<u8>> {
        let handle = self.open(self.resolve(path)?, false)?;
        let mut data = Vec::new();
        let mut buffer = vec![0; 70_000];
        let result = loop {
            match self.read(&handle, data.len() as u64, &mut buffer) {
                Ok(read) => data.extend(&buffer[..read]),
                Err(END_OF_FILE) => break Ok(data),
                Err(code) => break Err(code),
            }
        };
        self.close(&handle);
        result
    }

    fn names(&self, path: &str) -> Vec<String> {
        let list = self.list(self.resolve(path).unwrap()).unwrap();
        list.into_iter().map(|(name, _)| name).collect()
    }

    fn with(&self, path: &str, run: impl FnOnce(&Handle) -> Result<()>) -> Result<()> {
        let handle = self.open(self.resolve(path)?, false)?;
        let result = run(&handle);
        self.close(&handle);
        result
    }

    fn rename_to(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        self.with(from, |handle| self.rename(handle, to, replace))
    }

    fn remove(&self, path: &str) -> Result<()> {
        self.with(path, |handle| {
            self.can_delete(handle)?;
            self.delete(handle.number);
            Ok(())
        })
    }

    pub fn wait_uploaded(&self) {
        let start = Instant::now();
        while self.waiting() > 0 {
            let late = start.elapsed() > Duration::from_secs(30);
            assert!(!late, "not uploaded: {:#?}", self.queue());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn queue(&self) -> Vec<(Upload, u32, u32, u64)> {
        let tree = self.tree();
        let contents: Vec<_> = tree.dirty.iter().map(|n| tree.nodes[n].content().unwrap().clone()).collect();
        drop(tree);
        let state = contents.iter().map(|content| {
            let data = content.data();
            (data.open, data.writers, data.version)
        });
        self.uploads().into_iter().zip(state).map(|(u, (o, w, v))| (u, o, w, v)).collect()
    }
}

#[test]
fn parts_are_kept_in_order_and_apart() {
    let mut parts = Parts::default();
    let mut model = [false; 100];
    let random = bytes(600, 7);
    for pair in random.chunks(2) {
        let from = u64::from(pair[0]) % 95;
        let to = (from + 1 + u64::from(pair[1]) % 6).min(100);
        // Now and then from the beginning, so that it does not just fill up.
        if pair[0] > 245 {
            (parts, model) = (Parts::default(), [false; 100]);
        }
        parts.add(from, to);
        model[from as usize..to as usize].fill(true);
        assert_eq!(parts.size(), model.iter().filter(|here| **here).count() as u64);
        assert!(parts.0.windows(2).all(|two| two[0].1 < two[1].0), "{parts:?}");
        for from in 0..100 {
            let missing = (from..100).find(|at| !model[*at as usize]);
            assert_eq!(parts.missing(from, 100), missing, "{parts:?}");
        }
    }
}

#[test]
fn names_become_ones_that_windows_allows() {
    for (real, name) in [
        ("a.txt", "a.txt"),
        ("a/b:c?.txt", "a／b：c？.txt"),
        ("end.", "end．"),
        ("end ", "end␠"),
        (".", "．"),
        ("..", ".．"),
        ("", "_"),
        ("tab\t", "tab␉"),
        ("ไทย.txt", "ไทย.txt"),
    ] {
        assert_eq!(shown(real, false), name);
    }
    assert_eq!(shown("Plan?", true), "Plan？.url");
    let long = shown(&format!("{}.txt", "ก".repeat(400)), false);
    assert!(long.encode_utf16().count() <= 230 && long.ends_with(".txt"));
    assert_eq!(marked("a.b.txt", "x"), "a.b [x].txt");
    assert_eq!(marked(".hidden", "x"), ".hidden [x]");
}

#[test]
fn folders_and_files_are_found_and_read() {
    let trial = Trial::new("read");
    let big = bytes(3_000_000, 1);
    {
        let mut state = trial.fake.state();
        state.page = 3;
        state.folder("f", "Folder", TOP);
        state.folder("g", "deep/er", "f");
        state.file("big", "big.bin", "g", &big);
        state.file("none", "empty", "g", b"");
        state.put("doc", "Plan", "application/vnd.google-apps.document", TOP, b"");
        state.put("cut", "Away", SHORTCUT, TOP, b"nothing");
        state.file("twin1", "Twin.txt", TOP, b"first");
        std::thread::sleep(Duration::from_millis(2));
        state.file("twin2", "twin.TXT", TOP, b"second");
    }
    let vfs = trial.start();
    assert_eq!(vfs.volume().0, 15 << 30, "the size is known from the beginning");
    assert_eq!(vfs.names(r"\"), ["Away.url", "Folder", "Plan.url", "Twin.txt", "twin [twin2].TXT"]);
    assert_eq!(vfs.load(r"\TWIN.txt").unwrap(), b"first");
    assert_eq!(vfs.load(r"\Twin [twin2].txt").unwrap(), b"second");
    assert_eq!(vfs.names(r"\folder\deep／er"), ["big.bin", "empty"]);
    assert_eq!(vfs.load(r"\Folder\deep／er\big.bin").unwrap(), big);
    assert_eq!(vfs.load(r"\Folder\deep／er\empty").unwrap(), b"");
    let link = String::from_utf8(vfs.load(r"\Plan.url").unwrap()).unwrap();
    assert_eq!(link, "[InternetShortcut]\r\nURL=https://docs.google.com/doc\r\n");
    assert_eq!(vfs.resolve(r"\nothing").unwrap_err(), NOT_FOUND);
    assert_eq!(vfs.resolve(r"\nothing\x").unwrap_err(), PATH_NOT_FOUND);
    assert_eq!(vfs.resolve(r"\Twin.txt\x").unwrap_err(), PATH_NOT_FOUND);
    // What is known is not asked for again.
    let asked = trial.fake.asked("GET /drive/v3/files ");
    vfs.names(r"\Folder\deep／er");
    assert_eq!(trial.fake.asked("GET /drive/v3/files "), asked);
    assert!(trial.told("som•••@example.com"));
    assert_eq!(vfs.volume().0, 15 << 30);
    vfs.join();
}

#[test]
fn only_what_is_read_is_fetched_and_only_once() {
    let trial = Trial::new("parts");
    let data = bytes(40_000_000, 2);
    trial.fake.state().file("a", "a", TOP, &data);
    let vfs = trial.start();
    let handle = vfs.open(vfs.resolve(r"\a").unwrap(), false).unwrap();
    let mut buffer = vec![0; 100_000];
    let mut check = |at: usize| {
        let read = vfs.read(&handle, at as u64, &mut buffer).unwrap();
        assert_eq!(read, buffer.len().min(data.len() - at));
        assert!(buffer[..read] == data[at..at + read], "wrong bytes at {at}");
    };
    let fetched = || vfs.fetched.load(Ordering::Relaxed);
    check(30_000_000);
    check(39_950_000);
    check(10);
    assert!(fetched() < 3_000_000, "{} bytes for three small reads", fetched());
    let before = (fetched(), trial.fake.asked("alt") + trial.fake.asked("files/a"));
    check(30_000_000);
    check(39_950_000);
    assert_eq!(before, (fetched(), trial.fake.asked("alt") + trial.fake.asked("files/a")));
    // In order, with few requests, as each is longer than the one before.
    for at in (0..data.len()).step_by(100_000) {
        check(at);
    }
    assert!(trial.fake.asked("files/a") < 15, "{} requests", trial.fake.asked("files/a"));
    assert!(fetched() < 45_000_000);
    // All over the place, from several threads at once.
    let trial = Trial::new("parts2");
    trial.fake.state().file("a", "a", TOP, &data[..5_000_000]);
    let other = trial.start();
    let handle = other.open(other.resolve(r"\a").unwrap(), false).unwrap();
    std::thread::scope(|threads| {
        for seed in 0..6 {
            let (handle, other, data) = (&handle, &other, &data);
            threads.spawn(move || {
                let mut buffer = vec![0; 33_333];
                for place in bytes(400, seed + 10).chunks(4) {
                    let at = u32::from_le_bytes(place.try_into().unwrap()) as usize % 4_900_000;
                    let read = other.read(handle, at as u64, &mut buffer).unwrap();
                    assert!(buffer[..read] == data[at..at + read], "wrong bytes at {at}");
                }
            });
        }
    });
    vfs.join();
    other.join();
}

#[test]
fn a_connection_that_breaks_does_not_break_a_read() {
    let trial = Trial::new("breaks");
    let data = bytes(2_000_000, 3);
    trial.fake.state().file("a", "a", TOP, &data);
    let vfs = trial.start();
    trial.fake.fail("files/a", 2, How::Cut(100_000));
    trial.fake.fail("files/a", 2, How::Refuse(503, ""));
    assert!(vfs.load(r"\a").unwrap() == data);
    trial.fake.state().file("b", "b", TOP, &data);
    wait("the new file", || vfs.resolve(r"\b").is_ok());
    trial.fake.state().offline = true;
    assert_eq!(vfs.load(r"\b"), Err(UNREACHABLE));
    assert!(vfs.load(r"\a").unwrap() == data, "what is cached is there without a network");
    trial.fake.state().offline = false;
    assert!(vfs.load(r"\b").unwrap() == data);
    vfs.join();
}

#[test]
fn new_files_arrive_whole_and_once() {
    let trial = Trial::new("new");
    let vfs = trial.start();
    vfs.create(r"\Folder", true).map(|handle| vfs.close(&handle)).unwrap();
    let mut expected = BTreeMap::from([("/Folder".to_string(), None)]);
    trial.fake.fail("PUT /session", 2, How::LoseAnswer);
    trial.fake.fail("PUT /session", 2, How::Cut(10));
    trial.fake.fail("POST /upload", 2, How::LoseAnswer);
    for (i, size) in [0, 1, 4096, 100_000, 1_000_000].into_iter().enumerate() {
        let data = bytes(size, i as u32);
        vfs.save(&format!(r"\Folder\{i}.bin"), &data).unwrap();
        assert!(vfs.load(&format!(r"\Folder\{i}.bin")).unwrap() == data);
        expected.insert(format!("/Folder/{i}.bin"), Some(data));
    }
    vfs.wait_uploaded();
    assert!(trial.fake.tree() == expected);
    assert_eq!(not_uploaded(&trial.dir), 0);
    assert!(trial.told("uploaded 1000000"));
    assert_eq!(vfs.create(r"\Folder\1.BIN", false).err(), Some(COLLISION));
    assert_eq!(vfs.create(r"\None\x", false).err(), Some(PATH_NOT_FOUND));
    // Read back from the cache, without asking.
    assert!(vfs.load(r"\Folder\4.bin").unwrap() == bytes(1_000_000, 4));
    assert_eq!(trial.fake.asked("bytes="), 0);
    vfs.join();
    drop(vfs);
    // Four files with their records; the empty one needs none.
    assert_eq!(trial.in_cache(), (4, 4));
    let vfs = trial.start();
    vfs.remove(r"\Folder\4.bin").unwrap();
    for name in vfs.names(r"\Folder") {
        vfs.remove(&format!(r"\Folder\{name}")).unwrap();
    }
    vfs.join();
    drop(vfs);
    assert_eq!(fs::read_dir(&trial.dir).unwrap().count(), 0, "something is left in the cache");
}

#[test]
fn times_set_by_programs_are_kept() {
    let trial = Trial::new("times");
    let vfs = trial.start();
    let day = 24 * 60 * 60 * 10_000_000;
    let handle = vfs.create(r"\a", false).unwrap();
    vfs.write(&handle, Some(0), false, b"1").unwrap();
    vfs.set_modified(&handle, 150_000 * day).unwrap();
    vfs.close(&handle);
    vfs.wait_uploaded();
    let file = || trial.fake.state().named("a")[0].1.clone();
    assert_eq!(file().modified, "2011-09-09T00:00:00.000Z");
    vfs.with(r"\a", |handle| vfs.set_modified(handle, 150_001 * day)).unwrap();
    assert_eq!(file().modified, "2011-09-10T00:00:00.000Z");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(vfs.info(vfs.resolve(r"\a").unwrap()).unwrap().modified, 150_001 * day);
    vfs.join();
}

#[test]
fn a_change_in_the_middle_keeps_the_rest() {
    let trial = Trial::new("middle");
    let mut data = bytes(3_000_000, 5);
    trial.fake.state().file("a", "a", TOP, &data);
    let vfs = trial.start();
    let handle = vfs.open(vfs.resolve(r"\a").unwrap(), true).unwrap();
    vfs.write(&handle, Some(1_500_000), false, b"changed").unwrap();
    data[1_500_000..1_500_007].copy_from_slice(b"changed");
    vfs.write(&handle, None, false, b"end").unwrap();
    data.extend(b"end");
    // Paging must not make a file longer.
    assert_eq!(vfs.write(&handle, Some(data.len() as u64 - 1), true, b"xyz"), Ok(1));
    *data.last_mut().unwrap() = b'x';
    assert_eq!(vfs.write(&handle, Some(data.len() as u64 + 9), true, b"xyz"), Ok(0));
    vfs.set_size(&handle, 2_000_000).unwrap();
    data.truncate(2_000_000);
    vfs.write(&handle, Some(2_000_010), false, b"far").unwrap();
    data.extend([0; 10]);
    data.extend(b"far");
    vfs.close(&handle);
    vfs.wait_uploaded();
    assert!(trial.fake.state().files["a"].data == data);
    assert!(vfs.load(r"\a").unwrap() == data);
    vfs.save(r"\a", b"short").unwrap();
    vfs.wait_uploaded();
    assert_eq!(trial.fake.state().files["a"].data, b"short");
    vfs.join();
}

#[test]
fn a_file_that_is_not_what_google_said_is_not_changed() {
    let mut trial = Trial::new("other");
    trial.poll = Duration::from_secs(3600);
    trial.fake.state().file("a", "a", TOP, &bytes(1000, 1));
    let vfs = trial.start();
    let handle = vfs.open(vfs.resolve(r"\a").unwrap(), true).unwrap();
    let mut buffer = [0; 10];
    vfs.read(&handle, 0, &mut buffer).unwrap();
    // Someone else changes it, and the app has not heard of it yet.
    trial.fake.state().file("a", "a", TOP, &bytes(1000, 2));
    vfs.streams_closed(&handle);
    let content = handle.content.as_ref().unwrap();
    content.data().forget(&content.path).unwrap();
    assert_eq!(vfs.write(&handle, Some(5), false, b"x"), Err(IO_ERROR));
    vfs.close(&handle);
    std::thread::sleep(Duration::from_millis(200));
    assert!(trial.fake.state().files["a"].data == bytes(1000, 2));
    assert_eq!(vfs.waiting(), 0);
    vfs.join();
}

impl Vfs {
    fn streams_closed(&self, handle: &Handle) {
        handle.content.as_ref().unwrap().streams().open.clear();
    }
}

#[test]
fn what_was_not_uploaded_survives_a_restart() {
    let trial = Trial::new("restart");
    trial.fake.state().folder("f", "Folder", TOP);
    trial.fake.state().file("old", "old", "f", b"before");
    let vfs = trial.start();
    trial.fake.fail("PUT /session", 1000, How::Refuse(503, ""));
    let data = bytes(500_000, 6);
    vfs.save(r"\Folder\new", &data).unwrap();
    vfs.save(r"\Folder\old", b"after").unwrap();
    vfs.save(r"\gone", b"x").unwrap();
    vfs.remove(r"\gone").unwrap();
    wait("a failure", || vfs.uploads().iter().any(|upload| upload.failed > 0));
    let mut names: Vec<String> = vfs.uploads().into_iter().map(|upload| upload.name).collect();
    names.sort();
    assert_eq!(names, ["new", "old"]);
    vfs.join();
    drop(vfs);
    assert_eq!(not_uploaded(&trial.dir), 2);
    assert_eq!(trial.at("/Folder/old").unwrap(), b"before");

    // This time the answer to the first try is lost, and the app ends right then.
    trial.fake.state().faults.clear();
    trial.fake.fail("PUT /session", 1000, How::LoseAnswer);
    let vfs = trial.start();
    assert!(vfs.load(r"\Folder\new").unwrap() == data);
    assert_eq!(vfs.load(r"\Folder\old").unwrap(), b"after");
    wait("both to arrive", || trial.fake.state().files.len() == 4);
    vfs.join();
    drop(vfs);
    assert!(not_uploaded(&trial.dir) > 0);

    trial.fake.state().faults.clear();
    let vfs = trial.start();
    vfs.wait_uploaded();
    let tree = trial.fake.tree();
    assert_eq!(tree.len(), 3, "{:?}", tree.keys());
    assert!(tree["/Folder/new"].as_ref() == Some(&data));
    assert_eq!(tree["/Folder/old"].as_deref(), Some(&b"after"[..]));
    vfs.join();
}

#[test]
fn a_rename_that_google_does_not_have_yet_survives_a_restart() {
    let trial = Trial::new("pending");
    trial.fake.state().folder("f", "Folder", TOP);
    let vfs = trial.start();
    vfs.names(r"\Folder");
    // It arrives, but the app does not know, and gives it another place.
    trial.fake.fail("PUT /session", 1, How::LoseAnswer);
    vfs.save(r"\a", b"data").unwrap();
    wait("its arrival", || trial.at("/a").is_some());
    vfs.rename_to(r"\a", r"\Folder\b", false).unwrap();
    vfs.join();
    drop(vfs);
    assert_eq!(not_uploaded(&trial.dir), 1);

    trial.fake.fail("PATCH /upload", 3, How::Refuse(503, ""));
    let vfs = trial.start();
    wait("the old place to be known", || trial.fake.asked("PATCH /upload") > 0);
    for _ in 0..20 {
        assert_eq!((vfs.names(r"\"), vfs.names(r"\Folder")), (vec!["Folder".into()], vec!["b".into()]));
        std::thread::sleep(Duration::from_millis(20));
    }
    vfs.wait_uploaded();
    let tree: Vec<String> = trial.fake.tree().into_keys().collect();
    assert_eq!(tree, ["/Folder", "/Folder/b"]);
    vfs.join();
}

#[test]
fn a_damaged_note_is_told_and_nothing_is_deleted() {
    let trial = Trial::new("damaged");
    fs::create_dir_all(&trial.dir).unwrap();
    fs::write(trial.dir.join("a.json"), "{").unwrap();
    fs::write(trial.dir.join("a.data"), "precious").unwrap();
    fs::write(trial.dir.join("b.data"), "only cached").unwrap();
    let vfs = trial.start();
    assert!(trial.told("cannot be read"));
    vfs.join();
    assert_eq!(fs::read(trial.dir.join("a.data")).unwrap(), b"precious");
    assert!(!trial.dir.join("b.data").exists());
    assert_eq!(not_uploaded(&trial.dir), 1);
}

#[test]
fn writing_during_an_upload_never_mixes_two_versions() {
    let trial = Trial::new("during");
    let vfs = trial.start();
    trial.fake.state().delay = Duration::from_millis(5);
    let versions: Vec<Vec<u8>> = (0..12).map(|i| bytes(3_000_000, 100 + i)).collect();
    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                if let Some(data) = trial.at("/a") {
                    // Emptied is a version too: overwriting closes nothing, so it cannot arrive.
                    assert!(versions.contains(&data), "{} bytes of no version", data.len());
                }
                std::thread::sleep(Duration::from_millis(3));
            }
        });
        for (i, data) in versions.iter().enumerate() {
            vfs.save(r"\a", data).unwrap();
            std::thread::sleep(Duration::from_millis(40 + 15 * i as u64));
        }
        vfs.wait_uploaded();
        done.store(true, Ordering::Relaxed);
    });
    assert!(trial.at("/a").unwrap() == versions[11]);
    assert_eq!(trial.fake.tree().len(), 1);
    vfs.join();
}

#[test]
fn files_and_folders_move_and_get_new_names() {
    let trial = Trial::new("move");
    trial.fake.state().folder("f", "One", TOP);
    trial.fake.state().folder("g", "Two", TOP);
    trial.fake.state().file("a", "a:1", "f", b"a");
    trial.fake.state().put("doc", "Plan", "application/vnd.google-apps.document", "f", b"");
    let vfs = trial.start();
    vfs.rename_to(r"\One\a：1", r"\Two\a：1", false).unwrap();
    assert_eq!(trial.at("/Two/a:1").unwrap(), b"a", "Google keeps the name it had");
    vfs.rename_to(r"\Two\a：1", r"\Two\B.txt", false).unwrap();
    vfs.rename_to(r"\Two\B.txt", r"\Two\b.TXT", false).unwrap();
    vfs.rename_to(r"\One\Plan.url", r"\One\Plan 2.url", false).unwrap();
    vfs.rename_to(r"\Two", r"\One\Three", false).unwrap();
    let names: Vec<String> = trial.fake.tree().into_keys().collect();
    assert_eq!(names, ["/One", "/One/Plan 2", "/One/Three", "/One/Three/b.TXT"]);
    assert_eq!(vfs.load(r"\One\Three\b.txt").unwrap(), b"a");
    assert_eq!(vfs.rename_to(r"\One", r"\One\Three\x", false), Err(INVALID));
    assert_eq!(vfs.rename_to(r"\One\Three", r"\One\Plan 2.url", false), Err(COLLISION));
    // What the app did itself comes back as news, and changes nothing.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(vfs.names(r"\One"), ["Plan 2.url", "Three"]);
    assert_eq!(vfs.names(r"\One\Three"), ["b.TXT"]);
    trial.fake.state().offline = true;
    assert_eq!(vfs.rename_to(r"\One\Three", r"\x", false), Err(UNREACHABLE));
    trial.fake.state().offline = false;
    assert_eq!(vfs.names(r"\One"), ["Plan 2.url", "Three"]);
    vfs.join();
}

#[test]
fn a_file_moved_while_it_is_uploaded_ends_up_in_its_new_place() {
    let trial = Trial::new("moving");
    trial.fake.state().folder("f", "Folder", TOP);
    let vfs = trial.start();
    vfs.names(r"\Folder");
    trial.fake.state().delay = Duration::from_millis(300);
    vfs.save(r"\a", b"data").unwrap();
    wait("its upload", || trial.fake.asked("POST /upload") == 1);
    vfs.rename_to(r"\a", r"\Folder\b", false).unwrap();
    vfs.wait_uploaded();
    assert_eq!(trial.at("/Folder/b").unwrap(), b"data");
    assert_eq!(trial.fake.tree().len(), 2);
    // Deleted while it is uploaded: it does not come back.
    vfs.save(r"\c", b"data").unwrap();
    wait("its upload", || trial.fake.asked("POST /upload") == 2);
    vfs.remove(r"\c").unwrap();
    assert_eq!(vfs.waiting(), 0);
    trial.fake.state().delay = Duration::ZERO;
    wait("both requests", || trial.fake.asked("PUT /session") >= 2 || vfs.uploads().is_empty());
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(trial.fake.tree().len(), 2);
    assert_eq!(vfs.names(r"\"), ["Folder"]);
    vfs.join();
}

#[test]
fn saving_by_way_of_another_file_keeps_the_one_on_drive() {
    let trial = Trial::new("replace");
    trial.fake.state().file("a", "a.txt", TOP, b"1");
    trial.fake.state().file("b", "b.txt", TOP, b"b");
    let vfs = trial.start();
    vfs.save(r"\a.tmp", b"2").unwrap();
    assert_eq!(vfs.rename_to(r"\a.tmp", r"\a.txt", false), Err(COLLISION));
    vfs.rename_to(r"\a.tmp", r"\a.txt", true).unwrap();
    assert_eq!(vfs.load(r"\a.txt").unwrap(), b"2");
    vfs.wait_uploaded();
    assert_eq!(trial.fake.state().files["a"].data, b"2");
    assert_eq!(vfs.names(r"\"), ["a.txt", "b.txt"]);
    assert_eq!(trial.fake.tree().len(), 2);
    // Both on Drive: the replaced one goes to the trash.
    vfs.rename_to(r"\b.txt", r"\a.txt", true).unwrap();
    assert_eq!(vfs.load(r"\a.txt").unwrap(), b"b");
    assert_eq!(trial.at("/a.txt").unwrap(), b"b");
    assert!(trial.fake.state().files["a"].trashed);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(vfs.names(r"\"), ["a.txt"]);
    vfs.join();
}

#[test]
fn deleting_goes_to_the_trash_and_spares_what_is_not_seen() {
    let mut trial = Trial::new("delete");
    trial.poll = Duration::from_secs(3600);
    trial.fake.state().folder("f", "Folder", TOP);
    trial.fake.state().file("a", "a", "f", b"a");
    trial.fake.state().file("r", "mine not", TOP, b"r");
    trial.fake.state().files.get_mut("r").unwrap().read_only = true;
    let vfs = trial.start();
    assert_eq!(vfs.remove(r"\Folder"), Err(NOT_EMPTY));
    vfs.remove(r"\Folder\a").unwrap();
    assert!(trial.fake.state().files["a"].trashed);
    assert_eq!(vfs.resolve(r"\Folder\a"), Err(NOT_FOUND));
    // Someone else puts a file there, of which the app has not heard.
    trial.fake.state().file("b", "b", "f", b"b");
    assert_eq!(vfs.remove(r"\Folder"), Err(NOT_EMPTY));
    assert_eq!(vfs.names(r"\Folder"), ["b"]);
    vfs.remove(r"\Folder\b").unwrap();
    vfs.remove(r"\Folder").unwrap();
    assert!(trial.fake.state().files["f"].trashed);
    assert_eq!(vfs.remove(r"\mine not"), Err(ACCESS_DENIED));
    assert_eq!(vfs.save(r"\mine not", b"x"), Err(ACCESS_DENIED));
    vfs.save(r"\c", b"c").unwrap();
    vfs.wait_uploaded();
    trial.fake.state().offline = true;
    let _ = vfs.drive.root();
    assert_eq!(vfs.remove(r"\c"), Err(UNREACHABLE));
    trial.fake.state().offline = false;
    vfs.remove(r"\c").unwrap();
    assert_eq!(trial.fake.tree().len(), 1);
    vfs.join();
}

#[test]
fn a_changed_file_stays_deleted_when_the_answer_is_lost() {
    let trial = Trial::new("lost");
    trial.fake.state().file("a", "a", TOP, b"a");
    trial.fake.state().file("b", "b", TOP, b"b");
    trial.fake.state().folder("f", "Folder", TOP);
    let vfs = trial.start();
    vfs.names(r"\Folder");
    // The trash answers so late that the news of it comes first.
    trial.fake.fail("PUT /session", 2, How::Refuse(503, ""));
    trial.fake.fail("PATCH /drive/v3/files/a", 2, How::LoseAnswer);
    vfs.save(r"\a", b"changed").unwrap();
    vfs.remove(r"\a").unwrap();
    // A move whose answer is lost has happened all the same.
    trial.fake.fail("PATCH /drive/v3/files/b", 1, How::LoseAnswer);
    vfs.rename_to(r"\b", r"\Folder\c", false).unwrap();
    vfs.wait_uploaded();
    std::thread::sleep(Duration::from_millis(400));
    let tree: Vec<String> = trial.fake.tree().into_keys().collect();
    assert_eq!(tree, ["/Folder", "/Folder/c"]);
    assert_eq!((vfs.names(r"\"), vfs.names(r"\Folder")), (vec!["Folder".into()], vec!["c".into()]));
    vfs.join();
}

#[test]
fn changes_made_elsewhere_are_seen() {
    let trial = Trial::new("elsewhere");
    trial.fake.state().folder("f", "Folder", TOP);
    trial.fake.state().file("a", "a", TOP, b"one");
    let vfs = trial.start();
    assert_eq!(vfs.load(r"\a").unwrap(), b"one");
    assert_eq!(vfs.names(r"\Folder"), [""; 0]);
    trial.fake.state().file("a", "a", TOP, b"two, longer");
    wait("new content", || vfs.load(r"\a") == Ok(b"two, longer".to_vec()));
    trial.fake.state().change("a", |file| (file.name, file.parent) = ("b".into(), "f".into()));
    wait("the move", || vfs.names(r"\Folder") == ["b"] && vfs.names(r"\") == ["Folder"]);
    trial.fake.state().file("c", "c", "f", b"c");
    wait("a new file", || vfs.names(r"\Folder") == ["b", "c"]);
    trial.fake.state().change("a", |file| file.trashed = true);
    trial.fake.state().erase("c");
    wait("both to go", || vfs.names(r"\Folder").is_empty());
    trial.fake.state().change("f", |file| file.trashed = true);
    wait("the folder to go", || vfs.names(r"\").is_empty());

    // Google forgets where the app was in the list of changes.
    trial.fake.fail("GET /drive/v3/changes ", 1, How::Refuse(400, "invalid"));
    trial.fake.state().file("d", "d", TOP, b"d");
    wait("a new list", || vfs.names(r"\") == ["d"]);
    vfs.join();
}

#[test]
fn changes_made_elsewhere_are_passed_on_by_every_path() {
    let trial = Trial::new("notices");
    {
        let mut state = trial.fake.state();
        state.folder("f", "Folder", TOP);
        state.folder("g", "deep", "f");
        state.file("a", "a.txt", "g", b"a");
        state.file("b", "b.txt", TOP, b"b");
        state.put("cut", "link", SHORTCUT, TOP, b"f");
        state.put("twin", "to b.txt", SHORTCUT, TOP, b"b");
    }
    let vfs = trial.start();
    for folder in [r"\", r"\Folder", r"\Folder\deep"] {
        vfs.names(folder);
    }
    let heard: Arc<Mutex<Vec<Notice>>> = Arc::default();
    let ears = heard.clone();
    vfs.set_watcher(Some(Box::new(move |notices| ears.lock().unwrap().extend_from_slice(notices))));
    let hears = |what: &str, expected: &[(&str, bool, Happened)]| {
        wait(what, || heard.lock().unwrap().len() >= expected.len());
        let mut found = std::mem::take(&mut *heard.lock().unwrap());
        found.sort_by(|a, b| a.path.cmp(&b.path));
        let found: Vec<_> = found.iter().map(|n| (n.path.as_str(), n.folder, n.happened)).collect();
        assert_eq!(found, expected, "{what}");
    };
    use Happened::*;
    let target = r"\.shortcut-targets-by-id\f\deep";
    trial.fake.state().file("new", "new.txt", "g", b"new");
    hears("a new file", &[(&format!(r"{target}\new.txt"), false, Added), (r"\Folder\deep\new.txt", false, Added)]);
    trial.fake.state().change("new", |file| file.trashed = true);
    hears("a deleted one", &[(&format!(r"{target}\new.txt"), false, Removed), (r"\Folder\deep\new.txt", false, Removed)]);
    trial.fake.state().change("b", |file| file.data = b"longer".to_vec());
    hears("a changed one", &[(r"\b.txt", false, Modified), (r"\to b.txt", false, Modified)]);
    trial.fake.state().change("g", |file| file.name = "renamed".into());
    let renamed = r"\.shortcut-targets-by-id\f\renamed";
    hears("a renamed folder", &[(target, true, Removed), (renamed, true, Added),
        (r"\Folder\deep", true, Removed), (r"\Folder\renamed", true, Added)]);
    // What this PC does itself comes back from Google too, and is no news.
    vfs.save(r"\own.txt", b"own").unwrap();
    vfs.wait_uploaded();
    trial.fake.state().file("last", "last.txt", TOP, b"");
    hears("only the last", &[(r"\last.txt", false, Added)]);
    vfs.join();
}

#[test]
fn what_was_changed_here_outlives_its_deletion_elsewhere() {
    let trial = Trial::new("saved");
    trial.fake.state().folder("f", "Folder", TOP);
    trial.fake.state().file("a", "a", "f", b"a");
    trial.fake.state().file("b", "b", TOP, b"b");
    let vfs = trial.start();
    let (a, b) = (vfs.resolve(r"\Folder\a").unwrap(), vfs.resolve(r"\b").unwrap());
    let (a, b) = (vfs.open(a, true).unwrap(), vfs.open(b, true).unwrap());
    let new = vfs.create(r"\Folder\new", false).unwrap();
    for handle in [&a, &b, &new] {
        vfs.write(handle, Some(0), false, b"work").unwrap();
    }
    trial.fake.state().change("f", |file| file.trashed = true);
    trial.fake.state().erase("b");
    wait("the news", || vfs.names(r"\") == ["a", "b", "new"]);
    for handle in [&a, &b, &new] {
        vfs.close(handle);
    }
    vfs.wait_uploaded();
    let tree = trial.fake.tree();
    assert_eq!(tree.keys().collect::<Vec<_>>(), ["/a", "/b", "/new"]);
    assert!(tree.values().all(|data| data.as_deref() == Some(b"work")));
    assert!(trial.told("was deleted elsewhere"));
    vfs.join();
    drop(vfs);

    // The same when only the upload finds out, as after a restart.
    let vfs = trial.start();
    trial.fake.fail("PUT /session", 1000, How::Refuse(503, ""));
    vfs.save(r"\b", b"more work").unwrap();
    vfs.join();
    drop(vfs);
    let id = trial.fake.state().named("b").last().unwrap().0.clone();
    trial.fake.state().erase(&id);
    trial.fake.state().faults.clear();
    let vfs = trial.start();
    wait("the upload", || trial.at("/b") == Some(b"more work".to_vec()));
    vfs.join();
}

#[test]
fn an_expired_upload_begins_anew_in_the_same_folder() {
    let trial = Trial::new("expired");
    trial.fake.state().folder("f", "Folder", TOP);
    let vfs = trial.start();
    trial.fake.fail("PUT /session", 1, How::Refuse(404, "notFound"));
    vfs.save(r"\Folder\a", b"data").unwrap();
    vfs.wait_uploaded();
    assert_eq!(trial.at("/Folder/a").unwrap(), b"data");
    vfs.join();
}

#[test]
fn a_full_account_is_told_and_tried_again() {
    let trial = Trial::new("full");
    trial.fake.state().quota = 10;
    let vfs = trial.start();
    vfs.save(r"\a", &bytes(100, 1)).unwrap();
    wait("the problem", || trial.told("problem: a cannot be uploaded: the Google account has no"));
    assert_eq!(vfs.waiting(), 1);
    trial.fake.state().quota = 1000;
    vfs.wait_uploaded();
    assert_eq!(trial.at("/a").unwrap(), bytes(100, 1));
    vfs.join();
}

#[test]
fn the_cache_stays_within_its_limit() {
    let mut trial = Trial::new("limit");
    trial.limit = 4 << 20;
    for i in 0..10 {
        let name = format!("{i}");
        trial.fake.state().file(&name, &name, TOP, &bytes(1_500_000, i));
    }
    let big = bytes(20_000_000, 50);
    trial.fake.state().file("big", "big", TOP, &big);
    let vfs = trial.start();
    let cached = || {
        let tree = vfs.tree();
        let contents = tree.nodes.values().filter_map(Node::content);
        contents.map(|content| content.data().parts.size()).sum::<u64>()
    };
    for i in 0..10 {
        assert!(vfs.load(&format!(r"\{i}")).unwrap() == bytes(1_500_000, i));
        assert!(cached() < 6 << 20, "{} bytes", cached());
    }
    // One file that is larger than all of the cache.
    assert!(vfs.load(r"\big").unwrap() == big);
    assert!(cached() < 6 << 20, "{} bytes", cached());
    // What waits for upload is never let go.
    trial.fake.fail("PUT /session", 1000, How::Refuse(503, ""));
    let waiting = bytes(6_000_000, 60);
    vfs.save(r"\new", &waiting).unwrap();
    assert!(vfs.load(r"\big").unwrap() == big);
    assert!(vfs.load(r"\new").unwrap() == waiting);
    trial.fake.state().faults.clear();
    vfs.wait_uploaded();
    assert!(trial.at("/new").unwrap() == waiting);
    vfs.join();
}

#[test]
fn the_cache_outlives_a_restart() {
    let mut trial = Trial::new("again");
    // Nothing is noted before the end but by the first look.
    trial.poll = Duration::from_secs(3600);
    let big = bytes(30_000_000, 1);
    let whole = |i: u32| bytes(500_000, 10 + i);
    trial.fake.state().file("big", "big", TOP, &big);
    for i in 0..5 {
        trial.fake.state().file(&format!("f{i}"), &format!("f{i}"), TOP, &whole(i));
    }
    let downloads = || trial.fake.asked(" bytes=");
    let part = |vfs: &Vfs, at: usize| {
        let mut buffer = vec![0; 100_000];
        vfs.with(r"\big", |handle| vfs.read(handle, at as u64, &mut buffer).map(drop)).unwrap();
        assert!(buffer == big[at..at + 100_000], "wrong bytes at {at}");
    };
    let vfs = trial.start();
    for i in 0..5 {
        assert!(vfs.load(&format!(r"\f{i}")).unwrap() == whole(i));
    }
    part(&vfs, 20_000_000);
    vfs.save(r"\new", b"saved here").unwrap();
    vfs.wait_uploaded();
    vfs.join();
    drop(vfs);
    assert_eq!(trial.in_cache(), (7, 7));

    // Meanwhile one is changed and one deleted, and the records of two are damaged.
    trial.fake.state().file("f1", "f1", TOP, &whole(99));
    trial.fake.state().erase("f2");
    for file in fs::read_dir(&trial.dir).unwrap().flatten().map(|file| file.path()) {
        let text = fs::read_to_string(&file).unwrap_or_default();
        if text.contains("\"id\":\"f3\"") {
            fs::write(&file, &text[..text.len() / 2]).unwrap();
        } else if text.contains("\"id\":\"f4\"") {
            fs::write(file.with_extension("data"), b"cut short").unwrap();
        }
    }
    let before = downloads();
    assert!(before >= 6);
    let vfs = trial.start();
    assert!(vfs.load(r"\f0").unwrap() == whole(0));
    assert_eq!(vfs.load(r"\new").unwrap(), b"saved here");
    part(&vfs, 20_000_000);
    assert_eq!(downloads(), before, "what was there is not fetched again");
    assert!(vfs.load(r"\f1").unwrap() == whole(99), "the old content of a changed file");
    assert_eq!(downloads(), before + 1);
    part(&vfs, 5_000_000);
    assert_eq!(vfs.load(r"\f2"), Err(NOT_FOUND));
    assert!(vfs.load(r"\f3").unwrap() == whole(3));
    assert!(vfs.load(r"\f4").unwrap() == whole(4));
    // Changed here, with its record from before, and not uploaded when the app ends.
    trial.fake.fail("PATCH /upload", 1000, How::Refuse(503, ""));
    vfs.save(r"\f0", b"changed").unwrap();
    vfs.join();
    drop(vfs);
    assert_eq!(not_uploaded(&trial.dir), 1);

    trial.fake.state().faults.clear();
    let before = downloads();
    let vfs = trial.start();
    assert_eq!(vfs.load(r"\f0").unwrap(), b"changed");
    part(&vfs, 5_000_000);
    part(&vfs, 20_000_000);
    assert_eq!(downloads(), before);
    vfs.wait_uploaded();
    assert_eq!(trial.at("/f0").unwrap(), b"changed");
    vfs.join();
    drop(vfs);

    // What no program asks for again goes first when there is no room.
    trial.limit = 1_200_000;
    trial.poll = Duration::from_millis(50);
    let vfs = trial.start();
    assert!(vfs.load(r"\f4").unwrap() == whole(4));
    let room = || fs::read_dir(&trial.dir).unwrap().flatten().filter(|f| f.path().extension().is_some_and(|e| e == RECORD)).count();
    wait("the cache to shrink", || room() <= 4);
    vfs.join();
    drop(vfs);
    let vfs = trial.start();
    let before = downloads();
    assert!(vfs.load(r"\f4").unwrap() == whole(4));
    assert_eq!(downloads(), before, "the one in use was let go");
    vfs.join();
}

#[test]
fn shortcuts_open_what_they_lead_to() {
    let trial = Trial::new("shortcuts");
    {
        let mut state = trial.fake.state();
        // Shared by others, so in none of the folders here.
        state.folder("shared", "Their folder", "");
        state.folder("sub", "sub", "shared");
        state.file("in", "in.txt", "shared", b"inside");
        state.file("deep", "deep.txt", "sub", b"deeper");
        state.file("real", "Their name.txt", "", b"real");
        state.file("closed", "closed.txt", "", b"closed");
        state.change("closed", |file| file.read_only = true);
        state.put("doc", "Plan", "application/vnd.google-apps.document", "", b"");
        state.folder("mine", "Mine", TOP);
        state.put("c1", "Folder", SHORTCUT, TOP, b"shared");
        state.put("c2", "file.txt", SHORTCUT, TOP, b"real");
        state.put("c3", "closed.txt", SHORTCUT, TOP, b"closed");
        state.put("c4", "Doc", SHORTCUT, TOP, b"doc");
        state.put("c5", "Broken", SHORTCUT, TOP, b"nothing");
        state.put("c6", "To mine", SHORTCUT, TOP, b"mine");
        state.file("here", "here.txt", "mine", b"here");
    }
    let data = |id: &str| trial.fake.state().files[id].data.clone();
    let place = |id: &str| {
        let file = trial.fake.state().files[id].clone();
        (file.name, file.parent, file.trashed)
    };
    let vfs = trial.start();
    let all = ["Broken.url", "Doc.url", "Folder", "Mine", "To mine", "closed.txt", "file.txt"];
    assert_eq!(vfs.names(r"\"), all);
    assert_eq!(vfs.load(r"\file.txt").unwrap(), b"real");
    assert!(String::from_utf8(vfs.load(r"\Doc.url").unwrap()).unwrap().contains("/doc\r\n"));
    assert!(String::from_utf8(vfs.load(r"\Broken.url").unwrap()).unwrap().contains("/c5\r\n"));
    // The shortcut itself is a link, and looks empty to who does not follow it.
    let link = vfs.resolve(r"\Folder").unwrap();
    assert!(vfs.info(link).unwrap().link && vfs.names(r"\Folder").is_empty());
    let target = vfs.target(link).unwrap();
    assert_eq!(target, r"\.shortcut-targets-by-id\shared");
    assert!(is_target(&target) && !is_target(&format!(r"{target}\sub")));
    assert!(is_target(&target.to_uppercase()));
    assert_eq!(vfs.resolve(&target.to_uppercase()), vfs.resolve(&target));
    assert_eq!(vfs.names(&target), ["in.txt", "sub"]);
    assert_eq!(vfs.load(r"\Folder\sub\deep.txt").unwrap(), b"deeper");
    assert_eq!(vfs.load(&format!(r"{target}\sub\deep.txt")).unwrap(), b"deeper");
    // One folder, seen from two sides.
    assert_eq!(vfs.resolve(r"\Mine\here.txt"), vfs.resolve(r"\To mine\here.txt"));

    // Saving goes to the file it leads to, and renaming to the shortcut.
    vfs.save(r"\file.txt", b"changed here").unwrap();
    vfs.rename_to(r"\file.txt", r"\Mine\new name.txt", false).unwrap();
    vfs.save(r"\Folder\new.txt", b"new").unwrap();
    vfs.save(r"\Folder\in.txt", b"inside, changed").unwrap();
    assert_eq!(vfs.save(r"\closed.txt", b"x"), Err(ACCESS_DENIED));
    vfs.wait_uploaded();
    assert_eq!(data("real"), b"changed here");
    assert_eq!(place("real"), ("Their name.txt".into(), "".into(), false));
    assert_eq!(place("c2"), ("new name.txt".into(), "mine".into(), false));
    assert_eq!(data("in"), b"inside, changed");
    let new = trial.fake.state().named("new.txt");
    assert_eq!((new.len(), new[0].1.parent.as_str()), (1, "shared"));
    // Programs save by way of another file.
    vfs.save(r"\Mine\temp", b"replaced").unwrap();
    vfs.rename_to(r"\Mine\temp", r"\Mine\new name.txt", true).unwrap();
    vfs.wait_uploaded();
    assert_eq!((data("real"), data("c2")), (b"replaced".to_vec(), b"real".to_vec()));

    // Changes made elsewhere.
    trial.fake.state().change("real", |file| file.data = b"theirs".to_vec());
    wait("their change", || vfs.load(r"\Mine\new name.txt").unwrap() == b"theirs");
    trial.fake.state().file("more", "more.txt", "shared", b"more");
    wait("their new file", || vfs.load(r"\Folder\more.txt").is_ok());
    trial.fake.state().change("shared", |file| file.name = "Renamed by them".into());
    trial.fake.state().file("mark", "mark", TOP, b"");
    wait("their new name", || vfs.resolve(r"\mark").is_ok());
    assert_eq!(vfs.load(r"\Folder\more.txt").unwrap(), b"more");

    // Deleting takes the shortcut only.
    vfs.remove(r"\Folder").unwrap();
    vfs.remove(r"\closed.txt").unwrap();
    vfs.remove(r"\Mine\new name.txt").unwrap();
    for id in ["c1", "c2", "c3"] {
        assert!(place(id).2, "{id} is still there");
    }
    for id in ["shared", "sub", "in", "deep", "more", "real", "closed"] {
        assert!(!place(id).2, "{id} was deleted with its shortcut");
    }
    vfs.join();
}

#[test]
fn what_was_saved_through_a_shortcut_outlives_the_file() {
    let trial = Trial::new("lost-target");
    trial.fake.state().file("real", "real", "", b"before");
    trial.fake.state().file("kept", "kept", "", b"before");
    trial.fake.state().put("c1", "one.txt", SHORTCUT, TOP, b"real");
    trial.fake.state().put("c2", "two.txt", SHORTCUT, TOP, b"kept");
    let vfs = trial.start();
    trial.fake.fail("PATCH /upload", 1000, How::Refuse(503, ""));
    vfs.save(r"\one.txt", b"after").unwrap();
    vfs.save(r"\two.txt", b"after").unwrap();
    wait("a failure", || vfs.uploads().iter().all(|upload| upload.failed > 0));
    vfs.join();
    drop(vfs);
    trial.fake.state().erase("real");
    trial.fake.state().faults.clear();
    let vfs = trial.start();
    vfs.wait_uploaded();
    assert_eq!(trial.fake.state().files["kept"].data, b"after");
    let one = trial.fake.state().named("one.txt");
    let one: Vec<_> = one.into_iter().filter(|(id, _)| id != "c1").collect();
    assert_eq!((one.len(), &one[0].1.data[..], one[0].1.parent.as_str()), (1, &b"after"[..], TOP));
    vfs.join();
}

#[test]
fn stopping_does_not_wait_for_a_network_that_hangs() {
    let trial = Trial::new("stop");
    let vfs = trial.start();
    vfs.names(r"\");
    trial.fake.state().offline = true;
    vfs.save(r"\a", b"a").unwrap();
    wait("a try", || vfs.uploads()[0].uploading);
    let start = Instant::now();
    vfs.join();
    assert!(start.elapsed() < Duration::from_secs(3));
    assert_eq!(not_uploaded(&trial.dir), 1);
}
