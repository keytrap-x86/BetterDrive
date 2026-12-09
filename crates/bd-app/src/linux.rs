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
    let dir = dirs::runtime_dir()
        .or_else(|| dirs::data_local_dir().map(|d| d.join("BetterDrive")))
        .unwrap_or_else(|| {
            let user: String = std::env::var("USER")
                .unwrap_or_else(|_| "user".into())
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                .collect();
            let suffix = if user.is_empty() { "user" } else { &user };
            std::env::temp_dir().join(format!("betterdrive-{suffix}"))
        });
    let _ = std::fs::create_dir_all(&dir);
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir.join("betterdrive.sock")
}

/// Returns `false` when BetterDrive already runs: that copy is asked to show
/// its window and this one must exit.
pub fn claim_single_instance() -> bool {
    let path = socket_path();
    if let Ok(mut running) = UnixStream::connect(&path) {
        let _ = running.set_write_timeout(Some(std::time::Duration::from_secs(2)));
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
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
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
        let data = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[3], p[0], p[1], p[2]]).collect();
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
    summary: Mutex<Option<String>>,
    tray: Mutex<Option<ksni::blocking::Handle<Tray>>>,
    /// The engine reports from its own thread; the app shows it later.
    trouble: Arc<Mutex<Option<String>>>,
    /// False for a further account: the tray icon, the autostart and the
    /// single instance belong to the first host.
    primary: bool,
}

