use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use super::*;
use crate::fake::{How, ROOT, SHORTCUT};
use crate::vfs::tests::{Trial, bytes, wait};

fn mount(trial: &Trial) -> (Mount, PathBuf) {
    // Two tests at once could both get a letter, and one would see the drive of the other.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    // Other programs take letters too.
    for letter in ('M'..='Z').rev().filter(|letter| !win::drive_exists(*letter)) {
        if let Ok(mount) = Mount::new(trial.start(), letter) {
            let root = PathBuf::from(format!("{letter}:\\"));
            wait("the drive", || root.exists());
            return (mount, root);
        }
    }
    panic!("no drive could be mounted");
}

/// Every file and folder below a folder, by path, with its content.
fn tree(root: &Path) -> Tree {
    let mut tree = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            let content = path.is_file().then(|| fs::read(&path).unwrap());
            if content.is_none() {
                folders.push(path);
            }
            tree.insert(format!("/{name}"), content);
        }
    }
    tree
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn windows_programs_can_use_the_drive() {
    let trial = Trial::new("windows");
    let big = bytes(5_000_000, 1);
    trial.fake.state().folder("f", "โฟลเดอร์", ROOT);
    trial.fake.state().file("big", "big file.bin", "f", &big);
    for i in 0..700 {
        trial.fake.state().file(&format!("m{i:03}"), &format!("many {i:03} {}", "x".repeat(60)), ROOT, b"");
    }
    let (mount, root) = mount(&trial);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 701, "a long list comes in several parts");
    assert!(fs::read(root.join("โฟลเดอร์").join("BIG file.bin")).unwrap() == big);

    fs::create_dir_all(root.join(r"a\b\c")).unwrap();
    fs::write(root.join(r"a\b\c\one.txt"), "one").unwrap();
    fs::copy(root.join(r"a\b\c\one.txt"), root.join(r"a\two.txt")).unwrap();
    fs::rename(root.join(r"a\b"), root.join(r"a\d")).unwrap();
    let mut file = OpenOptions::new().append(true).open(root.join(r"a\two.txt")).unwrap();
    file.write_all(b" and two").unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    file.set_modified(time).unwrap();
    drop(file);
    let two = fs::metadata(root.join(r"a\two.txt")).unwrap();
    assert_eq!((two.len(), two.modified().unwrap()), (11, time));

    let mut file = File::options().read(true).write(true).open(root.join(r"a\two.txt")).unwrap();
    file.seek(SeekFrom::Start(4)).unwrap();
    file.write_all(b"AND").unwrap();
    file.set_len(9).unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut text = String::new();
    file.read_to_string(&mut text).unwrap();
    assert_eq!(text, "one AND t");
    drop(file);

    assert!(fs::remove_dir(root.join("a")).is_err(), "it is not empty");
    fs::remove_file(root.join(r"a\d\c\one.txt")).unwrap();
    fs::remove_dir_all(root.join(r"a\d")).unwrap();
    assert!(!root.join(r"a\d").exists());
    assert!(fs::read(root.join("nothing")).is_err());
    mount.vfs().wait_uploaded();
    let on_drive = trial.fake.tree();
    assert_eq!(on_drive["/a/two.txt"].as_deref(), Some(&b"one AND t"[..]));
    assert_eq!(on_drive.keys().filter(|path| path.starts_with("/a")).count(), 2);
    let letter = root.to_string_lossy().chars().next().unwrap();
    drop(mount);
    assert!(!win::drive_exists(letter));
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn other_programs_understand_the_drive() {
    let trial = Trial::new("programs");
    let (mount, root) = mount(&trial);
    let run = |command: &str| {
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", command])
            .current_dir(&root)
            .output()
            .unwrap();
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && errors.is_empty(), "{command}: {errors}");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let drive = root.display();
    assert_eq!(run(&format!("(Get-PSDrive {}).Name", &drive.to_string()[..1])), drive.to_string()[..1]);
    let volume = format!("(New-Object IO.DriveInfo '{drive}') | % {{ $_.VolumeLabel + $_.IsReady }}");
    assert_eq!(run(&volume), "Google DriveTrue");
    run("Set-Content a.txt hello; Copy-Item a.txt b.txt; Move-Item b.txt c.txt; Remove-Item a.txt");
    assert_eq!(run("(Get-ChildItem).Name"), "c.txt");
    // A file mapped into memory, as databases and compilers use them.
    let mapped = "$f=[IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile(\"$pwd\\map.bin\",'Create','m',100000); \
                  $v=$f.CreateViewAccessor(); $v.Write(70000,[int]12345); $v.Flush(); $v.Dispose(); $f.Dispose()";
    run(mapped);
    let icacls = run("(Get-Acl c.txt).Access.Count");
    assert_eq!(icacls, "3");
    mount.vfs().wait_uploaded();
    let on_drive = trial.fake.tree();
    assert_eq!(on_drive["/c.txt"].as_deref(), Some(&b"hello\r\n"[..]));
    let map = on_drive["/map.bin"].as_ref().unwrap();
    assert_eq!((map.len(), &map[70000..70004]), (100_000, &12345i32.to_le_bytes()[..]));
}

