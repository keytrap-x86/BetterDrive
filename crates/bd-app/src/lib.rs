//! BetterDrive window, written with GPUI (GPUI Kit). The engine is called
//! directly; system services go through [`Host`].

mod accounts;
mod desktop_icons;
pub(crate) mod diagnostics;
#[cfg(windows)]
mod explorer_win;
mod host;
mod i18n;
#[cfg(windows)]
mod links_win;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(all(target_os = "macos", feature = "mac-host"))]
mod mac;
pub mod mac_ffi;
pub(crate) mod migration_tx;
pub(crate) mod motion;
#[cfg(any(windows, target_os = "linux"))]
mod mounted_host;
pub(crate) mod onedrive_folder_import;
#[cfg(target_os = "linux")]
mod onedrive_linux;
#[cfg(any(all(target_os = "macos", feature = "mac-host"), test))]
mod onedrive_mac;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod onedrive_reset;
#[cfg(windows)]
mod onedrive_win;
mod profile_import;
pub(crate) mod scale;
mod settings;
pub(crate) mod sharepoint_discovery;
mod state;
#[cfg(windows)]
mod status_ui_win;
pub(crate) mod takeover_journal;
pub(crate) mod telemetry;
pub(crate) mod theme;
pub(crate) mod ui;
mod view;
#[cfg(windows)]
mod windows;

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt as _;
use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::KeyBinding;
use gpui_kit::{
    actions, point, px, size, AnyWindowHandle, App, AppContext as _, AssetSource, AsyncApp, Bounds, DisplayId, Entity,
    Global, GraphicalEnvironment, Menu, MenuItem, Pixels, QuitMode, SharedString, Size, TitlebarOptions, Window,
    WindowBounds, WindowOptions, WindowingRequest,
};
use rust_i18n::t;

use accounts::Accounts;
pub use host::{Host, MenuLabels, StubHost};
use settings::{Appearance, SavedWindowBounds, UiZoom};
use view::MainView;

rust_i18n::i18n!("locales", fallback = "en");

actions!(betterdrive, [Quit, ShowMain, RefreshAll, ZoomIn, ZoomOut, ResetZoom]);

/// Commands sent to the app from outside the window (menu bar).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    ShowWindow,
    Refresh,
    OpenFolder,
    TogglePause,
    CheckUpdates,
    Quit,
}

/// Where the project and its releases live on GitHub.
pub const REPOSITORY: &str = "keytrap-x86/BetterDrive";

/// BetterDrive's application ID at Microsoft (public, not a secret).
pub const CLIENT_ID: &str = "d44c265c-4977-4f6f-8a7f-c953f443fa88";

/// The host of the system the app was built for, when it has one in Rust.
/// `Err(true)`: BetterDrive already runs and was asked to show its window.
#[cfg(windows)]
pub fn system_host() -> Result<Arc<dyn Host>, bool> {
    leave_link();
    if !windows::claim_single_instance() {
        return Err(true);
    }
    match windows::WindowsHost::new() {
        Ok(host) => Ok(host),
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize WindowsHost");
            Err(false)
        }
    }
}

#[cfg(target_os = "linux")]
pub fn system_host() -> Result<Arc<dyn Host>, bool> {
    leave_link();
    if !linux::claim_single_instance() {
        return Err(true);
    }
    match linux::LinuxHost::new() {
        Ok(host) => Ok(host),
        Err(err) => {
            tracing::error!(error = %err, "failed to initialize LinuxHost");
            Err(false)
        }
    }
}

/// A "Sync" link of a SharePoint library given to this copy of the app is
/// left in the data folder: the copy that runs (this one, or the one that
/// is asked to show its window) picks it up.
#[cfg(any(windows, target_os = "linux"))]
fn leave_link() {
    let link = std::env::args().skip(1).find(|arg| bd_ffi::library::is_link(arg));
    if let (Some(link), Some(root)) = (link, dirs::data_local_dir()) {
        bd_ffi::library::leave(&root.join("BetterDrive"), &link);
    }
}

/// Adds the library of a "Sync" link left for the app, if there is one.
fn take_link(cx: &mut App) {
    let accounts = cx.global::<Shell>().accounts.clone();
    let link = accounts.read(cx).root().and_then(|root| bd_ffi::library::take(&root));
    if let Some(link) = link {
        show_window(cx);
        accounts.update(cx, |accounts, cx| accounts.open_link(&link, cx));
    }
}

