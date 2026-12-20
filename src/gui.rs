//! The settings window.

use std::path::{Path, PathBuf};
use std::process;

use cpui::{App, Appearance, Bitmap, Color, FileDialog, Font, IconName, Rect, Sizing, Theme, Ui};

use crate::drive::Storage;
use crate::sign_in::Client;
use crate::supervisor::{
    Command, Days, Handle, Settings, State, Status, Uploaded,
};
use crate::update::{self, Update, Updater, VERSION};
use crate::vfs::Upload;
use crate::{BACKGROUND, NAME, win, winfsp};

/// Google's page that makes a project only its owner can use: no review and no weekly sign-in.
const PERSONAL_PROJECT: &str = "https://console.cloud.google.com/auth/overview/personal";
const WHITE: Color = Color::hex(0xffffff);
const ACCOUNT_ACCESS: &str = "https://myaccount.google.com/connections";

pub struct Gui {
    pub handle: Handle,
    updater: Updater,
    settings: Settings,
    folder: PathBuf,
    autostart: bool,
    icon: Bitmap,
    built_in: Option<Client>,
    /// What is being pasted.
    client: Client,
    /// The user wants a client of their own in place of the saved or built-in one.
    other_client: bool,
    /// A problem of the window itself, such as a setting Windows refused.
    problem: Option<String>,
}

pub fn status_text(status: Status) -> &'static str {
    match status {
        Status::Stopped => "Not mounted",
        Status::SigningIn => "Waiting for sign-in",
        Status::Starting => "Mounting",
        Status::Mounted => "Mounted",
        Status::Retrying => "Trying again",
        Status::Stopping => "Unmounting",
    }
}

pub fn appearance(settings: &Settings) -> Appearance {
    match settings.dark {
        None => Appearance::System,
        Some(false) => Appearance::Light,
        Some(true) => Appearance::Dark,
    }
}

fn size(bytes: u64) -> String {
    let megabytes = bytes as f64 / f64::from(1 << 20);
    if megabytes < 1000.0 {
        format!("{megabytes:.1} MB")
    } else if megabytes < 1000.0 * 1024.0 {
        format!("{:.1} GB", megabytes / 1024.0)
    } else {
        format!("{:.1} TB", megabytes / f64::from(1 << 20))
    }
}

fn time_left(seconds: f64) -> String {
    let minutes = (seconds / 60.0).ceil() as u64;
    match minutes {
        0 | 1 => "less than a minute left".into(),
        2..60 => format!("about {minutes} min left"),
        _ => format!("about {} h {} min left", minutes / 60, minutes % 60),
    }
}

/// Where the part of Drive and the part of the others end on a bar of `width`. However little it
/// is, what is used shows.
fn storage_ends(storage: &Storage, total: u64, width: f32) -> (f32, f32) {
    let total = total.max(storage.drive + storage.other).max(1) as f32;
    let part = |bytes: u64| {
        if bytes == 0 { 0.0 } else { (bytes as f32 / total * width).max(6.0) }
    };
    let (drive, other) = (part(storage.drive), part(storage.other));
    let fit = (width / (drive + other)).min(1.0);
    (drive * fit, (drive + other) * fit)
}

/// The storage of the account as one bar with a color for each part, as Google Drive shows it.
fn storage_bar(ui: &mut Ui<'_>, storage: &Storage) {
    const R: f32 = 4.0;
    let (blue, yellow) = (Color::hex(0x3b82f6), Color::hex(0xfbbc04));
    let Storage { drive, other, free } = *storage;
    if let Some((free, total)) = free {
        let used = size(drive + other);
        ui.text(format_args!("{used} of {} used · {} free", size(total), size(free)));
        ui.canvas(Sizing::FILL, 2.0 * R).aria_label("Storage used").paint(|p| {
            let width = p.size().0;
            let (first, second) = storage_ends(storage, total, width);
            let track = p.theme().foreground.alpha(0.1);
            p.rounded(Rect::new(0.0, 0.0, width, 2.0 * R), R, track);
            if other > 0 {
                // It begins under the round end of the blue part, which lies on top.
                let (from, start) = if drive > 0 { (first - R, 0.0) } else { (0.0, R) };
                let rest = Rect::new(from, 0.0, second - from, 2.0 * R);
                p.rounded(rest, [start, R, R, start], yellow);
            }
            p.rounded(Rect::new(0.0, 0.0, first, 2.0 * R), R, blue);
        });
    }
    ui.flow().w_fill().gap(12).children(|ui| {
        for (color, name, bytes) in [(blue, "Drive", drive), (yellow, "Photos and Gmail", other)] {
            ui.row().gap(6).children(|ui| {
                ui.canvas(8, 8).paint(|p| p.rounded(Rect::new(0.0, 0.0, 8.0, 8.0), R, color));
                ui.text(format_args!("{name} {}", size(bytes))).text_sm().muted();
            });
        }
    });
}

