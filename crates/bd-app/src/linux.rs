//! Linux host: the folder (a FUSE mount served by `bd-mount` inside the
//! app), the tray icon where the desktop has one, launch at sign-in, and a
//! single running copy of the app.

use std::io::{Read as _, Write as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use bd_mount::{Config, Engine, Event, ItemStatus, WriteFolder};
use ksni::blocking::TrayMethods as _;
use rust_i18n::t;
use serde_json::json;

use crate::host::{Host, MenuLabels, OneDriveFound};
use crate::Command;

/// Passed by the desktop at sign-in: start without a window.
pub const BACKGROUND_FLAG: &str = "--background";
/// Open the OneDrive / SharePoint share dialog for an item.
pub const SHARE_FLAG: &str = "--share";
/// Copy a view-only sharing link for an item to the clipboard.
pub const COPY_LINK_FLAG: &str = "--copy-link";
/// Open the OneDrive / SharePoint manage-access dialog for an item.
pub const MANAGE_ACCESS_FLAG: &str = "--manage-access";
/// Open an item on the OneDrive / SharePoint website.
pub const VIEW_ONLINE_FLAG: &str = "--view-online";
/// Open an item's version history on OneDrive / SharePoint.
pub const VERSION_HISTORY_FLAG: &str = "--version-history";
/// Evict a single idle cached file from the local FUSE cache.
pub const FREE_FILE_FLAG: &str = "--free-file";
/// Print the non-hydrating local sync/cache status of an item.
pub const STATUS_FLAG: &str = "--status";
/// Name of the launcher installed with the app, and of its icon.
const DESKTOP_ID: &str = "betterdrive";

/// Live `LinuxHost` instances (primary + secondary accounts) reachable by the
/// single-instance Unix socket server.
static HOSTS: OnceLock<Mutex<Vec<Weak<LinuxHost>>>> = OnceLock::new();

fn register_host(host: &Arc<LinuxHost>) {
    let hosts = HOSTS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut list) = hosts.lock() {
        list.retain(|w| w.strong_count() > 0);
        list.push(Arc::downgrade(host));
    }
}

fn strip_folder_prefix(item: &Path, folder: &Path) -> Option<PathBuf> {
    if let Ok(rel) = item.strip_prefix(folder) {
        return Some(rel.to_path_buf());
    }
    let canon_folder = std::fs::canonicalize(folder).ok()?;
    let canon_item = std::fs::canonicalize(item).ok()?;
    canon_item.strip_prefix(&canon_folder).ok().map(Path::to_path_buf)
}

fn host_for_path(path: &Path) -> Option<(Arc<LinuxHost>, PathBuf)> {
    let hosts = HOSTS.get()?;
    let live: Vec<Arc<LinuxHost>> = {
        let Ok(mut list) = hosts.lock() else { return None };
        list.retain(|w| w.strong_count() > 0);
        list.iter().filter_map(Weak::upgrade).collect()
    };
    let mut best: Option<(usize, Arc<LinuxHost>, PathBuf)> = None;
    for host in live {
        let folder = host.folder();
        if let Some(rel) = strip_folder_prefix(path, &folder) {
            let depth = folder.components().count();
            if best.as_ref().is_none_or(|(d, _, _)| depth > *d) {
                best = Some((depth, host, rel));
            }
        }
    }
    best.map(|(_, host, rel)| (host, rel))
}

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

fn handle_ipc_stream(
    mut stream: UnixStream,
    on_show: &impl Fn(),
    on_json: &impl Fn(&serde_json::Value) -> serde_json::Value,
) {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(2)));
    let mut first = [0u8; 1];
    if stream.read_exact(&mut first).is_err() {
        return;
    }
    // Backward compatibility with legacy raw `show` command (4 bytes, no newline).
    if first[0] == b's' {
        let mut rest = [0u8; 3];
        if stream.read_exact(&mut rest).is_ok() && &rest == b"how" {
            on_show();
        }
        return;
    }
    if first[0] != b'{' {
        return;
    }
    let mut buf = Vec::with_capacity(256);
    buf.push(first[0]);
    let mut chunk = [0u8; 512];
    while buf.len() < 65_536 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(nl) = chunk[..n].iter().position(|&b| b == b'\n') {
                    buf.extend_from_slice(&chunk[..nl]);
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(_) => break,
        }
    }
    let reply = match serde_json::from_slice::<serde_json::Value>(&buf) {
        Ok(req) => on_json(&req),
        Err(e) => json!({ "error": format!("invalid request: {e}") }),
    };
    if let Ok(mut line) = serde_json::to_vec(&reply) {
        line.push(b'\n');
        let _ = stream.write_all(&line);
        let _ = stream.flush();
    }
}