/// Helper modes of the Windows app. `--download-all <folder>` reads every
/// file of the folder and prints the bytes read. `--hydrate-profile` is the
/// strict variant for restoring or resuming one recorded Windows folder.
/// `--share`, `--copy-link`, `--manage-access`, `--view-online`, and
/// `--version-history` are the entries of Explorer's context menu. True when
/// this was such a call and the process should exit.
#[cfg(windows)]
pub fn run_helper() -> bool {
    let mut args = std::env::args().skip(1);
    let flag = args.next().unwrap_or_default();
    let target = args.next().map(std::path::PathBuf::from);
    match flag.as_str() {
        windows::DOWNLOAD_FLAG | windows::HYDRATE_PROFILE_FLAG => {
            if let Some(folder) = target {
                use std::io::Write as _;
                use std::sync::atomic::{AtomicBool, Ordering};
                let disconnected = AtomicBool::new(false);
                let mut output = std::io::stdout().lock();
                let mut report = |line: std::fmt::Arguments<'_>| {
                    if !disconnected.load(Ordering::Relaxed) {
                        if let Err(error) = writeln!(output, "{line}").and_then(|_| output.flush()) {
                            tracing::debug!(%error, "stopping download helper after the parent closed its pipe");
                            disconnected.store(true, Ordering::Relaxed);
                        }
                    }
                };
                let mut last = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or_else(std::time::Instant::now);
                let progress = |files: u64, done_bytes: u64, name: &str| {
                    if last.elapsed() >= std::time::Duration::from_millis(120) {
                        last = std::time::Instant::now();
                        let clean = name.replace(['\t', '\r', '\n'], " ");
                        report(format_args!("P\t{files}\t{done_bytes}\t{clean}"));
                    }
                };
                let bytes = if flag == windows::HYDRATE_PROFILE_FLAG {
                    match profile_import::hydrate_for_restore(&folder, &disconnected, progress) {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            let clean = error.replace(['\t', '\r', '\n'], " ");
                            report(format_args!("E\t{clean}"));
                            return true;
                        }
                    }
                } else {
                    bd_mount::read_everything_with_progress(&folder, &disconnected, progress).1
                };
                report(format_args!("D\t{bytes}"));
            }
        }
        windows::APPLY_UPDATE_FLAG => {
            let pid = target
                .and_then(|p| p.to_str().and_then(|s| s.parse::<u32>().ok()))
                .unwrap_or(0);
            if let Some(installer) = args.next().map(std::path::PathBuf::from) {
                windows::apply_update(pid, &installer);
            }
        }
        links_win::RELEASE_FLAG => links_win::release(),
        onedrive_win::RESTORE_ON_UNINSTALL_FLAG => {
            if let Some(root) = dirs::data_local_dir() {
                onedrive_win::restore_on_uninstall(&root.join("BetterDrive"));
            }
        }
        bd_ffi::office_integration::windows::OFFICE_COM_SERVER_FLAG => {
            bd_ffi::office_integration::windows::run_com_server();
        }
        bd_ffi::office_integration::windows::OFFICE_TAKEOVER_OFF_FLAG => {
            let _ = bd_ffi::office_integration::windows::disable_office_takeover();
        }
        status_ui_win::STATUS_UI_SERVER_FLAG => {
            status_ui_win::run_out_of_proc_server();
        }
        explorer_win::OPEN_OFFICE_SMART_FLAG => {
            if let Some(item) = target {
                explorer_win::open_office_smart(&item);
            }
        }
        explorer_win::HYDRATE_FILE_FLAG => {
            if let Some(item) = target {
                explorer_win::hydrate_file_deferred(&item);
            }
        }
        explorer_win::OPEN_OFFICE_FLAG
        | explorer_win::SHARE_FLAG
        | explorer_win::COPY_LINK_FLAG
        | explorer_win::MANAGE_ACCESS_FLAG
        | explorer_win::VIEW_ONLINE_FLAG
        | explorer_win::VERSION_HISTORY_FLAG => {
            if let Some(item) = target {
                explorer_win::run(&flag, &item);
            }
        }
        _ => return false,
    }
    true
}

/// Helper modes of the Linux app: item context-menu actions (`--share`,
/// `--copy-link`, `--manage-access`, `--view-online`, `--version-history`,
/// `--free-file`), non-hydrating sync status queries (`--status`), and
/// headless uninstall rollback (`--restore-on-uninstall`).
/// Returns `true` when handled and the process should exit.
#[cfg(target_os = "linux")]
pub fn run_helper() -> bool {
    let mut args = std::env::args().skip(1);
    let flag = args.next().unwrap_or_default();
    let target = args.next().map(std::path::PathBuf::from);
    match flag.as_str() {
        onedrive_linux::RESTORE_ON_UNINSTALL_FLAG => {
            if let Some(root) = dirs::data_local_dir() {
                if let Err(err) = onedrive_linux::restore_on_uninstall(&root.join("BetterDrive")) {
                    eprintln!("BetterDrive: could not restore OneDrive during uninstall: {err}");
                    std::process::exit(1);
                }
            }
            true
        }
        linux::SHARE_FLAG
        | linux::COPY_LINK_FLAG
        | linux::MANAGE_ACCESS_FLAG
        | linux::VIEW_ONLINE_FLAG
        | linux::VERSION_HISTORY_FLAG
        | linux::FREE_FILE_FLAG
        | linux::STATUS_FLAG => {
            if let Some(item) = target {
                linux::run_helper_action(&flag, &item);
            }
            true
        }
        _ => false,
    }
}

