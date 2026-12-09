//! BetterDrive window, written with GPUI (GPUI Kit). The engine is called
//! directly; system services go through [`Host`].

mod accounts;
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
pub(crate) mod motion;
#[cfg(target_os = "linux")]
mod onedrive_linux;
#[cfg(windows)]
mod onedrive_win;
mod settings;
mod state;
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
#[cfg(target_os = "macos")]
use gpui_kit::KeyBinding;
use gpui_kit::{
    actions, px, size, AnyWindowHandle, App, AppContext as _, AssetSource, AsyncApp, Bounds, Entity, Global,
    GraphicalEnvironment, Menu, MenuItem, QuitMode, SharedString, TitlebarOptions, Window, WindowBounds, WindowOptions,
    WindowingRequest,
};
use rust_i18n::t;

use accounts::Accounts;
pub use host::{Host, MenuLabels, StubHost};
use settings::Appearance;
use view::MainView;

rust_i18n::i18n!("locales", fallback = "en");

actions!(betterdrive, [Quit, ShowMain, RefreshAll]);

/// Commands sent to the app from outside the window (menu bar).
#[derive(Clone, Copy, Debug)]
pub enum Command {
    ShowWindow,
    Refresh,
    OpenFolder,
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
        Err(_) => Err(false),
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
        Err(_) => Err(false),
    }
}

/// Leaves the first `odopen:` SharePoint "Sync" link found in `args` inside `root`
/// so the running app instance picks it up via [`take_link`].
fn leave_link_from_args<I, S>(args: I, root: &std::path::Path) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if let Some(link) = args.into_iter().find(|arg| bd_ffi::library::is_link(arg.as_ref())) {
        bd_ffi::library::leave(root, link.as_ref());
        return true;
    }
    false
}

