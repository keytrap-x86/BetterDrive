//! The window: it shows the state and triggers its actions, nothing else.
//!
//! Until the computer is set up, the window is the first-run setup. After
//! that it is the settings: sections on the left, cards on the right.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonGroup, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
    progress::Progress,
    scroll::ScrollableElement as _,
    spinner::Spinner,
    switch::Switch,
    v_flex, ActiveTheme, Disableable as _, Icon, Sizable as _, Theme, TitleBar,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, rgb, svg, AnyElement, AppContext as _, Context, Div, Entity, FontWeight,
    Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window,
};
use rust_i18n::t;

use crate::accounts::Accounts;
use crate::i18n::Language;
use crate::settings::Appearance;
use crate::state::{human_size, AppState};

const SOURCE_URL: &str = "https://github.com/keytrap-x86/BetterDrive";
const ISSUES_URL: &str = "https://github.com/keytrap-x86/BetterDrive/issues";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Sync,
    Activity,
    Account,
    Notifications,
    General,
    About,
}

pub struct MainView {
    accounts: Entity<Accounts>,
    /// The account shown.
    state: Entity<AppState>,
    /// The first account: the app-wide choices (language, appearance,
    /// notifications, updates) are made with it.
    app: Entity<AppState>,
    /// Follows the account shown.
    _shown: Subscription,
    page: Page,
    write_folder: Entity<InputState>,
    folder_name: Entity<InputState>,
    exclusion: Entity<InputState>,
    download_limit: Entity<InputState>,
    upload_limit: Entity<InputState>,
    /// The list of top folders is open on the account page.
    choosing_folders: bool,
    /// "Unlink this computer" was clicked once and waits for a confirmation.
    confirming_unlink: bool,
    /// Language the placeholders were last written in.
    placeholder_language: Language,
    _subscriptions: Vec<Subscription>,
}

fn text(value: std::borrow::Cow<'_, str>) -> SharedString {
    value.into_owned().into()
}

/// The colours the window derives from the theme.
#[derive(Clone, Copy)]
struct Palette {
    page: Hsla,
    side: Hsla,
    card: Hsla,
    line: Hsla,
    tile: Hsla,
    muted: Hsla,
    primary: Hsla,
    danger: Hsla,
    success: Hsla,
    warning: Hsla,
}

impl Palette {
    fn new(theme: &Theme) -> Self {
        let dark = theme.is_dark();
        Self {
            page: if dark { theme.background } else { theme.muted },
            side: if dark {
                theme.foreground.opacity(0.03)
            } else {
                theme.foreground.opacity(0.035)
            },
            card: if dark {
                theme.foreground.opacity(0.045)
            } else {
                theme.background
            },
            line: theme.border.opacity(if dark { 0.7 } else { 0.8 }),
            tile: theme.primary.opacity(if dark { 0.18 } else { 0.1 }),
            muted: theme.muted_foreground,
            primary: theme.primary,
            danger: theme.danger,
            success: theme.success,
            warning: theme.warning,
        }
    }
}

/// The BetterDrive cloud on the accent colour.
fn logo(side: f32) -> impl IntoElement {
    div()
        .size(px(side))
        .flex_none()
        .rounded(px(side * 0.25))
        .bg(rgb(0x7C3AED))
        .flex()
        .items_center()
        .justify_center()
        .child(
            svg()
                .path("bd/cloud.svg")
                .w(px(side * 0.76))
                .h(px(side * 0.52))
                .text_color(gpui_kit::white()),
        )
}

/// A small heading above a card.
fn heading(title: SharedString, palette: Palette) -> Div {
    h_flex()
        .px_1()
        .gap_2()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.muted)
        .child(title)
}

fn card(palette: Palette) -> Div {
    v_flex()
        .rounded(px(12.))
        .border_1()
        .border_color(palette.line)
        .bg(palette.card)
        .overflow_hidden()
}

/// A heading and its card.
fn section(heading: Div, card: Div) -> Div {
    v_flex().gap_2().child(heading).child(card)
}

/// One line of a card: an icon, a title, a detail, and room for a control.
fn row(icon: IconName, title: SharedString, detail: Option<AnyElement>, palette: Palette) -> Div {
    tinted_row(icon, palette.primary, title, detail, palette)
}

/// A row whose icon takes another colour than the accent.
fn tinted_row(icon: IconName, tint: Hsla, title: SharedString, detail: Option<AnyElement>, palette: Palette) -> Div {
    h_flex()
        .px_4()
        .py_3()
        .gap_3()
        .child(
            div()
                .size(px(30.))
                .flex_none()
                .rounded(px(8.))
                .bg(tint.opacity(palette.tile.a))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).small().text_color(tint)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .children(detail),
        )
}

fn detail(value: impl Into<SharedString>, color: Hsla) -> Option<AnyElement> {
    Some(div().text_xs().text_color(color).child(value.into()).into_any_element())
}

/// A detail with a coloured dot in front of it.
fn state_detail(value: SharedString, dot: Hsla, palette: Palette) -> Option<AnyElement> {
    Some(
        h_flex()
            .gap_1p5()
            .text_xs()
            .text_color(palette.muted)
            .child(div().size(px(7.)).flex_none().rounded_full().bg(dot))
            .child(value)
            .into_any_element(),
    )
}

fn divider(palette: Palette) -> Div {
    div().h(px(1.)).ml(px(58.)).bg(palette.line)
}

/// The digits of a limit field as kilobytes per second. `None`: not a usable number.
fn typed_limit(value: &str) -> Option<u64> {
    let digits: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    digits.parse::<u64>().ok().filter(|&n| n > 0 && n <= 10_000_000)
}

/// What can be done with one item of OneDrive, from a row that names it.
#[derive(Clone)]
struct ItemMenu {
    state: Entity<AppState>,
    /// The item's path in OneDrive.
    what: SharedString,
    /// False once the item is gone (deleted): only its path is left to copy.
    exists: bool,
    file_manager: &'static str,
    frees_files: bool,
}

impl ItemMenu {
    fn fill(&self, menu: PopupMenu) -> PopupMenu {
        let entry =
            |label: std::borrow::Cow<'_, str>, icon: IconName, act: fn(&mut AppState, &str, &mut Context<AppState>)| {
                let (state, what) = (self.state.clone(), self.what.clone());
                PopupMenuItem::new(text(label))
                    .icon(icon)
                    .on_click(move |_, _, cx| state.update(cx, |s, cx| act(s, &what, cx)))
            };
        if !self.exists {
            return menu.item(entry(t!("item.copy_path"), IconName::Copy, |s, what, cx| {
                s.copy_item_path(what, cx)
            }));
        }
        let menu = menu
            .item(entry(t!("item.open"), IconName::ExternalLink, |s, what, cx| {
                s.open_item(what, cx)
            }))
            .item(entry(
                t!("item.reveal", app = self.file_manager),
                IconName::FolderOpen,
                |s, what, cx| s.reveal_item(what, cx),
            ))
            .item(entry(t!("item.copy_path"), IconName::Copy, |s, what, cx| {
                s.copy_item_path(what, cx)
            }))
            .separator()
            .item(entry(t!("item.view_online"), IconName::Globe, |s, what, cx| {
                s.view_online(what, cx)
            }))
            .item(entry(t!("item.copy_link"), IconName::Link, |s, what, cx| {
                s.copy_share_link(what, cx)
            }));
        if !self.frees_files {
            return menu;
        }
        menu.separator()
            .item(entry(t!("item.free"), IconName::HardDriveDownload, |s, what, cx| {
                s.free_item(what, cx)
            }))
    }

    /// The "…" button of a row.
    fn button(&self, id: SharedString) -> impl IntoElement {
        let menu = self.clone();
        Button::new(id)
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::Ellipsis))
            .tooltip(text(t!(
                "item.more",
                name = self.what.rsplit('/').next().unwrap_or_default()
            )))
            .dropdown_menu(move |popup, _, _| menu.fill(popup))
    }
}

