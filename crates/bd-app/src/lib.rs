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
mod view;
#[cfg(windows)]
mod windows;

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt as _;
use gpui_kit::component::{Theme, ThemeMode, TitleBar};
use gpui_kit::{
    actions, px, rgb, size, AnyWindowHandle, App, AppContext as _, AssetSource, AsyncApp, Bounds, Entity, Global,
    KeyBinding, Menu, MenuItem, QuitMode, SharedString, Window, WindowBounds, WindowOptions,
};
use rust_i18n::t;

use accounts::Accounts;
pub use host::{Host, MenuLabels, StubHost};
use settings::Appearance;
use view::MainView;

rust_i18n::i18n!("locales", fallback = "en");

actions!(
    betterdrive,
    [
        Quit,
        ShowMain,
        RefreshAll,
        NavSync,
        NavActivity,
        NavLogs,
        NavAccount,
        NavNotifications,
        NavGeneral,
        NavAbout,
        TogglePause
    ]
);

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
/// file of the folder (which downloads it) and prints the bytes read;
/// `--copy-link <item>` and `--view-online <item>` are the entries of
/// Explorer's menu. True when this was such a call and the process should exit.
#[cfg(windows)]
pub fn run_helper() -> bool {
    let mut args = std::env::args().skip(1);
    let flag = args.next().unwrap_or_default();
    let target = args.next().map(std::path::PathBuf::from);
    match flag.as_str() {
        windows::DOWNLOAD_FLAG => {
            if let Some(folder) = target {
                let (_, bytes) = bd_mount::read_everything(&folder);
                println!("{bytes}");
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
        explorer_win::COPY_LINK_FLAG | explorer_win::VIEW_ONLINE_FLAG => {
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

/// GPUI Kit's icons, plus BetterDrive's own images (`bd/…`).
struct Assets;

// Icons the window uses beyond the default set of GPUI Kit.
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        UserRound,
        Timer,
        Lock,
        LockOpen,
        Power,
        SunMoon,
        Languages,
        Activity,
        ScrollText,
        Trash,
        Link,
        HardDriveDownload,
        File,
        FileText,
        FileSpreadsheet,
        Presentation,
        FileImage,
        FileVideoCamera,
        FileMusic,
        FileArchive,
        FileCode,
        Package
    ]
);

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match path {
            "bd/cloud.svg" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/cloud.svg")))),
            "bd/app-icon.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/app-icon.png")))),
            "bd/onedrive.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/onedrive.png")))),
            "bd/sharepoint.png" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/sharepoint.png")))),
            _ => match ExtraIcons.load(path) {
                Ok(Some(bytes)) => Ok(Some(bytes)),
                _ => gpui_kit::assets::Assets.load(path),
            },
        }
    }
    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

struct Shell {
    accounts: Entity<Accounts>,
    window: Option<AnyWindowHandle>,
}

impl Global for Shell {}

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
    match appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    apply_brand(cx);
}

/// BetterDrive's glacial cyan-cobalt accent on top of the stock theme.
fn apply_brand(cx: &mut App) {
    // `Theme::update` keeps the tokens the components paint from in step with the colours.
    Theme::update(cx, |theme| {
        if theme.is_dark() {
            // Luminous glacial sky for icons, progress bars, and focus rings;
            // deeper cobalt-sky for solid primary buttons so white labels stay WCAG AA legible.
            theme.primary = rgb(0x38BDF8).into();
            theme.primary_hover = rgb(0x7DD3FC).into();
            theme.primary_active = rgb(0x0EA5E9).into();
            theme.primary_foreground = gpui_kit::white();
            theme.button_primary = rgb(0x0284C7).into();
            theme.button_primary_hover = rgb(0x0EA5E9).into();
            theme.button_primary_active = rgb(0x0369A1).into();
            theme.button_primary_foreground = gpui_kit::white();
            theme.ring = rgb(0x38BDF8).into();
        } else {
            theme.primary = rgb(0x0284C7).into();
            theme.primary_hover = rgb(0x0369A1).into();
            theme.primary_active = rgb(0x075985).into();
            theme.primary_foreground = gpui_kit::white();
            theme.button_primary = rgb(0x0277B5).into();
            theme.button_primary_hover = rgb(0x0369A1).into();
            theme.button_primary_active = rgb(0x075985).into();
            theme.button_primary_foreground = gpui_kit::white();
            theme.ring = rgb(0x0284C7).into();
        }
        theme.radius = px(8.);
        theme.radius_lg = px(12.);
    });
}

fn show_window(cx: &mut App) {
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
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(940.), px(660.)),
            cx,
        ))),
        window_min_size: Some(size(px(760.), px(480.))),
        ..TitleBar::window_options()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| {
        cx.new(|cx| MainView::new(accounts, window, cx))
    });
    match opened {
        Ok((window, _)) => {
            cx.global_mut::<Shell>().window = Some(window);
            cx.activate(true);
        }
        Err(e) => eprintln!("BetterDrive: cannot open the window: {e}"),
    }
}

/// Runs the app; returns only when it quits. `demo`: sample state, no engine.
pub fn run(host: Arc<dyn Host>, demo: bool) {
    let app = gpui_kit::application().with_assets(Assets);
    // Click on the Dock icon while the window is closed.
    app.on_reopen(show_window);
    app.run(move |cx| {
        gpui_kit::init(cx);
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
        cx.set_global(Shell { accounts, window: None });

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

        // App menu and cross-platform shortcuts (`secondary` = Cmd on macOS, Ctrl on Windows/Linux).
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &ShowMain, cx| show_window(cx));
        cx.on_action(|_: &RefreshAll, cx| {
            let states = cx.global::<Shell>().accounts.read(cx).list.clone();
            for state in states {
                state.update(cx, |state, cx| state.refresh(cx));
            }
        });
        let bind = |keys: &str, action: Box<dyn gpui_kit::Action>| {
            KeyBinding::load(keys, action, None, false, None, cx).expect("valid static keybinding")
        };
        cx.bind_keys([
            bind("secondary-q", Box::new(Quit)),
            bind("secondary-0", Box::new(ShowMain)),
            bind("secondary-r", Box::new(RefreshAll)),
            bind("secondary-1", Box::new(NavSync)),
            bind("secondary-2", Box::new(NavActivity)),
            bind("secondary-l", Box::new(NavLogs)),
            bind("secondary-3", Box::new(NavAccount)),
            bind("secondary-4", Box::new(NavNotifications)),
            bind("secondary-5", Box::new(NavGeneral)),
            bind("secondary-6", Box::new(NavAbout)),
            bind("secondary-p", Box::new(TogglePause)),
        ]);
        refresh_app_menus(cx);

        let closing = host.clone();
        cx.on_window_closed(move |cx, _| {
            if cx.windows().is_empty() {
                cx.global_mut::<Shell>().window = None;
                closing.set_window_visible(false);
            }
            // Asked each time: on Linux it depends on the desktop having a tray.
            if closing.quit_on_close() && cx.windows().is_empty() {
                cx.quit();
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
        if !started_in_background() {
            show_window(cx);
        }
        take_link(cx);
    });
}