/// A "Sync" link of a SharePoint library given to this copy of the app is
/// left in the data folder: the copy that runs (this one, or the one that
/// is asked to show its window) picks it up.
#[cfg(any(windows, target_os = "linux"))]
fn leave_link() {
    if let Some(root) = dirs::data_local_dir() {
        leave_link_from_args(std::env::args().skip(1), &root.join("BetterDrive"));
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
/// file of the folder (which downloads it) and prints the bytes read;
/// `--share`, `--copy-link`, `--manage-access`, `--view-online`, and
/// `--version-history` are the entries of Explorer's context menu. True when
/// this was such a call and the process should exit.
#[cfg(windows)]
pub fn run_helper() -> bool {
    let mut args = std::env::args().skip(1);
    let flag = args.next().unwrap_or_default();
    let target = args.next().map(std::path::PathBuf::from);
    match flag.as_str() {
        windows::DOWNLOAD_FLAG => {
            if let Some(folder) = target {
                use std::io::Write as _;
                let never = std::sync::atomic::AtomicBool::new(false);
                let mut last = std::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(1))
                    .unwrap_or_else(std::time::Instant::now);
                let (_, bytes) = bd_mount::read_everything_with_progress(&folder, &never, |files, done_bytes, name| {
                    if last.elapsed() >= std::time::Duration::from_millis(120) {
                        last = std::time::Instant::now();
                        let clean = name.replace(['\t', '\r', '\n'], " ");
                        println!("P\t{files}\t{done_bytes}\t{clean}");
                        let _ = std::io::stdout().flush();
                    }
                });
                println!("D\t{bytes}");
                let _ = std::io::stdout().flush();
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
        bd_ffi::office_integration::windows::OFFICE_COM_SERVER_FLAG => {
            bd_ffi::office_integration::windows::run_com_server();
        }
        bd_ffi::office_integration::windows::OFFICE_TAKEOVER_OFF_FLAG => {
            let _ = bd_ffi::office_integration::windows::disable_office_takeover();
        }
        explorer_win::OPEN_OFFICE_SMART_FLAG => {
            if let Some(item) = target {
                explorer_win::open_office_smart(&item);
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
}

impl Global for Shell {}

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
        MenuItem::action(t!("menu.quit").into_owned(), Quit),
    ])]);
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
    let states = accounts.read(cx).list.clone();
    for state in states {
        state.update(cx, |state, cx| state.on_window_opened(cx));
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(940.), px(660.)),
            cx,
        ))),
        window_min_size: Some(size(px(680.), px(480.))),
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
        #[cfg(target_os = "macos")]
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
        refresh_app_menus(cx);

        let closing = host.clone();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                WINDOW_OPEN.store(false, Ordering::Relaxed);
                let gen = {
                    let shell = cx.global_mut::<Shell>();
                    shell.window = None;
                    shell.cleanup_gen = shell.cleanup_gen.wrapping_add(1);
                    shell.cleanup_gen
                };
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
                    let bridges: Vec<Arc<bd_ffi::Bridge>> = cx.update(|cx| {
                        let states = cx.global::<Shell>().accounts.read(cx).list.clone();
                        let mut bridges = Vec::new();
                        for state in states {
                            state.update(cx, |s, _| {
                                s.trim_for_background();
                                if let Some(b) = s.bridge() {
                                    bridges.push(b);
                                }
                            });
                        }
                        bridges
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
        } else {
            // Trim any one-shot startup allocations (SQLite migrations, settings load).
            cx.spawn(async move |cx: &mut AsyncApp| {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                let still_hidden = cx.update(|cx| cx.windows().is_empty() && !cx.global::<Shell>().opening_window);
                if still_hidden {
                    let bridges: Vec<Arc<bd_ffi::Bridge>> = cx.update(|cx| {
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
        if !demo {
            if let Ok(root) = host.data_dir() {
                leave_link_from_args(std::env::args().skip(1), &root);
            }
        }
        take_link(cx);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_LINK: &str = "odopen://sync/?userEmail=Sam%40contoso.com&siteId=%7B11111111-2222-3333-4444-555555555555%7D&webId=%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D&webTitle=Team%20Space&webTemplate=64&webUrl=https%3A%2F%2Fcontoso.sharepoint.com%2Fsites%2Fteam%2520alpha&onPrem=0&libraryType=3&listId=%7B99999999-8888-7777-6666-555555555555%7D&listTitle=Documents&scope=OPENLIST&version=1";

    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = format!(
                "bd-app-test-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos())
            );
            let path = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn leave_link_from_args_stages_exact_percent_encoded_url() {
        let dir = TempDir::new("exact");
        let args = ["--ui-window", "--background", SAMPLE_LINK];
        assert!(leave_link_from_args(args, dir.path()));
        let taken = bd_ffi::library::take(dir.path()).expect("staged link should be present");
        assert_eq!(taken, SAMPLE_LINK);
        assert!(bd_ffi::library::take(dir.path()).is_none(), "link should be consumed once");
    }

    #[test]
    fn leave_link_from_args_ignores_non_odopen_arguments() {
        let dir = TempDir::new("ignore");
        let args = ["--ui-window", "https://contoso.sharepoint.com/sites/team"];
        assert!(!leave_link_from_args(args, dir.path()));
        assert!(bd_ffi::library::take(dir.path()).is_none());
    }

    #[test]
    fn leave_link_from_args_accepts_uppercase_scheme() {
        let dir = TempDir::new("upper");
        let upper = SAMPLE_LINK.replacen("odopen://", "ODOPEN://", 1);
        assert!(leave_link_from_args([upper.as_str()], dir.path()));
        assert_eq!(bd_ffi::library::take(dir.path()).as_deref(), Some(upper.as_str()));
    }

    #[test]
    fn library_error_and_notice_keys_exist_in_en_and_fr() {
        let keys = [
            "library.bad_link",
            "library.already",
            "library.no_account",
            "library.needs_consent",
            "library.no_access",
            "library.not_found",
        ];
        for locale in ["en", "fr"] {
            for key in keys {
                let text = rust_i18n::t!(key, locale = locale);
                assert!(
                    !text.is_empty() && text.as_ref() != key,
                    "missing translation for {key} in locale {locale}"
                );
            }
        }
    }
}