impl MainView {
    pub fn new(accounts: Entity<Accounts>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = accounts.read(cx).shown();
        let app = accounts.read(cx).first();
        let write_folder = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text(t!("writes.placeholder")))
                .default_value("BetterDrive-Test")
        });
        let exclusion = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("exclude.placeholder"))));
        let chosen_name = state
            .read(cx)
            .folder_name
            .clone()
            .unwrap_or_else(|| "BetterDrive".into());
        let folder_name = cx.new(|cx| InputState::new(window, cx).default_value(chosen_name));
        let prefs = state.read(cx).prefs.clone();
        let limit_text = |limit: u64| {
            if limit > 0 {
                limit.to_string()
            } else {
                "1000".to_owned()
            }
        };
        let download_limit =
            cx.new(|cx| InputState::new(window, cx).default_value(limit_text(prefs.download_limit_kbps)));
        let upload_limit = cx.new(|cx| InputState::new(window, cx).default_value(limit_text(prefs.upload_limit_kbps)));

        let shown = cx.observe(&state, |_, _, cx| cx.notify());
        let mut subscriptions = vec![
            cx.observe(&accounts, |_, _, cx| cx.notify()),
            cx.observe(&app, |_, _, cx| cx.notify()),
        ];
        // Follow the system when it switches between light and dark.
        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            let appearance = this.app.read(cx).settings.appearance;
            crate::apply_appearance(appearance, Some(window), cx);
        }));
        subscriptions.push(
            cx.subscribe_in(&exclusion, window, |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.add_exclusion(window, cx);
                }
            }),
        );
        // A limit applies when its field is left or Enter is pressed, if it is switched on.
        subscriptions.push(
            cx.subscribe_in(&download_limit, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let typed = typed_limit(&input.read(cx).value());
                    this.state.update(cx, |s, cx| {
                        if let (Some(limit), true) = (typed, s.prefs.download_limit_kbps > 0) {
                            s.set_limits(Some(limit), None, cx);
                        }
                    });
                }
            }),
        );
        subscriptions.push(
            cx.subscribe_in(&upload_limit, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let typed = typed_limit(&input.read(cx).value());
                    this.state.update(cx, |s, cx| {
                        if let (Some(limit), true) = (typed, s.prefs.upload_limit_kbps > 0) {
                            s.set_limits(None, Some(limit), cx);
                        }
                    });
                }
            }),
        );

        let settings = app.read(cx).settings.clone();
        crate::apply_appearance(settings.appearance, Some(window), cx);
        let page = match std::env::var("BD_PAGE").as_deref() {
            Ok("activity") => Page::Activity,
            Ok("account") => Page::Account,
            Ok("notifications") => Page::Notifications,
            Ok("general") => Page::General,
            Ok("about") => Page::About,
            _ => Page::Sync,
        };
        Self {
            accounts,
            state,
            app,
            _shown: shown,
            page,
            write_folder,
            folder_name,
            exclusion,
            download_limit,
            upload_limit,
            choosing_folders: std::env::var_os("BD_PAGE").is_some(),
            confirming_unlink: false,
            placeholder_language: settings.language,
            _subscriptions: subscriptions,
        }
    }

    fn add_exclusion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.exclusion.read(cx).value().to_string();
        if self.state.update(cx, |s, cx| s.add_exclusion(&typed, cx)) {
            self.exclusion.update(cx, |input, cx| input.set_value("", window, cx));
        }
    }

    /// Keeps the window on the account that is shown: after a switch, an
    /// addition, or the removal of the account it was on.
    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A further account that was unlinked leaves the list.
        let gone = {
            let accounts = self.accounts.read(cx);
            let shown = accounts.shown().read(cx);
            (shown.secondary && shown.unlinked && !shown.busy).then_some(accounts.current)
        };
        if let Some(index) = gone {
            self.accounts.update(cx, |accounts, cx| accounts.forget(index, cx));
        }
        let shown = self.accounts.read(cx).shown();
        if shown == self.state {
            return;
        }
        self._shown = cx.observe(&shown, |_, _, cx| cx.notify());
        self.state = shown;
        self.confirming_unlink = false;
        self.choosing_folders = false;
        let name = self.state.read(cx).folder_name.clone().unwrap_or_default();
        self.folder_name
            .update(cx, |input, cx| input.set_value(name, window, cx));
    }

    fn show(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.confirming_unlink = false;
        cx.notify();
    }

    /// What is going on, with the code to type during a sign-in.
    fn status_line(&self, palette: Palette, cx: &Context<Self>) -> Div {
        let state = self.state.read(cx);
        h_flex()
            .gap_1p5()
            .items_start()
            .text_sm()
            .text_color(if state.status.failed {
                palette.danger
            } else {
                palette.muted
            })
            .when(state.busy, |line| {
                line.child(Spinner::new().small().color(palette.muted))
            })
            .when(state.status.failed, |line| {
                line.child(Icon::new(IconName::CircleAlert).small().mt_0p5())
            })
            // The idle status only repeats the title above it.
            .children(
                match (&state.last_sync, state.is_idle()) {
                    _ if state.prefs.paused && !state.busy && !state.status.failed => {
                        Some(text(t!("sync.paused_detail")))
                    }
                    // Which files, not how many.
                    (_, true) if state.activity.running.iter().any(|task| !task.what.is_empty()) => {
                        let named: Vec<&str> = state
                            .activity
                            .running
                            .iter()
                            .filter(|task| !task.what.is_empty())
                            .map(|task| task.what.rsplit('/').next().unwrap_or(&task.what))
                            .collect();
                        Some(text(if named.len() == 1 {
                            t!("activity.summary", what = named[0])
                        } else {
                            t!("activity.summary_more", what = named[0], count = named.len() - 1)
                        }))
                    }
                    (Some(at), true) => Some(text(t!("menu.up_to_date", time = at))),
                    (None, true) => None,
                    _ => Some(state.status.text.clone()),
                }
                .map(|line| div().flex_1().min_w_0().child(line)),
            )
    }

    fn code_box(&self, code: SharedString, palette: Palette, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        v_flex()
            .py_3()
            .gap_1()
            .items_center()
            .rounded(px(10.))
            .border_1()
            .border_color(palette.line)
            .bg(theme.background.opacity(0.6))
            .child(
                div()
                    .text_3xl()
                    .font_weight(FontWeight::BOLD)
                    .font_family(theme.mono_font_family.clone())
                    .child(code),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(palette.muted)
                    .child(text(t!("account.code_hint"))),
            )
    }

    // ---- First-run setup ------------------------------------------------

    fn render_setup(&mut self, palette: Palette, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let busy = state.busy;
        let signed_in = state.signed_in;
        let found = state.onedrive.clone();
        let choices = state.setup;
        let place = state.folder_place.clone();
        let library = state.library;
        let secondary = state.secondary;
        let nameable = state.folder_name.is_some();
        let file_manager = state.file_manager;
        let login_code = state.login_code.clone();
        let show_status = busy || state.status.failed;

        let step = |number: usize| {
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.muted)
                .child(text(t!("setup.step", number = number, total = 2)))
        };

        let body = if !signed_in {
            let known = found
                .as_ref()
                .and_then(|f| f.accounts.first())
                .map(|account| text(t!("setup.onedrive_account", account = account)));
            v_flex()
                .gap_3()
                .child(step(1))
                .child(
                    card(palette)
                        .child(
                            row(
                                IconName::UserRound,
                                text(t!("setup.sign_in_title")),
                                detail(text(t!("setup.sign_in_detail")), palette.muted),
                                palette,
                            )
                            .child(
                                Button::new("setup-sign-in")
                                    .primary()
                                    .label(text(t!("account.sign_in")))
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.sign_in(cx))),
                                    ),
                            ),
                        )
                        .when_some(login_code, |card, code| {
                            card.child(div().px_4().pb_4().child(self.code_box(code, palette, cx)))
                        }),
                )
                .children(known.map(|line| div().px_1().text_xs().text_color(palette.muted).child(line)))
        } else {
            let check = |id: &'static str,
                         checked: bool,
                         title: SharedString,
                         explanation: SharedString,
                         change: fn(&mut crate::state::SetupChoices, bool)| {
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_start()
                    .child(
                        div()
                            .mt_0p5()
                            .child(Checkbox::new(id).checked(checked).disabled(busy).on_click(cx.listener(
                                move |this, checked: &bool, _, cx| {
                                    let checked = *checked;
                                    this.state
                                        .update(cx, |s, cx| s.toggle_setup(|c| change(c, checked), cx));
                                },
                            ))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                            .child(div().text_xs().text_color(palette.muted).child(explanation)),
                    )
            };
            let replaceable = found.as_ref().filter(|f| !secondary && (f.running || f.autostart));
            let importable = found
                .as_ref()
                .filter(|_| !secondary)
                .filter(|f| f.download_limit_kbps > 0 || f.upload_limit_kbps > 0 || !f.exclude.is_empty());
            let mut list = card(palette)
                .child(check(
                    "setup-folder",
                    choices.folder,
                    text(t!("setup.folder_title", app = file_manager)),
                    text(t!("setup.folder_detail")),
                    |c, on| c.folder = on,
                ))
                .when(nameable && choices.folder, |list| {
                    list.child(
                        h_flex()
                            .pl(px(44.))
                            .pr_4()
                            .pb_3()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("setup.folder_name"))),
                            )
                            .child(div().flex_1().child(Input::new(&self.folder_name).disabled(busy))),
                    )
                })
                .when_some(place.filter(|_| nameable && choices.folder), |list, place| {
                    list.child(
                        h_flex()
                            .pl(px(44.))
                            .pr_4()
                            .pb_3()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("setup.folder_place"))),
                            )
                            .child(div().flex_1().min_w_0().text_sm().truncate().child(place))
                            .child(
                                Button::new("setup-place")
                                    .small()
                                    .label(text(t!("setup.change_place")))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.choose_folder_place(cx));
                                    })),
                            ),
                    )
                })
                // The app itself was set up with the first account.
                .when(!secondary, |list| {
                    list.child(divider(palette).ml(px(44.))).child(check(
                        "setup-login",
                        choices.launch_at_login,
                        text(t!("settings.launch_at_login")),
                        text(t!("setup.login_detail")),
                        |c, on| c.launch_at_login = on,
                    ))
                });
            if let Some(found) = replaceable {
                list = list.child(divider(palette).ml(px(44.))).child(check(
                    "setup-onedrive",
                    choices.stop_onedrive,
                    text(t!("setup.onedrive_title")),
                    text(if cfg!(target_os = "macos") {
                        t!("setup.onedrive_detail_macos")
                    } else {
                        t!("setup.onedrive_detail")
                    }),
                    |c, on| c.stop_onedrive = on,
                ));
                if choices.stop_onedrive && !found.redirected.is_empty() {
                    list = list.child(
                        h_flex()
                            .mx_4()
                            .mb_3()
                            .ml(px(44.))
                            .p_2()
                            .gap_2()
                            .items_start()
                            .rounded(px(8.))
                            .bg(palette.warning.opacity(0.12))
                            .text_xs()
                            .child(Icon::new(IconName::TriangleAlert).small().text_color(palette.warning))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(text(t!("setup.redirected", folders = found.redirected.join(", ")))),
                            ),
                    );
                }
            }
            if let Some(found) = importable {
                let mut parts = Vec::new();
                if found.download_limit_kbps > 0 {
                    parts.push(t!("setup.import_download", limit = found.download_limit_kbps).into_owned());
                }
                if found.upload_limit_kbps > 0 {
                    parts.push(t!("setup.import_upload", limit = found.upload_limit_kbps).into_owned());
                }
                if !found.exclude.is_empty() {
                    parts.push(t!("setup.import_exclude", count = found.exclude.len()).into_owned());
                }
                list = list.child(divider(palette).ml(px(44.))).child(check(
                    "setup-import",
                    choices.import_settings,
                    text(t!("setup.import_title")),
                    parts.join(" · ").into(),
                    |c, on| c.import_settings = on,
                ));
            }
            v_flex().gap_3().child(step(2)).child(list).child(
                h_flex()
                    .w_full()
                    .gap_4()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .children(detail(text(t!("setup.start_detail")), palette.muted)),
                    )
                    .child(
                        Button::new("setup-finish")
                            .primary()
                            .label(text(t!("setup.finish")))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let name = nameable.then(|| this.folder_name.read(cx).value().to_string());
                                this.state.update(cx, |s, cx| s.finish_setup(name, cx))
                            })),
                    ),
            )
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(540.))
                    .px_6()
                    .pt_8()
                    .pb_6()
                    .gap_5()
                    .child(
                        h_flex().gap_4().child(logo(56.)).child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(text(if library {
                                    t!("library.add")
                                } else if secondary {
                                    t!("accounts.add")
                                } else {
                                    t!("setup.title")
                                })),
                        ),
                    )
                    .child(body)
                    .when(show_status, |column| column.child(self.status_line(palette, cx).px_1()))
                    .when(secondary, |column| {
                        column.child(
                            h_flex().child(
                                Button::new("setup-cancel")
                                    .ghost()
                                    .small()
                                    .label(text(if library {
                                        t!("library.cancel_add")
                                    } else {
                                        t!("accounts.cancel_add")
                                    }))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        // Signed in or not, nothing of it is kept.
                                        this.accounts.update(cx, |accounts, cx| {
                                            let index = accounts.current;
                                            accounts.forget(index, cx)
                                        });
                                    })),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }

    // ---- Settings pages -------------------------------------------------

    /// The accounts of this computer, to pick the one shown. `None` while
    /// there is only one.
    fn account_switcher(&self, palette: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let accounts = self.accounts.read(cx);
        let shown = accounts.current;
        (accounts.list.len() > 1).then(|| {
            let mut list = v_flex().gap_1().pb_2().mb_1().border_b_1().border_color(palette.line);
            for (index, account) in accounts.list.iter().enumerate() {
                let account = account.read(cx);
                let who = account
                    .account
                    .as_ref()
                    .map(|a| {
                        if a.email.is_empty() {
                            a.name.clone()
                        } else {
                            a.email.clone()
                        }
                    })
                    .filter(|who| !who.is_empty())
                    .unwrap_or_else(|| text(t!("accounts.new")));
                let folder = account.folder_name.clone().unwrap_or_default();
                let active = index == shown;
                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("account-{index}")))
                        .px_3()
                        .py_1p5()
                        .gap_2p5()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .when(active, |item| {
                            item.bg(palette.card).border_1().border_color(palette.line)
                        })
                        .when(!active, |item| item.hover(|style| style.bg(palette.line.opacity(0.5))))
                        .child(Icon::new(IconName::Folder).small().text_color(if active {
                            palette.primary
                        } else {
                            palette.muted
                        }))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(folder))
                                .child(div().text_xs().text_color(palette.muted).truncate().child(who)),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.accounts.update(cx, |accounts, cx| accounts.show(index, cx));
                        })),
                );
            }
            list
        })
    }

    fn render_sidebar(&mut self, palette: Palette, cx: &mut Context<Self>) -> Div {
        let switcher = self.account_switcher(palette, cx);
        let state = self.state.read(cx);
        let account = state.account.clone();
        let current = self.page;
        let alert = !state.refusals.is_empty();
        let item = |id: &'static str, page: Page, icon: IconName, label: SharedString, dot: bool| {
            let active = current == page;
            h_flex()
                .id(id)
                .px_3()
                .py_2()
                .gap_2p5()
                .rounded(px(8.))
                .text_sm()
                .cursor_pointer()
                .when(active, |item| {
                    item.bg(palette.tile)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.primary)
                })
                .when(!active, |item| item.hover(|style| style.bg(palette.line.opacity(0.5))))
                .child(Icon::new(icon).small())
                .child(div().flex_1().min_w_0().child(label))
                .when(dot, |item| {
                    item.child(div().size(px(7.)).flex_none().rounded_full().bg(palette.danger))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.show(page, cx)))
        };
        let storage = account.filter(|a| a.quota_total > 0).map(|account| {
            v_flex()
                .px_3()
                .py_3()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_2()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .child(Icon::new(IconName::HardDrive).small().text_color(palette.muted))
                        .child(text(t!("storage.title"))),
                )
                .child(
                    Progress::new("sidebar-storage")
                        .value(account.used_fraction() * 100.)
                        .color(if account.used_fraction() > 0.9 {
                            palette.danger
                        } else {
                            palette.primary
                        }),
                )
                .child(div().text_xs().text_color(palette.muted).child(text(t!(
                    "storage.used_of",
                    used = human_size(account.quota_used),
                    total = human_size(account.quota_total)
                ))))
        });
        v_flex()
            .w(px(208.))
            .flex_none()
            .h_full()
            .p_3()
            .gap_1()
            .bg(palette.side)
            .border_r_1()
            .border_color(palette.line)
            .children(switcher)
            .child(item(
                "nav-sync",
                Page::Sync,
                IconName::RefreshCw,
                text(t!("page.sync")),
                alert,
            ))
            .child(item(
                "nav-activity",
                Page::Activity,
                IconName::Activity,
                text(t!("page.activity")),
                false,
            ))
            .child(item(
                "nav-account",
                Page::Account,
                IconName::CircleUser,
                text(t!("page.account")),
                false,
            ))
            .child(item(
                "nav-notifications",
                Page::Notifications,
                IconName::Bell,
                text(t!("page.notifications")),
                false,
            ))
            .child(item(
                "nav-general",
                Page::General,
                IconName::Settings,
                text(t!("page.general")),
                false,
            ))
            .child(item(
                "nav-about",
                Page::About,
                IconName::Info,
                text(t!("page.about")),
                false,
            ))
            .child(div().flex_1())
            .children(storage)
    }

    fn page_sync(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let theme = cx.theme();
        let busy = state.busy;
        let paused = state.prefs.paused;
        let folder_enabled = state.folder_enabled;
        let write_scope = state.write_scope.clone();
        let prefs = state.prefs.clone();
        let mut sections: Vec<AnyElement> = Vec::new();

        // What is going on, and the two things done most often.
        let hero = card(palette)
            .p_4()
            .gap_4()
            .child(
                h_flex()
                    .gap_4()
                    .child(logo(48.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().size(px(9.)).flex_none().rounded_full().bg(if paused {
                                        palette.warning
                                    } else {
                                        palette.success
                                    }))
                                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(text(if paused {
                                        t!("hero.paused")
                                    } else {
                                        t!("hero.connected")
                                    }))),
                            )
                            .child(self.status_line(palette, cx)),
                    )
                    .child(
                        Button::new("pause")
                            .icon(Icon::new(if paused { IconName::Play } else { IconName::Pause }))
                            .label(text(if paused { t!("sync.resume") } else { t!("sync.pause") }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.set_paused(!paused, cx))
                            })),
                    )
                    .child(
                        Button::new("refresh")
                            .icon(Icon::new(IconName::RefreshCw))
                            .label(text(t!("folder.refresh")))
                            .disabled(busy || paused)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh(cx)))),
                    ),
            )
            .when_some(state.login_code.clone(), |hero, code| {
                hero.child(self.code_box(code, palette, cx))
            });
        sections.push(hero.into_any_element());

        let refusals = (!state.refusals.is_empty()).then(|| {
            section(
                heading(text(t!("refusals.title", count = state.refusals.len())), palette)
                    .text_color(palette.danger)
                    .child(div().flex_1())
                    .child(
                        Button::new("clear-refusals")
                            .label(text(t!("refusals.clear")))
                            .xsmall()
                            .ghost()
                            .font_weight(FontWeight::NORMAL)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.clear_refusals(cx))),
                            ),
                    ),
                card(palette)
                    .border_color(palette.danger.opacity(0.35))
                    .py_1()
                    .children(state.refusals.iter().take(50).map(|refusal| {
                        h_flex()
                            .id(refusal.key.clone())
                            .px_4()
                            .py_1p5()
                            .gap_3()
                            .items_start()
                            .text_sm()
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .mt_0p5()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_color(palette.muted)
                                    .child(refusal.time.clone()),
                            )
                            .child(div().flex_1().min_w_0().child(refusal.text()))
                    })),
            )
        });
        sections.extend(refusals.map(IntoElement::into_any_element));

        let mut folder = card(palette).child(
            row(
                IconName::Folder,
                text(t!("folder.title", app = state.file_manager)),
                match folder_enabled {
                    Some(true) => state_detail(text(t!("folder.enabled")), palette.success, palette),
                    Some(false) => state_detail(text(t!("folder.disabled")), palette.muted.opacity(0.6), palette),
                    None => state_detail(text(t!("folder.unknown")), palette.muted.opacity(0.6), palette),
                },
                palette,
            )
            .when(folder_enabled == Some(true), |row| {
                row.child(
                    Button::new("folder-open")
                        .small()
                        .label(text(t!("folder.open")))
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_folder(cx)))),
                )
            })
            .child(if folder_enabled == Some(true) {
                Button::new("folder-off")
                    .small()
                    .label(text(t!("folder.remove")))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(false, cx))))
            } else {
                Button::new("folder-on")
                    .small()
                    .primary()
                    .label(text(t!("folder.enable")))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(true, cx))))
            }),
        );
        if let Some(current) = state.folder_name.clone() {
            // The name can change only while the folder is out of the file manager.
            let shown = folder_enabled == Some(true);
            folder = folder.child(divider(palette)).child(
                row(
                    IconName::Folder,
                    text(t!("folder.name_title", app = state.file_manager)),
                    detail(
                        if shown {
                            text(t!("folder.name_locked", name = current))
                        } else {
                            text(t!("folder.name_detail"))
                        },
                        palette.muted,
                    ),
                    palette,
                )
                .when(!shown, |row| {
                    row.child(div().w(px(180.)).child(Input::new(&self.folder_name).disabled(busy)))
                        .child(
                            Button::new("folder-rename")
                                .small()
                                .label(text(t!("folder.rename")))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let name = this.folder_name.read(cx).value().to_string();
                                    this.state.update(cx, |s, cx| s.rename_folder(name, cx));
                                })),
                        )
                }),
            );
        }
        if state.on_demand_actions && folder_enabled == Some(true) {
            folder = folder
                .child(divider(palette))
                .child(
                    row(
                        IconName::HardDrive,
                        text(t!("ondemand.free_title")),
                        detail(text(t!("ondemand.free_detail")), palette.muted),
                        palette,
                    )
                    .child(
                        Button::new("free-space")
                            .small()
                            .label(text(t!("ondemand.free")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.free_space(cx)))),
                    ),
                )
                .child(divider(palette))
                .child(
                    row(
                        IconName::ArrowDown,
                        text(t!("ondemand.download_title")),
                        detail(text(t!("ondemand.download_detail")), palette.muted),
                        palette,
                    )
                    .child(
                        Button::new("download-all")
                            .small()
                            .label(text(t!("ondemand.download")))
                            .disabled(busy || paused)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.download_all(cx)))),
                    ),
                );
        }
        sections.push(section(heading(text(t!("section.files")), palette), folder).into_any_element());

        // Names that are never sent.
        let chips = h_flex()
            .px_4()
            .pb_3()
            .gap_1p5()
            .flex_wrap()
            .children(prefs.exclude.iter().enumerate().map(|(index, pattern)| {
                let removed = pattern.clone();
                h_flex()
                    .id(("exclusion", index))
                    .pl_2p5()
                    .pr_1()
                    .py_0p5()
                    .gap_1()
                    .rounded_full()
                    .border_1()
                    .border_color(palette.line)
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(SharedString::from(pattern.clone()))
                    .child(
                        Button::new(("remove-exclusion", index))
                            .xsmall()
                            .ghost()
                            .icon(Icon::new(IconName::Close))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.remove_exclusion(&removed, cx))
                            })),
                    )
            }));
        let excluded = card(palette)
            .child(
                row(
                    IconName::Ban,
                    text(t!("exclude.title")),
                    detail(text(t!("exclude.detail")), palette.muted),
                    palette,
                )
                .items_start(),
            )
            .child(
                h_flex()
                    .px_4()
                    .pb_3()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.exclusion)))
                    .child(
                        Button::new("add-exclusion")
                            .label(text(t!("exclude.add")))
                            .on_click(cx.listener(|this, _, window, cx| this.add_exclusion(window, cx))),
                    ),
            )
            .when(!prefs.exclude.is_empty(), |card| card.child(chips));
        sections.push(section(heading(text(t!("section.excluded")), palette), excluded).into_any_element());

        // Transfer limits.
        let limit_row = |id: &'static str,
                         icon: IconName,
                         title: SharedString,
                         limit: u64,
                         input: &Entity<InputState>,
                         download: bool| {
            let field = input.clone();
            row(icon, title, None, palette)
                .when(limit > 0, |row| {
                    row.child(
                        h_flex()
                            .gap_1p5()
                            .child(div().w(px(96.)).child(Input::new(input)))
                            .child(div().text_xs().text_color(palette.muted).child(text(t!("limits.unit")))),
                    )
                })
                .child(
                    Switch::new(id)
                        .checked(limit > 0)
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            let wanted = if *on {
                                typed_limit(&field.read(cx).value()).unwrap_or(1000)
                            } else {
                                0
                            };
                            this.state.update(cx, |s, cx| {
                                if download {
                                    s.set_limits(Some(wanted), None, cx)
                                } else {
                                    s.set_limits(None, Some(wanted), cx)
                                }
                            });
                        })),
                )
        };
        let limits = card(palette)
            .child(limit_row(
                "limit-download",
                IconName::ArrowDown,
                text(t!("limits.download")),
                prefs.download_limit_kbps,
                &self.download_limit,
                true,
            ))
            .child(divider(palette))
            .child(limit_row(
                "limit-upload",
                IconName::ArrowUp,
                text(t!("limits.upload")),
                prefs.upload_limit_kbps,
                &self.upload_limit,
                false,
            ));
        sections.push(section(heading(text(t!("section.network")), palette), limits).into_any_element());

        let writes = card(palette)
            .child(
                tinted_row(
                    if write_scope.is_some() {
                        IconName::LockOpen
                    } else {
                        IconName::Lock
                    },
                    if write_scope.is_some() {
                        palette.warning
                    } else {
                        palette.primary
                    },
                    match &write_scope {
                        Some(path) => text(t!("writes.allowed", path = path)),
                        None => text(t!("writes.read_only")),
                    },
                    detail(text(t!("writes.detail")), palette.muted),
                    palette,
                )
                .when(write_scope.is_some(), |row| {
                    row.child(
                        Button::new("forbid-writes")
                            .small()
                            .label(text(t!("writes.make_read_only")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.forbid_writes(cx)))),
                    )
                }),
            )
            .child(divider(palette))
            .child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(text(t!("writes.folder_label"))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.write_folder).disabled(busy)))
                            .child(
                                Button::new("allow-writes")
                                    .label(text(t!("writes.allow")))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let folder = this.write_folder.read(cx).value().to_string();
                                        this.state.update(cx, |s, cx| s.allow_writes(&folder, cx));
                                    })),
                            ),
                    ),
            );
        sections.push(section(heading(text(t!("writes.title")), palette), writes).into_any_element());
        sections
    }

    /// What is in progress, file by file, and what happened lately.
    fn page_activity(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use bd_activity::{Kind, Outcome, Wait};
        let state = self.state.read(cx);
        let activity = state.activity.clone();
        let paused = state.prefs.paused;
        let icon_of = |kind: Kind| match kind {
            Kind::Download => IconName::ArrowDown,
            Kind::Upload => IconName::ArrowUp,
            Kind::CreateFolder => IconName::Folder,
            Kind::Move => IconName::Replace,
            Kind::Delete | Kind::RemoteDeleted => IconName::Trash,
            Kind::Read | Kind::Remote => IconName::RefreshCw,
            Kind::Throttled => IconName::Timer,
        };

        // Each entry belongs to an account: its menu acts in that account's
        // folder, and with several accounts the folder is named.
        let owners: Vec<(Entity<AppState>, SharedString, SharedString)> = self
            .accounts
            .read(cx)
            .list
            .iter()
            .map(|account| {
                let read = account.read(cx);
                (
                    account.clone(),
                    read.data_path.clone(),
                    read.folder_name.clone().unwrap_or_default(),
                )
            })
            .collect();
        let several = owners.len() > 1;
        let owner_of = {
            let (owners, shown) = (owners.clone(), self.state.clone());
            move |account: &str| {
                owners
                    .iter()
                    .find(|(_, data_path, _)| !account.is_empty() && data_path.as_ref() == account)
                    .map(|(state, _, _)| state.clone())
                    .unwrap_or_else(|| shown.clone())
            }
        };
        let named = move |account: &str, what: &str| -> SharedString {
            let folder = owners
                .iter()
                .find(|(_, data_path, _)| data_path.as_ref() == account)
                .map(|(_, _, folder)| folder.clone())
                .filter(|folder| several && !folder.is_empty());
            match folder {
                Some(folder) => format!("{folder} › {what}").into(),
                None => SharedString::from(what.to_owned()),
            }
        };
        let item_menu = {
            let (file_manager, frees_files) = (state.file_manager, state.frees_files);
            move |account: &str, what: &str, exists: bool| ItemMenu {
                state: owner_of(account),
                what: SharedString::from(what.to_owned()),
                exists,
                file_manager,
                frees_files,
            }
        };
        let notice = state.notice.clone();
        let mut now = card(palette);
        let mut lines = 0;
        let mut add = |card: Div, line: AnyElement| {
            lines += 1;
            if lines > 1 {
                card.child(divider(palette)).child(line)
            } else {
                card.child(line)
            }
        };
        if paused {
            now = add(
                now,
                tinted_row(
                    IconName::Pause,
                    palette.warning,
                    text(t!("hero.paused")),
                    detail(text(t!("sync.paused_detail")), palette.muted),
                    palette,
                )
                .into_any_element(),
            );
        }
        if let Some((why, seconds)) = activity.waiting {
            let (title, explanation) = match why {
                Wait::Throttled => (
                    t!("activity.throttled"),
                    t!("activity.throttled_detail", seconds = seconds),
                ),
                Wait::Network => (t!("activity.network"), t!("activity.network_detail", seconds = seconds)),
            };
            now = add(
                now,
                tinted_row(
                    IconName::Timer,
                    palette.warning,
                    text(title),
                    detail(text(explanation), palette.muted),
                    palette,
                )
                .into_any_element(),
            );
        }
        for task in &activity.running {
            let how_far = match task.kind {
                Kind::Read => t!(
                    "activity.read_progress",
                    items = crate::state::group_thousands(task.done)
                ),
                Kind::Download | Kind::Upload if task.total > 0 => t!(
                    "activity.bytes_progress",
                    done = human_size(task.done),
                    total = human_size(task.total)
                ),
                _ => "".into(),
            };
            let doing = match task.kind {
                Kind::Download => t!("activity.downloading"),
                Kind::Upload => t!("activity.uploading"),
                Kind::CreateFolder => t!("activity.creating_folder"),
                Kind::Move => t!("activity.moving"),
                Kind::Delete => t!("activity.deleting"),
                _ => t!("activity.reading"),
            };
            let explanation = if how_far.is_empty() {
                doing.into_owned()
            } else {
                format!("{doing} · {how_far}")
            };
            let title = if task.what.is_empty() {
                named(&task.account, &t!("activity.file_list"))
            } else {
                named(&task.account, &task.what)
            };
            let menu = (!task.what.is_empty()).then(|| item_menu(&task.account, &task.what, true));
            let mut line = v_flex().child(
                row(icon_of(task.kind), title, detail(explanation, palette.muted), palette).children(
                    menu.as_ref()
                        .map(|menu| menu.button(format!("task-menu-{}", task.id).into())),
                ),
            );
            if task.total > 0 && matches!(task.kind, Kind::Download | Kind::Upload) {
                line = line.child(
                    div().pl(px(58.)).pr_4().pb_3().child(
                        Progress::new(SharedString::from(format!("task-{}", task.id)))
                            .value(task.done as f32 / task.total as f32 * 100.)
                            .color(palette.primary),
                    ),
                );
            }
            now = add(
                now,
                match menu {
                    Some(menu) => line
                        .id(SharedString::from(format!("task-{}", task.id)))
                        .context_menu(move |popup, _, _| menu.fill(popup))
                        .into_any_element(),
                    None => line.into_any_element(),
                },
            );
        }
        if lines == 0 {
            now = now.child(
                div()
                    .px_4()
                    .py_3()
                    .text_sm()
                    .text_color(palette.muted)
                    .child(text(t!("activity.idle"))),
            );
        }

        let today = chrono::Local::now().date_naive();
        let mut recent = card(palette);
        for (index, past) in activity.recent.iter().take(120).enumerate() {
            let when = chrono::DateTime::from_timestamp(past.time as i64, 0)
                .map(|t| t.with_timezone(&chrono::Local))
                .map(|t| {
                    if t.date_naive() == today {
                        t.format("%H:%M").to_string()
                    } else {
                        t.format("%d/%m %H:%M").to_string()
                    }
                })
                .unwrap_or_default();
            let said = match (past.outcome, past.kind) {
                (Outcome::Failed, Kind::Download) => t!("activity.download_failed"),
                (Outcome::Failed, _) => t!("activity.failed"),
                (Outcome::Refused, _) => t!("activity.refused"),
                (_, Kind::Download) => t!("activity.downloaded", size = human_size(past.amount)),
                (_, Kind::Upload) => t!("activity.uploaded", size = human_size(past.amount)),
                (_, Kind::CreateFolder) => t!("activity.folder_created"),
                (_, Kind::Move) => t!("activity.moved"),
                (_, Kind::Delete) => t!("activity.deleted"),
                (_, Kind::Remote) => t!("activity.remote"),
                (_, Kind::RemoteDeleted) => t!("activity.remote_deleted"),
                (_, Kind::Read) => t!("activity.read", items = crate::state::group_thousands(past.amount)),
                (_, Kind::Throttled) => t!("activity.was_throttled", seconds = past.amount),
            };
            let wrong = past.outcome != Outcome::Done;
            let said = if wrong && !past.reason.is_empty() {
                format!("{said} · {}", past.reason)
            } else {
                said.into_owned()
            };
            let tint = if wrong { palette.danger } else { palette.muted };
            let menu = (!past.what.is_empty()).then(|| {
                item_menu(
                    &past.account,
                    &past.what,
                    !matches!(past.kind, Kind::Delete | Kind::RemoteDeleted),
                )
            });
            let entry = h_flex()
                .px_4()
                .py_2()
                .gap_3()
                .items_start()
                .child(
                    div()
                        .w(px(74.))
                        .flex_none()
                        .text_xs()
                        .font_family("monospace")
                        .text_color(palette.muted)
                        .mt_0p5()
                        .child(when),
                )
                .child(Icon::new(icon_of(past.kind)).small().text_color(tint).mt_0p5())
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .when(!past.what.is_empty(), |column| {
                            column.child(div().text_sm().child(named(&past.account, &past.what)))
                        })
                        .child(div().text_xs().text_color(tint).child(said)),
                )
                .children(
                    menu.as_ref()
                        .map(|menu| menu.button(format!("past-menu-{index}").into())),
                );
            recent = recent
                .when(index > 0, |card| card.child(divider(palette)))
                .child(match menu {
                    Some(menu) => entry
                        .id(SharedString::from(format!("past-{index}")))
                        .context_menu(move |popup, _, _| menu.fill(popup))
                        .into_any_element(),
                    None => entry.into_any_element(),
                });
        }
        if activity.recent.is_empty() {
            recent = recent.child(
                div()
                    .px_4()
                    .py_3()
                    .text_sm()
                    .text_color(palette.muted)
                    .child(text(t!("activity.nothing_yet"))),
            );
        }
        let recent_heading = heading(text(t!("activity.recent")), palette).justify_between().when(
            !activity.recent.is_empty(),
            |heading| {
                heading.child(
                    Button::new("activity-clear")
                        .ghost()
                        .xsmall()
                        .label(text(t!("refusals.clear")))
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.clear_activity(cx)))),
                )
            },
        );
        let mut sections = Vec::new();
        if let Some(notice) = notice {
            sections.push(
                h_flex()
                    .px_1()
                    .gap_1p5()
                    .text_sm()
                    .text_color(if notice.failed { palette.danger } else { palette.success })
                    .child(
                        Icon::new(if notice.failed {
                            IconName::CircleAlert
                        } else {
                            IconName::CircleCheck
                        })
                        .small(),
                    )
                    .child(notice.text)
                    .into_any_element(),
            );
        }
        sections.extend([
            section(heading(text(t!("activity.now")), palette), now).into_any_element(),
            section(recent_heading, recent).into_any_element(),
        ]);
        sections
    }

    fn page_account(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let busy = state.busy;
        let account = state.account.clone().unwrap_or_default();
        let confirming = self.confirming_unlink;
        let mut sections: Vec<AnyElement> = Vec::new();

        let name = if account.name.is_empty() {
            text(t!("account.title"))
        } else {
            account.name.clone()
        };
        let who = card(palette)
            .child(
                row(
                    IconName::CircleUser,
                    name,
                    if account.email.is_empty() {
                        state_detail(text(t!("header.connected")), palette.success, palette)
                    } else {
                        detail(account.email.clone(), palette.muted)
                    },
                    palette,
                )
                .child(
                    Button::new("sign-in-again")
                        .small()
                        .label(text(t!("account.sign_in_again")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show(Page::Sync, cx);
                            this.state.update(cx, |s, cx| s.sign_in(cx));
                        })),
                ),
            )
            .child(divider(palette))
            .child(
                tinted_row(
                    IconName::CircleX,
                    palette.danger,
                    text(t!("account.unlink_title")),
                    detail(text(t!("account.unlink_detail")), palette.muted),
                    palette,
                )
                .when(!confirming, |row| {
                    row.child(
                        Button::new("unlink")
                            .small()
                            .label(text(t!("account.unlink")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_unlink = true;
                                cx.notify();
                            })),
                    )
                })
                .when(confirming, |row| {
                    row.child(
                        Button::new("unlink-cancel")
                            .small()
                            .label(text(t!("action.cancel")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_unlink = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("unlink-confirm")
                            .small()
                            .danger()
                            .label(text(t!("account.unlink_confirm")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_unlink = false;
                                this.state.update(cx, |s, cx| s.sign_out(cx));
                            })),
                    )
                }),
            );
        sections.push(who.into_any_element());

        if self.accounts.read(cx).can_add() {
            let add = card(palette).child(
                row(
                    IconName::UserRound,
                    text(t!("accounts.add_title")),
                    detail(text(t!("accounts.add_detail")), palette.muted),
                    palette,
                )
                .child(
                    Button::new("add-account")
                        .small()
                        .label(text(t!("accounts.add")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let added = this.accounts.update(cx, |accounts, cx| accounts.add(cx));
                            if let Err(e) = added {
                                eprintln!("BetterDrive: cannot add an account: {e}");
                            }
                        })),
                ),
            );
            sections.push(add.into_any_element());
        }

        if account.quota_total > 0 {
            let fraction = account.used_fraction();
            let storage = card(palette).child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(text(t!(
                                        "storage.used_of",
                                        used = human_size(account.quota_used),
                                        total = human_size(account.quota_total)
                                    ))))
                                    .child(div().text_xs().text_color(palette.muted).child(text(t!(
                                        "storage.free",
                                        free = human_size(account.quota_total.saturating_sub(account.quota_used))
                                    )))),
                            )
                            .when(account.personal, |row| {
                                row.child(
                                    Button::new("manage-storage")
                                        .small()
                                        .icon(Icon::new(IconName::ExternalLink))
                                        .label(text(t!("storage.manage")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.manage_storage(cx))
                                        })),
                                )
                            }),
                    )
                    .child(
                        Progress::new("account-storage")
                            .value(fraction * 100.)
                            .color(if fraction > 0.9 {
                                palette.danger
                            } else {
                                palette.primary
                            }),
                    ),
            );
            sections.push(section(heading(text(t!("storage.title")), palette), storage).into_any_element());
        }

        let choosing = self.choosing_folders;
        let mut folders = card(palette).child(
            row(
                IconName::FolderOpen,
                text(t!("folders.title")),
                detail(text(t!("folders.detail")), palette.muted),
                palette,
            )
            .child(
                Button::new("choose-folders")
                    .small()
                    .label(text(if choosing {
                        t!("action.done")
                    } else {
                        t!("folders.choose")
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.choosing_folders = !this.choosing_folders;
                        if this.choosing_folders {
                            this.state.update(cx, |s, cx| s.load_top_folders(cx));
                        }
                        cx.notify();
                    })),
            ),
        );
        if choosing {
            folders = folders.child(divider(palette).ml_0());
            folders = match &state.top_folders {
                None => folders.child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .child(Spinner::new().small().color(palette.muted)),
                ),
                Some(list) if list.is_empty() => folders.child(
                    div()
                        .px_4()
                        .py_3()
                        .text_xs()
                        .text_color(palette.muted)
                        .child(text(t!("folders.none"))),
                ),
                Some(list) => folders.child(v_flex().px_4().py_2().children(list.iter().enumerate().map(
                    |(index, folder)| {
                        let id = folder.id.clone();
                        h_flex().py_1p5().child(
                            Checkbox::new(("top-folder", index))
                                .checked(folder.shown)
                                .label(folder.name.clone())
                                .on_click(cx.listener(move |this, shown: &bool, _, cx| {
                                    let shown = *shown;
                                    this.state.update(cx, |s, cx| s.set_folder_shown(&id, shown, cx));
                                })),
                        )
                    },
                ))),
            };
        }
        sections.push(section(heading(text(t!("section.folders")), palette), folders).into_any_element());
        sections
    }

    fn page_notifications(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let settings = self.app.read(cx).settings.clone();
        let toggle = |id: &'static str,
                      icon: IconName,
                      title: SharedString,
                      explanation: SharedString,
                      on: bool,
                      change: fn(&mut crate::settings::Settings, bool)| {
            row(icon, title, detail(explanation, palette.muted), palette).child(Switch::new(id).checked(on).on_click(
                cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.app.update(cx, |s, cx| s.set_notifications(|n| change(n, on), cx));
                }),
            ))
        };
        let list = card(palette)
            .child(toggle(
                "notify-refused",
                IconName::CircleAlert,
                text(t!("notifications.refused")),
                text(t!("notifications.refused_detail")),
                settings.notify_refused,
                |n, on| n.notify_refused = on,
            ))
            .child(divider(palette))
            .child(toggle(
                "notify-paused",
                IconName::Pause,
                text(t!("notifications.paused")),
                text(t!("notifications.paused_detail")),
                settings.notify_paused,
                |n, on| n.notify_paused = on,
            ))
            .child(divider(palette))
            .child(toggle(
                "notify-sign-in",
                IconName::UserRound,
                text(t!("notifications.sign_in")),
                text(t!("notifications.sign_in_detail")),
                settings.notify_sign_in,
                |n, on| n.notify_sign_in = on,
            ));
        vec![list.into_any_element()]
    }

    fn page_general(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.app.read(cx);
        let appearance = state.settings.appearance;
        let language = state.settings.language;

        let appearance_choice = ButtonGroup::new("appearance")
            .small()
            .children(
                [
                    ("appearance-system", t!("theme.system"), Appearance::System),
                    ("appearance-light", t!("theme.light"), Appearance::Light),
                    ("appearance-dark", t!("theme.dark"), Appearance::Dark),
                ]
                .map(|(id, label, choice)| {
                    Button::new(id)
                        .label(text(label))
                        .when(appearance == choice, |b| b.primary())
                }),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, window, cx| {
                let choice = match clicks.first() {
                    Some(0) => Appearance::System,
                    Some(1) => Appearance::Light,
                    Some(2) => Appearance::Dark,
                    _ => return,
                };
                this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                crate::apply_appearance(choice, Some(window), cx);
            }));

        let language_choice = ButtonGroup::new("language")
            .small()
            .children(
                [
                    ("language-auto", text(t!("language.auto")), Language::Auto),
                    ("language-en", "English".into(), Language::En),
                    ("language-fr", "Français".into(), Language::Fr),
                ]
                .map(|(id, label, choice)| Button::new(id).label(label).when(language == choice, |b| b.primary())),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                let choice = match clicks.first() {
                    Some(0) => Language::Auto,
                    Some(1) => Language::En,
                    Some(2) => Language::Fr,
                    _ => return,
                };
                this.app.update(cx, |s, cx| s.set_language(choice, cx));
            }));

        let list = card(palette)
            .child(
                row(IconName::Power, text(t!("settings.launch_at_login")), None, palette).child(
                    Switch::new("launch-at-login")
                        .checked(state.launch_at_login)
                        .on_click(cx.listener(|this, wanted: &bool, _, cx| {
                            let wanted = *wanted;
                            this.app.update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                        })),
                ),
            )
            .child(divider(palette))
            .child(row(IconName::SunMoon, text(t!("settings.theme")), None, palette).child(appearance_choice))
            .child(divider(palette))
            .child(row(IconName::Languages, text(t!("settings.language")), None, palette).child(language_choice));
        vec![list.into_any_element()]
    }

    fn page_about(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.app.read(cx);
        let busy = state.busy;
        let mut sections: Vec<AnyElement> = Vec::new();

        let about =
            card(palette)
                .child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .gap_3()
                        .child(logo(30.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("BetterDrive"))
                                .child(div().text_xs().text_color(palette.muted).child(text(
                                    match &state.new_version {
                                        Some(new) => t!("about.version_new", version = state.version, new = new),
                                        None => t!("about.version", version = state.version),
                                    },
                                )))
                                .when_some(state.update_note.clone(), |column, note| {
                                    column.child(
                                        div()
                                            .text_xs()
                                            .text_color(if note.failed { palette.danger } else { palette.primary })
                                            .child(note.text),
                                    )
                                }),
                        )
                        .when(state.updates_available || state.manual_updates, |row| {
                            row.child(
                                Button::new("check-updates")
                                    .small()
                                    .label(text(t!("about.check_updates")))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.check_updates(cx))),
                                    ),
                            )
                        }),
                )
                .child(divider(palette))
                .child(
                    row(
                        IconName::Github,
                        text(t!("about.source")),
                        detail(text(t!("about.license")), palette.muted),
                        palette,
                    )
                    .child(Button::new("report").small().label(text(t!("about.report"))).on_click(
                        cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.open_url(ISSUES_URL, cx))),
                    ))
                    .child(
                        Button::new("source")
                            .small()
                            .icon(Icon::new(IconName::ExternalLink))
                            .label("GitHub")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.open_url(SOURCE_URL, cx))),
                            ),
                    ),
                );
        sections.push(about.into_any_element());

        // The official app, when it is on this computer.
        if let Some(found) = &state.onedrive {
            let stopped = state.onedrive_stopped;
            let active = found.running || found.autostart;
            let onedrive = card(palette).child(
                row(
                    IconName::Replace,
                    text(t!("onedrive.title")),
                    if stopped && !active {
                        state_detail(text(t!("onedrive.stopped")), palette.muted.opacity(0.6), palette)
                    } else if active {
                        state_detail(text(t!("onedrive.active")), palette.warning, palette)
                    } else {
                        state_detail(text(t!("onedrive.idle")), palette.muted.opacity(0.6), palette)
                    },
                    palette,
                )
                .when(stopped, |row| {
                    row.child(
                        Button::new("restore-onedrive")
                            .small()
                            .label(text(t!("onedrive.restore")))
                            .disabled(busy)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.restore_onedrive(cx))),
                            ),
                    )
                })
                .when(active && !stopped, |row| {
                    row.child(
                        Button::new("stop-onedrive")
                            .small()
                            .label(text(t!("onedrive.stop")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.stop_onedrive(cx)))),
                    )
                }),
            );
            sections.push(section(heading(text(t!("onedrive.heading")), palette), onedrive).into_any_element());
        }

        if !state.data_path.is_empty() {
            sections.push(
                div()
                    .px_1()
                    .text_xs()
                    .text_color(palette.muted)
                    .child(text(t!("about.data", path = state.data_path)))
                    .into_any_element(),
            );
        }
        sections
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.follow(window, cx);
        let language = self.app.read(cx).settings.language;
        if language != self.placeholder_language {
            self.placeholder_language = language;
            self.write_folder.update(cx, |input, cx| {
                input.set_placeholder(text(t!("writes.placeholder")), window, cx)
            });
            self.exclusion.update(cx, |input, cx| {
                input.set_placeholder(text(t!("exclude.placeholder")), window, cx)
            });
        }

        let palette = Palette::new(cx.theme());
        let foreground = cx.theme().foreground;
        let needs_setup = self.state.read(cx).needs_setup();

        let content = if needs_setup {
            // The other accounts stay within reach while one is being set up.
            match self.account_switcher(palette, cx) {
                Some(switcher) => h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(208.))
                            .flex_none()
                            .h_full()
                            .p_3()
                            .bg(palette.side)
                            .border_r_1()
                            .border_color(palette.line)
                            .child(switcher.border_b_0()),
                    )
                    .child(self.render_setup(palette, cx))
                    .into_any_element(),
                None => self.render_setup(palette, cx),
            }
        } else {
            let (title, sections) = match self.page {
                Page::Sync => (t!("page.sync"), self.page_sync(palette, cx)),
                Page::Activity => (t!("page.activity"), self.page_activity(palette, cx)),
                Page::Account => (t!("page.account"), self.page_account(palette, cx)),
                Page::Notifications => (t!("page.notifications"), self.page_notifications(palette, cx)),
                Page::General => (t!("page.general"), self.page_general(palette, cx)),
                Page::About => (t!("page.about"), self.page_about(palette, cx)),
            };
            // The status is on the first page; elsewhere it shows only while something happens.
            let state = self.state.read(cx);
            let show_status = self.page != Page::Sync && (state.busy || state.status.failed);
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.render_sidebar(palette, cx))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .px_6()
                        .pt_4()
                        .pb_6()
                        .gap_5()
                        .overflow_y_scrollbar()
                        .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(text(title)))
                        .when(show_status, |page| page.child(self.status_line(palette, cx).px_1()))
                        .children(sections),
                )
                .into_any_element()
        };

        v_flex()
            .size_full()
            .bg(palette.page)
            .text_color(foreground)
            .child(
                TitleBar::new()
                    .bg(palette.page)
                    .border_color(gpui_kit::transparent_black())
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.muted)
                            .child("BetterDrive"),
                    ),
            )
            .child(content)
    }
}