/// Was the app started by the system at sign-in (no window wanted)?
pub fn started_in_background() -> bool {
    #[cfg(all(target_os = "macos", feature = "mac-host"))]
    if mac::is_ui_child() {
        return false;
    }
    let arg = std::env::args().any(|a| a == "--background");
    #[cfg(all(target_os = "macos", feature = "mac-host"))]
    {
        arg || mac::launched_at_login()
    }
    #[cfg(not(all(target_os = "macos", feature = "mac-host")))]
    {
        arg
    }
}

static COMMANDS: OnceLock<UnboundedSender<Command>> = OnceLock::new();
static PENDING_COMMANDS: std::sync::Mutex<Vec<Command>> = std::sync::Mutex::new(Vec::new());

/// Sends a command to the running app. Buffers commands that arrive before
/// the GPUI event loop finishes booting so early single-instance signals are never lost.
pub fn send(command: Command) {
    if let Some(sender) = COMMANDS.get() {
        let _ = sender.unbounded_send(command);
        return;
    }
    if let Ok(mut pending) = PENDING_COMMANDS.lock() {
        // Re-check after acquiring the lock so we never race with the startup drain.
        if let Some(sender) = COMMANDS.get() {
            let _ = sender.unbounded_send(command);
        } else {
            pending.push(command);
        }
    }
}

/// BetterDrive's embedded images (`bd/…`) plus only the exact Lucide icons used
/// by BetterDrive and its active `gpui-component` controls (avoiding embedding
/// unused default icons).
struct Assets;

gpui_kit::assets::icon_assets!(
    AppIcons,
    [
        ALargeSmall,
        Activity,
        ArrowDown,
        ArrowUp,
        Ban,
        Check,
        ChevronDown,
        ChevronLeft,
        ChevronRight,
        CircleAlert,
        CircleCheck,
        CircleUser,
        CircleX,
        Close,
        Copy,
        Delete,
        Ellipsis,
        ExternalLink,
        File,
        FileArchive,
        FileCode,
        FileImage,
        FileMusic,
        FileSpreadsheet,
        FileText,
        FileVideoCamera,
        Folder,
        FolderInput,
        FolderOpen,
        Globe,
        HardDrive,
        HardDriveDownload,
        Languages,
        Link,
        Loader,
        Lock,
        LockOpen,
        Minus,
        Moon,
        Package,
        Pause,
        Play,
        Plus,
        Power,
        Presentation,
        RefreshCw,
        Replace,
        ScrollText,
        Search,
        Settings,
        SlidersHorizontal,
        Sun,
        SunMoon,
        Timer,
        Trash,
        TriangleAlert,
        UserRound,
        WindowClose,
        WindowMaximize,
        WindowMinimize,
        WindowRestore
    ]
);

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match path {
            "bd/cloud.svg" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/cloud.svg")))),
            "bd/app-icon.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/app-icon.png")))),
            "bd/app-icon-sm.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/app-icon-sm.png")))),
            "bd/wordmark-light.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/wordmark-light.png")))),
            "bd/wordmark-dark.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/wordmark-dark.png")))),
            "bd/onedrive.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/onedrive.png")))),
            "bd/sharepoint.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/sharepoint.png")))),
            _ => AppIcons.load(path),
        }
    }
    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        AppIcons.list(path)
    }
}

static WINDOW_OPEN: AtomicBool = AtomicBool::new(false);

/// True while the main GPUI window is open on screen.
pub(crate) fn is_window_open() -> bool {
    WINDOW_OPEN.load(Ordering::Relaxed)
}

/// Asks the OS allocator / virtual memory manager to release freed heap pages back
/// to the system after closing the window and detaching GPU resources.
pub(crate) fn reclaim_os_memory() {
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t) -> libc::size_t;
        }
        // SAFETY: Passing NULL reliefs all malloc zones; goal 0 relieves as much as possible.
        unsafe {
            let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        // SAFETY: Standard Win32 working-set trim for the current process handle.
        unsafe {
            let process = GetCurrentProcess();
            let _ = SetProcessWorkingSetSize(process, usize::MAX, usize::MAX);
            let _ = K32EmptyWorkingSet(process);
        }
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: libc::size_t) -> libc::c_int;
        }
        // SAFETY: Standard glibc heap trim releasing free arenas back to the OS.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
}

