//! The window: it shows the state and triggers its actions, nothing else.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonGroup, ButtonVariants as _},
    h_flex,
    input::{Input, InputState},
    scroll::ScrollableElement as _,
    spinner::Spinner,
    switch::Switch,
    v_flex, ActiveTheme, Disableable as _, Icon, Sizable as _, Theme, TitleBar,
};
use gpui_kit::{
    div, linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, rgb, svg, AnyElement,
    AppContext as _, Context, Div, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::i18n::Language;
use crate::settings::Appearance;
use crate::state::AppState;

pub struct MainView {
    state: Entity<AppState>,
    write_folder: Entity<InputState>,
    /// Language the placeholder was last written in.
    placeholder_language: Language,
}

fn text(value: std::borrow::Cow<'_, str>) -> SharedString {
    value.into_owned().into()
}

/// The colours the window derives from the theme.
#[derive(Clone, Copy)]
struct Palette {
    page: Hsla,
    card: Hsla,
    line: Hsla,
    tile: Hsla,
    muted: Hsla,
    primary: Hsla,
    danger: Hsla,
    success: Hsla,
}

impl Palette {
    fn new(theme: &Theme) -> Self {
        let dark = theme.is_dark();
        Self {
            page: if dark { theme.background } else { theme.muted },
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
        }
    }
}

/// The BetterDrive cloud on its gradient.
fn logo(side: f32) -> impl IntoElement {
    div()
        .size(px(side))
        .flex_none()
        .rounded(px(side * 0.25))
        .bg(linear_gradient(
            160.,
            linear_color_stop(rgb(0xFF8FD8), 0.),
            linear_color_stop(rgb(0x4B2BD6), 1.),
        ))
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

/// One line of a card: an icon, a title, a detail and a control.
fn row(icon: IconName, title: SharedString, detail: Option<AnyElement>, palette: Palette) -> Div {
    tinted_row(icon, palette.primary, title, detail, palette)
}

/// A row whose icon takes another colour than the accent.
fn tinted_row(
    icon: IconName,
    tint: Hsla,
    title: SharedString,
    detail: Option<AnyElement>,
    palette: Palette,
) -> Div {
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
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .children(detail),
        )
}

fn detail(value: impl Into<SharedString>, color: Hsla) -> Option<AnyElement> {
    Some(
        div()
            .text_xs()
            .text_color(color)
            .child(value.into())
            .into_any_element(),
    )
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

impl MainView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let write_folder = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(text(t!("writes.placeholder")))
                .default_value("BetterDrive-Test")
        });
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
        // Follow the system when it switches between light and dark.
        cx.observe_window_appearance(window, |this, window, cx| {
            let appearance = this.state.read(cx).settings.appearance;
            crate::apply_appearance(appearance, Some(window), cx);
        })
        .detach();
        let settings = state.read(cx).settings.clone();
        crate::apply_appearance(settings.appearance, Some(window), cx);
        Self {
            state,
            write_folder,
            placeholder_language: settings.language,
        }
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let language = self.state.read(cx).settings.language;
        if language != self.placeholder_language {
            self.placeholder_language = language;
            self.write_folder.update(cx, |input, cx| {
                input.set_placeholder(text(t!("writes.placeholder")), window, cx)
            });
        }

        let state = self.state.read(cx);
        let theme = cx.theme();
        let palette = Palette::new(theme);
        let busy = state.busy;
        let signed_in = state.signed_in;
        let folder_enabled = state.folder_enabled;
        let write_scope = state.write_scope.clone();
        let appearance = state.settings.appearance;
        let entity = self.state.clone();

        // What is going on, and the one thing to do next.
        let hero = v_flex()
            .rounded(px(14.))
            .border_1()
            .border_color(palette.primary.opacity(0.28))
            .bg(linear_gradient(
                135.,
                linear_color_stop(
                    palette
                        .primary
                        .opacity(if theme.is_dark() { 0.22 } else { 0.13 }),
                    0.,
                ),
                linear_color_stop(palette.primary.opacity(0.03), 1.),
            ))
            .p_4()
            .gap_4()
            .child(
                h_flex()
                    .gap_4()
                    .child(logo(52.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().size(px(9.)).flex_none().rounded_full().bg(
                                        if signed_in {
                                            palette.success
                                        } else {
                                            palette.muted.opacity(0.6)
                                        },
                                    ))
                                    .child(
                                        div().text_lg().font_weight(FontWeight::SEMIBOLD).child(
                                            text(if signed_in {
                                                t!("hero.connected")
                                            } else {
                                                t!("hero.not_connected")
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_start()
                                    .text_sm()
                                    .text_color(if state.status.failed {
                                        palette.danger
                                    } else {
                                        palette.muted
                                    })
                                    .when(busy, |line| {
                                        line.child(Spinner::new().small().color(palette.muted))
                                    })
                                    .when(state.status.failed, |line| {
                                        line.child(
                                            Icon::new(IconName::CircleAlert).small().mt_0p5(),
                                        )
                                    })
                                    // The idle status only repeats the title above.
                                    .children(
                                        match (&state.last_sync, state.is_idle()) {
                                            (Some(at), true) => {
                                                Some(text(t!("menu.up_to_date", time = at)))
                                            }
                                            (None, true) => None,
                                            _ => Some(state.status.text.clone()),
                                        }
                                        .map(|line| div().flex_1().min_w_0().child(line)),
                                    ),
                            ),
                    )
                    .child(if signed_in {
                        Button::new("refresh")
                            .icon(Icon::new(IconName::RefreshCw))
                            .label(text(t!("folder.refresh")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.refresh(cx))
                            }))
                    } else {
                        Button::new("hero-sign-in")
                            .primary()
                            .label(text(t!("account.sign_in")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.sign_in(cx))
                            }))
                    }),
            )
            .when_some(state.login_code.clone(), |hero, code| {
                hero.child(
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
                        ),
                )
            });

        let onedrive = card(palette)
            .child(
                row(
                    IconName::UserRound,
                    text(t!("account.title")),
                    if signed_in {
                        state_detail(text(t!("header.connected")), palette.success, palette)
                    } else {
                        state_detail(
                            text(t!("header.not_connected")),
                            palette.muted.opacity(0.6),
                            palette,
                        )
                    },
                    palette,
                )
                .when(signed_in, |row| {
                    row.child(
                        Button::new("sign-in")
                            .small()
                            .label(text(t!("account.sign_in_again")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.sign_in(cx))
                            })),
                    )
                }),
            )
            .child(divider(palette))
            .child(
                row(
                    IconName::Folder,
                    text(t!("folder.title", app = state.file_manager)),
                    match folder_enabled {
                        Some(true) => {
                            state_detail(text(t!("folder.enabled")), palette.success, palette)
                        }
                        Some(false) => state_detail(
                            text(t!("folder.disabled")),
                            palette.muted.opacity(0.6),
                            palette,
                        ),
                        None => state_detail(
                            text(t!("folder.unknown")),
                            palette.muted.opacity(0.6),
                            palette,
                        ),
                    },
                    palette,
                )
                .child(if folder_enabled == Some(true) {
                    Button::new("folder-off")
                        .small()
                        .label(text(t!("folder.remove")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.set_folder(false, cx))
                        }))
                } else {
                    Button::new("folder-on")
                        .small()
                        .label(text(t!("folder.enable")))
                        .when(signed_in, |b| b.primary())
                        .disabled(busy || !signed_in)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.set_folder(true, cx))
                        }))
                }),
            )
            .child(divider(palette))
            .child(row(
                IconName::Timer,
                text(t!("sync.title")),
                detail(
                    match &state.last_sync {
                        Some(at) => text(t!("sync.every_last", time = at)),
                        None => text(t!("sync.every")),
                    },
                    palette.muted,
                ),
                palette,
            ));

        let writes = card(palette)
            .child(
                tinted_row(
                    if write_scope.is_some() {
                        IconName::LockOpen
                    } else {
                        IconName::Lock
                    },
                    if write_scope.is_some() {
                        theme.warning
                    } else {
                        palette.primary
                    },
                    match &write_scope {
                        Some(path) => text(t!("writes.allowed", path = path)),
                        None => text(t!("writes.read_only")),
                    },
                    None,
                    palette,
                )
                .when(write_scope.is_some(), |row| {
                    row.child(
                        Button::new("forbid-writes")
                            .small()
                            .label(text(t!("writes.make_read_only")))
                            .disabled(busy || !signed_in)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.forbid_writes(cx))
                            })),
                    )
                }),
            )
            .child(divider(palette).ml_0())
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.write_folder).disabled(busy || !signed_in)),
                    )
                    .child(
                        Button::new("allow-writes")
                            .label(text(t!("writes.allow")))
                            .disabled(busy || !signed_in)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let folder = this.write_folder.read(cx).value().to_string();
                                this.state.update(cx, |s, cx| s.allow_writes(&folder, cx));
                            })),
                    ),
            );

        let refusals = (!state.refusals.is_empty()).then(|| {
            section(
                heading(
                    text(t!("refusals.title", count = state.refusals.len())),
                    palette,
                )
                .text_color(palette.danger)
                .child(div().flex_1())
                .child(
                    Button::new("clear-refusals")
                        .label(text(t!("refusals.clear")))
                        .xsmall()
                        .ghost()
                        .font_weight(FontWeight::NORMAL)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.clear_refusals(cx))
                        })),
                ),
                card(palette)
                    .border_color(palette.danger.opacity(0.35))
                    .py_1()
                    .children(state.refusals.iter().map(|refusal| {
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
                this.state.update(cx, |s, cx| s.set_appearance(choice, cx));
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
                .map(|(id, label, choice)| {
                    Button::new(id)
                        .label(label)
                        .when(language == choice, |b| b.primary())
                }),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                let choice = match clicks.first() {
                    Some(0) => Language::Auto,
                    Some(1) => Language::En,
                    Some(2) => Language::Fr,
                    _ => return,
                };
                this.state.update(cx, |s, cx| s.set_language(choice, cx));
            }));

        let settings = card(palette)
            .child(
                row(
                    IconName::Power,
                    text(t!("settings.launch_at_login")),
                    None,
                    palette,
                )
                .child(
                    Switch::new("launch-at-login")
                        .checked(state.launch_at_login)
                        .on_click(cx.listener(|this, wanted: &bool, _, cx| {
                            let wanted = *wanted;
                            this.state
                                .update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                        })),
                ),
            )
            .child(divider(palette))
            .child(
                row(IconName::SunMoon, text(t!("settings.theme")), None, palette)
                    .child(appearance_choice),
            )
            .child(divider(palette))
            .child(
                row(
                    IconName::Languages,
                    text(t!("settings.language")),
                    None,
                    palette,
                )
                .child(language_choice),
            );

        let about = card(palette).child(
            row(
                IconName::Info,
                text(t!("about.version", version = state.version)),
                if state.updates_available {
                    None
                } else {
                    detail(text(t!("about.updates_disabled")), palette.muted)
                },
                palette,
            )
            .child(
                Button::new("check-updates")
                    .small()
                    .label(text(t!("about.check_updates")))
                    .disabled(!state.updates_available)
                    .on_click(move |_, _, cx| entity.update(cx, |s, cx| s.check_updates(cx))),
            ),
        );

        let data = (!state.data_path.is_empty()).then(|| {
            div()
                .px_1()
                .text_xs()
                .text_color(palette.muted)
                .child(text(t!("about.data", path = state.data_path)))
        });

        v_flex()
            .size_full()
            .bg(palette.page)
            .text_color(theme.foreground)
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
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .px_5()
                    .pb_5()
                    .pt_1()
                    .gap_5()
                    .overflow_y_scrollbar()
                    .child(hero)
                    .child(section(
                        heading(text(t!("section.onedrive")), palette),
                        onedrive,
                    ))
                    .child(section(heading(text(t!("writes.title")), palette), writes))
                    .children(refusals)
                    .child(section(
                        heading(text(t!("settings.title")), palette),
                        settings,
                    ))
                    .child(section(heading(text(t!("section.about")), palette), about))
                    .children(data),
            )
    }
}