fn dispatch_ipc_json(req: &serde_json::Value) -> serde_json::Value {
    let op = req.get("op").and_then(serde_json::Value::as_str).unwrap_or("");
    match op {
        "show" => {
            crate::send(Command::ShowWindow);
            json!({ "ok": true })
        }
        "free_file" => {
            let Some(path_str) = req.get("path").and_then(serde_json::Value::as_str) else {
                return json!({ "error": "missing path" });
            };
            let path = Path::new(path_str);
            let Some((host, _rel)) = host_for_path(path) else {
                return json!({ "error": t!("error.folder_unavailable").into_owned() });
            };
            match host.free_file(path) {
                Ok(bytes) => json!({ "ok": { "bytes": bytes } }),
                Err(e) => json!({ "error": e }),
            }
        }
        "status" => {
            let Some(path_str) = req.get("path").and_then(serde_json::Value::as_str) else {
                return json!({ "error": "missing path" });
            };
            let path = Path::new(path_str);
            match host_for_path(path) {
                Some((host, rel)) => {
                    let status = host.item_status(&rel);
                    json!({ "ok": { "status": status.as_str() } })
                }
                None => json!({ "ok": { "status": "none" } }),
            }
        }
        _ => json!({ "error": "unknown operation" }),
    }
}

/// Sends a single JSON request over a Unix socket and parses the JSON reply.
fn ipc_call(sock: &Path, req: &serde_json::Value, timeout: std::time::Duration) -> Result<serde_json::Value, String> {
    let mut stream = UnixStream::connect(sock).map_err(|e| e.to_string())?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut payload = serde_json::to_vec(req).map_err(|e| e.to_string())?;
    payload.push(b'\n');
    stream.write_all(&payload).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    let mut chunk = [0u8; 512];
    while resp.len() < 65_536 {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(nl) = chunk[..n].iter().position(|&b| b == b'\n') {
                    resp.extend_from_slice(&chunk[..nl]);
                    break;
                }
                resp.extend_from_slice(&chunk[..n]);
            }
            Err(e) => return Err(e.to_string()),
        }
    }
    serde_json::from_slice(&resp).map_err(|e| e.to_string())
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
            let Ok(stream) = stream else { break };
            handle_ipc_stream(stream, &|| crate::send(Command::ShowWindow), &dispatch_ipc_json);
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
        let host = Arc::new(Self::serving(data_dir, true)?);
        register_host(&host);
        Ok(host)
    }

    fn item_status(&self, relative: &Path) -> ItemStatus {
        let Ok(engine) = self.engine.lock() else {
            return ItemStatus::Unknown;
        };
        match engine.as_ref() {
            Some(engine) => engine.item_status(relative),
            None => ItemStatus::Unknown,
        }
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
        let host = Arc::new(Self::serving(data_dir.to_owned(), false).ok()?);
        register_host(&host);
        Some(host)
    }
    fn is_primary(&self) -> bool {
        self.primary
    }
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(self.data_dir.clone())
    }
    fn client_id(&self) -> String {
        self.policy().client_id
    }
    fn policy(&self) -> bd_auth::policy::EnterprisePolicy {
        let os = bd_auth::policy::load_linux_policy_from(std::path::Path::new(
            bd_auth::policy::LINUX_POLICY_PATH,
        ))
        .unwrap_or_default();
        let env = bd_auth::policy::load_env_policy();
        bd_auth::policy::resolve_from_layers(os, env, crate::CLIENT_ID).unwrap_or_else(|e| {
            eprintln!("BetterDrive: invalid enterprise policy: {e}");
            bd_auth::policy::EnterprisePolicy::default()
        })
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
    fn frees_files(&self) -> bool {
        true
    }
    fn free_file(&self, path: &std::path::Path) -> Result<u64, String> {
        let folder = self.folder();
        let rel = strip_folder_prefix(path, &folder)
            .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
        let engine = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?;
        let engine = engine
            .as_ref()
            .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
        Ok(engine.free_file(&rel))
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
        // Only x86_64 and aarch64 user-local archive installs (~/.local/bin/betterdrive-app)
        // can self-update; system .deb packages (/usr/bin/betterdrive-app) update via APT.
        let exe = std::env::current_exe().ok()?;
        let home = dirs::home_dir()?;
        update_file_for(std::env::consts::ARCH, &exe, &home)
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

/// Returns the release asset suffix for self-updates when running from a per-user
/// archive install (`~/.local/bin/betterdrive-app`) on a supported Linux architecture.
/// System `.deb` installs (`/usr/bin/betterdrive-app`) return `None` so APT manages upgrades.
fn update_file_for(arch: &str, exe: &std::path::Path, home: &std::path::Path) -> Option<&'static str> {
    let suffix = match arch {
        "x86_64" => "-linux-x86_64.tar.gz",
        "aarch64" => "-linux-aarch64.tar.gz",
        _ => return None,
    };
    let expected = home.join(".local/bin/betterdrive-app");
    let matches = exe == expected
        || matches!(
            (std::fs::canonicalize(exe), std::fs::canonicalize(&expected)),
            (Ok(a), Ok(b)) if a == b
        );
    matches.then_some(suffix)
}

/// Data folder and BetterDrive mount folder for every configured account
/// (primary + secondary accounts/libraries).
fn configured_accounts(root: &Path, home: &Path) -> Vec<(PathBuf, PathBuf)> {
    bd_ffi::profiles::all(root)
        .into_iter()
        .map(|data_dir| {
            let folder = bd_mount::folder_path(&data_dir, home);
            (data_dir, folder)
        })
        .collect()
}

/// Resolves an absolute item path to `(account_data_dir, relative_path)` across
/// primary and secondary accounts, preferring the deepest matching folder.
fn account_for_item(root: &Path, home: &Path, item: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut best: Option<(usize, PathBuf, PathBuf)> = None;
    for (data_dir, folder) in configured_accounts(root, home) {
        if let Some(rel) = strip_folder_prefix(item, &folder) {
            let depth = folder.components().count();
            if best.as_ref().is_none_or(|(d, _, _)| depth > *d) {
                best = Some((depth, data_dir, rel));
            }
        }
    }
    best.map(|(_, data_dir, rel)| (data_dir, rel))
}

fn notify_user(title: &str, body: &str) {
    let _ = notify_rust::Notification::new()
        .appname("BetterDrive")
        .icon(DESKTOP_ID)
        .summary(title)
        .body(body)
        .show();
}

fn open_url_linux(url: &str) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not open browser: {e}"))
}