impl LinuxHost {
    pub fn new() -> Result<Arc<Self>, String> {
        let base = dirs::data_local_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        let data_dir = base.join("BetterDrive");
        bd_model::private_fs::create_private_dir_all(&data_dir).map_err(|e| e.to_string())?;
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
            summary: Mutex::new(None),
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
        let mut engine = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?;
        if engine.is_some() {
            return Ok(());
        }
        let trouble = self.trouble.clone();
        let started = Engine::start(Config {
            data_dir: self.data_dir.clone(),
            folder: self.folder(),
            write_folder: WriteFolder::All,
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
    fn supports_multiple_accounts(&self) -> bool {
        true
    }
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
        if rust_i18n::locale().starts_with("fr") {
            "Fichiers"
        } else {
            "Files"
        }
    }

    fn folder_enabled(&self) -> Option<bool> {
        Some(self.enabled.load(Ordering::Relaxed))
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            return self.start_engine();
        }
        let running = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?
            .take();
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
    fn free_space(&self, progress: &crate::host::TaskProgress) -> Result<u64, String> {
        let engine = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?;
        let engine = engine
            .as_ref()
            .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
        let (files, bytes) = engine.free_space();
        progress.update(files, bytes, "");
        Ok(bytes)
    }
    fn download_all(&self, cancel: &AtomicBool, progress: &crate::host::TaskProgress) -> Result<u64, String> {
        if self.engine.lock().is_ok_and(|engine| engine.is_none()) {
            return Err(t!("error.folder_unavailable").into_owned());
        }
        Ok(bd_mount::read_everything_with_progress(&self.folder(), cancel, |files, bytes, name| {
            progress.update(files, bytes, name);
        })
        .1)
    }
    fn available_disk_space(&self) -> Option<u64> {
        // On Linux, FUSE stores downloaded file contents in `data_dir/folder/contents`.
        crate::host::available_disk_space_at(&self.data_dir)
    }
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        let mut files = 0u64;
        let mut bytes = 0u64;
        let folder_state = self.data_dir.join("folder");
        let contents = folder_state.join("contents");
        if contents.is_dir() {
            let (f, b) = contents_disk_usage(&contents);
            files += f;
            bytes = bytes.saturating_add(b);
        }
        let aside = folder_state.join("aside");
        if aside.is_dir() {
            let (f, b) = crate::host::dir_disk_usage(&aside);
            files += f;
            bytes = bytes.saturating_add(b);
        }
        Some((files, bytes))
    }

    fn find_onedrive(&self) -> Option<OneDriveFound> {
        crate::onedrive_linux::find()
    }
    fn find_onedrive_status(&self) -> Option<OneDriveFound> {
        crate::onedrive_linux::find_status()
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
    fn supports_in_place_takeover(&self) -> bool {
        true
    }
    fn takeover_active(&self) -> bool {
        crate::onedrive_linux::takeover_active(&self.data_dir)
            || (self.primary && crate::takeover_journal::has_active_takeover(&self.data_dir))
    }
    fn take_over_onedrive_folder(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
    ) -> Result<crate::host::TakeoverSummary, String> {
        crate::onedrive_linux::stop(&self.data_dir)?;
        let res = self.take_over_onedrive_folder_without_stopping(onedrive_folder, account_data_dir);
        if res.is_err() {
            let _ = crate::onedrive_linux::restore(&self.data_dir);
        }
        res
    }
    fn take_over_onedrive_folder_without_stopping(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
    ) -> Result<crate::host::TakeoverSummary, String> {
        if !onedrive_folder.is_dir() {
            return Err(t!("error.folder_place_invalid").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let canon_od = std::fs::canonicalize(onedrive_folder).map_err(|_| t!("error.folder_place_invalid").into_owned())?;
        let canon_home = std::fs::canonicalize(&home).unwrap_or_else(|_| home.clone());
        let canon_data = std::fs::canonicalize(&self.data_dir).unwrap_or_else(|_| self.data_dir.clone());
        // Never allow renaming `$HOME`, `/`, or any directory containing/inside BetterDrive's own data dir.
        if canon_od == canon_home
            || canon_od.parent().is_none()
            || canon_data.starts_with(&canon_od)
            || canon_od.starts_with(&canon_data)
        {
            return Err(t!("error.folder_place_invalid").into_owned());
        }

        // Snapshot previous folder config so any failure restores everything cleanly.
        let prev_place = std::fs::read(self.data_dir.join("folder-place")).ok();
        let prev_name = std::fs::read(self.data_dir.join("folder-name")).ok();
        let prev_folder = self.folder();
        let restore_folder_config = || {
            match &prev_place {
                Some(b) => {
                    let _ = bd_model::private_fs::write_private_atomic(&self.data_dir.join("folder-place"), b);
                }
                None => {
                    let _ = std::fs::remove_file(self.data_dir.join("folder-place"));
                }
            }
            match &prev_name {
                Some(b) => {
                    let _ = bd_model::private_fs::write_private_atomic(&self.data_dir.join("folder-name"), b);
                }
                None => {
                    let _ = std::fs::remove_file(self.data_dir.join("folder-name"));
                }
            }
            if let Ok(mut current) = self.folder.lock() {
                *current = prev_folder.clone();
            }
        };

        // 1. Stop any active FUSE mount on this account (OneDrive was already stopped in Phase 3).
        if let Ok(mut guard) = self.engine.lock() {
            if let Some(engine) = guard.take() {
                engine.stop();
            }
        }

        // 2. Measure the existing directory, then move it safely aside to `<name>.onedrive-backup`
        //    so FUSE mounts over a clean empty directory at the exact original path without hiding files.
        let (files, _bytes) = crate::host::dir_disk_usage(onedrive_folder);
        let parent = onedrive_folder
            .parent()
            .ok_or_else(|| t!("error.folder_place_invalid").into_owned())?;
        let base_name = onedrive_folder
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| t!("error.folder_name_invalid").into_owned())?;
        let mut backup = parent.join(format!("{base_name}.onedrive-backup"));
        let mut suffix = 1u32;
        while backup.symlink_metadata().is_ok() {
            backup = parent.join(format!("{base_name}.onedrive-backup-{suffix}"));
            suffix += 1;
        }
        if let Err(e) = std::fs::rename(onedrive_folder, &backup) {
            return Err(e.to_string());
        }
        if let Err(e) = std::fs::create_dir_all(onedrive_folder) {
            let _ = std::fs::rename(&backup, onedrive_folder);
            return Err(e.to_string());
        }

        let rollback = |data_dir: &std::path::Path, od: &std::path::Path, bk: &std::path::Path| {
            let _ = std::fs::remove_dir(od);
            let _ = std::fs::rename(bk, od);
            crate::onedrive_linux::clear_takeover_record(data_dir);
            let _ = crate::takeover_journal::remove_root(data_dir, data_dir);
            restore_folder_config();
        };

        let record = crate::onedrive_linux::LinuxTakeoverRecord {
            folder: onedrive_folder.to_path_buf(),
            backup: backup.clone(),
        };
        if let Err(e) = crate::onedrive_linux::save_takeover_record(&self.data_dir, &record) {
            rollback(&self.data_dir, onedrive_folder, &backup);
            return Err(e);
        }
        let kind_label = if bd_ffi::library::load(&self.data_dir).is_some() {
            Some("sharepoint".to_owned())
        } else {
            None
        };
        let _ = crate::takeover_journal::upsert_root(
            &self.data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: self.data_dir.clone(),
                folder: onedrive_folder.to_path_buf(),
                backup: Some(backup.clone()),
                kind: kind_label.clone(),
                phase: "preparing".into(),
            },
        );

        let adopted = match bd_mount::adopt_existing_folder(&self.data_dir, &home, onedrive_folder) {
            Ok(p) => p,
            Err(_) => {
                rollback(&self.data_dir, onedrive_folder, &backup);
                return Err(t!("error.folder_place_invalid").into_owned());
            }
        };
        if let Ok(mut current) = self.folder.lock() {
            *current = adopted.clone();
        }
        if let Err(e) = self.start_engine() {
            rollback(&self.data_dir, onedrive_folder, &backup);
            return Err(e);
        }

        // 3. Copy any truly unsynced / modified local-only files from the backup into the
        //    mounted BetterDrive folder, verified via QuickXorHash against state.db.
        let unsynced_copied = copy_unsynced_from_backup(&backup, &adopted, account_data_dir);
        let _ = crate::takeover_journal::upsert_root(
            &self.data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: self.data_dir.clone(),
                folder: adopted.clone(),
                backup: Some(backup.clone()),
                kind: kind_label,
                phase: "mounted".into(),
            },
        );
        if self.primary {
            self.take_sync_links();
        }

        Ok(crate::host::TakeoverSummary {
            folder: adopted,
            hydrated_kept_files: files,
            // Linux FUSE mounts an on-demand cache while keeping the previous copy intact in `.onedrive-backup`.
            hydrated_kept_bytes: 0,
            pins_restored: 0,
            stubs_replaced: 0,
            unsynced_copied,
        })
    }
    fn revert_takeover_root_only(&self) -> Result<(), String> {
        let rec = crate::onedrive_linux::load_takeover_record(&self.data_dir);
        self.set_folder(false)?;
        if let Some(rec) = rec {
            if rec.backup.is_dir() {
                // Wait briefly for lazy FUSE unmount (`fusermount3 -u -z`) to release the mountpoint
                // before removing it and moving the backup back — NEVER restart `onedrive` on an empty folder.
                let mut removed = !rec.folder.exists();
                for _ in 0..30 {
                    if removed {
                        break;
                    }
                    match std::fs::remove_dir(&rec.folder) {
                        Ok(()) => {
                            removed = true;
                            break;
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            removed = true;
                            break;
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
                    }
                }
                if !removed {
                    return Err(format!(
                        "could not remove mount directory {} (still busy); close terminals/files using it and retry",
                        rec.folder.display()
                    ));
                }
                std::fs::rename(&rec.backup, &rec.folder).map_err(|e| {
                    format!(
                        "could not restore {} from backup {}: {e}",
                        rec.folder.display(),
                        rec.backup.display()
                    )
                })?;
            }
        }
        if let Some(home) = dirs::home_dir() {
            let default_folder = bd_mount::reset_folder_location(&self.data_dir, &home);
            if let Ok(mut current) = self.folder.lock() {
                *current = default_folder;
            }
        }
        crate::onedrive_linux::clear_takeover_record(&self.data_dir);
        let _ = crate::takeover_journal::remove_root(&self.data_dir, &self.data_dir);
        Ok(())
    }
    fn revert_onedrive_takeover(&self) -> Result<(), String> {
        self.revert_takeover_root_only()?;
        if crate::onedrive_linux::stopped(&self.data_dir) {
            crate::onedrive_linux::restore(&self.data_dir)?;
        }
        Ok(())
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
    fn update_file(&self) -> Option<&'static str> {
        // Only x86_64 user-local archive installs (~/.local/bin/betterdrive-app)
        // can self-update; system packages and other architectures update manually.
        if !cfg!(target_arch = "x86_64") {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let home = dirs::home_dir()?;
        let expected = home.join(".local/bin/betterdrive-app");
        let matches = exe == expected
            || std::fs::canonicalize(&exe).ok() == std::fs::canonicalize(&expected).ok();
        matches.then_some("-linux-x86_64.tar.gz")
    }
    fn install_update(&self, file: &std::path::Path) -> Result<(), String> {
        let installed_bin = dirs::home_dir()
            .map(|h| h.join(".local/bin/betterdrive-app"))
            .ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let dir = file
            .parent()
            .ok_or_else(|| t!("error.no_data_dir").into_owned())?
            .join("unpacked");
        let _ = std::fs::remove_dir_all(&dir);
        bd_model::private_fs::create_private_dir_all(&dir).map_err(|e| e.to_string())?;
        let run = |command: &mut std::process::Command| match command.status() {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(format!("{command:?}: {status}")),
            Err(e) => Err(e.to_string()),
        };
        let install_res = run(std::process::Command::new("tar")
            .arg("-xzf")
            .arg(file)
            .arg("-C")
            .arg(&dir))
            .and_then(|()| {
                run(std::process::Command::new("sh")
                    .arg(dir.join("BetterDrive").join("install.sh"))
                    .stdout(std::process::Stdio::null()))
            });
        let _ = std::fs::remove_dir_all(&dir);
        install_res?;
        // Wait for this process to exit cleanly (releasing FUSE & socket) before relaunching.
        // Uses strictly POSIX `sleep 1` (dash/ash compatible) and detaches via `setsid` if present.
        let pid = std::process::id().to_string();
        std::process::Command::new("sh")
            .arg("-c")
            .arg("i=0; while kill -0 \"$1\" 2>/dev/null && [ \"$i\" -lt 120 ]; do sleep 1; i=$((i+1)); done; if command -v setsid >/dev/null 2>&1; then exec setsid \"$2\" --background; else exec \"$2\" --background; fi")
            .arg("betterdrive-relaunch")
            .arg(pid)
            .arg(installed_bin)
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
        if !self.primary {
            return;
        }
        if let Ok(mut slot) = self.summary.lock() {
            if slot.as_deref() == Some(summary) {
                return;
            }
            *slot = Some(summary.to_owned());
        }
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
        if self.enabled.load(Ordering::Relaxed) {
            let host = self.clone();
            std::thread::spawn(move || {
                if let Err(e) = host.start_engine() {
                    host.enabled.store(false, Ordering::Relaxed);
                    if let Ok(mut slot) = host.trouble.lock() {
                        *slot = Some(e);
                    }
                }
            });
        }
        if !self.primary {
            return;
        }
        // Spawn the tray independently of `start_engine` so a slow/failed FUSE mount
        // never blocks the tray icon from appearing.
        std::thread::spawn(move || {
            let labels = self.labels.lock().ok().and_then(|slot| slot.clone());
            let initial_summary = self
                .summary
                .lock()
                .ok()
                .and_then(|slot| slot.clone())
                .unwrap_or_else(|| "BetterDrive".to_owned());
            let tray = Tray {
                summary: initial_summary,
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
        if self.primary {
            let _ = std::fs::remove_file(socket_path());
        }
    }

    fn quit_on_close(&self) -> bool {
        // Without a tray icon there would be no way to reach the app again.
        self.primary && self.tray.lock().is_ok_and(|tray| tray.is_none())
    }
}

/// Returns `true` if `s` looks like a base64-encoded 20-byte QuickXorHash (28 chars, `=`).
fn is_quick_xor_hash(s: &str) -> bool {
    s.len() == 28
        && s.ends_with('=')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Copies any truly local-only or hash-differing files from `backup_root` into the
/// newly mounted BetterDrive folder `dst_root`, checking `state.db` via `bd_ffi::Bridge`
/// so already-synced files are never redundantly uploaded.
fn copy_unsynced_from_backup(backup_root: &std::path::Path, dst_root: &std::path::Path, data_dir: &std::path::Path) -> u64 {
    let Ok(bridge) = bd_ffi::Bridge::open(data_dir) else {
        return 0;
    };
    let Some(root_id) = serde_json::from_str::<serde_json::Value>(&bridge.call(r#"{"op":"root"}"#))
        .ok()
        .and_then(|v| v.get("ok")?.get("id")?.as_str().map(str::to_owned))
    else {
        // Without a synced remote root in `state.db`, never blindly copy the entire backup.
        return 0;
    };
    let prefs = bd_ffi::prefs::sync(data_dir);
    copy_unsynced_dir(backup_root, dst_root, &bridge, &prefs, Some(&root_id), "", 0)
}

fn copy_unsynced_dir(
    src_dir: &std::path::Path,
    dst_dir: &std::path::Path,
    bridge: &bd_ffi::Bridge,
    prefs: &bd_ffi::prefs::Prefs,
    remote_dir_id: Option<&str>,
    rel_prefix: &str,
    depth: usize,
) -> u64 {
    if depth > 64 {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(src_dir) else {
        return 0;
    };
    let mut copied = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel_path = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        if bd_ffi::write::stays_local(&name_str)
            || bd_fuse::is_scratch(&name_str)
            || prefs.excludes(&name_str)
            || prefs.excludes_path(&rel_path)
        {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        let remote = remote_dir_id.and_then(|pid| {
            let req = serde_json::json!({ "op": "child", "parent": pid, "name": name_str }).to_string();
            let reply = serde_json::from_str::<serde_json::Value>(&bridge.call(&req)).ok()?;
            let item = reply.get("ok")?;
            (!item.is_null()).then(|| item.clone())
        });
        if ft.is_dir() {
            let child_id = remote
                .as_ref()
                .filter(|v| v.get("folder").and_then(serde_json::Value::as_bool) == Some(true))
                .and_then(|v| v.get("id").and_then(serde_json::Value::as_str))
                .map(str::to_owned);
            copied += copy_unsynced_dir(
                &src_path,
                &dst_path,
                bridge,
                prefs,
                child_id.as_deref(),
                &rel_path,
                depth + 1,
            );
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let should_copy = match remote.as_ref().filter(|v| v.get("folder").and_then(serde_json::Value::as_bool) != Some(true)) {
            None => true,
            Some(item) => {
                let remote_size = item.get("size").and_then(serde_json::Value::as_u64).unwrap_or(0);
                let version = item.get("version").and_then(serde_json::Value::as_str);
                let remote_hash = item
                    .get("contentVersion")
                    .and_then(serde_json::Value::as_str)
                    .filter(|h| Some(*h) != version && is_quick_xor_hash(h));
                if meta.len() != remote_size {
                    true
                } else if let Some(expected) = remote_hash {
                    bd_hash::hash_file(&src_path).ok().is_some_and(|actual| actual != expected)
                } else {
                    false
                }
            }
        };
        if !should_copy {
            continue;
        }
        if let Some(parent) = dst_path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        if std::fs::copy(&src_path, &dst_path).is_ok() {
            copied += 1;
        }
    }
    copied
}

/// Counts files and allocated disk bytes in the FUSE `folder/contents` cache directory.
/// Matches `bd_fuse::Cache::free`: skips extension sidecars (`.meta`, `.dirty`, etc.)
/// and counts allocated blocks (`meta.blocks() * 512`) so sparse placeholders with
/// zero allocated blocks do not inflate local disk usage.
fn contents_disk_usage(dir: &std::path::Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;

    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    let mut files = 0u64;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        if path.extension().is_some() {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let blocks = meta.blocks();
        if blocks > 0 {
            files += 1;
            bytes = bytes.saturating_add(blocks.saturating_mul(512));
        }
    }
    (files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("bd-linux-{label}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn local_disk_usage_handles_missing_folder_dir() {
        let tmp = TempDir::new("missing-folder");
        let host = LinuxHost::serving(tmp.0.clone(), false).expect("create LinuxHost");
        assert_eq!(host.local_disk_usage(), Some((0, 0)));
    }

    #[test]
    fn local_disk_usage_counts_allocated_cache_blocks_and_aside_ignoring_sidecars_and_sparse() {
        let tmp = TempDir::new("cache-usage");
        let contents = tmp.0.join("folder").join("contents");
        let aside = tmp.0.join("folder").join("aside");
        std::fs::create_dir_all(&contents).expect("create contents dir");
        std::fs::create_dir_all(&aside).expect("create aside dir");

        // Sparse placeholder with non-zero logical length but zero allocated blocks.
        let sparse_path = contents.join("0001_sparse");
        let sparse_file = std::fs::File::create(&sparse_path).expect("create sparse file");
        sparse_file.set_len(1024 * 1024).expect("set sparse len");
        drop(sparse_file);
        assert_eq!(
            std::fs::metadata(&sparse_path).expect("sparse metadata").blocks(),
            0,
            "sparse placeholder should have zero allocated blocks"
        );

        // Allocated cache file with written content.
        let allocated_path = contents.join("0002_allocated");
        let mut allocated_file = std::fs::File::create(&allocated_path).expect("create allocated file");
        allocated_file
            .write_all(&vec![0xAB; 8192])
            .expect("write allocated file");
        allocated_file.sync_data().expect("sync allocated file");
        drop(allocated_file);
        let allocated_blocks = std::fs::metadata(&allocated_path)
            .expect("allocated metadata")
            .blocks();
        assert!(allocated_blocks > 0, "allocated file should consume disk blocks");

        // Sidecars with non-zero data that must be ignored.
        std::fs::write(contents.join("0002_allocated.meta"), vec![0x01; 4096]).expect("write .meta sidecar");
        std::fs::write(contents.join("0002_allocated.dirty"), vec![0x02; 4096]).expect("write .dirty sidecar");

        // Aside file counted via dir_disk_usage (logical byte size).
        let aside_data = b"unsynced aside payload";
        std::fs::write(aside.join("local.tmp"), aside_data).expect("write aside file");

        let host = LinuxHost::serving(tmp.0.clone(), false).expect("create LinuxHost");
        let expected_bytes = allocated_blocks * 512 + aside_data.len() as u64;
        assert_eq!(host.local_disk_usage(), Some((2, expected_bytes)));
    }

    #[test]
    fn copy_unsynced_from_backup_skips_path_excluded_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let backup = tmp.path().join("backup");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&data_dir).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        // Populate a minimal state.db with a drive root so copy_unsynced_from_backup runs.
        {
            let mut store = bd_store::Store::open(&data_dir.join("state.db")).unwrap();
            let account_id = store
                .upsert_account(bd_model::AccountKind::Personal, None, "linux@example.com")
                .unwrap();
            let drive_id = store.upsert_drive(account_id, "drive-1").unwrap();
            store
                .apply_delta_page(
                    drive_id,
                    &[bd_model::RemoteChange::Upsert(bd_model::RemoteItem {
                        id: "root".into(),
                        parent_id: None,
                        name: "root".into(),
                        is_folder: true,
                        size: 0,
                        etag: None,
                        ctag: None,
                        quick_xor_hash: None,
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                    })],
                    None,
                    None,
                )
                .unwrap();
        }

        // Save relative-path exclusions into prefs.json.
        let prefs = bd_ffi::prefs::Prefs {
            exclude_paths: vec!["node_modules".into(), "Projects/Build".into()],
            ..Default::default()
        };
        bd_ffi::prefs::store(&data_dir, prefs).unwrap();

        // Create local-only files in both excluded and non-excluded folders.
        std::fs::create_dir_all(backup.join("app/node_modules/pkg")).unwrap();
        std::fs::write(backup.join("app/node_modules/pkg/index.js"), "ignored").unwrap();
        std::fs::create_dir_all(backup.join("Projects/Build/obj")).unwrap();
        std::fs::write(backup.join("Projects/Build/obj/main.o"), "ignored").unwrap();
        std::fs::create_dir_all(backup.join("Projects/src")).unwrap();
        std::fs::write(backup.join("Projects/src/main.rs"), "fn main() {}").unwrap();

        let copied = copy_unsynced_from_backup(&backup, &dst, &data_dir);
        assert_eq!(copied, 1);
        assert!(dst.join("Projects/src/main.rs").is_file());
        assert!(!dst.join("app/node_modules/pkg/index.js").exists());
        assert!(!dst.join("Projects/Build/obj/main.o").exists());

        // Reset global prefs so other tests are unaffected.
        bd_ffi::prefs::store(&data_dir, bd_ffi::prefs::Prefs::default()).unwrap();
    }
}
