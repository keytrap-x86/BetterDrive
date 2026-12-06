//! The window: it shows the state and triggers its actions, nothing else.

use gpui_kit::component::{
    alert::Alert,
    button::{Button, ButtonVariants as _},
    group_box::{GroupBox, GroupBoxVariants as _},
    h_flex,
    input::{Input, InputState},
    scroll::ScrollableElement as _,
    switch::Switch,
    tag::Tag,
    v_flex, ActiveTheme, Disableable as _, Sizable as _,
};
use gpui_kit::{
    div, linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, rgb, svg, AppContext as _, Context, Entity,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _, Window,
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

impl MainView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let write_folder = cx.new(|cx| {
            InputState::new(window, cx).placeholder(text(t!("writes.placeholder"))).default_value("BetterDrive-Test")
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
        Self { state, write_folder, placeholder_language: settings.language }
    }

    /// The BetterDrive cloud on its gradient.
    fn logo(&self) -> impl IntoElement {
        div()
            .size(px(44.))
            .flex_none()
            .rounded(px(11.))
            .bg(linear_gradient(160., linear_color_stop(rgb(0xFF8FD8), 0.), linear_color_stop(rgb(0x4B2BD6), 1.)))
            .flex()
            .items_center()
            .justify_center()
            .child(svg().path("bd/cloud.svg").w(px(34.)).h(px(23.)).text_color(gpui_kit::white()))
    }

    fn card(title: SharedString) -> GroupBox {
        GroupBox::new().outline().title(title)
    }

    /// One button of a row of exclusive choices.
    fn choice(id: &'static str, label: SharedString, selected: bool) -> Button {
        Button::new(id).label(label).small().when(selected, |button| button.primary())
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let language = self.state.read(cx).settings.language;
        if language != self.placeholder_language {
            self.placeholder_language = language;
            self.write_folder
                .update(cx, |input, cx| input.set_placeholder(text(t!("writes.placeholder")), window, cx));
        }

        let state = self.state.read(cx);
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let busy = state.busy;
        let signed_in = state.signed_in;
        let folder_enabled = state.folder_enabled;
        let write_scope = state.write_scope.clone();
        let appearance = state.settings.appearance;
        let entity = self.state.clone();

        let header = h_flex()
            .gap_3()
            .child(self.logo())
            .child(div().flex_1().text_xl().font_weight(FontWeight::SEMIBOLD).child("BetterDrive"))
            .child(if signed_in {
                Tag::success().child(text(t!("header.connected")))
            } else {
                Tag::secondary().child(text(t!("header.not_connected")))
            });

        let status = if state.status.failed {
            Alert::error("status", state.status.text.clone()).into_any_element()
        } else {
            Alert::info("status", state.status.text.clone()).into_any_element()
        };

        let account = Self::card(text(t!("account.title")))
            .child(
                h_flex().gap_3().child(div().flex_1()).child(
                    Button::new("sign-in")
                        .label(text(if signed_in { t!("account.sign_in_again") } else { t!("account.sign_in") }))
                        .when(!signed_in, |b| b.primary())
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.sign_in(cx)))),
                ),
            )
            .when_some(state.login_code.clone(), |card, code| {
                card.child(
                    v_flex()
                        .mt_3()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .text_3xl()
                                .font_weight(FontWeight::BOLD)
                                .font_family(theme.mono_font_family.clone())
                                .child(code),
                        )
                        .child(div().text_xs().text_color(muted).child(text(t!("account.code_hint")))),
                )
            });

        let folder = Self::card(text(t!("folder.title", app = state.file_manager))).child(
            h_flex()
                .gap_3()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(h_flex().gap_2().child(div().text_sm().child(text(t!("folder.name")))).child(
                            match folder_enabled {
                                Some(true) => Tag::success().small().child(text(t!("folder.enabled"))),
                                Some(false) => Tag::secondary().small().child(text(t!("folder.disabled"))),
                                None => Tag::secondary().small().child(text(t!("folder.unknown"))),
                            },
                        ))
                        .child(div().text_xs().text_color(muted).child(match &state.last_sync {
                            Some(at) => text(t!("folder.poll_last", time = at)),
                            None => text(t!("folder.poll")),
                        })),
                )
                .child(
                    Button::new("refresh")
                        .label(text(t!("folder.refresh")))
                        .disabled(busy || !signed_in)
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh(cx)))),
                )
                .child(if folder_enabled == Some(true) {
                    Button::new("folder-off")
                        .label(text(t!("folder.remove")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(false, cx))))
                } else {
                    Button::new("folder-on")
                        .label(text(t!("folder.enable")))
                        .when(signed_in, |b| b.primary())
                        .disabled(busy || !signed_in)
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(true, cx))))
                }),
        );

        let writes = Self::card(text(t!("writes.title")))
            .child(h_flex().child(match &write_scope {
                Some(path) => Tag::warning().child(text(t!("writes.allowed", path = path))),
                None => Tag::secondary().child(text(t!("writes.read_only"))),
            }))
            .child(
                h_flex()
                    .mt_3()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.write_folder).disabled(busy || !signed_in)))
                    .child(
                        Button::new("allow-writes")
                            .label(text(t!("writes.allow")))
                            .disabled(busy || !signed_in)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let folder = this.write_folder.read(cx).value().to_string();
                                this.state.update(cx, |s, cx| s.allow_writes(&folder, cx));
                            })),
                    )
                    .child(
                        Button::new("forbid-writes")
                            .label(text(t!("writes.make_read_only")))
                            .disabled(busy || !signed_in || write_scope.is_none())
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.forbid_writes(cx)))),
                    ),
            );

        let refusals = (!state.refusals.is_empty()).then(|| {
            GroupBox::new()
                .outline()
                .title(
                    h_flex()
                        .gap_2()
                        .child(div().text_color(theme.danger).child(text(t!("refusals.title", count = state.refusals.len()))))
                        .child(
                            Button::new("clear-refusals")
                                .label(text(t!("refusals.clear")))
                                .xsmall()
                                .ghost()
                                .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.clear_refusals(cx)))),
                        ),
                )
                .child(v_flex().gap_1().children(
                    state.refusals.iter().map(|refusal| div().id(refusal.key.clone()).text_sm().child(refusal.text())),
                ))
        });

        let appearance_row = h_flex()
            .gap_2()
            .child(div().flex_1().text_sm().child(text(t!("settings.theme"))))
            .children([
                ("appearance-system", t!("theme.system"), Appearance::System),
                ("appearance-light", t!("theme.light"), Appearance::Light),
                ("appearance-dark", t!("theme.dark"), Appearance::Dark),
            ]
            .map(|(id, label, choice)| {
                Self::choice(id, text(label), appearance == choice).on_click(cx.listener(move |this, _, window, cx| {
                    this.state.update(cx, |s, cx| s.set_appearance(choice, cx));
                    crate::apply_appearance(choice, Some(window), cx);
                }))
            }));

        let language_row = h_flex()
            .gap_2()
            .child(div().flex_1().text_sm().child(text(t!("settings.language"))))
            .children([
                ("language-auto", text(t!("language.auto")), Language::Auto),
                ("language-en", "English".into(), Language::En),
                ("language-fr", "Français".into(), Language::Fr),
            ]
            .map(|(id, label, choice)| {
                Self::choice(id, label, language == choice)
                    .on_click(cx.listener(move |this, _, _, cx| this.state.update(cx, |s, cx| s.set_language(choice, cx))))
            }));

        let settings = Self::card(text(t!("settings.title"))).child(
            v_flex()
                .gap_3()
                .child(
                    Switch::new("launch-at-login")
                        .label(text(t!("settings.launch_at_login")))
                        .checked(state.launch_at_login)
                        .on_click(cx.listener(|this, wanted: &bool, _, cx| {
                            let wanted = *wanted;
                            this.state.update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                        })),
                )
                .child(appearance_row)
                .child(language_row),
        );

        let about = v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_xs().text_color(muted).child(text(t!("about.version", version = state.version))))
                    .child(
                        Button::new("check-updates")
                            .label(text(t!("about.check_updates")))
                            .xsmall()
                            .disabled(!state.updates_available)
                            .on_click(move |_, _, cx| entity.update(cx, |s, cx| s.check_updates(cx))),
                    )
                    .when(!state.updates_available, |row| {
                        row.child(div().text_xs().text_color(muted).child(text(t!("about.updates_disabled"))))
                    }),
            )
            .when(!state.data_path.is_empty(), |column| {
                column.child(div().text_xs().text_color(muted).child(text(t!("about.data", path = state.data_path))))
            });

        div().size_full().bg(theme.background).text_color(theme.foreground).child(
            v_flex()
                .size_full()
                .p_6()
                .gap_4()
                .overflow_y_scrollbar()
                .child(header)
                .child(status)
                .child(account)
                .child(folder)
                .child(writes)
                .children(refusals)
                .child(settings)
                .child(about),
        )
    }
}
