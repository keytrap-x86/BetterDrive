//! Transfer rules (exclusions and bandwidth limits) and Account & connection accordions.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, input::{Input, InputState}, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, Div, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};
use rust_i18n::t;

use crate::theme::Tokens;
use crate::ui::{
    actions, animated_switch, btn_danger, btn_icon, btn_secondary, card, detail, divider, row,
    state_detail, tinted_row, ButtonCursorExt as _,
};

use super::components::{animated_disclosure, text, typed_limit};
use super::sync::SyncSnap;
use super::MainView;

impl MainView {
    pub(super) fn sync_transfer_rules_section(
        &mut self,
        snap: &SyncSnap,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let prefs = &snap.prefs;
        // Progressive-disclosure Accordion 2: Transfer rules (exclusions + bandwidth limits).
        let open_rules = self.sync_ui.open_rules;
        let exclude_summary = match prefs.exclude.len() {
            0 => text(t!("exclude.summary_none")),
            1 => text(t!("exclude.summary_one")),
            count => text(t!("exclude.summary_many", count = count)),
        };
        let limits_summary: SharedString = {
            let mut parts = Vec::new();
            if prefs.download_limit_kbps > 0 {
                parts.push(
                    t!(
                        "limits.summary_down",
                        limit = crate::state::group_thousands(prefs.download_limit_kbps)
                    )
                    .into_owned(),
                );
            }
            if prefs.upload_limit_kbps > 0 {
                parts.push(
                    t!(
                        "limits.summary_up",
                        limit = crate::state::group_thousands(prefs.upload_limit_kbps)
                    )
                    .into_owned(),
                );
            }
            if parts.is_empty() {
                text(t!("limits.unlimited"))
            } else {
                parts.join(" · ").into()
            }
        };
        let rules_summary: SharedString = format!("{exclude_summary} · {limits_summary}").into();

        let mut rules_card = card(palette).child(
            h_flex()
                .id("acc-rules")
                .px_4()
                .py_3()
                .gap_3()
                .items_center()
                .cursor_pointer()
                .rounded_t(px(11.))
                .when(!open_rules, |el| el.rounded_b(px(11.)))
                .hover(|s| s.bg(palette.row_hover))
                .child(Icon::new(IconName::SlidersHorizontal).small().flex_none().text_color(palette.icon))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(text(t!("section.transfer_rules"))),
                )
                .child(
                    div()
                        .max_w(px(260.))
                        .text_xs()
                        .text_color(palette.muted)
                        .truncate()
                        .child(rules_summary),
                )
                .child(
                    Icon::new(if open_rules {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .flex_none()
                    .text_color(palette.muted),
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    if this.sync_ui.open_rules {
                        this.commit_limits(window, cx);
                    }
                    this.sync_ui.open_rules = !this.sync_ui.open_rules;
                    cx.notify();
                })),
        );

        // Build transfer rules controls lazily only while the disclosure is visible;
        // once fully collapsed, drop the 3 InputState entities to keep memory minimal.
        let rules_sample = gpui_kit::base::Presence::new("panel-rules", open_rules)
            .transition(crate::motion::spatial(crate::motion::DURATION_NORMAL))
            .sample(window, cx);

        if rules_sample.should_render() {
            let rules_panel = self.sync_rules_panel(snap, limits_summary, palette, window, cx);
            let child = div().opacity(rules_sample.progress).child(rules_panel).into_any_element();
            rules_card = rules_card.child(
                gpui_kit::base::MotionReveal::new(
                    gpui_kit::ElementId::NamedChild(gpui_kit::ElementId::from("panel-rules").into(), "reveal".into()),
                    rules_sample.progress,
                    child,
                )
                .into_any_element(),
            );
        } else {
            self.inputs.exclusion = None;
            self.inputs.download_limit = None;
            self.inputs.upload_limit = None;
        }