struct Shell {
    accounts: Entity<Accounts>,
    window: Option<AnyWindowHandle>,
    ui_initialized: bool,
    opening_window: bool,
    cleanup_gen: u64,
    window_bounds_dirty: bool,
}

impl Global for Shell {}

pub(crate) fn mark_window_bounds_dirty(dirty: bool, cx: &mut App) {
    cx.global_mut::<Shell>().window_bounds_dirty = dirty;
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedWindowGeometry {
    window_bounds: WindowBounds,
    min_size: Size<Pixels>,
    display_id: Option<DisplayId>,
}

fn intersection_area(a: Bounds<Pixels>, b: Bounds<Pixels>) -> f32 {
    let ax0: f32 = a.origin.x.into();
    let ay0: f32 = a.origin.y.into();
    let ax1 = ax0 + f32::from(a.size.width);
    let ay1 = ay0 + f32::from(a.size.height);

    let bx0: f32 = b.origin.x.into();
    let by0: f32 = b.origin.y.into();
    let bx1 = bx0 + f32::from(b.size.width);
    let by1 = by0 + f32::from(b.size.height);

    let overlap_w = (ax1.min(bx1) - ax0.max(bx0)).max(0.0);
    let overlap_h = (ay1.min(by1) - ay0.max(by0)).max(0.0);
    overlap_w * overlap_h
}

/// Resolves initial window bounds and minimum size clamped to the visible work area of the
/// target display. Falls back to centering on the primary display when no saved bounds exist
/// or the previously used monitor is disconnected.
fn resolve_window_geometry(
    saved: Option<SavedWindowBounds>,
    displays: &[(Option<DisplayId>, Bounds<Pixels>)],
    primary: Option<(Option<DisplayId>, Bounds<Pixels>)>,
) -> Option<ResolvedWindowGeometry> {
    let primary = primary.or_else(|| displays.first().copied())?;
    let valid_saved = saved.filter(|s| s.is_valid());

    let (target_display_id, work_area, restore_position) = if let Some(s) = valid_saved {
        let saved_rect = Bounds::new(point(px(s.x), px(s.y)), size(px(s.width), px(s.height)));
        let matched = displays
            .iter()
            .copied()
            .filter_map(|(id, area)| {
                let overlap = intersection_area(saved_rect, area);
                (overlap > 0.0).then_some((overlap, id, area))
            })
            .max_by(|(a, _, _), (b, _, _)| a.total_cmp(b));
        if let Some((_, id, area)) = matched {
            (id, area, true)
        } else {
            (primary.0, primary.1, false)
        }
    } else {
        (primary.0, primary.1, false)
    };

    let work_x: f32 = work_area.origin.x.into();
    let work_y: f32 = work_area.origin.y.into();
    let work_w = f32::from(work_area.size.width).max(1.0);
    let work_h = f32::from(work_area.size.height).max(1.0);

    let min_w = MIN_WINDOW_WIDTH.min(work_w).max(1.0);
    let min_h = MIN_WINDOW_HEIGHT.min(work_h).max(1.0);

    let (desired_w, desired_h, maximized) = match valid_saved {
        Some(s) => (s.width, s.height, s.maximized),
        None => (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT, false),
    };

    let w = desired_w.clamp(min_w, work_w);
    let h = desired_h.clamp(min_h, work_h);

    let (x, y) = if restore_position {
        let s = valid_saved.expect("restore_position requires valid saved bounds");
        let max_x = work_x + (work_w - w).max(0.0);
        let max_y = work_y + (work_h - h).max(0.0);
        (s.x.clamp(work_x, max_x), s.y.clamp(work_y, max_y))
    } else {
        (
            work_x + ((work_w - w) * 0.5).max(0.0),
            work_y + ((work_h - h) * 0.5).max(0.0),
        )
    };

    let bounds = Bounds::new(point(px(x), px(y)), size(px(w), px(h)));
    let window_bounds = if maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    };

    Some(ResolvedWindowGeometry {
        window_bounds,
        min_size: size(px(min_w), px(min_h)),
        display_id: target_display_id,
    })
}

fn ensure_ui_initialized(cx: &mut App) {
    if cx.global::<Shell>().ui_initialized {
        return;
    }
    theme::register_fonts(cx);
    gpui_kit::init(cx);
    gpui_kit::base::apply_system_reduce_motion(cx);
    theme::apply_theme(cx);
    cx.global_mut::<Shell>().ui_initialized = true;
}

