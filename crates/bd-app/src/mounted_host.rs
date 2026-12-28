//! Shared host state and folder/engine lifecycle for mounted-folder hosts
//! (`WindowsHost` on Windows, `LinuxHost` on Linux).
//!
//! Platform-specific UX hooks (Windows Explorer refresh, icon string formatting,
//! Win32 tray; Linux `ksni` tray updates, Unix socket cleanup) stay in the
//! platform host structs that compose [`MountedHost`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bd_mount::{Config, Engine, Event, WriteFolder};
use rust_i18n::t;

use crate::host::MenuLabels;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrayMenuState {
    pub(crate) summary: String,
    pub(crate) alert: bool,
    pub(crate) paused: bool,
}

impl Default for TrayMenuState {
    fn default() -> Self {
        Self {
            summary: "BetterDrive".to_owned(),
            alert: false,
            paused: false,
        }
    }
}

pub(crate) struct MountedHost {
    data_dir: PathBuf,
    /// Where the folder is: the person's folder, then the name they chose.
    folder: Mutex<PathBuf>,
    engine: Mutex<Option<Engine>>,
    enabled: AtomicBool,
    labels: Mutex<Option<MenuLabels>>,
    tray_state: Mutex<Option<TrayMenuState>>,
    /// The engine reports from its own thread; the app shows it later.
    trouble: Arc<Mutex<Option<String>>>,
    /// False for a further account: the tray icon, launch at sign-in, and
    /// single instance belong to the first host.
    primary: bool,
}

impl MountedHost {
    pub(crate) fn new(data_dir: PathBuf, primary: bool) -> Result<Self, String> {
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::folder_path(&data_dir, &home);
        Ok(Self {
            enabled: AtomicBool::new(bd_mount::is_registered(&data_dir)),
            data_dir,
            folder: Mutex::new(folder),
            engine: Mutex::new(None),
            labels: Mutex::new(None),
            tray_state: Mutex::new(None),
            trouble: Arc::new(Mutex::new(None)),
            primary,
        })
    }

    pub(crate) fn primary_default() -> Result<Self, String> {
        let base = dirs::data_local_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
        let data_dir = base.join("BetterDrive");
        bd_model::private_fs::create_private_dir_all(&data_dir).map_err(|e| e.to_string())?;
        Self::new(data_dir, true)
    }

    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(crate) fn is_primary(&self) -> bool {
        self.primary
    }

    pub(crate) fn folder(&self) -> PathBuf {
        self.folder.lock().map(|folder| folder.clone()).unwrap_or_default()
    }

    pub(crate) fn set_folder_cached(&self, folder: PathBuf) {
        if let Ok(mut current) = self.folder.lock() {
            *current = folder;
        }
    }

    #[cfg(windows)]
    pub(crate) fn folder_lock(&self) -> &Mutex<PathBuf> {
        &self.folder
    }

