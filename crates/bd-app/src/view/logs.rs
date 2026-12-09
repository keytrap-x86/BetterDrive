//! Live engine logs page (filtering, search, pause/freeze, and copy).

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    h_flex,
    input::Input,
    scroll::ScrollableElement as _,
    v_flex, v_virtual_list, ActiveTheme, Icon, Sizable as _,
};
use gpui_kit::{
    div, point, prelude::FluentBuilder as _, px,
    size, AnyElement, Context,
    FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, SharedString, Size, StatefulInteractiveElement as _, Styled as _,
    Window,
};
use rust_i18n::t;

use crate::theme::Tokens;
use crate::ui::{
    btn_ghost, card, divider, empty_state,
    focus_handle, segmented, status_pill, ButtonCursorExt as _,
};

use super::components::{localize_log_message, text};
use super::{LogFilter, MainView};

impl MainView {
    pub(super) fn page_logs(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use bd_activity::LogLevel;

        let logs_search_input = self.ensure_logs_search(window, cx);
        let state = self.state.read(cx);
        let file_manager = state.file_manager();
        let is_fr = self.app.read(cx).settings.language.code() == "fr";
        let mono_font = cx.theme().mono_font_family.clone();
        let paused = self.logs_ui.paused;
        let all_entries: &[bd_activity::LogEntry] = if paused {
            &self.logs_ui.frozen
        } else {
            &state.sync.logs
        };
        let warn_or_err_count = all_entries.iter().filter(|e| e.level != LogLevel::Info).count();
        let err_count = all_entries.iter().filter(|e| e.level == LogLevel::Error).count();
        let filter = self.logs_ui.filter;
        let query = logs_search_input.read(cx).value().trim().to_lowercase();
        let filtered_indices: Vec<usize> = all_entries
            .iter()
            .enumerate()
            .filter(|(_, e)| match filter {
                LogFilter::All => true,
                LogFilter::Warnings => e.level != LogLevel::Info,
                LogFilter::Errors => e.level == LogLevel::Error,
            })
            .filter(|(_, e)| {
                if query.is_empty() {
                    true
                } else {
                    e.message.to_lowercase().contains(&query)
                        || e.area.to_lowercase().contains(&query)
                        || e.account.to_lowercase().contains(&query)
                }
            })
            .map(|(idx, _)| idx)
            .collect();
        let has_any = !all_entries.is_empty();
        let has_filtered = !filtered_indices.is_empty();

        let area_label = |area: &str| -> SharedString {
            match area {
                "folder" => text(t!("logs.area_folder")),
                "sync" => text(t!("logs.area_sync")),
                "network" => text(t!("logs.area_network")),
                "app" => text(t!("logs.area_app")),
                other => SharedString::from(other.to_owned()),
            }
        };

        let warnings_label: SharedString = if warn_or_err_count > 0 {
            format!("{} ({warn_or_err_count})", t!("logs.filter_warnings")).into()
        } else {
            text(t!("logs.filter_warnings"))
        };
        let errors_label: SharedString = if err_count > 0 {
            format!("{} ({err_count})", t!("logs.filter_errors")).into()
        } else {
            text(t!("logs.filter_errors"))
        };

        let account_names: Rc<Vec<(SharedString, SharedString)>> = Rc::new(
            self.accounts
                .read(cx)
                .list
                .iter()
                .filter_map(|acc| {
                    let read = acc.read(cx);
                    let folder = read.sync.folder_name.clone().filter(|f| !f.is_empty())?;
                    Some((read.auth.data_path.clone(), folder))
                })
                .collect(),
        );
        let live_badge = status_pill(
            if paused { palette.warning } else { palette.success },
            text(if paused { t!("logs.paused") } else { t!("logs.live") }),
        );
        let view_logs_filter = cx.entity().clone();
        let logs_filter_idx = match filter {
            LogFilter::All => 0,
            LogFilter::Warnings => 1,
            LogFilter::Errors => 2,
        };

        let toolbar = h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .justify_between()
            .flex_wrap()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(live_badge)
                    .child(segmented(
                        "logs-filter",
                        vec![
                            ("logs-filter-all", text(t!("logs.filter_all"))),
                            ("logs-filter-warnings", warnings_label),
                            ("logs-filter-errors", errors_label),
                        ],
                        logs_filter_idx,
                        palette,
                        window,
                        cx,
                        move |index, _, cx| {
                            view_logs_filter.update(cx, |this, cx| {
                                this.logs_ui.filter = match index {
                                    1 => LogFilter::Warnings,
                                    2 => LogFilter::Errors,
                                    _ => LogFilter::All,
                                };
                                this.logs_ui.scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            });
                        },
                    ))
                    .child(
                        div()
                            .w(px(188.))
                            .font_weight(FontWeight::NORMAL)
                            .text_xs()
                            .child(Input::new(&logs_search_input).cleanable(true).h(px(34.)).rounded(px(8.))),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        btn_ghost("logs-pause", palette, cx)
                            .icon(Icon::new(if paused { IconName::Play } else { IconName::Pause }))
                            .label(text(if paused { t!("logs.resume") } else { t!("logs.pause") }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.logs_ui.paused {
                                    this.logs_ui.paused = false;
                                    this.logs_ui.frozen.clear();
                                    this.logs_ui.frozen.shrink_to_fit();
                                } else {
                                    this.logs_ui.paused = true;
                                    this.logs_ui.frozen = this.state.read(cx).sync.logs.clone();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        btn_ghost("logs-copy", palette, cx)
                            .disabled_cursor(!has_filtered)
                            .icon(Icon::new(IconName::Copy))
                            .label(text(t!("logs.copy")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let names: Vec<(SharedString, SharedString)> = this
                                    .accounts
                                    .read(cx)
                                    .list
                                    .iter()
                                    .filter_map(|acc| {
                                        let read = acc.read(cx);
                                        let folder = read.sync.folder_name.clone().filter(|f| !f.is_empty())?;
                                        Some((read.auth.data_path.clone(), folder))
                                    })
                                    .collect();
                                let query = this
                                    .inputs
                                    .logs_search
                                    .as_ref()
                                    .map(|(i, _)| i.read(cx).value().trim().to_lowercase())
                                    .unwrap_or_default();
                                let filter = this.logs_ui.filter;
                                let copy_entries: Vec<bd_activity::LogEntry> = {
                                    let state = this.state.read(cx);
                                    let source: &[bd_activity::LogEntry] = if this.logs_ui.paused {
                                        &this.logs_ui.frozen
                                    } else {
                                        &state.sync.logs
                                    };
                                    source
                                        .iter()
                                        .filter(|e| match filter {
                                            LogFilter::All => true,
                                            LogFilter::Warnings => e.level != LogLevel::Info,
                                            LogFilter::Errors => e.level == LogLevel::Error,
                                        })
                                        .filter(|e| {
                                            query.is_empty()
                                                || e.message.to_lowercase().contains(&query)
                                                || e.area.to_lowercase().contains(&query)
                                                || e.account.to_lowercase().contains(&query)
                                        })
                                        .cloned()
                                        .map(|mut e| {
                                            if let Some((_, folder)) =
                                                names.iter().find(|(dp, _)| dp.as_ref() == e.account)
                                            {
                                                e.account = folder.to_string();
                                            }
                                            e
                                        })
                                        .collect()
                                };
                                this.state.update(cx, |s, cx| s.copy_logs(&copy_entries, cx));
                            })),
                    )
                    .child(
                        btn_ghost("logs-clear", palette, cx)
                            .disabled_cursor(!has_any)
                            .label(text(t!("refusals.clear")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.logs_ui.frozen.clear();
                                this.logs_ui.frozen.shrink_to_fit();
                                this.logs_ui.copied_log_id = None;
                                this.state.update(cx, |s, cx| s.clear_logs(cx));
                            })),
                    ),
            );

        let mut list_card = card(palette);
        if has_filtered {
            let row_h = 56.0_f32;
            let row_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(
                filtered_indices
                    .iter()
                    .map(|_| size(px(0.), px(row_h)))
                    .collect(),
            );
            let filtered_indices = Rc::new(filtered_indices);
            let mono = mono_font.clone();
            let copied_id = self.logs_ui.copied_log_id;
            let vlist = v_virtual_list(
                cx.entity().clone(),
                "live-logs-list",
                row_sizes,
                move |this, range, window, cx| {
                    let mut rows = Vec::with_capacity(range.len());
                    for index in range {
                        let Some(&src_idx) = filtered_indices.get(index) else {
                            continue;
                        };
                        let Some(entry) = ({
                            if this.logs_ui.paused {
                                this.logs_ui.frozen.get(src_idx).cloned()
                            } else {
                                this.state.read(cx).sync.logs.get(src_idx).cloned()
                            }
                        }) else {
                            continue;
                        };
                        let entry = &entry;
                        let secs = (entry.time_ms / 1000) as i64;
                        let millis = entry.time_ms % 1000;
                        let ts: SharedString = chrono::DateTime::from_timestamp(secs, (millis * 1_000_000) as u32)
                            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                            .unwrap_or_default()
                            .into();
                        let (lvl_text, lvl_color) = match entry.level {
                            LogLevel::Info => ("INFO", palette.primary),
                            LogLevel::Warn => ("WARN", palette.warning),
                            LogLevel::Error => ("ERR", palette.danger),
                        };
                        let area = area_label(&entry.area);
                        let account_label: &str = account_names
                            .iter()
                            .find(|(data_path, _)| data_path.as_ref() == entry.account)
                            .map(|(_, folder)| folder.as_ref())
                            .unwrap_or(&entry.account);
                        let source_label: SharedString = if account_label.is_empty() {
                            area
                        } else {
                            format!("{area} · {account_label}").into()
                        };
                        let msg = localize_log_message(&entry.message, is_fr);
                        let entry_id = entry.id;
                        let just_copied = copied_id == Some(entry_id);
                        let mut click_entry = entry.clone();
                        click_entry.account = account_label.to_owned();
                        let key_entry = click_entry.clone();
                        let row_id = SharedString::from(format!("log-row-{entry_id}"));
                        let fh = focus_handle(row_id.clone(), window, cx);
                        let row = v_flex()
                            .id(row_id)
                            .w_full()
                            .h(px(row_h))
                            .overflow_hidden()
                            .cursor_pointer()
                            .track_focus(&fh)
                            .tab_stop(true)
                            .border_1()
                            .border_color(gpui_kit::transparent_black())
                            .hover(|s| s.bg(palette.row_hover))
                            .focus_visible(|s| s.border_color(palette.ring))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.logs_ui.copied_log_id = Some(entry_id);
                                this.state
                                    .update(cx, |s, cx| s.copy_logs(std::slice::from_ref(&click_entry), cx));
                                cx.notify();
                            }))
                            .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                                if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                                    this.logs_ui.copied_log_id = Some(entry_id);
                                    this.state
                                        .update(cx, |s, cx| s.copy_logs(std::slice::from_ref(&key_entry), cx));
                                    cx.notify();
                                }
                            }))
                            .when(index > 0, |wrap| wrap.child(divider(palette).ml_4()))
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_4()
                                    .py_2()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .text_color(palette.muted)
                                                    .flex_none()
                                                    .child(ts),
                                            )
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .bg(lvl_color.opacity(0.14))
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(lvl_color)
                                                    .flex_none()
                                                    .child(lvl_text),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .truncate()
                                                    .child(source_label),
                                            )
                                            .when(just_copied, |bar| {
                                                bar.child(
                                                    h_flex()
                                                        .flex_none()
                                                        .gap_1()
                                                        .items_center()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.success)
                                                        .child(Icon::new(IconName::Check).xsmall())
                                                        .child(text(t!("logs.line_copied"))),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(if entry.level == LogLevel::Error {
                                                palette.danger
                                            } else {
                                                cx.theme().foreground
                                            })
                                            .truncate()
                                            .child(msg),
                                    ),
                            );
                        rows.push(row.into_any_element());
                    }
                    rows
                },
            )
            .track_scroll(&self.logs_ui.scroll);
            list_card = list_card.flex_1().min_h_0().child(
                div()
                    .id("live-logs-viewport")
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(vlist)
                    .vertical_scrollbar(&self.logs_ui.scroll),
            );
        } else if !has_any {
            list_card = list_card.child(empty_state(
                IconName::ScrollText,
                text(t!("logs.empty")),
                text(t!("logs.empty_detail", app = file_manager)),
                palette,
            ));
        } else {
            list_card = list_card.child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().text_color(palette.muted).child(text(t!("logs.no_matches"))))
                    .child(
                        btn_ghost("logs-filter-reset", palette, cx)
                            .label(text(t!("logs.filter_all")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.logs_ui.filter = LogFilter::All;
                                if let Some((input, _)) = &this.inputs.logs_search {
                                    input.update(cx, |input, cx| input.set_value("", window, cx));
                                }
                                this.logs_ui.scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    ),
            );
        }

        vec![
            v_flex()
                .when(has_filtered, |col| col.flex_1().min_h_0())
                .gap_3()
                .child(toolbar.flex_none())
                .child(list_card)
                .child(
                    div()
                        .flex_none()
                        .px_1()
                        .text_xs()
                        .text_color(palette.muted)
                        .child(text(t!("logs.hint"))),
                )
                .into_any_element(),
        ]
    }

}