pub(crate) fn refresh_app_menus(cx: &mut App) {
    cx.set_menus(vec![Menu::new("BetterDrive").items([
        MenuItem::action(t!("menu.show").into_owned(), ShowMain),
        MenuItem::action(t!("menu.refresh").into_owned(), RefreshAll),
        MenuItem::separator(),
        MenuItem::action(t!("menu.zoom_in").into_owned(), ZoomIn),
        MenuItem::action(t!("menu.zoom_out").into_owned(), ZoomOut),
        MenuItem::action(t!("menu.zoom_reset").into_owned(), ResetZoom),
        MenuItem::separator(),
        MenuItem::action(t!("menu.quit").into_owned(), Quit),
    ])]);
}

#[derive(Clone, Copy)]
enum ZoomChange {
    In,
    Out,
    Reset,
}

fn adjust_ui_zoom(change: ZoomChange, cx: &mut App) {
    let (app_state, window_handle) = {
        let shell = cx.global::<Shell>();
        (shell.accounts.read(cx).first(), shell.window)
    };
    let sys = scale::cached_system_scale(cx);
    let current = app_state.read(cx).settings.ui_zoom;
    let next = match change {
        ZoomChange::In => current.step_up(sys),
        ZoomChange::Out => current.step_down(sys),
        ZoomChange::Reset => UiZoom::System,
    };
    app_state.update(cx, |s, cx| s.set_ui_zoom(next, cx));
    if let Some(handle) = window_handle {
        let _ = handle.update(cx, |_, window, cx| {
            scale::apply_text_scale(next, Some(window), cx);
        });
    }
}

/// Applies the appearance choice: light, dark, or whatever the system uses now.
pub(crate) fn apply_appearance(appearance: Appearance, window: Option<&mut Window>, cx: &mut App) {
    if !cx.global::<Shell>().ui_initialized {
        return;
    }
    match appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    theme::apply_theme(cx);
}

/// Default initial window width in logical pixels.
pub const DEFAULT_WINDOW_WIDTH: f32 = 940.0;
/// Default initial window height in logical pixels.
pub const DEFAULT_WINDOW_HEIGHT: f32 = 660.0;
/// Minimum allowed window width in logical pixels.
pub const MIN_WINDOW_WIDTH: f32 = 680.0;
/// Minimum allowed window height in logical pixels.
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;

/// Clamps the default window dimensions to fit within a target display size
/// while never shrinking below the minimum window size.
pub fn clamped_default_window_size(display_w: f32, display_h: f32) -> (f32, f32) {
    (
        DEFAULT_WINDOW_WIDTH.min(display_w).max(MIN_WINDOW_WIDTH),
        DEFAULT_WINDOW_HEIGHT.min(display_h).max(MIN_WINDOW_HEIGHT),
    )
}

fn open_main_window(cx: &mut App) {
    ensure_ui_initialized(cx);
    gpui_kit::base::apply_system_reduce_motion(cx);
    let shell = cx.global::<Shell>();
    let accounts = shell.accounts.clone();
    let host = accounts.read(cx).first().read(cx).host.clone();
    host.set_window_visible(true);
    if let Some(window) = shell.window {
        #[cfg(windows)]
        {
            if window.update(cx, |_, _, _| ()).is_ok() {
                // Bypass GPUI's Windows `activate_window()`, which injects synthetic
                // `SendInput(VK_MENU)` and drops Win32 into a modal `SC_KEYMENU` freeze.
                if windows::focus_existing_window() {
                    return;
                }
            }
        }
        #[cfg(not(windows))]
        if window.update(cx, |_, window, _| window.activate_window()).is_ok() {
            cx.activate(true);
            return;
        }
    }
    WINDOW_OPEN.store(true, Ordering::Relaxed);
    accounts.update(cx, |accounts, cx| accounts.on_window_opened(cx));
    let saved_bounds = accounts.read(cx).first().read(cx).settings.window_bounds;
    let displays: Vec<(Option<DisplayId>, Bounds<Pixels>)> = cx
        .displays()
        .into_iter()
        .map(|d| (Some(d.id()), d.visible_bounds()))
        .collect();
    let primary = cx.primary_display().map(|d| (Some(d.id()), d.visible_bounds()));
    let (window_bounds, window_min_size, display_id) = match resolve_window_geometry(saved_bounds, &displays, primary) {
        Some(resolved) => (resolved.window_bounds, resolved.min_size, resolved.display_id),
        None => (
            WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(DEFAULT_WINDOW_WIDTH), px(DEFAULT_WINDOW_HEIGHT)),
                cx,
            )),
            size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT)),
            None,
        ),
    };
    let options = WindowOptions {
        window_bounds: Some(window_bounds),
        window_min_size: Some(window_min_size),
        display_id,
        titlebar: Some(TitlebarOptions {
            title: Some("BetterDrive".into()),
            ..TitleBar::title_bar_options()
        }),
        ..TitleBar::window_options()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| MainView::new(accounts, window, cx))
    });
    match opened {
        Ok((window, _)) => {
            cx.global_mut::<Shell>().window = Some(window);
            #[cfg(windows)]
            {
                let _ = windows::focus_existing_window();
            }
            #[cfg(not(windows))]
            {
                let _ = window.update(cx, |_, window, _| window.activate_window());
                cx.activate(true);
                host.set_window_visible(true);
            }
        }
        Err(e) => {
            WINDOW_OPEN.store(false, Ordering::Relaxed);
            eprintln!("BetterDrive: cannot open the window: {e}");
        }
    }
}

