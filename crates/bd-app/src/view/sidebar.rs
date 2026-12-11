//! Sidebar navigation, multi-account switcher, and isolated telemetry footer.

use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::{
    h_flex, progress::Progress, scroll::ScrollableElement as _, v_flex, ActiveTheme, Icon, Sizable as _,
};
use gpui_kit::{
    canvas, div, linear_color_stop, linear_gradient, prelude::FluentBuilder as _, px, rems, Context, Div, Entity,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, WeakEntity, Window,
};
use rust_i18n::t;

use crate::accounts::Accounts;
use crate::telemetry::{format_net_rate, format_net_rate_compact, TelemetrySampler};
use crate::theme::Tokens;
use crate::ui::{btn_icon_compact, count_badge, focus_handle, telemetry_chip, SemanticTone};

use super::components::{paint_series, service_icon, text};
use super::{Layout, MainView, Page};

pub(super) struct TelemetryFooter {
    accounts: Entity<Accounts>,
    telemetry: TelemetrySampler,
    focused_metric: Option<u8>,
}

impl TelemetryFooter {
    pub(super) fn new(accounts: Entity<Accounts>, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut telemetry = TelemetrySampler::new();
        {
            let shown = accounts.read(cx).shown();
            telemetry.seed_watermark(&shown.read(cx).sync.activity.recent);
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let alive = this.update(cx, |this, cx| {
                if crate::is_window_open() {
                    this.sample_now(cx);
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
        Self {
            accounts,
            telemetry,
            focused_metric: None,
        }
    }

    fn sample_now(&mut self, cx: &mut Context<Self>) {
        let shown = self.accounts.read(cx).shown();
        let state = shown.read(cx);
        self.telemetry.sample(&state.sync.activity.recent);
        cx.notify();
    }
}

impl Render for TelemetryFooter {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Tokens::from_theme(cx.theme());
        let layout = Layout::from_window(window);
        let short = layout.short;
        let compact = layout.compact;
        let paused = self.accounts.read(cx).shown().read(cx).transfers.prefs.paused;
        let last_ram = self.telemetry.last_ram();
        let last_cpu = self.telemetry.last_cpu();
        let last_net = self.telemetry.last_net();
        let focused = self.focused_metric;

        let ram_color = tokens.primary;
        let cpu_color = if paused { tokens.warning } else { tokens.orchid };
        let net_color = tokens.apricot;

        let footer = cx.entity().clone();
        let make_toggle = |idx: u8| {
            let footer = footer.clone();
            move |_: &mut Window, cx: &mut gpui_kit::App| {
                footer.update(cx, |this, cx| {
                    this.focused_metric = if this.focused_metric == Some(idx) {
                        None
                    } else {
                        Some(idx)
                    };
                    cx.notify();
                });
            }
        };
        let ram_chip = telemetry_chip(
            "m-ram",
            ram_color,
            format!("{:.0}M", last_ram),
            t!("telemetry.ram").into_owned(),
            focused == Some(0),
            focused.is_some() && focused != Some(0),
            compact,
            tokens,
            window,
            cx,
            make_toggle(0),
        );
        let cpu_chip = telemetry_chip(
            "m-cpu",
            cpu_color,
            format!("{:.1}%", last_cpu),
            t!("telemetry.cpu").into_owned(),
            focused == Some(1),
            focused.is_some() && focused != Some(1),
            compact,
            tokens,
            window,
            cx,
            make_toggle(1),
        );
        let net_label = if compact {
            format_net_rate_compact(last_net)
        } else {
            format_net_rate(last_net)
        };
        let net_chip = telemetry_chip(
            "m-net",
            net_color,
            net_label,
            t!("telemetry.net").into_owned(),
            focused == Some(2),
            focused.is_some() && focused != Some(2),
            compact,
            tokens,
            window,
            cx,
            make_toggle(2),
        );

        if short {
            return v_flex()
                .flex_none()
                .mx(px(-12.))
                .mb(px(-12.))
                .border_t_1()
                .border_color(tokens.border_subtle)
                .child(
                    h_flex()
                        .px(px(if compact { 8. } else { 12. }))
                        .py_2()
                        .items_center()
                        .justify_between()
                        .flex_wrap()
                        .gap_0p5()
                        .child(ram_chip)
                        .child(cpu_chip)
                        .child(net_chip),
                );
        }

        let ram: Vec<f32> = self.telemetry.ram_mb.iter().copied().collect();
        let cpu: Vec<f32> = self.telemetry.cpu_pct.iter().copied().collect();
        let net: Vec<f32> = self.telemetry.net_kbps.iter().copied().collect();
        let base_fill = if tokens.dark { 0.20 } else { 0.14 };

        let ram_min = (ram.iter().copied().fold(f32::INFINITY, f32::min).min(last_ram) - 8.0).max(0.0);
        let ram_max = ram.iter().copied().fold(0.0_f32, f32::max).max(ram_min + 24.0) + 8.0;
        let cpu_peak = cpu.iter().copied().fold(8.0_f32, f32::max).max(8.0);
        let net_peak = net.iter().copied().fold(1024.0_f32, f32::max).max(1024.0);

        let alpha_for = |idx: u8| -> (f32, f32) {
            match focused {
                None => (0.90, base_fill),
                Some(f) if f == idx => (1.0, base_fill * 1.35),
                Some(_) => (0.20, 0.03),
            }
        };
        let (ram_a, ram_f) = alpha_for(0);
        let (cpu_a, cpu_f) = alpha_for(1);
        let (net_a, net_f) = alpha_for(2);

        let chart_canvas = canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                paint_series(window, bounds, &ram, ram_min, ram_max, ram_color.opacity(ram_a), ram_f);
                paint_series(
                    window,
                    bounds,
                    &cpu,
                    0.0,
                    cpu_peak * 1.15,
                    cpu_color.opacity(cpu_a),
                    cpu_f,
                );
                paint_series(
                    window,
                    bounds,
                    &net,
                    0.0,
                    net_peak * 1.15,
                    net_color.opacity(net_a),
                    net_f,
                );
            },
        )
        .size_full();

        let top_fade = div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(30.))
            .bg(linear_gradient(
                180.0,
                linear_color_stop(tokens.sidebar, 0.0),
                linear_color_stop(tokens.sidebar.opacity(0.0), 1.0),
            ));

        v_flex()
            .flex_none()
            .mx(px(-12.))
            .mb(px(-12.))
            .pt_1()
            .gap_0p5()
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(58.))
                    .overflow_hidden()
                    .child(chart_canvas)
                    .child(top_fade),
            )
            .child(
                h_flex()
                    .px(px(if compact { 8. } else { 15. }))
                    .pb_2p5()
                    .pt_0p5()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_0p5()
                    .child(ram_chip)
                    .child(cpu_chip)
                    .child(net_chip),
            )
    }
}

