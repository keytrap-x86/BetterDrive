//! Linux host: the folder (a FUSE mount served by `bd-mount` inside the
//! app), the tray icon where the desktop has one, launch at sign-in, and a
//! single running copy of the app.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bd_mount::{Config, Engine, Event, WriteFolder};
use ksni::blocking::TrayMethods as _;
use rust_i18n::t;

use crate::host::{Host, MenuLabels, OneDriveFound};
use crate::Command;

/// Passed by the desktop at sign-in: start without a window.
pub const BACKGROUND_FLAG: &str = "--background";
/// Name of the launcher installed with the app, and of its icon.
const DESKTOP_ID: &str = "betterdrive";

fn socket_path() -> PathBuf {
    dirs::runtime_dir()
        .or_else(dirs::cache_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("betterdrive.sock")
}

/// Returns `false` when BetterDrive already runs: that copy is asked to show
/// its window and this one must exit.
pub fn claim_single_instance() -> bool {
    let path = socket_path();
    if let Ok(mut running) = UnixStream::connect(&path) {
        let _ = running.write_all(b"show");
        return false;
    }
    // Left behind by a copy that no longer runs.
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        return true;
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut word = [0u8; 4];
            if stream.read_exact(&mut word).is_ok() && &word == b"show" {
                crate::send(Command::ShowWindow);
            }
        }
    });
    true
}

/// The icon in the tray (StatusNotifierItem), with its menu.
struct Tray {
    summary: String,
    labels: MenuLabels,
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        DESKTOP_ID.into()
    }
    fn title(&self) -> String {
        "BetterDrive".into()
    }
    fn icon_name(&self) -> String {
        DESKTOP_ID.into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        // Used when the named icon is not installed (running from a build folder).
        let rgba = include_bytes!("../windows/tray-32.rgba");
        let data = rgba.chunks_exact(4).flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
        vec![ksni::Icon {
            width: 32,
            height: 32,
            data,
        }]
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "BetterDrive".into(),
            description: self.summary.clone(),
            ..Default::default()
        }
    }
    fn activate(&mut self, _x: i32, _y: i32) {
        crate::send(Command::ShowWindow);
    }
    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::StandardItem;
        let item = |label: &str, command: fn() -> Command| -> ksni::MenuItem<Self> {
            StandardItem {
                label: label.to_owned(),
                activate: Box::new(move |_| crate::send(command())),
                ..Default::default()
            }
            .into()
        };
        vec![
            StandardItem {
                label: self.summary.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            item(&self.labels.show, || Command::ShowWindow),
            item(&self.labels.folder, || Command::OpenFolder),
            item(&self.labels.refresh, || Command::Refresh),
            ksni::MenuItem::Separator,
            item(&self.labels.quit, || Command::Quit),
        ]
    }
}

pub struct LinuxHost {
    data_dir: PathBuf,
    /// Where the folder is: the person's folder, then the name they chose.
    folder: Mutex<PathBuf>,
    engine: Mutex<Option<Engine>>,
    enabled: AtomicBool,
    labels: Mutex<Option<MenuLabels>>,
    tray: Mutex<Option<ksni::blocking::Handle<Tray>>>,
    /// The engine reports from its own thread; the app shows it later.
    trouble: Arc<Mutex<Option<String>>>,
    /// False for a further account: the tray icon, the autostart and the
    /// single instance belong to the first host.
    primary: bool,
}

impl LinuxHost {
    pub fn new() -> Result<Arc<Self>, String> {
        let data_dir = dirs::data_local_dir()
            .ok_or_else(|| t!("error.no_data_dir").into_owned())?
            .join("BetterDrive");
        std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
        Self::serving(data_dir, true).map(Arc::new)
    }

    fn serving(data_dir: PathBuf, primary: bool) -> Result<Self, String> {
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::folder_path(&data_dir, &home);
        Ok(Self {
            enabled: AtomicBool::new(bd_mount::is_registered(&data_dir)),
            data_dir,
            folder: Mutex::new(folder),
            engine: Mutex::new(None),
            labels: Mutex::new(None),
            tray: Mutex::new(None),
            trouble: Arc::new(Mutex::new(None)),
            primary,
        })
    }

    fn folder(&self) -> PathBuf {
        self.folder.lock().map(|folder| folder.clone()).unwrap_or_default()
    }