pub(crate) fn show_window(cx: &mut App) {
    let existing = {
        let shell = cx.global_mut::<Shell>();
        // Cancel any pending background teardown task if the user reopened quickly.
        shell.cleanup_gen = shell.cleanup_gen.wrapping_add(1);
        if shell.opening_window {
            return;
        }
        shell.window.map(|w| (w, shell.accounts.clone()))
    };
    if let Some((window, accounts)) = existing {
        let host = accounts.read(cx).first().read(cx).host.clone();
        host.set_window_visible(true);
        #[cfg(windows)]
        {
            if window.update(cx, |_, _, _| ()).is_ok() && windows::focus_existing_window() {
                return;
            }
        }
        #[cfg(not(windows))]
        if window.update(cx, |_, window, _| window.activate_window()).is_ok() {
            cx.activate(true);
            return;
        }
    }

    // Re-attach GPU / display server when waking up from headless tray mode.
    if cx.graphical_environment().is_none() {
        cx.global_mut::<Shell>().opening_window = true;
        let env = GraphicalEnvironment::detect();
        cx.spawn(async move |cx: &mut AsyncApp| {
            let task = cx.update(|cx| cx.request_windowing(WindowingRequest::Windowed(env)));
            if let Err(err) = task.await {
                if !err.to_string().contains("already windowed") {
                    eprintln!("BetterDrive: cannot re-attach graphical session: {err}");
                }
            }
            cx.update(|cx| {
                cx.global_mut::<Shell>().opening_window = false;
                open_main_window(cx);
            });
        })
        .detach();
        return;
    }

    open_main_window(cx);
}