fn heading(ui: &mut Ui<'_>, icon: IconName, text: &str) {
    ui.row().gap(8).children(|ui| {
        ui.icon(icon);
        ui.text(text).font_semibold();
    });
}

/// How strong the color of a day is, from 0 for no uploads to 5.
fn level(bytes: u64) -> usize {
    [1, 10 << 20, 100 << 20, 1 << 30, 5 << 30].iter().filter(|least| bytes >= **least).count()
}

/// Today's uploads, and a cell for every day before: a column is a week, from Sunday down.
fn uploads_by_day(ui: &mut Ui<'_>, days: &Days) {
    const CELL: f32 = 12.0;
    const STEP: f32 = 14.0;
    const MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let of = |day: &str| days.get(day).copied().unwrap_or_default();
    let (today, weekday) = win::date(0);
    let pointer = ui.pointer();
    let blues = if ui.theme().is_dark() {
        [0x0c4a6e, 0x0369a1, 0x0ea5e9, 0x7dd3fc, 0xe0f2fe]
    } else {
        [0xbae6fd, 0x38bdf8, 0x0284c7, 0x075985, 0x082f49]
    };
    let empty = ui.theme().foreground.alpha(0.08);
    let color = |level: usize| if level == 0 { empty } else { Color::hex(blues[level - 1]) };
    let small = ui.theme().font_size_sm - 1.0;
    let top = small + 6.0;
    ui.card().w_fill().gap(8).children(|ui| {
        heading(ui, IconName::Upload, "Uploaded today");
        ui.row().gap(8).children(|ui| {
            ui.text(size(of(&today).bytes)).text_size(28).font_bold();
            ui.text(format_args!("{} file(s)", of(&today).files)).muted();
        });
        let mut pointed = None;
        let cells = ui.canvas(Sizing::FILL, top + 7.0 * STEP - (STEP - CELL)).track_pointer();
        cells.aria_label("Uploads per day").paint(|p| {
            let (font, muted) = (Font::ui(small), p.theme().muted_foreground);
            let left = p.measure(font, "Wed") + 8.0;
            for (row, name) in [(1.0, "Mon"), (3.0, "Wed"), (5.0, "Fri")] {
                p.text(font, (0.0, top + row * STEP - 1.0), name, muted);
            }
            let width = p.size().0;
            let weeks = ((width - left + STEP - CELL) / STEP).clamp(1.0, 53.0) as u32;
            let area = p.response().rect();
            let at = pointer.filter(|_| p.response().hovered()).and_then(|(x, y)| {
                let (x, y) = ((x - area.x - left) / STEP, (y - area.y - top) / STEP);
                (x >= 0.0 && y >= 0.0).then_some((x as u32, y as u32))
            });
            let (ink, surface) = (p.theme().foreground, p.theme().surface);
            let mut month = None;
            for week in 0..weeks {
                let x = left + week as f32 * STEP;
                // A month is named over its first whole week.
                let sunday = win::date((weeks - 1 - week) * 7 + weekday).0;
                let name = sunday[5..7].parse().ok().and_then(|m: usize| MONTHS.get(m - 1));
                if let Some(name) = name.filter(|_| month.is_some() && month != name)
                    && x + p.measure(font, name) <= width
                {
                    p.text(font, (x, 0.0), name, muted);
                }
                month = name;
                for row in 0..7 {
                    // The rest of this week is still to come.
                    let Some(ago) = ((weeks - 1 - week) * 7 + weekday).checked_sub(row) else {
                        continue;
                    };
                    let day = win::date(ago).0;
                    let color = color(level(of(&day).bytes));
                    let y = top + row as f32 * STEP;
                    if at == Some((week, row)) {
                        p.rounded(Rect::new(x, y, CELL, CELL), 3.0, ink);
                        let inside = Rect::new(x + 1.5, y + 1.5, CELL - 3.0, CELL - 3.0);
                        p.rounded(inside, 1.5, surface);
                        p.rounded(inside, 1.5, color);
                        pointed = Some(day);
                    } else {
                        p.rounded(Rect::new(x, y, CELL, CELL), 2.0, color);
                    }
                }
            }
        });
        ui.row().w_fill().gap(6).children(|ui| {
            match pointed {
                Some(day) => {
                    let Uploaded { files, bytes } = of(&day);
                    ui.text(format_args!("{day} · {} · {files} file(s)", size(bytes)))
                }
                None => ui.text("Point at a day to see it."),
            }
            .text_sm()
            .muted()
            .truncate()
            .w_fill();
            ui.text("Less").text_sm().muted();
            ui.canvas(6.0 * STEP - (STEP - CELL), CELL).pointer_events_none().paint(|p| {
                for level in 0..6 {
                    let cell = Rect::new(level as f32 * STEP, 0.0, CELL, CELL);
                    p.rounded(cell, 2.0, color(level));
                }
            });
            ui.text("More").text_sm().muted();
        });
    });
}