    /// Starts serving the folder. Waits for the mount: not for the main thread.
    fn start_engine(&self) -> Result<(), String> {
        let mut engine = self.engine.lock().map_err(|_| "engine unavailable".to_string())?;
        if engine.is_some() {
            return Ok(());
        }
        let trouble = self.trouble.clone();
        let started = Engine::start(Config {
            data_dir: self.data_dir.clone(),
            folder: self.folder(),
            write_folder: WriteFolder::Chosen,
            // The app reads OneDrive itself and signals after each read.
            poll: false,
            icon: String::new(),
            on_event: Arc::new(move |event| {
                if let Event::Trouble(text) = event {
                    if let Ok(mut slot) = trouble.lock() {
                        *slot = Some(text);
                    }
                }
            }),
        })?;
        *engine = Some(started);
        self.enabled.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn autostart_file() -> Option<PathBuf> {
        Some(
            dirs::config_dir()?
                .join("autostart")
                .join(format!("{DESKTOP_ID}.desktop")),
        )
    }

    fn update_tray(&self, change: impl FnOnce(&mut Tray)) {
        if let Ok(tray) = self.tray.lock() {
            if let Some(tray) = tray.as_ref() {
                tray.update(change);
            }
        }
    }
}

impl Host for LinuxHost {
    fn for_account(&self, data_dir: &std::path::Path) -> Option<Arc<dyn Host>> {
        let host = Self::serving(data_dir.to_owned(), false).ok()?;
        Some(Arc::new(host))
    }
    fn is_primary(&self) -> bool {
        self.primary
    }
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(self.data_dir.clone())
    }
    fn client_id(&self) -> String {
        std::env::var("BD_CLIENT_ID").unwrap_or_else(|_| crate::CLIENT_ID.to_owned())
    }
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }
    fn file_manager(&self) -> &'static str {
        "Files"
    }

    fn folder_enabled(&self) -> Option<bool> {
        Some(self.enabled.load(Ordering::Relaxed))
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            return self.start_engine();
        }
        let running = self.engine.lock().map_err(|_| "engine unavailable".to_string())?.take();
        if let Some(engine) = running {
            engine.stop();
        }
        if bd_mount::is_registered(&self.data_dir) {
            bd_mount::unregister(&self.data_dir)?;
        }
        self.enabled.store(false, Ordering::Relaxed);
        Ok(())
    }
    fn signal(&self) {
        if let Ok(engine) = self.engine.lock() {
            if let Some(engine) = engine.as_ref() {
                engine.signal();
            }
        }
    }
    fn folder_name(&self) -> Option<String> {
        Some(bd_mount::folder_name(&self.data_dir))
    }
    fn set_folder_name(&self, name: &str) -> Result<(), String> {
        if self.enabled.load(Ordering::Relaxed) {
            return Err(t!("error.folder_name_in_use").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::rename_folder(&self.data_dir, &home, name).map_err(|e| match e {
            bd_mount::NameError::Invalid => t!("error.folder_name_invalid").into_owned(),
            bd_mount::NameError::Taken => t!("error.folder_name_taken").into_owned(),
        })?;
        if let Ok(mut current) = self.folder.lock() {
            *current = folder;
        }
        Ok(())
    }
    fn set_folder_place(&self, place: &std::path::Path) -> Result<(), String> {
        if self.enabled.load(Ordering::Relaxed) {
            return Err(t!("error.folder_name_in_use").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::set_folder_place(&self.data_dir, &home, place)
            .map_err(|_| t!("error.folder_place_invalid").into_owned())?;
        if let Ok(mut current) = self.folder.lock() {
            *current = folder;
        }
        Ok(())
    }
    fn folder_path(&self) -> Option<PathBuf> {
        Some(self.folder())
    }
    fn take_trouble(&self) -> Option<String> {
        self.trouble.lock().ok()?.take()
    }

    fn on_demand_actions(&self) -> bool {
        true
    }
    fn free_space(&self) -> Result<u64, String> {
        let engine = self.engine.lock().map_err(|_| "engine unavailable".to_string())?;
        let engine = engine
            .as_ref()
            .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
        Ok(engine.free_space().1)
    }
    fn download_all(&self) -> Result<u64, String> {
        if self.engine.lock().map_or(true, |engine| engine.is_none()) {
            return Err(t!("error.folder_unavailable").into_owned());
        }
        Ok(bd_mount::read_everything(&self.folder()).1)
    }

    fn find_onedrive(&self) -> Option<OneDriveFound> {
        crate::onedrive_linux::find()
    }
    fn take_sync_links(&self) {
        // Best effort: the desktop file says BetterDrive opens these links;
        // this makes it the one chosen when another app says so too.
        let _ = std::process::Command::new("xdg-mime")
            .args(["default", "betterdrive.desktop", "x-scheme-handler/odopen"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    fn stop_onedrive(&self) -> Result<(), String> {
        crate::onedrive_linux::stop(&self.data_dir)
    }
    fn restore_onedrive(&self) -> Result<(), String> {
        crate::onedrive_linux::restore(&self.data_dir)
    }
    fn onedrive_stopped(&self) -> bool {
        crate::onedrive_linux::stopped(&self.data_dir)
    }

    fn notify(&self, title: &str, body: &str) {
        let _ = notify_rust::Notification::new()
            .appname("BetterDrive")
            .icon(DESKTOP_ID)
            .summary(title)
            .body(body)
            .show();
    }

    fn updates_available(&self) -> bool {
        false
    }
    fn manual_updates(&self) -> bool {
        true
    }
    fn check_updates(&self) {}
    fn update_file(&self, _version: &str) -> Option<String> {
        // Installed for this person from the archive: the app can replace
        // itself. A system package is updated by the system.
        let exe = std::env::current_exe().ok()?;
        let home = dirs::home_dir()?;
        exe.starts_with(&home)
            .then(|| "BetterDrive-linux-x86_64.tar.gz".to_owned())
    }
    fn install_update(&self, file: &std::path::Path) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let dir = file.parent().ok_or("no folder")?.join("unpacked");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let run = |command: &mut std::process::Command| match command.status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("{command:?}: {status}")),
            Err(e) => Err(e.to_string()),
        };
        run(std::process::Command::new("tar")
            .arg("-xzf")
            .arg(file)
            .arg("-C")
            .arg(&dir))?;
        run(std::process::Command::new("sh")
            .arg(dir.join("BetterDrive").join("install.sh"))
            .stdout(std::process::Stdio::null()))?;
        // The new version starts once this one has quit.
        std::process::Command::new("sh")
            .arg("-c")
            .arg("sleep 4; exec \"$0\" --background")
            .arg(exe)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn launch_at_login(&self) -> bool {
        Self::autostart_file().is_some_and(|file| file.is_file())
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
        let file = Self::autostart_file().ok_or_else(|| t!("error.login_item").into_owned())?;
        if wanted {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let entry = format!(
                "[Desktop Entry]\nType=Application\nName=BetterDrive\nIcon={DESKTOP_ID}\nExec=\"{}\" {BACKGROUND_FLAG}\nX-GNOME-Autostart-enabled=true\n",
                exe.display()
            );
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&file, entry).map_err(|e| e.to_string())?;
        } else if file.exists() {
            std::fs::remove_file(&file).map_err(|e| e.to_string())?;
        }
        Ok(self.launch_at_login())
    }

    fn set_menu(&self, summary: &str, _alert: bool) {
        let summary = summary.to_owned();
        self.update_tray(|tray| tray.summary = summary);
    }
    fn set_menu_labels(&self, labels: &MenuLabels) {
        let wanted = labels.clone();
        self.update_tray(|tray| tray.labels = wanted);
        if let Ok(mut slot) = self.labels.lock() {
            *slot = Some(labels.clone());
        }
    }

    fn ready(self: Arc<Self>) {
        // The folder enabled earlier is served again, off the main thread.
        // The tray talks to the session bus: off the main thread too.
        std::thread::spawn(move || {
            if self.enabled.load(Ordering::Relaxed) {
                if let Err(e) = self.start_engine() {
                    if let Ok(mut slot) = self.trouble.lock() {
                        *slot = Some(e);
                    }
                }
            }
            if !self.primary {
                return;
            }
            let labels = self.labels.lock().ok().and_then(|slot| slot.clone());
            let tray = Tray {
                summary: "BetterDrive".into(),
                labels: labels.unwrap_or(MenuLabels {
                    show: "Open BetterDrive".into(),
                    folder: "Open folder".into(),
                    refresh: "Refresh now".into(),
                    updates: String::new(),
                    quit: "Quit BetterDrive".into(),
                }),
            };
            // Desktops without a tray refuse: the app then quits with its window.
            if let Ok(handle) = tray.spawn() {
                if let Ok(mut slot) = self.tray.lock() {
                    *slot = Some(handle);
                }
            }
        });
    }

    fn stop(&self) {
        // A mount left behind would show an unreachable folder.
        let running = self.engine.lock().ok().and_then(|mut engine| engine.take());
        if let Some(engine) = running {
            engine.stop();
        }
    }

    fn quit_on_close(&self) -> bool {
        // Without a tray icon there would be no way to reach the app again.
        self.primary && self.tray.lock().map_or(true, |tray| tray.is_none())
    }
}
