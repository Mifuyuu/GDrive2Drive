#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod drive;
#[cfg(test)]
mod fake;
mod gui;
mod http;
mod sign_in;
mod supervisor;
mod update;
mod vfs;
mod win;
mod winfsp;

use std::sync::{Arc, OnceLock};

use cpui::{App, AppControl, Bitmap, Options, Ui, Waker, Window};
use cpui_desktop::{Acquired, SingleInstance, Tray, TrayEvent, TrayItem, TrayMenu};

use gui::Gui;
use sign_in::{Client, Google};
use supervisor::{Command, Handle, Paths, Status};
use update::Updater;

const NAME: &str = "GDrive2Drive";
const ID: &str = "io.github.gdrive2drive";
/// Given at login: start in the tray, without a window.
const BACKGROUND: &str = "--background";

struct Program {
    gui: Gui,
    instance: SingleInstance,
    icon: Bitmap,
    waker: Arc<OnceLock<Waker>>,
    tray: Option<Tray>,
    started: bool,
    show: bool,
    open: bool,
}

impl Program {
    fn window(&self) -> Options {
        Options::new(NAME)
            .size(520, 720)
            .min_size(420, 400)
            .icon(self.icon.clone())
            .decorations(false)
    }

    fn add_tray(&mut self, app: &AppControl<'_>) {
        match Tray::new(ID, &self.icon) {
            Ok(tray) => {
                tray.wake_with(app.waker());
                self.tray = Some(tray);
            }
            // Without an icon there is no other way in.
            Err(_) => self.show = true,
        }
    }

    fn describe_tray(&self) {
        let Some(tray) = &self.tray else { return };
        let state = self.gui.handle.state();
        let text = gui::status_text(state.status);
        tray.set_tooltip(&format!("{NAME}: {text}"));
        let stopped = state.status == Status::Stopped;
        let toggle = if stopped { ("mount", "Mount") } else { ("unmount", "Unmount") };
        tray.set_menu(
            &TrayMenu::new()
                .item(TrayItem::new("status", text).disabled(true))
                .separator()
                .item(TrayItem::new("window", "Settings"))
                .item(
                    TrayItem::new("explorer", "Open in File Explorer")
                        .disabled(state.status != Status::Mounted),
                )
                .item(
                    TrayItem::new(toggle.0, toggle.1)
                        .disabled(!state.signed_in || state.status == Status::SigningIn),
                )
                .separator()
                .item(TrayItem::new("quit", "Unmount and quit")),
        );
    }
}

impl App for Program {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.gui.ui(ui);
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if !std::mem::replace(&mut self.started, true) {
            let _ = self.waker.set(app.waker());
            self.instance.wake_with(app.waker());
            self.add_tray(app);
        }
        for activation in self.instance.activations() {
            self.show |= !activation.args().iter().any(|arg| arg == BACKGROUND);
        }
        let events: Vec<_> = self.tray.iter().flat_map(Tray::events).collect();
        for event in events {
            match event {
                TrayEvent::Clicked => self.show = true,
                TrayEvent::Menu(id) => match id.as_str() {
                    "window" => self.show = true,
                    "explorer" => self.gui.open_drive(),
                    "mount" => self.gui.handle.send(Command::Mount),
                    "unmount" => self.gui.handle.send(Command::Unmount),
                    "quit" => self.gui.handle.send(Command::Quit),
                    _ => {}
                },
                _ => {}
            }
        }
        let mut open = app.windows().contains(&Window::MAIN);
        if std::mem::take(&mut self.show) {
            if open {
                app.focus_window(Window::MAIN);
            } else {
                app.open_window(Window::MAIN, self.window());
                // It opens after this, and nothing runs `update` again for it.
                open = true;
            }
        }
        if open != std::mem::replace(&mut self.open, open) {
            self.gui.handle.send(Command::Watch(open));
        }
        self.describe_tray();
        if self.gui.handle.state().finished {
            app.quit();
        }
    }
}

fn paths() -> Result<Paths, String> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or("LOCALAPPDATA is not set")?;
    Ok(Paths {
        dir: std::path::Path::new(&local).join(NAME),
        credential: format!("{NAME}/google"),
        google: Google::default(),
        open: win::open,
    })
}

/// The client of whoever built the app, if they set one for the build. It spares the users making
/// their own, within Google's limits for such a client; see the README.
fn built_in_client() -> Option<Client> {
    let id = option_env!("GDRIVE2DRIVE_CLIENT_ID").filter(|t| !t.is_empty())?;
    let secret = option_env!("GDRIVE2DRIVE_CLIENT_SECRET").filter(|t| !t.is_empty())?;
    Some(Client { id: id.into(), secret: secret.into() })
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let instance = match SingleInstance::acquire(ID)? {
        Acquired::Held(instance) => instance,
        Acquired::Forwarded => return Ok(()),
    };
    let paths = paths()?;
    let settings = supervisor::Settings::load(&paths.dir);
    // Before anything is mounted, so that it interrupts nothing.
    if settings.auto_update && update::installed() && update::install(&paths.dir) {
        return Ok(());
    }
    let folder = paths.dir.clone();
    let waker: Arc<OnceLock<Waker>> = Arc::default();
    let wake = waker.clone();
    let changed = move || {
        if let Some(waker) = wake.get() {
            waker.wake();
        }
    };
    let updater = Updater::start(folder.clone(), settings.auto_update, changed.clone());
    let handle = Handle::start(paths, changed);
    let icon = Bitmap::from_png(include_bytes!("../assets/icon.png")).map_err(|e| e.to_string())?;
    let options = Options::new(NAME).appearance(gui::appearance(&settings));
    let program = Program {
        gui: Gui::new(
            handle,
            updater.clone(),
            settings,
            folder.clone(),
            icon.clone(),
            built_in_client(),
        ),
        instance,
        icon,
        waker,
        tray: None,
        started: false,
        open: false,
        show: !std::env::args().any(|arg| arg == BACKGROUND),
    };
    cpui::run_in_background(options, program)?;
    if updater.installs_on_exit() {
        update::install(&folder);
    }
    Ok(())
}