/// Runs the app; returns only when it quits. `demo`: sample state, no engine.
pub fn run(host: Arc<dyn Host>, demo: bool) {
    let start_hidden = !demo && started_in_background();
    let mut app = gpui_kit::application().with_assets(Assets);
    if start_hidden {
        // Defer DirectX / Vulkan / Dock activation until the user opens the window.
        app = app.with_windowing(WindowingRequest::Headless);
    }
    // Click on the Dock icon while the window is closed.
    app.on_reopen(show_window);
    app.run(move |cx| {
        // Stay alive in the system tray / menu bar when the main window is closed;
        // `on_window_closed` below explicitly quits when `host.quit_on_close()` is true.
        cx.set_quit_mode(QuitMode::Explicit);
        let accounts = cx.new(|cx| {
            if demo {
                Accounts::demo(host.clone(), cx)
            } else {
                Accounts::new(host.clone(), cx)
            }
        });
        cx.set_global(Shell {
            accounts,
            window: None,
            ui_initialized: false,
            opening_window: false,
            cleanup_gen: 0,
            window_bounds_dirty: false,
        });

        let (sender, mut receiver) = unbounded();
        {
            let mut pending = PENDING_COMMANDS.lock().unwrap_or_else(|p| p.into_inner());
            let _ = COMMANDS.set(sender.clone());
            for cmd in pending.drain(..) {
                let _ = sender.unbounded_send(cmd);
            }
        }
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(command) = receiver.next().await {
                cx.update(|cx| match command {
                    Command::ShowWindow => {
                        show_window(cx);
                        take_link(cx);
                    }
                    Command::Refresh => {
                        let states = cx.global::<Shell>().accounts.read(cx).list.clone();
                        for state in states {
                            state.update(cx, |state, cx| state.refresh(cx));
                        }
                    }
                    Command::OpenFolder => {
                        let state = cx.global::<Shell>().accounts.read(cx).shown();
                        state.update(cx, |state, cx| state.open_folder(cx));
                    }
                    Command::TogglePause => {
                        let states = cx.global::<Shell>().accounts.read(cx).list.clone();
                        if states.is_empty() {
                            return;
                        }
                        let all_paused = states.iter().all(|state| state.read(cx).is_paused());
                        let next_paused = !all_paused;
                        for state in states {
                            state.update(cx, |state, cx| state.set_paused(next_paused, cx));
                        }
                    }
                    Command::CheckUpdates => {
                        let state = cx.global::<Shell>().accounts.read(cx).shown();
                        state.update(cx, |state, cx| state.check_updates(cx));
                    }
                    Command::Quit => cx.quit(),
                });
            }
        })
        .detach();

        // App menu actions.
        let quitting = host.clone();
        cx.on_action(move |_: &Quit, cx| {
            quitting.request_quit_all();
            cx.quit();
        });
        cx.on_action(|_: &ShowMain, cx| show_window(cx));
        cx.on_action(|_: &RefreshAll, cx| {
            let states = cx.global::<Shell>().accounts.read(cx).list.clone();
            for state in states {
                state.update(cx, |state, cx| state.refresh(cx));
            }
        });
        cx.on_action(|_: &ZoomIn, cx| adjust_ui_zoom(ZoomChange::In, cx));
        cx.on_action(|_: &ZoomOut, cx| adjust_ui_zoom(ZoomChange::Out, cx));
        cx.on_action(|_: &ResetZoom, cx| adjust_ui_zoom(ZoomChange::Reset, cx));
        #[cfg(target_os = "macos")]
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-=", ZoomIn, None),
            KeyBinding::new("cmd-+", ZoomIn, None),
            KeyBinding::new("cmd-shift-=", ZoomIn, None),
            KeyBinding::new("cmd--", ZoomOut, None),
            KeyBinding::new("cmd-0", ResetZoom, None),
        ]);
        #[cfg(not(target_os = "macos"))]
        cx.bind_keys([
            KeyBinding::new("ctrl-=", ZoomIn, None),
            KeyBinding::new("ctrl-+", ZoomIn, None),
            KeyBinding::new("ctrl-shift-=", ZoomIn, None),
            KeyBinding::new("ctrl--", ZoomOut, None),
            KeyBinding::new("ctrl-0", ResetZoom, None),
        ]);
        refresh_app_menus(cx);

        let closing = host.clone();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                WINDOW_OPEN.store(false, Ordering::Relaxed);
                let (gen, flush_settings) = {
                    let shell = cx.global_mut::<Shell>();
                    shell.window = None;
                    shell.cleanup_gen = shell.cleanup_gen.wrapping_add(1);
                    let dirty = std::mem::take(&mut shell.window_bounds_dirty);
                    let accounts = shell.accounts.clone();
                    (shell.cleanup_gen, dirty.then_some(accounts))
                };
                if let Some(accounts) = flush_settings {
                    let settings = accounts.read(cx).first().read(cx).settings.clone();
                    cx.background_spawn(async move {
                        settings.save();
                    })
                    .detach();
                }
                closing.set_window_visible(false);
                // Asked each time: on Linux it depends on the desktop having a tray.
                if closing.quit_on_close() {
                    cx.quit();
                    return;
                }
                // Release GPU device/swapchain, UI-only caches, SQLite page caches, and
                // freed allocator pages once the window finishes tearing down.
                cx.spawn(async move |cx: &mut AsyncApp| {
                    cx.background_executor().timer(Duration::from_millis(300)).await;
                    let should_trim = cx.update(|cx| {
                        cx.windows().is_empty()
                            && !cx.global::<Shell>().opening_window
                            && cx.global::<Shell>().cleanup_gen == gen
                    });
                    if !should_trim {
                        return;
                    }
                    let bridges: Vec<Arc<dyn crate::state::EngineClient>> = cx.update(|cx| {
                        let accounts = cx.global::<Shell>().accounts.clone();
                        accounts.update(cx, |accounts, cx| accounts.trim_for_background(cx))
                    });
                    cx.background_spawn(async move {
                        for bridge in bridges {
                            bridge.shrink_memory();
                        }
                    })
                    .await;
                    let detach_task = cx.update(|cx| {
                        if cx.windows().is_empty()
                            && !cx.global::<Shell>().opening_window
                            && cx.global::<Shell>().cleanup_gen == gen
                        {
                            Some(cx.request_windowing(WindowingRequest::Headless))
                        } else {
                            None
                        }
                    });
                    if let Some(task) = detach_task {
                        let _ = task.await;
                    }
                    cx.background_executor().timer(Duration::from_millis(100)).await;
                    let still_hidden = cx.update(|cx| {
                        cx.windows().is_empty()
                            && !cx.global::<Shell>().opening_window
                            && cx.global::<Shell>().cleanup_gen == gen
                    });
                    if still_hidden {
                        reclaim_os_memory();
                    }
                })
                .detach();
            }
        })
        .detach();
        cx.on_app_quit(move |cx| {
            cx.global::<Shell>().accounts.read(cx).stop(cx);
            async {}
        })
        .detach();
        host.clone().ready();
        // Once set up, BetterDrive is what the "Sync" button of a library opens.
        if !demo
            && cx
                .global::<Shell>()
                .accounts
                .read(cx)
                .first()
                .read(cx)
                .settings
                .onboarded
        {
            host.take_sync_links();
        }
        if !start_hidden {
            show_window(cx);
            // Release one-shot startup allocations (bundled fonts, SQLite warm-up) shortly after first paint.
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let bridges: Vec<Arc<dyn crate::state::EngineClient>> = cx.update(|cx| {
                    cx.global::<Shell>()
                        .accounts
                        .read(cx)
                        .list
                        .iter()
                        .filter_map(|s| s.read(cx).bridge())
                        .collect()
                });
                cx.background_spawn(async move {
                    for bridge in bridges {
                        bridge.shrink_memory();
                    }
                })
                .await;
                reclaim_os_memory();
            })
            .detach();
        } else {
            // Trim any one-shot startup allocations (SQLite migrations, settings load).
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let still_hidden = cx.update(|cx| cx.windows().is_empty() && !cx.global::<Shell>().opening_window);
                if still_hidden {
                    let bridges: Vec<Arc<dyn crate::state::EngineClient>> = cx.update(|cx| {
                        cx.global::<Shell>()
                            .accounts
                            .read(cx)
                            .list
                            .iter()
                            .filter_map(|s| s.read(cx).bridge())
                            .collect()
                    });
                    cx.background_spawn(async move {
                        for bridge in bridges {
                            bridge.shrink_memory();
                        }
                    })
                    .await;
                    reclaim_os_memory();
                }
            })
            .detach();
        }
        take_link(cx);
    });
}