    pub(crate) fn folder_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Starts serving the folder. Waits for the OS mount: not for the main thread.
    pub(crate) fn start_engine(&self, icon: String) -> Result<(), String> {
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
            icon,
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

    /// Enables or disables the mounted folder (stops and unregisters when `enabled == false`).
    pub(crate) fn set_folder(&self, enabled: bool, icon: String) -> Result<(), String> {
        if enabled {
            return self.start_engine(icon);
        }
        #[cfg(windows)]
        let journal = crate::profile_import::disconnect_guard(&self.data_dir)?;
        let running = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?
            .take();
        if let Some(engine) = running {
            engine.stop();
        }
        if bd_mount::is_registered(&self.data_dir) {
            #[cfg(windows)]
            bd_mount::unregister_with_journal(&self.data_dir, &journal)?;
            #[cfg(not(windows))]
            bd_mount::unregister(&self.data_dir)?;
        }
        self.enabled.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Stops the running mount engine if one is active (without unregistering).
    pub(crate) fn stop_engine(&self) {
        let running = self.engine.lock().ok().and_then(|mut engine| engine.take());
        if let Some(engine) = running {
            engine.stop();
        }
    }

    pub(crate) fn signal(&self) {
        if let Ok(engine) = self.engine.lock() {
            if let Some(engine) = engine.as_ref() {
                engine.signal();
            }
        }
    }

    pub(crate) fn folder_name(&self) -> String {
        bd_mount::folder_name(&self.data_dir)
    }

    pub(crate) fn set_folder_name(&self, name: &str) -> Result<(), String> {
        if self.enabled.load(Ordering::Relaxed) {
            return Err(t!("error.folder_name_in_use").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::rename_folder(&self.data_dir, &home, name).map_err(|e| match e {
            bd_mount::NameError::Invalid => t!("error.folder_name_invalid").into_owned(),
            bd_mount::NameError::Taken => t!("error.folder_name_taken").into_owned(),
        })?;
        self.set_folder_cached(folder);
        Ok(())
    }

    pub(crate) fn set_folder_place(&self, place: &Path) -> Result<(), String> {
        if self.enabled.load(Ordering::Relaxed) {
            return Err(t!("error.folder_name_in_use").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::set_folder_place(&self.data_dir, &home, place)
            .map_err(|_| t!("error.folder_place_invalid").into_owned())?;
        self.set_folder_cached(folder);
        Ok(())
    }

    pub(crate) fn folder_path(&self) -> PathBuf {
        self.folder()
    }

    pub(crate) fn take_trouble(&self) -> Option<String> {
        self.trouble.lock().ok()?.take()
    }

    pub(crate) fn record_trouble(&self, message: String) {
        if let Ok(mut slot) = self.trouble.lock() {
            *slot = Some(message);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn with_engine<R>(&self, f: impl FnOnce(Option<&Engine>) -> Result<R, String>) -> Result<R, String> {
        let engine = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?;
        f(engine.as_ref())
    }

    pub(crate) fn is_engine_running(&self) -> bool {
        self.engine.lock().is_ok_and(|engine| engine.is_some())
    }

    /// Updates the cached tray state if any of `summary`, `alert`, or `paused`
    /// changed, returning `true` when callers should refresh their platform tray UI.
    pub(crate) fn update_menu_if_changed(&self, summary: &str, alert: bool, paused: bool) -> bool {
        let next = TrayMenuState {
            summary: summary.to_owned(),
            alert,
            paused,
        };
        if let Ok(mut slot) = self.tray_state.lock() {
            if slot.as_ref() == Some(&next) {
                return false;
            }
            *slot = Some(next);
        }
        true
    }

    pub(crate) fn set_labels(&self, labels: MenuLabels) {
        if let Ok(mut slot) = self.labels.lock() {
            *slot = Some(labels);
        }
    }

    pub(crate) fn snapshot_labels(&self) -> Option<MenuLabels> {
        self.labels.lock().ok().and_then(|slot| slot.clone())
    }

    pub(crate) fn snapshot_menu(&self) -> TrayMenuState {
        self.tray_state
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_state_refreshes_on_alert_or_paused_change_even_when_summary_is_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let host = MountedHost::new(dir.path().to_path_buf(), true).expect("mounted host");

        assert_eq!(host.snapshot_menu(), TrayMenuState::default());
        assert!(host.update_menu_if_changed("Connected", false, false));
        assert!(!host.update_menu_if_changed("Connected", false, false));

        // Alert flips with identical summary -> must refresh.
        assert!(host.update_menu_if_changed("Connected", true, false));
        assert!(!host.update_menu_if_changed("Connected", true, false));

        // Paused flips with identical summary and alert -> must refresh.
        assert!(host.update_menu_if_changed("Connected", true, true));
        assert!(!host.update_menu_if_changed("Connected", true, true));

        // Alert clears -> must refresh.
        assert!(host.update_menu_if_changed("Connected", false, true));
        assert_eq!(
            host.snapshot_menu(),
            TrayMenuState {
                summary: "Connected".to_owned(),
                alert: false,
                paused: true,
            }
        );
    }
}