impl MainView {
    // ---- Settings pages -------------------------------------------------

    /// The accounts of this computer, shown at the top of the sidebar on a crisp 9px left grid
    /// with a flush-right `+` trigger and smooth vertical sliding highlight plate.
    pub(super) fn account_switcher(&self, tokens: Tokens, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let (account_list, shown, can_add) = {
            let accounts = self.accounts.read(cx);
            (accounts.list.clone(), accounts.current, accounts.can_add())
        };
        if account_list.is_empty() {
            return None;
        }
        let multiple = account_list.len() > 1;
        // Group SharePoint libraries directly beneath their owning OneDrive account
        // without horizontal indent so every drive icon stays locked to the 9px sidebar grid.
        let mut placed = vec![false; account_list.len()];
        let mut ordered: Vec<(usize, bool)> = Vec::with_capacity(account_list.len());
        for (index, account) in account_list.iter().enumerate() {
            if placed[index] {
                continue;
            }
            let read = account.read(cx);
            if read.auth.library {
                continue;
            }
            placed[index] = true;
            ordered.push((index, false));
            let owner_email = read
                .auth
                .account
                .as_ref()
                .map(|a| a.email.clone())
                .filter(|e| !e.is_empty());
            if let Some(email) = owner_email {
                for (lib_index, candidate) in account_list.iter().enumerate() {
                    if placed[lib_index] {
                        continue;
                    }
                    let cand = candidate.read(cx);
                    if cand.auth.library
                        && cand
                            .auth
                            .account
                            .as_ref()
                            .is_some_and(|a| a.email.eq_ignore_ascii_case(&email))
                    {
                        placed[lib_index] = true;
                        ordered.push((lib_index, true));
                    }
                }
            }
        }
        for (index, was_placed) in placed.into_iter().enumerate() {
            if !was_placed {
                ordered.push((index, false));
            }
        }

        let (base_row_h, progress_extra_h, row_gap) = crate::scale::sidebar_account_heights(window.rem_size().into());
        let hovered_account = self.motion.hovered_account;

        let mut target_y = 0.0_f32;
        let mut target_h = base_row_h;
        let mut cursor_y = 0.0_f32;
        let mut rows_data = Vec::with_capacity(ordered.len());
        for (index, nested_library) in ordered {
            let account_entity = account_list[index].clone();
            let account = account_entity.read(cx);
            let is_library = account.auth.library;
            let who = account
                .auth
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
            let folder = account.sync.folder_name.clone().unwrap_or_default();
            let primary = if folder.is_empty() { who.clone() } else { folder };
            let subtitle: Option<SharedString> = if nested_library {
                Some(text(t!("account.type_library")))
            } else if is_library {
                if primary != who {
                    Some(format!("{} · {who}", t!("account.type_library")).into())
                } else {
                    Some(text(t!("account.type_library")))
                }
            } else {
                (primary != who).then_some(who)
            };
            let status_dot = if !account.sync.refusals.is_empty() || account.status.failed {
                Some(tokens.danger)
            } else if account.transfers.prefs.paused {
                Some(tokens.warning)
            } else if account.sync_overview().is_some() {
                Some(tokens.primary)
            } else {
                None
            };
            let hover_count = ((hovered_account == Some(index))
                && account.auth.signed_in
                && (account.settings.onboarded || account.sync.total_items.is_some()))
            .then_some(account.sync.total_items)
            .flatten()
            .map(format_sidebar_item_count);
            let overview = account.sync_overview();
            let row_h = if overview.is_some() {
                base_row_h + progress_extra_h
            } else {
                base_row_h
            };
            if index == shown {
                target_y = cursor_y;
                target_h = row_h;
            }
            cursor_y += row_h + row_gap;
            rows_data.push((
                index,
                account_entity,
                is_library,
                primary,
                subtitle,
                status_dot,
                hover_count,
                overview,
                row_h,
            ));
        }

        let pill_y = transition(
            "sidebar-drive-pill-y",
            target_y,
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );
        let pill_h = transition(
            "sidebar-drive-pill-h",
            target_h,
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );
        let sliding_bg = div()
            .absolute()
            .top(px(pill_y))
            .left_0()
            .right_0()
            .h(px(pill_h))
            .rounded(px(9.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .when(!tokens.dark, |el| el.shadow_xs());

        let mut drive_rows = v_flex().relative().gap(px(row_gap));
        for (index, account_entity, is_library, primary, subtitle, status_dot, hover_count, sync_overview, row_h) in
            rows_data
        {
            let active = index == shown;
            let item_id = SharedString::from(format!("account-{index}"));
            let fh = focus_handle(item_id.clone(), window, cx);
            drive_rows = drive_rows.child(
                v_flex()
                    .id(item_id)
                    .h(px(row_h))
                    .px(px(9.))
                    .justify_center()
                    .gap_1()
                    .rounded(px(9.))
                    .cursor_pointer()
                    .track_focus(&fh)
                    .tab_stop(true)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .when(!active, |item| {
                        item.hover(|style| style.bg(tokens.row_hover))
                            .active(|style| style.bg(tokens.active_subtle))
                    })
                    .focus_visible(|style| style.border_color(tokens.ring))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let next = if *hovered {
                            Some(index)
                        } else if this.motion.hovered_account == Some(index) {
                            None
                        } else {
                            this.motion.hovered_account
                        };
                        if *hovered {
                            account_entity.update(cx, |s, cx| {
                                if s.auth.signed_in && s.sync.total_items.is_none() {
                                    s.refresh_total_items(cx);
                                }
                            });
                        }
                        if next != this.motion.hovered_account {
                            this.motion.hovered_account = next;
                            cx.notify();
                        }
                    }))
                    .child(
                        h_flex()
                            .gap_2p5()
                            .items_center()
                            .child(service_icon(is_library, 17.))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        h_flex()
                                            .items_center()
                                            .gap_1p5()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .font_weight(if active {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::MEDIUM
                                                    })
                                                    .text_color(tokens.fg)
                                                    .truncate()
                                                    .child(primary),
                                            )
                                            .when_some(status_dot, |row, color| {
                                                row.child(div().size(px(6.)).flex_none().rounded_full().bg(color))
                                            }),
                                    )
                                    .when(subtitle.is_some() || hover_count.is_some(), |col| {
                                        let has_sub = subtitle.is_some();
                                        col.child(
                                            h_flex()
                                                .items_baseline()
                                                .gap_1p5()
                                                .min_w_0()
                                                .when(!has_sub, |row| row.justify_end())
                                                .when_some(subtitle, |row, sub| {
                                                    row.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .text_color(tokens.muted)
                                                            .truncate()
                                                            .child(sub),
                                                    )
                                                })
                                                .when_some(hover_count, |row, label| {
                                                    row.child(
                                                        div()
                                                            .flex_none()
                                                            .text_size(rems(0.625))
                                                            .line_height(rems(0.75))
                                                            .text_color(tokens.muted.opacity(0.78))
                                                            .whitespace_nowrap()
                                                            .child(label),
                                                    )
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .when_some(sync_overview, |item, overview| {
                        let bar = match overview.percent {
                            Some(pct) => Progress::new(("sidebar-account-progress", index))
                                .xsmall()
                                .value(pct)
                                .color(tokens.primary),
                            None => Progress::new(("sidebar-account-progress", index))
                                .xsmall()
                                .loading(true)
                                .color(tokens.primary),
                        };
                        item.child(
                            v_flex()
                                .pt_0p5()
                                .pb_1()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(tokens.active_text)
                                        .truncate()
                                        .child(overview.sidebar_label),
                                )
                                .child(bar),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if multiple {
                            this.accounts.update(cx, |accounts, cx| accounts.show(index, cx));
                        } else {
                            this.show(Page::Sync, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                        if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                            if multiple {
                                this.accounts.update(cx, |accounts, cx| accounts.show(index, cx));
                            } else {
                                this.show(Page::Sync, cx);
                            }
                        }
                    })),
            );
        }

        let header = h_flex()
            .pl(px(9.))
            .pr(px(1.))
            .pb_0p5()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted)
                    .child(text(t!("nav.drive"))),
            )
            .when(can_add, |bar| {
                bar.child(
                    btn_icon_compact("switcher-add-account", IconName::Plus, text(t!("accounts.add"))).on_click(
                        cx.listener(|this, _, _, cx| {
                            let added = this.accounts.update(cx, |accounts, cx| accounts.add(cx));
                            if let Err(e) = added {
                                this.state.update(cx, |s, cx| s.report(Err(e), cx));
                            }
                        }),
                    ),
                )
            });

        Some(
            v_flex()
                .flex_shrink(1.0)
                .min_h_0()
                .gap_1()
                .pb_3()
                .mb_2()
                .border_b_1()
                .border_color(tokens.border_subtle)
                .child(header.flex_none())
                .child(
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scrollbar()
                        .child(div().relative().child(sliding_bg).child(drive_rows)),
                ),
        )
    }

