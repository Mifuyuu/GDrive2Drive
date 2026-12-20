use cpui_test::{Harness, Role, Setup};

use super::*;

struct View {
    gui: Gui,
    state: State,
}

impl App for View {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().children(|ui| {
            title_bar(ui, &self.gui.icon);
            self.gui.page(ui, &self.state, true);
        });
    }
}

fn view(name: &str, state: State, built_in: Option<Client>) -> Harness<View> {
    let dir = std::env::temp_dir().join(format!("g2d-gui-{name}-{}", std::process::id()));
    let paths = crate::supervisor::Paths {
        dir: dir.clone(),
        credential: format!("GDrive2Drive-test-gui-{name}"),
        google: Default::default(),
        open: |_| {},
    };
    let icon = Bitmap::from_png(include_bytes!("../../assets/icon.png")).unwrap();
    let updater = Updater::start(dir.clone(), false, || {});
    let handle = Handle::start(paths, || {});
    let gui = Gui::new(handle, updater, Settings::default(), dir, icon, built_in);
    Harness::with(Setup::new().size(520, 1500), View { gui, state })
}

fn mounted() -> State {
    let mut uploaded = Days::new();
    for ago in (0..371).filter(|ago| ago % 7 < 5 && ago % 11 != 3) {
        let bytes = 1_300_000_000 >> (ago * 5 % 13);
        uploaded.insert(win::date(ago).0, Uploaded { files: 12, bytes });
    }
    let account = Some("som•••@gmail.com".to_string());
    let storage = Some(Storage { drive: 5 << 30, other: 8 << 30, free: Some((2 << 30, 15 << 30)) });
    let status = Status::Mounted;
    State { status, signed_in: true, account, storage, uploaded, ..State::default() }
}

#[test]
fn only_connecting_is_shown_until_it_is_done() {
    let mut view = view("connect", State::default(), None);
    let expired = State { sign_in_expired: true, ..mounted() };
    let page = Some("https://example.com".to_string());
    let off = State { signed_in: true, enable_drive: page, ..State::default() };
    let signing_in = State { status: Status::SigningIn, ..State::default() };
    for (state, button) in [
        (State::default(), "Choose file…"),
        (expired, "Sign in with Google"),
        (off, "Continue"),
        (signing_in, "Cancel"),
    ] {
        view.app.state = state;
        view.frame();
        save(button, &view);
        view.get(Role::Button, button);
        for absent in ["Mount", "Unmount", "Sign out", "Open log folder"] {
            assert!(view.find(Role::Button, absent).is_none(), "{absent} beside {button}");
        }
    }
    view.app.state = State { signed_in: true, enable_drive: Some("x".into()), ..State::default() };
    view.frame();
    view.click(Role::Button, "Use another key");
    view.get(Role::Button, "Choose file…");
    view.app.state = mounted();
    view.frame();
    save("main", &view);
    view.get(Role::Button, "Unmount");
    view.get(Role::Label, "Connected as som•••@gmail.com");
    view.get(Role::Label, "13.0 GB of 15.0 GB used · 2.0 GB free");
    view.get(Role::Label, "Drive 5.0 GB");
    view.get(Role::Label, "Photos and Gmail 8.0 GB");
    view.get(Role::Label, "1.2 GB");
    view.get(Role::Label, "12 file(s)");
    let hint = "Point at a day to see it.";
    view.get(Role::Label, hint);
    view.hover(Role::Image, "Uploads per day");
    assert!(view.find(Role::Label, hint).is_none());
    save("main-pointed", &view);
    view.hover(Role::Button, "Close");
    view.advance(std::time::Duration::from_secs(1));
    save("main-close", &view);
    assert!(view.find(Role::Button, "Sign in with Google").is_none());
}