#[cfg(test)]
mod window_bounds_tests {
    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn default_bounds_center_on_standard_display() {
        let primary = (None, rect(0., 0., 1920., 1040.));
        let resolved = resolve_window_geometry(None, &[primary], Some(primary)).unwrap();
        assert_eq!(resolved.min_size, size(px(680.), px(480.)));
        assert_eq!(
            resolved.window_bounds,
            WindowBounds::Windowed(rect(490., 190., 940., 660.))
        );
    }

    #[test]
    fn default_bounds_clamp_to_910x512_high_dpi_work_area() {
        // 1366x768 at 150% DPI (~910x512 logical viewport).
        let primary = (None, rect(0., 0., 910., 512.));
        let resolved = resolve_window_geometry(None, &[primary], Some(primary)).unwrap();
        assert_eq!(resolved.min_size, size(px(680.), px(480.)));
        assert_eq!(resolved.window_bounds, WindowBounds::Windowed(rect(0., 0., 910., 512.)));
    }

    #[test]
    fn tiny_display_shrinks_min_size_to_fit_work_area() {
        let primary = (None, rect(0., 24., 600., 400.));
        let resolved = resolve_window_geometry(None, &[primary], Some(primary)).unwrap();
        assert_eq!(resolved.min_size, size(px(600.), px(400.)));
        assert_eq!(
            resolved.window_bounds,
            WindowBounds::Windowed(rect(0., 24., 600., 400.))
        );
    }

    #[test]
    fn restored_bounds_clamp_partially_offscreen_window_into_visible_work_area() {
        let primary = (None, rect(0., 30., 1440., 870.));
        let saved = SavedWindowBounds {
            x: 1000.0,
            y: 10.0,
            width: 800.0,
            height: 600.0,
            maximized: false,
        };
        let resolved = resolve_window_geometry(Some(saved), &[primary], Some(primary)).unwrap();
        assert_eq!(
            resolved.window_bounds,
            WindowBounds::Windowed(rect(640., 30., 800., 600.))
        );
    }

    #[test]
    fn restored_bounds_on_disconnected_monitor_recenter_on_primary() {
        let primary = (None, rect(0., 0., 1280., 760.));
        let saved_on_disconnected = SavedWindowBounds {
            x: 2000.0,
            y: 100.0,
            width: 1000.0,
            height: 700.0,
            maximized: true,
        };
        let resolved = resolve_window_geometry(Some(saved_on_disconnected), &[primary], Some(primary)).unwrap();
        assert_eq!(
            resolved.window_bounds,
            WindowBounds::Maximized(rect(140., 30., 1000., 700.))
        );
    }

    #[test]
    fn restored_bounds_pick_secondary_display_with_largest_overlap() {
        let primary = (None, rect(0., 0., 1440., 900.));
        let secondary = (None, rect(1440., 0., 1920., 1040.));
        let saved = SavedWindowBounds {
            x: 1600.0,
            y: 120.0,
            width: 1024.0,
            height: 700.0,
            maximized: false,
        };
        let resolved = resolve_window_geometry(Some(saved), &[primary, secondary], Some(primary)).unwrap();
        assert_eq!(
            resolved.window_bounds,
            WindowBounds::Windowed(rect(1600., 120., 1024., 700.))
        );
    }
}