/// What Explorer listens to, so that its windows follow what happens elsewhere.
#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn windows_hears_of_changes_made_elsewhere() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::ReadDirectoryChangesW;

    let trial = Trial::new("heard");
    trial.fake.state().folder("f", "Folder", ROOT);
    trial.fake.state().file("old", "old.txt", "f", b"old");
    let (mount, root) = mount(&trial);
    let folder = root.join("Folder");
    assert_eq!(fs::read(folder.join("old.txt")).unwrap(), b"old");
    let heard: Arc<Mutex<Vec<(u32, String)>>> = Arc::default();
    let ears = heard.clone();
    let watched = OpenOptions::new().read(true).custom_flags(0x0200_0000).open(&folder).unwrap();
    std::thread::spawn(move || {
        let mut buffer = [0u32; 4096];
        let mut size = 0;
        while unsafe {
            let out = buffer.as_mut_ptr() as *mut c_void;
            let handle = watched.as_raw_handle();
            ReadDirectoryChangesW(handle, out, 16384, 0, 0x1F, &mut size, null_mut(), None) != 0
        } && size > 0
        {
            let mut at = 0;
            loop {
                let (next, action, length) = (buffer[at], buffer[at + 1], buffer[at + 2] as usize / 2);
                let units: Vec<u16> = buffer[at + 3..].iter()
                    .flat_map(|two| [*two as u16, (*two >> 16) as u16]).take(length).collect();
                ears.lock().unwrap().push((action, String::from_utf16(&units).unwrap()));
                if next == 0 {
                    break;
                }
                at += next as usize / 4;
            }
        }
    });
    let hears = |action: u32, name: &str| {
        let what = format!("{action} {name}");
        wait(&what, || heard.lock().unwrap().iter().any(|(a, n)| *a == action && n.eq_ignore_ascii_case(name)));
    };
    // The listener may not listen yet, so the first comes again until it is heard.
    let mut i = 0;
    wait("the first", || {
        i += 1;
        trial.fake.state().file(&format!("first{i}"), &format!("first{i}"), "f", b"");
        std::thread::sleep(Duration::from_millis(150));
        !heard.lock().unwrap().is_empty()
    });
    trial.fake.state().file("new", "ใหม่.txt", "f", b"new");
    hears(1, "ใหม่.txt");
    trial.fake.state().file("old", "old.txt", "f", b"changed");
    hears(3, "old.txt");
    assert_eq!(fs::read(folder.join("old.txt")).unwrap(), b"changed");
    trial.fake.state().change("old", |file| file.trashed = true);
    hears(2, "old.txt");
    assert!(!folder.join("old.txt").exists());
    // Many at once, while files here get new names.
    for i in 0..300 {
        trial.fake.state().file(&format!("many{i}"), &format!("many {i} {}", "x".repeat(80)), "f", b"");
        fs::write(root.join("here"), "x").unwrap();
        fs::rename(root.join("here"), root.join("there")).unwrap();
    }
    for i in [0, 150, 299] {
        hears(1, &format!("many {i} {}", "x".repeat(80)));
    }
    mount.vfs().wait_uploaded();
    // The listener is left to itself, as Windows does not wake it when the drive goes.
    drop(mount);
}