#[test]
fn an_update_is_offered_as_far_as_it_is() {
    let mut view = view("updates", mounted(), None);
    view.get(Role::Label, &format!("This is version {VERSION}."));
    let new: update::Release =
        serde_json::from_str(r#"{"version":"9.0.0","url":"","sha256":""}"#).unwrap();
    for (update, text, button) in [
        (Update::Latest, format!("Version {VERSION} is the latest."), "Check for updates"),
        (Update::Failed("No network".into()), "Cannot update. No network".into(), "Check for updates"),
        // The tests are no installed copy.
        (
            Update::Available(new.clone()),
            format!("Version 9.0.0 is available. This is {VERSION}."),
            "Open download page",
        ),
        (
            Update::Ready(new),
            "Version 9.0.0 is ready. Installing it unmounts the drive for a moment.".into(),
            "Update and restart",
        ),
    ] {
        view.app.gui.updater.set(update);
        view.frame();
        view.get(Role::Label, &text);
        view.get(Role::Button, button);
        save(&format!("update {button}"), &view);
    }
    assert!(!view.app.gui.updater.installs_on_exit());
    view.click(Role::Button, "Update and restart");
    assert!(view.app.gui.updater.installs_on_exit());
}

#[test]
fn the_terms_and_the_privacy_notice_can_be_read() {
    let mut connect = view("legal", State::default(), None);
    for (link, heading) in [("Terms", "No warranty"), ("Privacy", "Who receives data")] {
        connect.click(Role::Button, link);
        connect.settle();
        save(link, &connect);
        connect.get(Role::Label, heading);
        connect.click(Role::Button, "Done");
        connect.settle();
        assert!(connect.find(Role::Label, heading).is_none());
    }
    connect.app.state = mounted();
    connect.frame();
    save("main-all", &connect);
    connect.get(Role::Button, "Privacy");
}

#[test]
fn a_built_in_key_leaves_one_button() {
    let client = Client { id: "a".into(), secret: "b".into() };
    let mut view = view("built-in", State::default(), Some(client));
    save("built-in", &view);
    view.get(Role::Button, "Sign in with Google");
    assert!(view.find(Role::Button, "Choose file…").is_none());
    view.click(Role::Button, "Use a key of my own");
    view.get(Role::Button, "Choose file…");
    view.click(Role::Button, "Back");
    view.get(Role::Button, "Sign in with Google");
}

#[test]
fn the_queue_tells_the_state_of_each_file() {
    let upload = |name: &str, uploading, done, failed| Upload {
        name: name.into(),
        size: 3 << 20,
        uploading,
        done,
        speed: None,
        failed,
    };
    let mut uploads = vec![
        upload("a", true, Some(0.456), 1),
        upload("b", true, None, 1),
        upload("c", false, None, 0),
        upload("d", false, None, 2),
    ];
    uploads.extend((0..30).map(|i| upload(&format!("more {i}"), false, None, 0)));
    uploads[0].speed = Some(8192.0);
    let view = view("queue", State { uploads, ..mounted() }, None);
    view.get(Role::Label, "0.0 MB/s · about 4 min left");
    view.get(Role::Label, "Working out the time left…");
    for text in ["46%", "Starting", "Failed, will try again"] {
        view.get(Role::Label, &format!("3.0 MB · {text}"));
    }
    view.get(Role::Label, "and 29 more");
    // One for each that uploads, seen without scrolling in a window of the usual height.
    let bars = view.all(Role::ProgressIndicator);
    assert_eq!(bars.len(), 2);
    assert!(bars.iter().all(|bar| bar.rect().y < 600.0));
    save("queue", &view);
    for button in ["Minimize", "Maximize", "Close"] {
        view.get(Role::Button, button);
    }
}

#[test]
fn the_time_left_is_told_in_words() {
    let told = [0.0, 60.0, 61.0, 3540.0, 3541.0, 5400.0].map(time_left);
    let minute = "less than a minute left";
    let others = ["about 2 min left", "about 59 min left", "about 1 h 0 min left", "about 1 h 30 min left"];
    assert_eq!(told[..2], [minute, minute]);
    assert_eq!(told[2..], others);
}

#[test]
fn the_theme_can_be_chosen() {
    let mut view = view("theme", mounted(), None);
    // As in the app; here both are the light one at first.
    view.ctx.set_themes(Theme::light(), Theme::dark());
    for (name, dark) in [("Dark", Some(true)), ("Light", Some(false)), ("Dark", Some(true))] {
        view.click(Role::RadioButton, name);
        view.settle();
        assert_eq!(Some(view.ctx.theme().is_dark()), dark);
        assert_eq!(view.app.gui.settings.dark, dark);
        save(&format!("theme {name}"), &view);
    }
    view.click(Role::RadioButton, "System");
    assert_eq!(view.app.gui.settings.dark, None);
}

#[test]
fn both_parts_of_the_storage_show_however_small() {
    let ends = |drive, other| {
        storage_ends(&Storage { drive, other, free: None }, 1000, 100.0)
    };
    assert_eq!(ends(0, 0), (0.0, 0.0));
    assert_eq!(ends(200, 300), (20.0, 50.0));
    assert_eq!(ends(1, 1), (6.0, 12.0));
    for (first, second) in [ends(999, 1), ends(1, 999), ends(3000, 1000)] {
        assert!(first > 5.0 && second - first > 5.0 && (second - 100.0).abs() < 0.01);
    }
    let (drive, other, total) = (613 << 20, 1945 << 20, 5 << 40);
    let storage = Some(Storage { drive, other, free: Some((total - drive - other, total)) });
    let view = view("storage", State { storage, ..mounted() }, None);
    save("main-storage", &view);
    view.get(Role::Label, "2.5 GB of 5.0 TB used · 5.0 TB free");
}

#[test]
fn a_day_with_more_uploads_is_stronger() {
    let levels = [0, 1, 10 << 20, 100 << 20, 1 << 30, 5 << 30].map(level);
    assert_eq!(levels, [0, 1, 2, 3, 4, 5]);
    assert_eq!(level((10 << 20) - 1), 1);
}

#[test]
fn the_drive_settings_are_locked_while_mounted() {
    let view = view("locked", mounted(), None);
    assert!(view.find(Role::Button, "Unmount").is_some());
    assert!(!view.get(Role::Button, "Open in File Explorer").node.is_disabled());
    assert!(!view.get(Role::Button, "Sign out").node.is_disabled());
}

fn save(name: &str, view: &Harness<View>) {
    let Some(folder) = std::env::var_os("G2D_PICTURES") else { return };
    let picture = view.snapshot();
    let mut file = format!("P6 {} {} 255\n", picture.width, picture.height).into_bytes();
    file.extend(picture.pixels.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]));
    let name = name.replace([' ', '…'], "");
    std::fs::write(Path::new(&folder).join(name).with_extension("ppm"), file).unwrap();
}
