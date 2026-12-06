//! BetterDrive window, written with GPUI (GPUI Kit). The engine is called
//! directly; system services go through [`Host`].

mod host;
mod i18n;
#[cfg(all(target_os = "macos", feature = "mac-host"))]
mod mac;
mod settings;
mod state;
mod view;

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt as _;
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::{
    actions, px, size, AnyWindowHandle, App, AppContext as _, AssetSource, AsyncApp, Bounds, Entity, Global, KeyBinding,
    Menu, MenuItem, SharedString, TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use rust_i18n::t;

pub use host::{Host, MenuLabels, StubHost};
use settings::Appearance;
use state::AppState;
use view::MainView;

rust_i18n::i18n!("locales", fallback = "en");

actions!(betterdrive, [Quit, ShowMain]);

/// Commands sent to the app from outside the window (menu bar).
#[derive(Clone, Copy, Debug)]
pub enum Command {
    ShowWindow,
    Refresh,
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

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match path {
            "bd/cloud.svg" => Ok(Some(Cow::Borrowed(include_bytes!("../assets/cloud.svg")))),
            _ => gpui_kit::assets::Assets.load(path),
        }
    }
    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        gpui_kit::assets::Assets.list(path)
    }
}

struct Shell {
    state: Entity<AppState>,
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
}

fn show_window(cx: &mut App) {
    let shell = cx.global::<Shell>();
    let state = shell.state.clone();
    if let Some(window) = shell.window {
        if window.update(cx, |_, window, _| window.activate_window()).is_ok() {
            cx.activate(true);
            return;
        }
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(720.), px(760.)), cx))),
        window_min_size: Some(size(px(620.), px(480.))),
        titlebar: Some(TitlebarOptions { title: Some("BetterDrive".into()), ..Default::default() }),
        ..Default::default()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| MainView::new(state, window, cx)));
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
        let state = cx.new(|cx| if demo { AppState::demo(host.clone()) } else { AppState::new(host.clone(), cx) });
        cx.set_global(Shell { state, window: None });

        let (sender, mut receiver) = unbounded();
        let _ = COMMANDS.set(sender);
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(command) = receiver.next().await {
                let _ = cx.update(|cx| match command {
                    Command::ShowWindow => show_window(cx),
                    Command::Refresh => {
                        let state = cx.global::<Shell>().state.clone();
                        state.update(cx, |state, cx| state.refresh(cx));
                    }
                });
            }
        })
        .detach();

        // App menu and the usual shortcuts.
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &ShowMain, cx| show_window(cx));
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None), KeyBinding::new("cmd-0", ShowMain, None)]);
        cx.set_menus(vec![Menu::new("BetterDrive").items([
            MenuItem::action(t!("menu.show").into_owned(), ShowMain),
            MenuItem::separator(),
            MenuItem::action(t!("menu.quit").into_owned(), Quit),
        ])]);

        if host.quit_on_close() {
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
        }
        host.ready();
        show_window(cx);
    });
}