/// Links to the terms and the privacy notice, which are part of the program.
fn legal(ui: &mut Ui<'_>) {
    ui.row().gap(8).children(|ui| {
        for (title, text) in
            [("Terms", include_str!("../TERMS.md")), ("Privacy", include_str!("../PRIVACY.md"))]
        {
            if ui.button(title).link().small().clicked() {
                ui.open_dialog(title);
            }
            let height = (ui.window_size().1 - 220.0).clamp(120.0, 440.0);
            ui.dialog(title).title(title).children(|ui| {
                ui.scroll().w_fill().h(height).children(|ui| {
                    ui.column().w_fill().pr(12).gap(10).children(|ui| document(ui, text));
                });
                if ui.button("Done").clicked() {
                    ui.close_dialog(title);
                }
            });
        }
    });
}

/// Shows the little Markdown that those two use: headings, lists and paragraphs.
fn document(ui: &mut Ui<'_>, text: &str) {
    // The first line is the title, which the dialog has.
    for line in text.lines().skip(1).filter(|line| !line.is_empty()) {
        if let Some(heading) = line.strip_prefix("## ") {
            ui.text(heading).font_semibold();
        } else if let Some(item) = line.strip_prefix("- ") {
            ui.text(format_args!("• {item}")).selectable();
        } else {
            ui.text(line).selectable();
        }
    }
}

/// The app's own title bar, in place of the one Windows draws.
fn title_bar(ui: &mut Ui<'_>, icon: &Bitmap) {
    const HEIGHT: f32 = 40.0;
    // The buttons are squares as high as the bar.
    let theme = Theme { control_height: HEIGHT, radius: 0.0, ..ui.theme() };
    ui.row().w_fill().h(HEIGHT).pl(16).gap(8).bg_surface().drag_window().children(|ui| {
        ui.image(icon).size(20, 20);
        ui.text(NAME).font_semibold();
        ui.spacer();
        ui.with_theme(theme, |ui| ui.row().children(window_buttons));
    });
}

fn window_buttons(ui: &mut Ui<'_>) {
    let minimize = ui.button("Minimize").icon(IconName::Minus).icon_only().ghost();
    if minimize.tab_stop(false).tooltip("Minimize").clicked() {
        ui.minimize_window();
    }
    let maximized = ui.window_maximized();
    let (text, icon) = if maximized {
        ("Restore", IconName::WindowRestore)
    } else {
        ("Maximize", IconName::WindowMaximize)
    };
    // Marked as such, it shows the snap layouts of Windows 11.
    let maximize = ui.button(text).icon(icon).icon_only().ghost().maximize_button();
    if maximize.tab_stop(false).tooltip(text).clicked() {
        ui.set_window_maximized(!maximized);
    }
    // Red under the pointer only, with a white cross there. It is in the window's corner.
    let t = ui.theme();
    let corner = ui.window_size().0 - t.control_height;
    let over = ui.pointer().is_some_and(|(x, y)| x >= corner && y < t.control_height);
    let red = Color::hex(0xc42b1c);
    let theme = Theme {
        danger: red.alpha(0.0),
        danger_hover: red,
        danger_active: Color::hex(0x9f2317),
        danger_foreground: if over { WHITE } else { t.foreground },
        ..t
    };
    ui.with_theme(theme, |ui| {
        let close = ui.button("Close").icon(IconName::Close).icon_only().danger();
        if close.tab_stop(false).tooltip("Close. The drive stays mounted.").clicked() {
            ui.request_close();
        }
    });
}

