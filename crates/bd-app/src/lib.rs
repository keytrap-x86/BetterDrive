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
mod migrate;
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
    KeyBinding, Menu, MenuItem, SharedString, Window, WindowBounds, WindowOptions,
};
use rust_i18n::t;

use accounts::Accounts;
pub use host::{Host, MenuLabels, StubHost};
use settings::Appearance;
use view::MainView;

rust_i18n::i18n!("locales", fallback = "en");

actions!(betterdrive, [Quit, ShowMain]);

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
    std::env::args().any(|a| a == "--background")
}

static COMMANDS: OnceLock<UnboundedSender<Command>> = OnceLock::new();

/// Sends a command to the running app. Does nothing if it has not launched.
pub fn send(command: Command) {
    if let Some(sender) = COMMANDS.get() {
        let _ = sender.unbounded_send(command);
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
        Trash,
        Link,
        HardDriveDownload
    ]
);

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match path {
            "bd/cloud.svg" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/cloud.svg")))),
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

/// Applies the appearance choice: light, dark, or whatever the system uses now.
pub(crate) fn apply_appearance(appearance: Appearance, window: Option<&mut Window>, cx: &mut App) {
    match appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    apply_brand(cx);
}

/// BetterDrive's accent (the violet of its icon) on top of the stock theme.
fn apply_brand(cx: &mut App) {
    // `Theme::update` keeps the tokens the components paint from in step with the colours.
    Theme::update(cx, |theme| {
        let (base, hover, active): (u32, u32, u32) = if theme.is_dark() {
            (0x8B5CF6, 0x9B72F8, 0x7C3AED)
        } else {
            (0x7C3AED, 0x6D28D9, 0x5B21B6)
        };
        theme.primary = rgb(base).into();
        theme.primary_hover = rgb(hover).into();
        theme.primary_active = rgb(active).into();
        theme.primary_foreground = gpui_kit::white();
        theme.button_primary = rgb(base).into();
        theme.button_primary_hover = rgb(hover).into();
        theme.button_primary_active = rgb(active).into();
        theme.button_primary_foreground = gpui_kit::white();
        theme.ring = rgb(base).into();
        theme.radius = px(8.);
        theme.radius_lg = px(12.);
    });
}

/// Quits now: the windows close first, and a folder service that is busy
/// (a long pass over a large folder, a slow answer from OneDrive) cannot keep
/// the app on screen. What it was doing is picked up at the next start.
fn quit(cx: &mut App) {
    for window in cx.windows() {
        let _ = window.update(cx, |_, window, _| window.remove_window());
    }
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        end_now();
    });
    cx.global::<Shell>().accounts.read(cx).stop(cx);
    cx.quit();
}

/// Ends the process without waiting for anything. On Windows an ordinary
/// exit still runs code of the system libraries, which can wait on a folder
/// service that is busy: the app must never stay running with no window and
/// no icon.
fn end_now() -> ! {
    #[cfg(windows)]
    // SAFETY: ends this very process.
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), 0);
    }
    std::process::exit(0)
}

fn show_window(cx: &mut App) {
    let shell = cx.global::<Shell>();
    let accounts = shell.accounts.clone();
    if let Some(window) = shell.window {
        if window.update(cx, |_, window, _| window.activate_window()).is_ok() {
            cx.activate(true);
            return;
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(900.), px(660.)),
            cx,
        ))),
        window_min_size: Some(size(px(720.), px(480.))),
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
        let accounts = cx.new(|cx| {
            if demo {
                Accounts::demo(host.clone(), cx)
            } else {
                Accounts::new(host.clone(), cx)
            }
        });
        cx.set_global(Shell { accounts, window: None });

        let (sender, mut receiver) = unbounded();
        let _ = COMMANDS.set(sender);
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(command) = receiver.next().await {
                let _ = cx.update(|cx| match command {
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
                    Command::Quit => quit(cx),
                });
            }
        })
        .detach();

        // App menu and the usual shortcuts.
        cx.on_action(|_: &Quit, cx| quit(cx));
        cx.on_action(|_: &ShowMain, cx| show_window(cx));
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
            KeyBinding::new("cmd-0", ShowMain, None),
        ]);
        cx.set_menus(vec![Menu::new("BetterDrive").items([
            MenuItem::action(t!("menu.show").into_owned(), ShowMain),
            MenuItem::separator(),
            MenuItem::action(t!("menu.quit").into_owned(), Quit),
        ])]);

        let closing = host.clone();
        cx.on_window_closed(move |cx, _| {
            // Asked each time: on Linux it depends on the desktop having a tray.
            if closing.quit_on_close() && cx.windows().is_empty() {
                quit(cx);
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