fn copy_text_linux(text: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    let mut candidates: Vec<(&str, &[&str])> = Vec::new();
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        candidates.push(("wl-copy", &[]));
    }
    candidates.push(("xclip", &["-selection", "clipboard"]));
    candidates.push(("xsel", &["--clipboard", "--input"]));
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        candidates.push(("wl-copy", &[]));
    }

    for (cmd, args) in candidates {
        let Ok(mut child) = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        if wrote && child.wait().is_ok_and(|s| s.success()) {
            return Ok(());
        }
    }
    Err("the clipboard is not available (install wl-clipboard, xclip, or xsel)".into())
}

fn absolutize(item: &Path) -> PathBuf {
    if item.is_absolute() {
        item.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(item))
            .unwrap_or_else(|_| item.to_path_buf())
    }
}

/// Runs a Linux CLI helper flag (`--share`, `--copy-link`, `--manage-access`,
/// `--view-online`, `--version-history`, `--free-file`, or `--status`).
pub fn run_helper_action(flag: &str, item: &Path) {
    let abs = absolutize(item);
    if flag == STATUS_FLAG {
        let status = query_status_via_socket(&socket_path(), &abs);
        println!("{status}");
        return;
    }

    let root = dirs::data_local_dir().map(|d| d.join("BetterDrive"));
    if let Some(root) = &root {
        crate::i18n::apply(crate::settings::Settings::load(root).language);
    }
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "BetterDrive".into());

    let result = if flag == FREE_FILE_FLAG {
        free_file_via_socket(&socket_path(), &abs)
    } else {
        run_bridge_item_action(flag, &abs, root.as_deref())
    };

    let told = match result {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(e) => t!("error.prefix", message = e).into_owned(),
    };
    notify_user(&name, &told);
}