/// A switch whose thumb stays white when it is on, also in the dark theme. Whether it changed.
fn switch(ui: &mut Ui<'_>, on: &mut bool, text: &str) -> bool {
    let theme = Theme { accent_foreground: WHITE, ..ui.theme() };
    ui.with_theme(theme, |ui| ui.switch(on, text).changed())
}

/// Opens a folder or a web page the way the user's desktop does.
impl Gui {
    pub fn new(
        handle: Handle,
        updater: Updater,
        settings: Settings,
        folder: PathBuf,
        icon: Bitmap,
        built_in: Option<Client>,
    ) -> Gui {
        Gui {
            handle,
            updater,
            settings,
            folder,
            autostart: win::autostart(NAME),
            icon,
            built_in,
            client: Client { id: String::new(), secret: String::new() },
            other_client: false,
            problem: None,
        }
    }

    pub fn open_drive(&self) {
        win::open(&format!("{}:\\", self.settings.letter));
    }

    fn save(&self) {
        self.handle.send(Command::Configure(self.settings.clone()));
    }

    fn drive(&mut self, ui: &mut Ui<'_>, state: &State) {
        let idle = state.status == Status::Stopped;
        ui.card().w_fill().gap(12).children(|ui| {
            ui.row().gap(8).children(|ui| {
                ui.icon(IconName::HardDrive);
                ui.text("Drive").font_semibold();
                let badge = ui.badge(status_text(state.status));
                match state.status {
                    Status::Mounted if state.online == Some(false) => badge.warning(),
                    Status::Mounted => badge.primary(),
                    Status::Retrying => badge.warning(),
                    _ => badge,
                };
            });
            if state.status == Status::Mounted {
                ui.text(match state.online {
                    Some(true) => "Google Drive answers.",
                    Some(false) => "Google Drive cannot be reached.",
                    None => "Asking Google Drive…",
                })
                .muted();
            }
            if let Some(storage) = &state.storage {
                storage_bar(ui, storage);
            }
            if state.not_uploaded > 0 {
                ui.text(format_args!("{} file(s) waiting to upload", state.not_uploaded));
            }
            // The drive in use stays in the list, or the choice would be blank.
            let letters: Vec<(char, String)> = ('D'..='Z')
                .filter(|l| *l == self.settings.letter || !win::drive_exists(*l))
                .map(|l| (l, format!("{l}:")))
                .collect();
            let mut changed = false;
            ui.field("Drive letter").children(|ui| {
                let select = ui.select(&mut self.settings.letter, &letters).w(120);
                changed |= select.disabled(!idle).changed();
            });
            let sizes = [1, 2, 5, 10, 20, 50].map(|gb| (gb, format!("{gb} GB")));
            ui.field("Disk cache")
                .description("Files being uploaded can take more until they are done.")
                .children(|ui| {
                    let select = ui.select(&mut self.settings.cache_gb, &sizes).w(120);
                    changed |= select.disabled(!idle).changed();
                });
            if changed {
                self.save();
            }
            ui.row().gap(8).children(|ui| {
                if idle {
                    let mount = ui.button("Mount").icon(IconName::Plug).primary();
                    if mount.clicked() {
                        self.handle.send(Command::Mount);
                    }
                } else {
                    let stopping = state.status == Status::Stopping;
                    if ui.button("Unmount").icon(IconName::Unlink).loading(stopping).clicked() {
                        self.handle.send(Command::Unmount);
                    }
                }
                let explorer = ui.button("Open in File Explorer").icon(IconName::FolderOpen).outline();
                if explorer.disabled(state.status != Status::Mounted).clicked() {
                    self.open_drive();
                }
            });
        });
    }