/// Deleting a shortcut to a folder, in all the ways programs do it, must spare what is in there.
#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn other_programs_delete_a_shortcut_and_not_its_folder() {
    let trial = Trial::new("links");
    {
        let mut state = trial.fake.state();
        state.folder("shared", "Theirs", "");
        state.folder("sub", "sub", "shared");
        state.file("in", "in.txt", "shared", b"inside");
        state.file("deep", "deep.txt", "sub", b"deeper");
        for i in 0..12 {
            state.folder(&format!("f{i}"), &format!("f{i}"), ROOT);
            state.put(&format!("c{i}"), "link", SHORTCUT, &format!("f{i}"), b"shared");
        }
    }
    let (mount, root) = mount(&trial);
    let spared = |what: &str| {
        let state = trial.fake.state();
        let all = ["shared", "sub", "in", "deep"].iter().all(|id| !state.files[*id].trashed);
        assert!(all, "{what} deleted what the shortcut leads to:\n{:#?}", state.log);
    };
    let link = |i: usize| root.join(format!("f{i}")).join("link");
    // It opens as a folder, also for who asks where it leads.
    assert_eq!(fs::read(link(0).join("in.txt")).unwrap(), b"inside");
    assert_eq!(fs::read(link(0).join(r"sub\deep.txt")).unwrap(), b"deeper");
    assert_eq!(fs::read_dir(link(0)).unwrap().count(), 2);
    assert!(fs::symlink_metadata(link(0)).unwrap().is_symlink());
    assert!(fs::metadata(link(0)).unwrap().is_dir());
    assert_eq!(fs::read_link(link(0)).unwrap(), PathBuf::from(r"\.shortcut-targets-by-id\shared"));
    fs::write(link(0).join("new.txt"), "new").unwrap();
    fs::rename(link(0).join("new.txt"), link(0).join(r"sub\moved.txt")).unwrap();
    mount.vfs().wait_uploaded();
    assert_eq!(trial.fake.state().named("moved.txt")[0].1.parent, "sub");

    let run = |program: &str, arguments: &[&str]| {
        let output = std::process::Command::new(program).args(arguments).output().unwrap();
        let text = [output.stdout, output.stderr].map(|text| String::from_utf8_lossy(&text).into_owned());
        spared(&format!("{program} {arguments:?}"));
        text.concat()
    };
    let powershell = |command: String| run("powershell", &["-NoProfile", "-Command", &command]);
    let gone = |path: PathBuf, said: String| {
        assert!(fs::symlink_metadata(&path).is_err(), "{} is still there: {said}", path.display());
    };
    let path = |i: usize| link(i).display().to_string();
    let folder = |i: usize| root.join(format!("f{i}")).display().to_string();
    let names = powershell(format!("(Get-ChildItem '{}' | Sort-Object Name).Name -join ','", path(0)));
    assert_eq!(names.trim(), "in.txt,sub");
    assert!(run("cmd", &["/c", "type", &format!(r"{}\in.txt", path(0))]).contains("inside"));

    gone(link(0), run("cmd", &["/c", "rd", "/s", "/q", &path(0)]));
    gone(root.join("f1"), run("cmd", &["/c", "rd", "/s", "/q", &folder(1)]));
    run("cmd", &["/c", "del", "/s", "/q", &folder(2)]);
    gone(root.join("f3"), powershell(format!("Remove-Item -Recurse -Force '{}'", folder(3))));
    gone(root.join("f4"), powershell(format!("[IO.Directory]::Delete('{}', $true)", folder(4))));
    gone(link(5), powershell(format!("[IO.Directory]::Delete('{}', $true)", path(5))));
    // The engine of Explorer, without its questions.
    let shell = |path: String, how: &str| {
        powershell(format!(
            "Add-Type -AssemblyName Microsoft.VisualBasic; \
             [Microsoft.VisualBasic.FileIO.FileSystem]::DeleteDirectory('{path}', \
             'OnlyErrorDialogs', '{how}')"
        ))
    };
    gone(link(6), shell(path(6), "DeletePermanently"));
    gone(root.join("f7"), shell(folder(7), "DeletePermanently"));
    gone(link(8), shell(path(8), "SendToRecycleBin"));
    gone(root.join("f9"), shell(folder(9), "SendToRecycleBin"));
    fs::remove_dir_all(root.join("f10")).unwrap();
    gone(root.join("f10"), String::new());
    // Not by the place where the folder itself is, either.
    let target = root.join(r".shortcut-targets-by-id\shared");
    assert!(fs::remove_dir(&target).is_err() && fs::rename(&target, root.join("x")).is_err());
    fs::rename(link(11), root.join("renamed")).unwrap();
    assert_eq!(fs::read(root.join(r"renamed\in.txt")).unwrap(), b"inside");
    fs::remove_dir(root.join("renamed")).unwrap();
    spared("the end");
    assert_eq!(trial.fake.state().files["shared"].name, "Theirs");
}