        rules_card.into_any_element()
    }

    fn sync_rules_panel(
        &mut self,
        snap: &SyncSnap,
        limits_summary: SharedString,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let prefs = &snap.prefs;
        let mono_font = snap.mono_font.clone();
            let exclusion_input = self.ensure_exclusion(window, cx);
            let download_limit_input = self.ensure_download_limit(window, cx);
            let upload_limit_input = self.ensure_upload_limit(window, cx);
            let can_add_exclusion = exclusion_input
                .read(cx)
                .value()
                .split([',', ';', ' '])
                .any(|p| bd_ffi::prefs::normalize_pattern(p).is_some());
            let chips = h_flex()
                .pl(px(44.))
                .pr_4()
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
                        .bg(palette.surface_subtle)
                        .border_1()
                        .border_color(palette.border)
                        .text_xs()
                        .font_family(mono_font.clone())
                        .child(SharedString::from(pattern.clone()))
                        .child(
                            btn_icon(("remove-exclusion", index), IconName::Close)
                                .size(px(20.))
                                .rounded_full()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.remove_exclusion(&removed, cx))
                                })),
                        )
                }));
            let dl_invalid = self.inputs.download_limit_invalid;
            let ul_invalid = self.inputs.upload_limit_invalid;
            let mut limit_row = |id: &'static str,
                                 title: SharedString,
                                 limit: u64,
                                 input: &Entity<InputState>,
                                 invalid: bool,
                                 download: bool| {
                let field = input.clone();
                let view = cx.entity().clone();
                v_flex()
                    .pl(px(44.))
                    .pr_4()
                    .py_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(div().flex_1().min_w(px(160.)).text_sm().child(title))
                            .when(limit > 0, |row| {
                                row.child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(div().w(px(96.)).child(Input::new(input)))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .child(text(t!("limits.unit"))),
                                        ),
                                )
                            })
                            .child(animated_switch(
                                id,
                                limit > 0,
                                false,
                                palette,
                                window,
                                cx,
                                move |on, _, cx| {
                                    let field = field.clone();
                                    view.update(cx, |this, cx| {
                                        let wanted = if on {
                                            typed_limit(&field.read(cx).value()).unwrap_or(1000)
                                        } else {
                                            0
                                        };
                                        if download {
                                            this.inputs.download_limit_invalid = false;
                                        } else {
                                            this.inputs.upload_limit_invalid = false;
                                        }
                                        this.state.update(cx, |s, cx| {
                                            if download {
                                                s.set_limits(Some(wanted), None, cx)
                                            } else {
                                                s.set_limits(None, Some(wanted), cx)
                                            }
                                        });
                                    });
                                },
                            )),
                    )
                    .when(limit > 0 && invalid, |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(palette.danger)
                                .child(text(t!("limits.invalid"))),
                        )
                    })
            };
            let dl_row = limit_row(
                "limit-download",
                text(t!("limits.download")),
                prefs.download_limit_kbps,
                &download_limit_input,
                dl_invalid,
                true,
            );
            let ul_row = limit_row(
                "limit-upload",
                text(t!("limits.upload")),
                prefs.upload_limit_kbps,
                &upload_limit_input,
                ul_invalid,
                false,
            );
            let rules_panel = v_flex()
                .rounded_b(px(11.))
                .border_t_1()
                .border_color(palette.border_subtle)
                .child(row(
                    IconName::Ban,
                    text(t!("section.excluded")),
                    detail(text(t!("exclude.detail")), palette.muted),
                    palette,
                ))
                .child(
                    h_flex()
                        .pl(px(44.))
                        .pr_4()
                        .pb_3()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&exclusion_input)))
                        .child(
                            btn_secondary("add-exclusion")
                                .disabled_cursor(!can_add_exclusion)
                                .label(text(t!("exclude.add")))
                                .on_click(cx.listener(|this, _, window, cx| this.add_exclusion(window, cx))),
                        ),
                )
                .when(!prefs.exclude.is_empty(), |panel| panel.child(chips))
                .child(divider(palette))
                .child(row(
                    IconName::ArrowDown,
                    text(t!("limits.title")),
                    detail(limits_summary, palette.muted),
                    palette,
                ))
                .child(v_flex().pb_2().child(dl_row).child(ul_row));

        rules_panel
    }

    pub(super) fn sync_account_section(
        &self,
        snap: &SyncSnap,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let account_info = &snap.account_info;
        let busy = snap.busy;
        // Progressive-disclosure Accordion 3: Account & connection (collapsed by default).
        let open_account = self.sync_ui.open_account;
        let confirming_unlink = self.sync_ui.confirming_unlink;
        let account_display_name = if account_info.name.is_empty() {
            text(t!("account.title"))
        } else {
            account_info.name.clone()
        };
        let account_summary: SharedString = if !account_info.email.is_empty() {
            account_info.email.clone()
        } else {
            text(t!("header.connected"))
        };
        let mut account_card = card(palette).child(
            h_flex()
                .id("acc-account")
                .px_4()
                .py_3()
                .gap_3()
                .items_center()
                .cursor_pointer()
                .rounded_t(px(11.))
                .when(!open_account, |el| el.rounded_b(px(11.)))
                .hover(|s| s.bg(palette.row_hover))
                .child(Icon::new(IconName::CircleUser).small().flex_none().text_color(palette.icon))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(text(t!("section.account_connection"))),
                )
                .child(
                    div()
                        .max_w(px(260.))
                        .text_xs()
                        .text_color(palette.muted)
                        .truncate()
                        .child(account_summary),
                )
                .child(
                    Icon::new(if open_account {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .flex_none()
                    .text_color(palette.muted),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sync_ui.open_account = !this.sync_ui.open_account;
                    cx.notify();
                })),
        );
        if let Some(panel) = animated_disclosure("panel-account", open_account, window, cx, |cx| {
            v_flex()
                .rounded_b(px(11.))
                .border_t_1()
                .border_color(palette.border_subtle)
                .child(
                    row(
                        IconName::CircleUser,
                        account_display_name.clone(),
                        if account_info.email.is_empty() {
                            state_detail(text(t!("header.connected")), palette.success, palette)
                        } else {
                            detail(account_info.email.clone(), palette.muted)
                        },
                        palette,
                    )
                    .child(
                        btn_secondary("sign-in-again")
                            .label(text(t!("account.sign_in_again")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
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
                    .when(!confirming_unlink, |row| {
                        row.child(
                            btn_secondary("unlink")
                                .label(text(t!("account.unlink")))
                                .disabled_cursor(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sync_ui.confirming_unlink = true;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(confirming_unlink, |row| {
                        row.child(
                            actions()
                                .child(
                                    btn_secondary("unlink-cancel")
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sync_ui.confirming_unlink = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    btn_danger("unlink-confirm")
                                        .label(text(t!("account.unlink_confirm")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sync_ui.confirming_unlink = false;
                                            this.state.update(cx, |s, cx| s.sign_out(cx));
                                        })),
                                ),
                        )
                    }),
                )
                .into_any_element()
        }) {
            account_card = account_card.child(panel);
        }
        account_card.into_any_element()
    }
}
