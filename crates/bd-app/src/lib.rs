//! Fenêtre de BetterDrive, en GPUI (GPUI Kit). Le moteur est appelé directement ;
//! les services du système passent par [`Host`].

mod host;
#[cfg(all(target_os = "macos", feature = "mac-host"))]
mod mac;
mod state;
mod view;

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::StreamExt as _;
use gpui_kit::{
    actions, px, size, AnyWindowHandle, App, AppContext as _, AssetSource, AsyncApp, Bounds, Entity, Global, KeyBinding,
    Menu, MenuItem, SharedString, TitlebarOptions, WindowBounds, WindowOptions,
};

pub use host::{Host, StubHost};
use state::AppState;
use view::MainView;

actions!(betterdrive, [Quit, ShowMain]);

/// Commandes envoyées à l'app depuis l'extérieur de la fenêtre (barre des menus).
#[derive(Clone, Copy, Debug)]
pub enum Command {
    ShowWindow,
    Refresh,
}

static COMMANDS: OnceLock<UnboundedSender<Command>> = OnceLock::new();

/// Envoie une commande à l'app en cours. Sans effet si elle n'est pas lancée.
pub fn send(command: Command) {
    if let Some(sender) = COMMANDS.get() {
        let _ = sender.unbounded_send(command);
    }
}

/// Les icônes de GPUI Kit, plus les images propres à BetterDrive (`bd/…`).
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
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(720.), px(700.)), cx))),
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
        Err(e) => eprintln!("BetterDrive : fenêtre impossible à ouvrir : {e}"),
    }
}

/// Lance l'app et ne revient qu'à sa fermeture. `demo` : état d'exemple, sans moteur.
pub fn run(host: Arc<dyn Host>, demo: bool) {
    let app = gpui_kit::application().with_assets(Assets);
    // Clic sur l'icône du Dock alors que la fenêtre est fermée.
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

        // Menu de l'app et raccourcis habituels.
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &ShowMain, cx| show_window(cx));
        cx.bind_keys([KeyBinding::new("cmd-q", Quit, None), KeyBinding::new("cmd-0", ShowMain, None)]);
        cx.set_menus(vec![Menu::new("BetterDrive").items([
            MenuItem::action("Ouvrir BetterDrive", ShowMain),
            MenuItem::separator(),
            MenuItem::action("Quitter BetterDrive", Quit),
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