/// A small generator of numbers that are the same in every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % sides as u64) as usize
    }
}

/// Does one random thing, and says how it ended.
fn act(root: &Path, kind: usize, a: &str, b: &str, place: usize, data: &[u8]) -> (bool, String) {
    let (one, two) = (root.join(a), root.join(b));
    let done = match kind {
        0 | 1 => fs::write(&one, data),
        2 => fs::create_dir(&one),
        3 => fs::rename(&one, &two),
        4 => fs::remove_file(&one),
        5 => fs::remove_dir(&one),
        6 => OpenOptions::new().append(true).open(&one).and_then(|mut file| file.write_all(data)),
        7 => OpenOptions::new().write(true).open(&one).and_then(|mut file| {
            file.seek(SeekFrom::Start(place as u64))?;
            file.write_all(data)
        }),
        8 => OpenOptions::new().write(true).open(&one).and_then(|file| file.set_len(place as u64)),
        9 => fs::copy(&one, &two).map(drop),
        _ => fs::read(&one).map(|data| assert!(data.len() < 2_000_000)),
    };
    (done.is_ok(), format!("{done:?}"))
}

type Tree = BTreeMap<String, Option<Vec<u8>>>;

/// Ends the test if two trees differ, with all that helps to find out why.
fn same(trial: &Trial, what: &str, plain: &Tree, other: &Tree) {
    if plain == other {
        return;
    }
    let size = |tree: &Tree, path: &String| tree.get(path).map(|data| data.as_ref().map(Vec::len));
    let paths = plain.keys().chain(other.keys()).filter(|path| plain.get(*path) != other.get(*path));
    let paths: Vec<String> = paths
        .map(|path| format!("{path}: {:?}, not {:?}", size(other, path), size(plain, path)))
        .collect();
    panic!("{what}: {paths:#?}\n{}", past(trial));
}

fn past(trial: &Trial) -> String {
    let log = trial.fake.state().log.clone();
    let log: Vec<&String> = log.iter().filter(|line| !line.contains("/changes") && !line.contains("GET /drive/v3/files ")).collect();
    let log = &log[log.len().saturating_sub(120)..];
    format!("{:#?}\n{log:#?}", trial.news.lock().unwrap())
}

/// The same random work on the drive and on an ordinary folder must come out the same: on the
/// drive, at Google, and on a drive that starts anew.
#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn the_drive_behaves_like_an_ordinary_folder() {
    behaves_like_an_ordinary_folder("model", ROOT);
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn a_shortcut_behaves_like_an_ordinary_folder() {
    behaves_like_an_ordinary_folder("model2", "shared");
}