fn query_status_via_socket(sock: &Path, abs_path: &Path) -> String {
    let req = json!({ "op": "status", "path": abs_path.to_string_lossy() });
    match ipc_call(sock, &req, std::time::Duration::from_millis(500)) {
        Ok(reply) => reply
            .get("ok")
            .and_then(|ok| ok.get("status"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("none")
            .to_owned(),
        Err(_) => "none".to_owned(),
    }
}

fn free_file_via_socket(sock: &Path, abs_path: &Path) -> Result<Option<String>, String> {
    let req = json!({ "op": "free_file", "path": abs_path.to_string_lossy() });
    let reply = ipc_call(sock, &req, std::time::Duration::from_secs(10))
        .map_err(|_| t!("error.folder_unavailable").into_owned())?;
    if let Some(err) = reply.get("error").and_then(serde_json::Value::as_str) {
        return Err(err.to_owned());
    }
    let bytes = reply
        .get("ok")
        .and_then(|ok| ok.get("bytes"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if bytes == 0 {
        Ok(Some(t!("item.nothing_to_free").into_owned()))
    } else {
        Ok(Some(
            t!("item.freed", size = crate::state::human_size(bytes)).into_owned(),
        ))
    }
}

fn run_bridge_item_action(flag: &str, abs_path: &Path, root: Option<&Path>) -> Result<Option<String>, String> {
    let root = root.ok_or_else(|| t!("error.no_data_dir").into_owned())?;
    let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
    let (data_dir, inside) = account_for_item(root, &home, abs_path)
        .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
    let rel = inside.to_string_lossy().replace('\\', "/");
    let bridge = bd_ffi::Bridge::open(&data_dir).map_err(|e| e.to_string())?;
    if flag == COPY_LINK_FLAG {
        let reply: serde_json::Value =
            serde_json::from_str(&bridge.call(&json!({ "op": "share_link", "path": rel }).to_string()))
                .map_err(|e| e.to_string())?;
        let url = match reply["ok"]["url"].as_str() {
            Some(url) if url.starts_with("https://") => url.to_owned(),
            _ => {
                return Err(reply["error"]
                    .as_str()
                    .unwrap_or("no answer from OneDrive")
                    .to_owned())
            }
        };
        copy_text_linux(&url)?;
        let msg = if reply["ok"]["scope"].as_str() == Some("organization") {
            t!("item.link_copied_org")
        } else {
            t!("item.link_copied")
        };
        return Ok(Some(msg.into_owned()));
    }
    let field = match flag {
        SHARE_FLAG => "share",
        MANAGE_ACCESS_FLAG => "manageAccess",
        VERSION_HISTORY_FLAG => "versionHistory",
        _ => "viewOnline",
    };
    let reply: serde_json::Value =
        serde_json::from_str(&bridge.call(&json!({ "op": "item_actions", "path": rel }).to_string()))
            .map_err(|e| e.to_string())?;
    let url = match reply["ok"][field].as_str() {
        Some(url) if url.starts_with("https://") => url.to_owned(),
        _ => {
            return Err(reply["error"]
                .as_str()
                .unwrap_or("no answer from OneDrive")
                .to_owned())
        }
    };
    open_url_linux(&url)?;
    Ok(None)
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
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn update_file_x86_64_user_local_install() {
        let home = Path::new("/home/alice");
        let exe = home.join(".local/bin/betterdrive-app");
        assert_eq!(
            update_file_for("x86_64", &exe, home),
            Some("-linux-x86_64.tar.gz")
        );
    }

    #[test]
    fn update_file_aarch64_user_local_install() {
        let home = Path::new("/home/alice");
        let exe = home.join(".local/bin/betterdrive-app");
        assert_eq!(
            update_file_for("aarch64", &exe, home),
            Some("-linux-aarch64.tar.gz")
        );
    }

    #[test]
    fn update_file_disabled_for_deb_system_install() {
        let home = Path::new("/home/alice");
        let deb_exe = Path::new("/usr/bin/betterdrive-app");
        assert_eq!(update_file_for("x86_64", deb_exe, home), None);
        assert_eq!(update_file_for("aarch64", deb_exe, home), None);
    }

    #[test]
    fn update_file_disabled_for_unsupported_arch() {
        let home = Path::new("/home/alice");
        let exe = home.join(".local/bin/betterdrive-app");
        assert_eq!(update_file_for("riscv64", &exe, home), None);
    }

    #[test]
    fn update_file_resolves_symlink_and_rejects_missing_other_path() {
        let dir = std::env::temp_dir().join(format!("bd-linux-update-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bin_dir = dir.join(".local/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let real_bin = bin_dir.join("betterdrive-app");
        std::fs::write(&real_bin, b"").unwrap();
        let link_bin = dir.join("betterdrive-link");
        std::os::unix::fs::symlink(&real_bin, &link_bin).unwrap();

        assert_eq!(
            update_file_for("aarch64", &link_bin, &dir),
            Some("-linux-aarch64.tar.gz")
        );
        assert_eq!(
            update_file_for("aarch64", Path::new("/nonexistent/betterdrive-app"), &dir),
            None
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bd-app-linux-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ipc_socket_supports_legacy_show_and_json_requests() {
        let dir = temp_dir("ipc");
        let sock = dir.join("betterdrive.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let show_hits = Arc::new(AtomicUsize::new(0));
        let show_hits_srv = show_hits.clone();

        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(5) {
                let stream = stream.unwrap();
                let show_ref = show_hits_srv.clone();
                handle_ipc_stream(
                    stream,
                    &move || {
                        show_ref.fetch_add(1, Ordering::SeqCst);
                    },
                    &|req| match req["op"].as_str() {
                        Some("status") => match req["path"].as_str() {
                            Some("/home/u/BetterDrive/a.txt") => json!({ "ok": { "status": "cached" } }),
                            Some("/home/u/BetterDrive/b.txt") => json!({ "ok": { "status": "cloud" } }),
                            _ => json!({ "ok": { "status": "none" } }),
                        },
                        Some("free_file") => match req["path"].as_str() {
                            Some("/home/u/BetterDrive/a.txt") => json!({ "ok": { "bytes": 4096 } }),
                            Some("/home/u/BetterDrive/open.txt") => json!({ "ok": { "bytes": 0 } }),
                            _ => json!({ "error": "outside folder" }),
                        },
                        _ => json!({ "error": "unknown" }),
                    },
                );
            }
        });

        // 1. Legacy 4-byte `show` command (backward compatibility).
        {
            let mut s = UnixStream::connect(&sock).unwrap();
            s.write_all(b"show").unwrap();
        }
        // 2. Non-hydrating status queries.
        assert_eq!(query_status_via_socket(&sock, Path::new("/home/u/BetterDrive/a.txt")), "cached");
        assert_eq!(query_status_via_socket(&sock, Path::new("/home/u/BetterDrive/b.txt")), "cloud");
        // 3. Single-file eviction (freed bytes vs nothing to free).
        let freed_msg = free_file_via_socket(&sock, Path::new("/home/u/BetterDrive/a.txt"))
            .unwrap()
            .unwrap();
        assert!(!freed_msg.is_empty());
        let zero_msg = free_file_via_socket(&sock, Path::new("/home/u/BetterDrive/open.txt"))
            .unwrap()
            .unwrap();
        assert_ne!(freed_msg, zero_msg);

        server.join().unwrap();
        assert_eq!(show_hits.load(Ordering::SeqCst), 1);

        // Missing socket fails softly for status ("none") and returns Err for free_file.
        let missing = dir.join("missing.sock");
        assert_eq!(query_status_via_socket(&missing, Path::new("/home/u/BetterDrive/a.txt")), "none");
        assert!(free_file_via_socket(&missing, Path::new("/home/u/BetterDrive/a.txt")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_for_item_matches_primary_and_secondary_accounts() {
        let dir = temp_dir("accounts");
        let root = dir.join("data");
        let home = dir.join("home");
        let secondary = root.join("accounts").join("2");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&secondary).unwrap();
        std::fs::create_dir_all(&home).unwrap();

        let primary_item = home.join("BetterDrive").join("Docs").join("plan.docx");
        let (data_dir, rel) = account_for_item(&root, &home, &primary_item).unwrap();
        assert_eq!(data_dir, root);
        assert_eq!(rel, PathBuf::from("Docs/plan.docx"));

        let secondary_item = home.join("BetterDrive 2").join("Team").join("sheet.xlsx");
        let (data_dir2, rel2) = account_for_item(&root, &home, &secondary_item).unwrap();
        assert_eq!(data_dir2, secondary);
        assert_eq!(rel2, PathBuf::from("Team/sheet.xlsx"));

        let outside = home.join("Documents").join("other.txt");
        assert!(account_for_item(&root, &home, &outside).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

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
                        remote_drive_id: None,
                        remote_item_id: None,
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