    pub(super) fn render_sidebar(
        &mut self,
        tokens: Tokens,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let switcher = self.account_switcher(tokens, window, cx);
        let state = self.state.read(cx);
        let current = self.motion.page;
        let refusal_count = state.sync.refusals.len();
        let activity_error_count = state
            .sync
            .activity
            .recent
            .iter()
            .filter(|p| p.outcome != bd_activity::Outcome::Done)
            .count();
        let settings_warning_count = self.app.read(cx).onedrive_warning_count();

        let (nav_row_h, nav_gap) = crate::scale::sidebar_nav_heights(window.rem_size().into());
        let nav_idx = Self::page_index(current);
        let nav_pill_y = transition(
            "sidebar-nav-pill-y",
            nav_idx as f32 * (nav_row_h + nav_gap),
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );
        let nav_sliding_bg = div()
            .absolute()
            .top(px(nav_pill_y))
            .left_0()
            .right_0()
            .h(px(nav_row_h))
            .rounded(px(8.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .when(!tokens.dark, |el| el.shadow_xs());

        let mut item = |id: &'static str,
                        page: Page,
                        icon: IconName,
                        label: SharedString,
                        count: usize,
                        badge_tone: SemanticTone| {
            let active = current == page;
            let fh = focus_handle(id, window, cx);
            h_flex()
                .id(id)
                .h(px(nav_row_h))
                .px(px(9.))
                .gap_2p5()
                .items_center()
                .rounded(px(8.))
                .text_sm()
                .cursor_pointer()
                .track_focus(&fh)
                .tab_stop(true)
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .when(active, |item| {
                    item.font_weight(FontWeight::MEDIUM).text_color(tokens.fg)
                })
                .when(!active, |item| {
                    item.text_color(tokens.fg)
                        .hover(|style| style.bg(tokens.row_hover))
                        .active(|style| style.bg(tokens.active_subtle))
                })
                .focus_visible(|style| style.border_color(tokens.ring))
                .child(Icon::new(icon).small().flex_none().text_color(if active {
                    tokens.primary
                } else {
                    tokens.icon
                }))
                .child(div().flex_1().min_w_0().whitespace_nowrap().truncate().child(label))
                .when(count > 0, |item| item.child(count_badge(count, badge_tone, tokens)))
                .on_click(cx.listener(move |this, _, _, cx| this.show(page, cx)))
                .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                    if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                        this.show(page, cx);
                    }
                }))
        };
        let nav_sync = item(
            "nav-sync",
            Page::Sync,
            IconName::RefreshCw,
            text(t!("page.sync")),
            refusal_count,
            SemanticTone::Danger,
        );
        let nav_activity = item(
            "nav-activity",
            Page::Activity,
            IconName::Activity,
            text(t!("page.activity")),
            activity_error_count,
            SemanticTone::Warning,
        );
        let nav_settings = item(
            "nav-settings",
            Page::Settings,
            IconName::Settings,
            text(t!("page.settings")),
            settings_warning_count,
            SemanticTone::Warning,
        );

        let nav_group = div().flex_none().relative().child(nav_sliding_bg).child(
            v_flex()
                .relative()
                .gap(px(nav_gap))
                .child(nav_sync)
                .child(nav_activity)
                .child(nav_settings),
        );

        v_flex()
            .w(px(layout.sidebar_w))
            .flex_none()
            .h_full()
            .min_h_0()
            .p_3()
            .gap_0p5()
            .bg(tokens.sidebar)
            .border_r_1()
            .border_color(tokens.border)
            .children(switcher)
            .child(nav_group)
            .child(div().flex_1().min_h_0())
            .child(self.telemetry_footer.clone())
    }
}

pub(super) fn format_sidebar_item_count(count: u64) -> SharedString {
    let locale = rust_i18n::locale();
    format_sidebar_item_count_in_locale(count, &locale)
}

pub(super) fn format_sidebar_item_count_in_locale(count: u64, locale: &str) -> SharedString {
    if count == 1 {
        text(t!("accounts.item_count_one", locale = locale))
    } else {
        text(t!(
            "accounts.item_count",
            locale = locale,
            count = crate::state::group_thousands_in_locale(count, locale)
        ))
    }
}
