//! Shared status bar, login prompt box, and snackbar overlays on [`MainView`].

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, progress::Progress, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, rgb, AnyElement, Context, Div, Entity, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _,
    Styled as _, Window,
};
use rust_i18n::t;

use crate::state::{AppState, Status};
use crate::theme::Tokens;
use crate::ui::{btn_ghost, btn_icon, btn_icon_compact, btn_primary, btn_secondary, divider};

use super::components::{service_hero_badge, text};
use super::{LoginPrompt, MainView};

impl MainView {
    pub(super) fn status_line(&self, tokens: Tokens, cx: &Context<Self>) -> Div {
        self.status_line_for(&self.state, tokens, cx)
    }

    pub(super) fn status_line_for(&self, source: &Entity<AppState>, tokens: Tokens, cx: &Context<Self>) -> Div {
        let state = source.read(cx);
        let overview = state.busy.then(|| state.sync_overview()).flatten();
        v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_1p5()
                    .items_start()
                    .text_sm()
                    .text_color(if state.status.failed {
                        tokens.danger
                    } else {
                        tokens.muted
                    })
                    .when(state.status.failed, |line| {
                        line.child(
                            div()
                                .h(px(20.))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::CircleAlert).small()),
                        )
                    })
                    // The idle status only repeats the title above it.
                    .children(
                        match (&state.sync.last_sync, state.is_idle()) {
                            _ if state.transfers.prefs.paused && !state.busy && !state.status.failed => {
                                Some(text(t!("sync.paused_detail")))
                            }
                            // Which files, not how many (scoped to the currently viewed account).
                            (_, true)
                                if state.sync.activity.running.iter().any(|task| {
                                    !task.what.is_empty()
                                        && (task.account.is_empty() || task.account == state.auth.data_path.as_ref())
                                }) =>
                            {
                                let named: Vec<&str> = state
                                    .sync
                                    .activity
                                    .running
                                    .iter()
                                    .filter(|task| {
                                        !task.what.is_empty()
                                            && (task.account.is_empty()
                                                || task.account == state.auth.data_path.as_ref())
                                    })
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
                    ),
            )
            .when(state.busy, |col| {
                let bar = match overview.and_then(|o| o.percent) {
                    Some(pct) => Progress::new("status-line-progress")
                        .xsmall()
                        .value(pct)
                        .color(tokens.primary),
                    None => Progress::new("status-line-progress")
                        .xsmall()
                        .loading(true)
                        .color(tokens.primary),
                };
                col.child(bar)
            })
    }

    pub(super) fn login_box_for(
        &self,
        source: &Entity<AppState>,
        prompt: LoginPrompt,
        tokens: Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut panel = v_flex()
            .py_3()
            .px_4()
            .gap_2()
            .items_center()
            .rounded(px(10.))
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.surface_subtle);
        let mut buttons = h_flex().gap_2().pt_1();
        match prompt {
            LoginPrompt::DeviceCode(code) => {
                let copy_target = source.clone();
                panel = panel
                    .child(
                        div()
                            .text_3xl()
                            .font_weight(FontWeight::BOLD)
                            .font_family(Tokens::mono_font())
                            .child(code),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted)
                            .child(text(t!("account.code_hint"))),
                    );
                buttons = buttons.child(
                    btn_secondary("login-copy-code")
                        .icon(Icon::new(IconName::Copy))
                        .label(text(t!("account.copy_code")))
                        .on_click(
                            cx.listener(move |_, _, _, cx| copy_target.update(cx, |s, cx| s.copy_login_code(cx))),
                        ),
                );
            }
            LoginPrompt::Browser => {
                panel = panel.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted)
                        .child(text(t!("account.browser_hint"))),
                );
            }
        }
        let open_target = source.clone();
        let cancel_target = source.clone();
        buttons = buttons
            .child(
                btn_secondary("login-open-page")
                    .icon(Icon::new(IconName::ExternalLink))
                    .label(text(t!("account.open_page")))
                    .on_click(cx.listener(move |_, _, _, cx| open_target.update(cx, |s, cx| s.open_login_page(cx)))),
            )
            .child(
                btn_ghost("login-cancel", tokens, cx)
                    .label(text(t!("action.cancel")))
                    .on_click(cx.listener(move |_, _, _, cx| cancel_target.update(cx, |s, cx| s.cancel_sign_in(cx)))),
            );
        panel.child(buttons)
    }

    /// Modal confirmation prompt displayed before an `odopen://` SharePoint link
    /// can escalate OAuth scopes (`Files.ReadWrite.All`, `Sites.ReadWrite.All`) or
    /// add a SharePoint library.
    pub(super) fn render_pending_link_dialog(&self, tokens: Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.accounts.read(cx).pending_link().cloned()?;
        let site_label = if pending.link.site.is_empty() {
            "—".to_owned()
        } else {
            pending.link.site.clone()
        };
        let library_label = if pending.link.library.is_empty() {
            "—".to_owned()
        } else {
            pending.link.library.clone()
        };
        let detail_row = |label: SharedString, value: String, mono: bool| {
            h_flex()
                .w_full()
                .justify_between()
                .items_start()
                .gap_3()
                .child(div().flex_none().text_xs().text_color(tokens.muted).child(label))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tokens.fg)
                        .when(mono, |el| el.font_family(Tokens::mono_font()))
                        .child(value),
                )
        };

        let backdrop = if tokens.dark {
            Hsla::from(rgb(0x06050B)).opacity(0.72)
        } else {
            Hsla::from(rgb(0x16142A)).opacity(0.42)
        };

        Some(
            div()
                .id("pending-link-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_5()
                .bg(backdrop)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.accounts
                        .update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                }))
                .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.accounts
                            .update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                    }
                }))
                .child(
                    v_flex()
                        .id("pending-link-dialog")
                        .w_full()
                        .max_w(px(460.))
                        .p_5()
                        .gap_4()
                        .rounded(px(14.))
                        .bg(tokens.surface)
                        .border_1()
                        .border_color(if tokens.dark {
                            tokens.border_strong
                        } else {
                            tokens.border
                        })
                        .shadow_lg()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .items_start()
                                .justify_between()
                                .gap_3()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .items_center()
                                        .gap_3()
                                        .child(service_hero_badge(true, 36., tokens))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_base()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(tokens.fg)
                                                        .child(text(t!("library.confirm_title"))),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(tokens.muted)
                                                        .child(text(t!("library.confirm_detail"))),
                                                ),
                                        ),
                                )
                                .child(
                                    btn_icon("pending-link-close", IconName::Close, text(t!("action.dismiss")))
                                        .size(px(26.))
                                        .rounded(px(6.))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts
                                                .update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                                        })),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .p_3()
                                .gap_2()
                                .rounded(px(10.))
                                .bg(tokens.surface_subtle)
                                .border_1()
                                .border_color(tokens.border_subtle)
                                .child(detail_row(
                                    text(t!("library.confirm_host")),
                                    pending.link.host.clone(),
                                    true,
                                ))
                                .child(divider(tokens))
                                .child(detail_row(text(t!("library.confirm_site")), site_label, false))
                                .child(divider(tokens))
                                .child(detail_row(text(t!("library.confirm_library")), library_label, false))
                                .child(divider(tokens))
                                .child(detail_row(
                                    text(t!("library.confirm_account")),
                                    pending.account_email.clone(),
                                    false,
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .p_3()
                                .gap_2p5()
                                .items_start()
                                .rounded(px(10.))
                                .bg(tokens.warning.opacity(if tokens.dark { 0.12 } else { 0.10 }))
                                .border_1()
                                .border_color(tokens.warning.opacity(if tokens.dark { 0.34 } else { 0.28 }))
                                .child(
                                    Icon::new(IconName::CircleAlert)
                                        .small()
                                        .flex_none()
                                        .mt(px(1.))
                                        .text_color(tokens.warning),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(tokens.fg)
                                                .child(text(t!("library.confirm_permissions_title"))),
                                        )
                                        .child(div().text_xs().text_color(tokens.muted).child(text(t!(
                                            "library.confirm_permissions_detail",
                                            account = pending.account_email
                                        )))),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap_2()
                                .child(
                                    btn_secondary("pending-link-cancel")
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts
                                                .update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                                        })),
                                )
                                .child(
                                    btn_primary("pending-link-confirm")
                                        .label(text(t!("library.confirm_action")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts
                                                .update(cx, |accounts, cx| accounts.confirm_pending_link(cx));
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Zero-CLS floating bottom-right snackbar / toast (slides up 12px + fades in over 200ms;
    /// snaps cleanly when OS Reduce Motion is enabled).
    pub(super) fn render_snackbar(
        &self,
        id: &'static str,
        active: Option<Status>,
        fallback: Option<Status>,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let present = active.is_some();
        let sample = gpui_kit::base::Presence::new(id, present)
            .transition(crate::motion::spatial(crate::motion::DURATION_REVEAL))
            .sample(window, cx);
        if !sample.should_render() {
            return None;
        }
        let notice = active.or(fallback)?;
        let p = sample.progress;
        let slide_y = if cx.reduce_motion() { 0.0 } else { (1.0 - p) * 12.0 };
        let tint = if notice.failed { tokens.danger } else { tokens.success };
        Some(
            div()
                .absolute()
                .bottom(px(20. - slide_y))
                .right(px(20.))
                .opacity(p)
                .child(
                    h_flex()
                        .max_w(px(440.))
                        .pl_3p5()
                        .pr_2()
                        .py_2p5()
                        .gap_2p5()
                        .items_center()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(if notice.failed {
                            tint.opacity(if tokens.dark { 0.50 } else { 0.35 })
                        } else if tokens.dark {
                            tokens.border_strong
                        } else {
                            tokens.border
                        })
                        .bg(if tokens.dark {
                            rgb(0x211F33).into()
                        } else {
                            tokens.surface
                        })
                        .shadow_lg()
                        .child(
                            Icon::new(if notice.failed {
                                IconName::CircleAlert
                            } else {
                                IconName::CircleCheck
                            })
                            .small()
                            .flex_none()
                            .text_color(tint),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if notice.failed { tint } else { tokens.fg })
                                .child(notice.text),
                        )
                        .child(
                            btn_icon_compact("dismiss-notice", IconName::Close, text(t!("action.dismiss")))
                                .on_click(cx.listener(|this, _, _, cx| this.clear_notices(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_login_box(
        &self,
        id: &'static str,
        active: Option<LoginPrompt>,
        tokens: Tokens,
        padded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.render_login_box_for(&self.state, id, active, tokens, padded, window, cx)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_login_box_for(
        &self,
        source: &Entity<AppState>,
        id: &'static str,
        active: Option<LoginPrompt>,
        tokens: Tokens,
        padded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let present = active.is_some();
        let sample = gpui_kit::base::Presence::new(id, present)
            .transition(crate::motion::spatial(crate::motion::DURATION_REVEAL))
            .sample(window, cx);
        let opacity = gpui_kit::base::transition(
            (id, "fade"),
            if present { 1.0_f32 } else { 0.0_f32 },
            crate::motion::fade(crate::motion::DURATION_FADE),
            window,
            cx,
        );
        if !(sample.should_render() || opacity > 0.001) {
            return None;
        }
        let prompt = active.or_else(|| self.motion.last_login_prompt.clone())?;
        let content = self.login_box_for(source, prompt, tokens, cx);
        let wrapped = if padded {
            div().px_4().pb_4().opacity(opacity).child(content).into_any_element()
        } else {
            div().opacity(opacity).child(content).into_any_element()
        };
        if cx.reduce_motion() {
            Some(wrapped)
        } else {
            Some(
                gpui_kit::base::MotionReveal::new(
                    gpui_kit::ElementId::NamedChild(gpui_kit::ElementId::from(id).into(), "reveal".into()),
                    sample.progress,
                    wrapped,
                )
                .into_any_element(),
            )
        }
    }

    // ---- First-run setup wizard -----------------------------------------
}