    fn uploads(&self, ui: &mut Ui<'_>, uploads: &[Upload]) {
        const SHOWN: usize = 5;
        ui.card().w_fill().gap(12).children(|ui| {
            ui.row().gap(8).children(|ui| {
                ui.icon(IconName::ListOrdered);
                ui.text("Upload queue").font_semibold();
                ui.badge(uploads.len()).primary();
            });
            for upload in uploads.iter().take(SHOWN) {
                ui.key(&upload.name, |ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.row().w_fill().gap(8).children(|ui| {
                            ui.text(&upload.name).truncate().w_fill();
                            let state = match upload.done {
                                Some(done) => format!("{:.0}%", done * 100.0),
                                None if upload.uploading => "Starting".into(),
                                None if upload.failed > 0 => "Failed, will try again".into(),
                                None => "Waiting".into(),
                            };
                            ui.text(format_args!("{} · {state}", size(upload.size))).muted();
                        });
                        if upload.uploading {
                            ui.progress(upload.done);
                            match (upload.speed, upload.done) {
                                (Some(speed), Some(done)) => {
                                    let left = upload.size as f64 * (1.0 - done) / speed;
                                    let speed = size(speed as u64);
                                    ui.text(format_args!("{speed}/s · {}", time_left(left)))
                                }
                                _ => ui.text("Working out the time left…"),
                            }
                            .text_sm()
                            .muted();
                        }
                    });
                });
            }
            if uploads.len() > SHOWN {
                ui.text(format_args!("and {} more", uploads.len() - SHOWN)).muted();
            }
        });
    }

    fn account(&mut self, ui: &mut Ui<'_>, state: &State) {
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::User, "Google account");
            match &state.account {
                Some(account) => ui.text(format_args!("Connected as {account}")),
                None => ui.text("Connected"),
            };
            ui.text("The sign-in is stored encrypted on this PC.").muted();
            let out = ui.button("Sign out").icon(IconName::LogOut).danger();
            if out.disabled(state.status == Status::Stopping).clicked() {
                ui.open_dialog("sign out");
            }
        });
        let sign_out = ui
            .alert_dialog("sign out", "Sign out of Google?")
            .description(
                "The drive is unmounted, and the sign-in and the cache are removed from this PC. \
                 Your files stay in Google Drive.",
            )
            .confirm("Sign out")
            .danger();
        if sign_out.confirmed() {
            self.handle.send(Command::SignOut);
        }
    }

    fn sign_in(&mut self, client: Option<Client>) {
        self.problem = None;
        self.client.secret.clear();
        self.handle.send(Command::SignIn(client));
    }

    /// All there is to see until Google Drive is connected.
    fn connect(&mut self, ui: &mut Ui<'_>, state: &State) {
        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().max_w(460).self_center().px(24).py(40).gap(16).children(|ui| {
                ui.image(&self.icon).size(64, 64);
                ui.title("Connect Google Drive");
                ui.text("Your files then appear as a drive in File Explorer.").muted();
                for text in self.problem.iter().chain(&state.message) {
                    ui.alert(text);
                }
                if state.status == Status::SigningIn {
                    ui.row().gap(8).children(|ui| {
                        ui.spinner();
                        ui.text("Finish the sign-in in your browser.");
                    });
                    if ui.button("Cancel").clicked() {
                        self.handle.send(Command::CancelSignIn);
                    }
                } else if self.other_client {
                    self.own_client(ui);
                } else if let Some(page) = &state.enable_drive {
                    ui.text("One last step: choose Enable on Google's page, then continue here.");
                    ui.row().gap(8).children(|ui| {
                        if ui.button("Open Google's page").icon(IconName::ExternalLink).primary().clicked() {
                            win::open(page);
                        }
                        if ui.button("Continue").clicked() {
                            self.handle.send(Command::Mount);
                        }
                    });
                    self.other_client = ui.button("Use another key").link().clicked();
                } else if state.signed_in || self.built_in.is_some() {
                    // The saved client comes first: files that wait for upload belong to it.
                    let client = self.built_in.clone().filter(|_| !state.signed_in);
                    if ui
                        .button("Sign in with Google")
                        .icon(IconName::LogIn)
                        .primary()
                        .large()
                        .w_fill()
                        .clicked() {
                        self.sign_in(client);
                    }
                    self.other_client = ui.button("Use a key of my own").link().clicked();
                } else {
                    self.own_client(ui);
                }
                legal(ui);
            });
        });
    }

    /// Two steps to a client of the user's own, for which Google has no other way than its site.
    fn own_client(&mut self, ui: &mut Ui<'_>) {
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::Key, "1. Create your key");
            ui.text(
                "Google wants a key for the app. On its page, choose Desktop app, then Continue, \
                 then Download JSON.",
            )
            .muted();
            if ui.button("Open Google's page").icon(IconName::ExternalLink).clicked() {
                win::open(PERSONAL_PROJECT);
            }
        });
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::FileKey, "2. Choose the downloaded file");
            ui.text("Then sign in with the same Google account. The file can be deleted after.")
                .muted();
            if ui.button("Choose file…").icon(IconName::FolderOpen).primary().clicked() {
                let mut dialog = FileDialog::open_file().filter("Google key", &["json"]);
                if let Some(home) = std::env::var_os("USERPROFILE") {
                    dialog = dialog.directory(Path::new(&home).join("Downloads"));
                }
                ui.show_file_dialog("key", dialog);
            }
        });
        let chosen = ui.file_dialog_result("key").and_then(|paths| paths.first().cloned());
        if let Some(path) = chosen {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            match Client::from_download(&text) {
                Ok(client) => self.sign_in(Some(client)),
                Err(problem) => self.problem = Some(problem.into()),
            }
        }
        ui.collapsible("Paste the ID and secret instead").children(|ui| {
            ui.column().w_fill().gap(12).children(|ui| {
                ui.field("Client ID").children(|ui| {
                    ui.text_input(&mut self.client.id).placeholder("….apps.googleusercontent.com");
                });
                ui.field("Client secret").children(|ui| {
                    ui.text_input(&mut self.client.secret).password();
                });
                let id = self.client.id.trim();
                let secret = self.client.secret.trim();
                let ready = id.ends_with(".apps.googleusercontent.com") && !secret.is_empty();
                if ui.button("Sign in").icon(IconName::LogIn).disabled(!ready).clicked() {
                    self.sign_in(Some(Client { id: id.into(), secret: secret.into() }));
                }
            });
        });
        let back = self.other_client && ui.button("Back").clicked();
        self.other_client &= !back;
    }

    fn startup(&mut self, ui: &mut Ui<'_>) {
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::Power, "Startup");
            if switch(ui, &mut self.autostart, "Start when I log in to Windows") {
                let set = std::env::current_exe().and_then(|exe| {
                    let command = format!("\"{}\" {BACKGROUND}", exe.display());
                    win::set_autostart(NAME, self.autostart.then_some(&command))
                });
                self.problem = set.err().map(|e| format!("Cannot change the startup: {e}"));
                self.autostart = win::autostart(NAME);
            }
            if switch(ui, &mut self.settings.mount_on_start, "Mount when the app starts") {
                self.save();
            }
        });
    }

    fn theme(&mut self, ui: &mut Ui<'_>) {
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::Palette, "Theme");
            let choice = ui.segmented(&mut self.settings.dark).aria_label("Theme");
            let changed = choice.children(|group| {
                group.item(None, "System");
                group.item(Some(false), "Light");
                group.item(Some(true), "Dark");
            });
            if changed {
                ui.set_appearance(appearance(&self.settings));
                self.save();
            }
        });
    }

    fn updates(&mut self, ui: &mut Ui<'_>, installed: bool) {
        let update = self.updater.update();
        let busy = matches!(update, Update::Checking | Update::Downloading(_));
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::Refresh, "Updates");
            match &update {
                Update::Unchecked => ui.text(format_args!("This is version {VERSION}.")),
                Update::Checking => ui.text("Looking for a new version…"),
                Update::Latest => ui.text(format_args!("Version {VERSION} is the latest.")),
                Update::Available(new) => {
                    ui.text(format_args!("Version {} is available. This is {VERSION}.", new.version))
                }
                Update::Downloading(new) => {
                    ui.text(format_args!("Downloading version {}…", new.version))
                }
                Update::Ready(new) => ui.text(format_args!(
                    "Version {} is ready. Installing it unmounts the drive for a moment.",
                    new.version
                )),
                Update::Failed(error) => ui.text(format_args!("Cannot update. {error}")),
            };
            match update {
                Update::Available(_) if !installed => {
                    let page = ui.button("Open download page").icon(IconName::ExternalLink);
                    if page.primary().clicked() {
                        win::open(update::PAGE);
                    }
                }
                Update::Available(_) => {
                    if ui.button("Download").icon(IconName::Download).primary().clicked() {
                        self.updater.download();
                    }
                }
                Update::Ready(_) => {
                    let restart = ui.button("Update and restart").icon(IconName::Refresh);
                    if restart.primary().clicked() {
                        self.updater.install_on_exit();
                        self.handle.send(Command::Quit);
                    }
                }
                _ => {
                    if ui.button("Check for updates").loading(busy).clicked() {
                        self.updater.check();
                    }
                }
            }
            if switch(ui, &mut self.settings.auto_update, "Update automatically") {
                self.save();
                self.updater.automatic(self.settings.auto_update);
            }
            ui.text("Looks once a day, and installs a new version when the app starts.")
                .text_sm()
                .muted();
        });
    }

    fn troubleshooting(&mut self, ui: &mut Ui<'_>, state: &State) {
        ui.card().w_fill().gap(12).children(|ui| {
            heading(ui, IconName::History, "Activity");
            ui.scroll().w_fill().h(160).stick_to_end().children(|ui| {
                for line in &state.log {
                    ui.text(line).mono().text_sm().selectable();
                }
            });
            ui.row().gap(8).children(|ui| {
                if ui.button("Open log folder").icon(IconName::Folder).small().clicked() {
                    win::open(&self.folder.to_string_lossy());
                }
                if ui.button("Google account access").icon(IconName::ExternalLink).small().clicked() {
                    win::open(ACCOUNT_ACCESS);
                }
            });
            ui.text(concat!(
                "Closing this window keeps the drive mounted. To unmount and quit, use the icon ",
                "in the notification area. Uses WinFsp - Windows File System Proxy, Copyright (C) Bill ",
                "Zissimopoulos, https://github.com/winfsp/winfsp"
            ))
            .text_sm()
            .muted();
        });
    }

    fn page(&mut self, ui: &mut Ui<'_>, state: &State, winfsp: bool) {
        let connected = state.signed_in
            && !state.sign_in_expired
            && state.enable_drive.is_none()
            && state.status != Status::SigningIn;
        if connected {
            self.other_client = false;
            self.main(ui, state, winfsp);
        } else {
            self.connect(ui, state);
        }
    }

    fn main(&mut self, ui: &mut Ui<'_>, state: &State, winfsp: bool) {
        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().max_w(760).self_center().p(16).gap(12).children(|ui| {
                uploads_by_day(ui, &state.uploaded);
                if !state.uploads.is_empty() {
                    self.uploads(ui, &state.uploads);
                }
                if !winfsp {
                    ui.alert("WinFsp gives Windows the drive. It is free and installs once.")
                        .title("WinFsp is missing")
                        .warning();
                    if ui.button("Install WinFsp").icon(IconName::Download).primary().clicked() {
                        self.problem = install_winfsp().err().map(|e| {
                            format!("Cannot start winget ({e}). Get WinFsp from https://winfsp.dev")
                        });
                    }
                }
                for text in self.problem.iter().chain(&state.message) {
                    ui.alert(text);
                }
                self.drive(ui, state);
                self.account(ui, state);
                self.startup(ui);
                self.theme(ui);
                self.updates(ui, update::installed());
                self.troubleshooting(ui, state);
                legal(ui);
            });
        });
    }
}

impl App for Gui {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let state = self.handle.state();
        ui.column().fill().children(|ui| {
            title_bar(ui, &self.icon);
            self.page(ui, &state, winfsp::installed());
        });
    }
}

/// In a console of its own, where the user sees what winget does and answers it.
fn install_winfsp() -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;
    let winget = std::env::var_os("LOCALAPPDATA")
        .map(|p| Path::new(&p).join(r"Microsoft\WindowsApps\winget.exe"))
        .ok_or(std::io::ErrorKind::NotFound)?;
    process::Command::new(winget)
        .args(["install", "--exact", "--id", "WinFsp.WinFsp"])
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map(drop)
}

#[cfg(test)]
mod tests;