fn behaves_like_an_ordinary_folder(name: &str, folder: &str) {
    let trial = Trial::new(name);
    let mount = |trial: &Trial| {
        let (mount, root) = mount(trial);
        (mount, if folder == ROOT { root } else { root.join("link") })
    };
    if folder != ROOT {
        trial.fake.state().folder(folder, "Theirs", "");
        trial.fake.state().put("cut", "link", SHORTCUT, ROOT, folder.as_bytes());
    }
    let plain = std::env::temp_dir().join(format!("g2d-plain-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&plain);
    fs::create_dir_all(&plain).unwrap();
    let names = ["a", "B.txt", "ค", "d", r"d\a", r"d\B.txt", r"d\e", r"d\e\a", r"d\e\x y.bin", "f"];
    let seed = std::env::var("G2D_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(20_261_220);
    let mut dice = Dice(seed);
    let mut mounted = mount(&trial);
    for round in 0..6 {
        for step in 0..120 {
            let (a, b) = (names[dice.roll(names.len())], names[dice.roll(names.len())]);
            let (kind, place) = (dice.roll(11), dice.roll(200_000));
            let size = [0, 10, 5000, 150_000, 400_000][dice.roll(5)];
            let data = bytes(size, dice.roll(1 << 30) as u32);
            // NTFS lets a file take the place of an empty folder, if asked in the way of POSIX.
            let over_folder = kind == 3 && plain.join(b).is_dir();
            if over_folder || (a == b && matches!(kind, 3 | 9)) {
                continue;
            }
            // Now and then the network fails for a moment.
            if dice.roll(25) == 0 {
                let on = ["PUT /session", "GET /drive", "POST /", "PATCH /"][dice.roll(4)];
                let how = [How::LoseAnswer, How::Cut(5000), How::Refuse(503, "")][dice.roll(3)].clone();
                trial.fake.fail(on, 1, how);
            }
            trial.fake.state().log.push(format!("# {step}: {kind} {a} {b} {size} {place}"));
            let here = act(&plain, kind, a, b, place, &data);
            let there = act(&mounted.1, kind, a, b, place, &data);
            let step = format!("seed {seed}, round {round}, step {step}: {kind} {a} {b}");
            assert_eq!(here.0, there.0, "{step}: {here:?} {there:?}\n{}", past(&trial));
        }
        let expected = tree(&plain);
        same(&trial, &format!("seed {seed}: the drive in {round}"), &expected, &tree(&mounted.1));
        if round % 2 == 0 {
            mounted.0.vfs().wait_uploaded();
            same(&trial, &format!("seed {seed}: Google in {round}"), &expected, &trial.fake.tree_of(folder));
        }
        // Also with files that were not uploaded yet.
        drop(mounted);
        // Five in a row make a mount fail, which the app then tries again, and this test does not.
        trial.fake.state().faults.retain(|fault| fault.times > 0);
        trial.fake.state().faults.truncate(2);
        mounted = mount(&trial);
        same(&trial, &format!("seed {seed}: after {round}"), &expected, &tree(&mounted.1));
    }
    mounted.0.vfs().wait_uploaded();
    same(&trial, &format!("seed {seed}: Google at the end"), &tree(&plain), &trial.fake.tree_of(folder));
    drop(mounted);
    fs::remove_dir_all(plain).unwrap();
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn many_programs_at_once_do_not_disturb_each_other() {
    let trial = Trial::new("many");
    trial.fake.state().delay = Duration::from_millis(3);
    let (mount, root) = mount(&trial);
    std::thread::scope(|threads| {
        for worker in 0..8 {
            let root = &root;
            threads.spawn(move || {
                let folder = root.join(format!("worker {worker}"));
                fs::create_dir(&folder).unwrap();
                for i in 0..15 {
                    let data = bytes(1000 * (i + 1) * (worker + 1), (worker * 100 + i) as u32);
                    let (new, done) = (folder.join("new.tmp"), folder.join(format!("{i}.bin")));
                    fs::write(&new, &data).unwrap();
                    fs::rename(&new, &done).unwrap();
                    assert!(fs::read(&done).unwrap() == data);
                    if i % 3 == 0 {
                        fs::remove_file(&done).unwrap();
                    }
                    assert!(fs::read_dir(root).unwrap().count() > 0);
                }
            });
        }
    });
    mount.vfs().wait_uploaded();
    let on_drive = trial.fake.tree();
    assert_eq!(on_drive.len(), 8 + 8 * 10);
    for worker in 0..8 {
        for i in (0..15).filter(|i| i % 3 != 0) {
            let data = bytes(1000 * (i + 1) * (worker + 1), (worker * 100 + i) as u32);
            assert!(on_drive[&format!("/worker {worker}/{i}.bin")].as_ref() == Some(&data));
        }
    }
    assert!(tree(&root) == on_drive);
}

/// The program that the test below kills. It has a Google that takes no uploads.
#[test]
#[ignore = "part of the test below"]
fn killed_program() {
    let Some(dir) = std::env::var_os("G2D_KILLED").map(PathBuf::from) else { return };
    let mut trial = Trial::new("killed-program");
    trial.dir = dir.join("cache");
    trial.fake.fail("PUT /session", u32::MAX, How::Refuse(503, ""));
    trial.fake.state().file("old", "old.bin", ROOT, &bytes(3_000_000, 50));
    let (_mount, root) = mount(&trial);
    fs::write(dir.join("new"), root.to_string_lossy().as_bytes()).unwrap();
    fs::rename(dir.join("new"), dir.join("drive")).unwrap();
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
#[ignore = "needs WinFsp and a free drive letter"]
fn files_survive_when_the_app_is_killed() {
    let mut trial = Trial::new("killed");
    let dir = trial.dir.clone();
    fs::create_dir_all(&dir).unwrap();
    let mut program = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "winfsp::tests::killed_program"])
        .env("G2D_KILLED", &dir)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    wait("the other program", || dir.join("drive").exists());
    let root = PathBuf::from(fs::read_to_string(dir.join("drive")).unwrap());
    let files: Vec<Vec<u8>> = (0..20).map(|i| bytes(1 << i, i)).collect();
    for (i, data) in files.iter().enumerate() {
        fs::write(root.join(format!("{i}.bin")), data).unwrap();
    }
    let old = bytes(3_000_000, 50);
    assert!(fs::read(root.join("old.bin")).unwrap() == old);
    let recorded = || fs::read_dir(dir.join("cache")).unwrap().flatten().any(|file| {
        fs::read_to_string(file.path()).is_ok_and(|text| text.contains("[[0,3000000]]"))
    });
    wait("the record of what is cached", recorded);
    // One is still open, and half written.
    let mut open = File::create(root.join("open.bin")).unwrap();
    open.write_all(b"the first half").unwrap();
    program.kill().unwrap();
    program.wait().unwrap();
    drop(open);
    wait("the drive to go", || !root.exists());

    trial.dir = dir.join("cache");
    // As the real Google, it never gives out an ID that the other program got.
    trial.fake.state().next = 100_000;
    trial.fake.state().file("old", "old.bin", ROOT, &old);
    let (mount, root) = self::mount(&trial);
    for (i, data) in files.iter().enumerate() {
        assert!(fs::read(root.join(format!("{i}.bin"))).unwrap() == *data, "{i} is damaged");
    }
    assert_eq!(fs::read(root.join("open.bin")).unwrap(), b"the first half");
    assert!(fs::read(root.join("old.bin")).unwrap() == old);
    assert_eq!(trial.fake.asked(" bytes="), 0, "what was cached is fetched again");
    mount.vfs().wait_uploaded();
    let on_drive = trial.fake.tree();
    assert_eq!(on_drive.len(), 22);
    for (i, data) in files.iter().enumerate() {
        assert!(on_drive[&format!("/{i}.bin")].as_ref() == Some(data));
    }
    drop(mount);
    fs::remove_dir_all(dir).unwrap();
}

/// With the Google account that is signed in to the app, inside one folder that ends in the trash.
#[test]
#[ignore = "needs a real account, and G2D_REAL=1 to allow it"]
fn the_real_google_drive_works_like_the_stand_in() {
    if std::env::var("G2D_REAL").as_deref() != Ok("1") {
        return;
    }
    let cache = std::env::temp_dir().join(format!("g2d-real-{}", std::process::id()));
    let letter = ('M'..='Z').rev().find(|letter| !win::drive_exists(*letter)).unwrap();
    let root = PathBuf::from(format!("{letter}:\\"));
    let connect = || {
        let account = crate::sign_in::Account::saved("GDrive2Drive/google").unwrap();
        crate::drive::Drive::new(Default::default(), account, Arc::default()).unwrap()
    };
    let start = || {
        let drive = connect();
        let options = vfs::Options {
            dir: cache.clone(),
            limit: 1 << 30,
            spare: 1 << 30,
            delay: Duration::from_secs(1),
            poll: Duration::from_secs(5),
        };
        let tell = |news| match news {
            vfs::News::Log(line) | vfs::News::Problem(line) => eprintln!("{line}"),
            _ => {}
        };
        Mount::new(Vfs::start(drive, options, tell).unwrap(), letter).unwrap()
    };
    // The real network may be slow.
    let uploaded = |mount: &Mount| {
        let until = std::time::Instant::now() + Duration::from_secs(600);
        while mount.vfs().waiting() > 0 {
            assert!(std::time::Instant::now() < until, "not uploaded after 10 minutes");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    // So that the next start gets everything from Google.
    let empty_cache = || {
        assert_eq!(vfs::not_uploaded(&cache), 0);
        fs::remove_dir_all(&cache).unwrap();
    };
    let name = format!("GDrive2Drive test {}", win::now());
    let folder = root.join(&name);
    let mount = start();
    fs::create_dir(&folder).unwrap();
    let sizes = [0, 1, 300_000, 20_000_000];
    for (i, size) in sizes.into_iter().enumerate() {
        fs::write(folder.join(format!("ไฟล์ {i}.bin")), bytes(size, i as u32)).unwrap();
    }
    uploaded(&mount);
    drop(mount);
    empty_cache();
    let mount = start();
    let file = |i: usize| folder.join(format!("ไฟล์ {i}.bin"));
    for (i, size) in sizes.into_iter().enumerate() {
        assert!(fs::read(file(i)).unwrap() == bytes(size, i as u32), "{i} is damaged");
    }
    // Changed in the middle, replaced by another file, renamed, moved and deleted.
    let mut open = OpenOptions::new().write(true).open(file(3)).unwrap();
    open.seek(SeekFrom::Start(10_000_000)).unwrap();
    open.write_all(b"changed").unwrap();
    drop(open);
    fs::write(folder.join("new.tmp"), "the next version").unwrap();
    fs::rename(folder.join("new.tmp"), file(2)).unwrap();
    fs::create_dir(folder.join("inside")).unwrap();
    fs::rename(file(1), folder.join(r"inside\moved.bin")).unwrap();
    fs::remove_file(file(0)).unwrap();
    uploaded(&mount);
    drop(mount);
    empty_cache();
    let mount = start();
    let mut expected = bytes(20_000_000, 3);
    expected[10_000_000..10_000_007].copy_from_slice(b"changed");
    let found = tree(&folder);
    let names: Vec<&str> = found.keys().map(String::as_str).collect();
    assert_eq!(names, ["/inside", "/inside/moved.bin", "/ไฟล์ 2.bin", "/ไฟล์ 3.bin"]);
    assert!(found["/ไฟล์ 3.bin"].as_ref() == Some(&expected));
    assert_eq!(found["/ไฟล์ 2.bin"].as_deref(), Some(&b"the next version"[..]));
    assert_eq!(found["/inside/moved.bin"].as_ref(), Some(&bytes(1, 1)));
    drop(mount);

    // What was read is there after a restart, and shortcuts to a folder and a file work.
    let drive = connect();
    let inside = |parent: &str| drive.list(parent).unwrap();
    let id = |parent: &str, name: &str| {
        inside(parent).into_iter().find(|entry| entry.name == name).unwrap().id
    };
    let home = id(&drive.root().unwrap(), &name);
    let (target_folder, target_file) = (id(&home, "inside"), id(&home, "ไฟล์ 2.bin"));
    drive.create_shortcut("to folder", &home, &target_folder).unwrap();
    drive.create_shortcut("to file.bin", &home, &target_file).unwrap();
    let mount = start();
    assert!(fs::read(file(3)).unwrap() == expected);
    assert_eq!(mount.vfs().fetched(), 0, "the cache was not used again");
    let (link, copy) = (folder.join("to folder"), folder.join("to file.bin"));
    assert_eq!(fs::read(link.join("moved.bin")).unwrap(), bytes(1, 1));
    assert_eq!(fs::read(&copy).unwrap(), b"the next version");
    fs::write(&copy, "saved through a shortcut").unwrap();
    fs::write(link.join("added.txt"), "added").unwrap();
    uploaded(&mount);
    fs::remove_file(&copy).unwrap();
    fs::remove_dir_all(&link).unwrap();
    drop(mount);
    empty_cache();
    let mount = start();
    let found = tree(&folder);
    let names: Vec<&str> = found.keys().map(String::as_str).collect();
    let expected = ["/inside", "/inside/added.txt", "/inside/moved.bin", "/ไฟล์ 2.bin", "/ไฟล์ 3.bin"];
    assert_eq!(names, expected, "deleting a shortcut spares what it leads to");
    assert_eq!(found["/ไฟล์ 2.bin"].as_deref(), Some(&b"saved through a shortcut"[..]));

    fs::remove_dir_all(&folder).unwrap();
    assert!(!folder.exists());
    drop(mount);
    fs::remove_dir_all(cache).unwrap();
}
