//! Shared status bar, login prompt box, and snackbar overlays on [`MainView`].

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, progress::Progress, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, rgb, AnyElement, Context, Div, Entity,
    FontWeight, IntoElement, ParentElement as _, Styled as _, Window,
};
use rust_i18n::t;

use crate::state::{AppState, Status};
use crate::theme::Tokens;
use crate::ui::{btn_ghost, btn_icon, btn_secondary};

use super::components::text;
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
                                            && (task.account.is_empty() || task.account == state.auth.data_path.as_ref())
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

    pub(super) fn login_box(&self, prompt: LoginPrompt, tokens: Tokens, cx: &mut Context<Self>) -> Div {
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
                            cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.copy_login_code(cx))),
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
        buttons = buttons
            .child(
                btn_secondary("login-open-page")
                    .icon(Icon::new(IconName::ExternalLink))
                    .label(text(t!("account.open_page")))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_login_page(cx))),
                    ),
            )
            .child(
                btn_ghost("login-cancel", tokens, cx)
                    .label(text(t!("action.cancel")))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.cancel_sign_in(cx))),
                    ),
            );
        panel.child(buttons)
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
                        .bg(if tokens.dark { rgb(0x211F33).into() } else { tokens.surface })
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
                            btn_icon("dismiss-notice", IconName::Close)
                                .size(px(24.))
                                .rounded(px(6.))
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
        let content = self.login_box(prompt, tokens, cx);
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
