//! Activity feed page (active transfers, recent history, search, and account filter).

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    h_flex, input::Input, menu::ContextMenuExt, progress::Progress, scroll::ScrollableElement as _, v_flex,
    v_virtual_list, ActiveTheme, Icon, Sizable as _,
};
use gpui_kit::{
    div, point, prelude::FluentBuilder as _, px, rems, size, AnyElement, Context, Div, Entity, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, SharedString, Size, Styled as _, Window,
};
use rust_i18n::t;

use crate::state::{human_size, AppState};
use crate::theme::Tokens;
use crate::ui::{
    actions, btn_ghost, btn_secondary, card, detail, divider, empty_state, filter_toggle, heading, icon_tile, section,
    segmented, tinted_row, ButtonCursorExt as _,
};

use super::components::{activity_item_icon, text, ItemMenu};
use super::{ActivityFilter, MainView};

impl MainView {
    /// What is in progress, file by file, and what happened lately.
    pub(super) fn page_activity(
        &mut self,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        use bd_activity::{Kind, Outcome, Wait};
        let state = self.state.read(cx);
        let tile_alpha = if palette.dark { 0.16 } else { 0.11 };
        let activity = state.sync.activity.clone();
        let paused = state.transfers.prefs.paused;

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
                    read.auth.data_path.clone(),
                    read.sync.folder_name.clone().unwrap_or_default(),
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
            let (file_manager, frees_files) = (state.file_manager(), state.storage.frees_files);
            let owner_has_local: Vec<(SharedString, bool)> = self
                .accounts
                .read(cx)
                .list
                .iter()
                .map(|a| {
                    let read = a.read(cx);
                    (read.auth.data_path.clone(), read.folder_path_display().is_some())
                })
                .collect();
            let default_has_local = state.folder_path_display().is_some();
            move |account: &str, what: &str, exists: bool| {
                let has_local = owner_has_local
                    .iter()
                    .find(|(dp, _)| !account.is_empty() && dp.as_ref() == account)
                    .map(|(_, has)| *has)
                    .unwrap_or(default_has_local);
                ItemMenu {
                    state: owner_of(account),
                    what: SharedString::from(what.to_owned()),
                    exists,
                    has_local,
                    file_manager,
                    frees_files,
                }
            }
        };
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
                Kind::Read if task.total > 0 => t!(
                    "activity.read_progress_total",
                    done = crate::state::group_thousands(task.done),
                    total = crate::state::group_thousands(task.total.max(task.done))
                ),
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
            let full_title = if task.what.is_empty() {
                named(&task.account, &t!("activity.file_list"))
            } else {
                named(&task.account, &task.what)
            };
            let (task_name, task_dir) = match full_title.rsplit_once('/') {
                Some((dir, file)) => (
                    SharedString::from(file.to_owned()),
                    Some(SharedString::from(dir.to_owned())),
                ),
                None => (full_title, None),
            };
            let menu = (!task.what.is_empty()).then(|| item_menu(&task.account, &task.what, true));
            let (task_icon, task_color) = activity_item_icon(&task.what, task.kind, Outcome::Done, palette);
            let mut line = v_flex().child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .child(icon_tile(
                        task_icon,
                        task_color,
                        if task.what.is_empty() {
                            palette.surface_subtle
                        } else {
                            task_color.opacity(tile_alpha)
                        },
                        32.,
                    ))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .truncate()
                                            .child(task_name),
                                    )
                                    .when_some(task_dir, |line, dir| {
                                        line.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .truncate()
                                                .child(dir),
                                        )
                                    }),
                            )
                            .child(div().text_xs().text_color(palette.muted).truncate().child(explanation)),
                    )
                    .children(
                        menu.as_ref()
                            .map(|menu| menu.button(format!("task-menu-{}", task.id).into())),
                    ),
            );
            let bar = if task.total > 0 && matches!(task.kind, Kind::Download | Kind::Upload | Kind::Read) {
                let max_pct = if task.kind == Kind::Read { 99.0 } else { 100.0 };
                let pct = (task.done as f32 / task.total as f32 * 100.).clamp(0.0, max_pct);
                Progress::new(SharedString::from(format!("task-{}", task.id)))
                    .small()
                    .value(pct)
                    .color(palette.primary)
            } else {
                Progress::new(SharedString::from(format!("task-{}", task.id)))
                    .small()
                    .loading(true)
                    .color(palette.primary)
            };
            line = line.child(div().pl(px(60.)).pr_4().pb_3().child(bar));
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

        let filter = self.activity_ui.filter;
        let current_data_path = self.state.read(cx).auth.data_path.clone();
        let active_account_only = several && self.activity_ui.this_account;
        let activity_search_input = self.ensure_activity_search(window, cx);
        let query = activity_search_input.read(cx).value().trim().to_lowercase();
        let filtered_indices: Vec<usize> = activity
            .recent
            .iter()
            .enumerate()
            .filter(|(_, past)| match filter {
                ActivityFilter::All => true,
                ActivityFilter::Errors => past.outcome != Outcome::Done,
            })
            .filter(|(_, past)| {
                if active_account_only {
                    past.account == current_data_path.as_ref()
                } else {
                    true
                }
            })
            .filter(|(_, past)| {
                if query.is_empty() {
                    true
                } else {
                    past.what.to_lowercase().contains(&query) || past.reason.to_lowercase().contains(&query)
                }
            })
            .map(|(idx, _)| idx)
            .collect();
        let error_count = activity
            .recent
            .iter()
            .filter(|p| p.outcome != Outcome::Done && (!active_account_only || p.account == current_data_path.as_ref()))
            .count();

        let today = chrono::Local::now().date_naive();
        let date_fmt = if self.app.read(cx).settings.language.code() == "fr" {
            "%d/%m %H:%M"
        } else {
            "%m/%d %H:%M"
        };
        let has_older_dates = filtered_indices.iter().any(|&src_idx| {
            let past = &activity.recent[src_idx];
            chrono::DateTime::from_timestamp(past.time as i64, 0)
                .map(|t| t.with_timezone(&chrono::Local).date_naive() != today)
                .unwrap_or(false)
        });
        let rem_px: f32 = window.rem_size().into();
        let time_col_w = crate::scale::activity_time_col_width(has_older_dates, rem_px);
        let mono_font = cx.theme().mono_font_family.clone();
        let has_filtered = !filtered_indices.is_empty();
        let mut recent = card(palette);
        if has_filtered {
            let (row_one_line, row_two_line) = crate::scale::activity_row_heights(rem_px);
            let item_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(
                filtered_indices
                    .iter()
                    .map(|&src_idx| {
                        let h = if activity.recent[src_idx].what.is_empty() {
                            row_one_line
                        } else {
                            row_two_line
                        };
                        size(px(0.), px(h))
                    })
                    .collect(),
            );
            let filtered_indices = Rc::new(filtered_indices);
            let view_entity = cx.entity().clone();
            let vlist = v_virtual_list(
                view_entity,
                "activity-recent-list",
                item_sizes,
                move |this, range, _, cx| {
                    let state = this.state.read(cx);
                    let list = &state.sync.activity.recent;
                    let mut rows = Vec::with_capacity(range.len());
                    for index in range {
                        let Some(&src_idx) = filtered_indices.get(index) else {
                            continue;
                        };
                        let Some(past) = list.get(src_idx) else {
                            continue;
                        };
                        let row_h = if past.what.is_empty() {
                            row_one_line
                        } else {
                            row_two_line
                        };
                        let when = chrono::DateTime::from_timestamp(past.time as i64, 0)
                            .map(|t| t.with_timezone(&chrono::Local))
                            .map(|t| {
                                if t.date_naive() == today {
                                    t.format("%H:%M").to_string()
                                } else {
                                    t.format(date_fmt).to_string()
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
                        let deleted = matches!(past.kind, Kind::Delete | Kind::RemoteDeleted);
                        let said = if wrong && !past.reason.is_empty() {
                            format!("{said} · {}", past.reason)
                        } else {
                            said.into_owned()
                        };
                        let tint = if wrong { palette.danger } else { palette.muted };
                        let (item_icon, item_color) = activity_item_icon(&past.what, past.kind, past.outcome, palette);
                        let menu = (!past.what.is_empty()).then(|| item_menu(&past.account, &past.what, !deleted));
                        let full_label = (!past.what.is_empty()).then(|| named(&past.account, &past.what));
                        let (file_name, parent_prefix) = match &full_label {
                            Some(label) => match label.rsplit_once('/') {
                                Some((dir, file)) => (
                                    Some(SharedString::from(file.to_owned())),
                                    Some(SharedString::from(dir.to_owned())),
                                ),
                                None => (Some(label.clone()), None),
                            },
                            None => (None, None),
                        };
                        let icon_el: AnyElement = if past.what.is_empty() {
                            div()
                                .w(rems(1.75))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(item_icon).small().text_color(item_color))
                                .into_any_element()
                        } else {
                            let bg = if deleted && !wrong {
                                palette.surface_subtle
                            } else {
                                item_color.opacity(tile_alpha)
                            };
                            let fg = if deleted && !wrong {
                                item_color.opacity(0.65)
                            } else {
                                item_color
                            };
                            div()
                                .size(rems(1.75))
                                .flex_none()
                                .rounded(px(7.))
                                .bg(bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(item_icon).small().text_color(fg))
                                .into_any_element()
                        };
                        let entry = h_flex()
                            .flex_1()
                            .w_full()
                            .px_4()
                            .py_2()
                            .gap_3()
                            .items_center()
                            .hover(|s| s.bg(palette.row_hover))
                            .child(
                                div()
                                    .w(px(time_col_w))
                                    .flex_none()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .font_family(mono_font.clone())
                                    .text_color(palette.muted)
                                    .child(when),
                            )
                            .child(icon_el)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .when_some(file_name, |column, name| {
                                        column.child(
                                            h_flex()
                                                .min_w_0()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .truncate()
                                                        .child(name),
                                                )
                                                .when_some(parent_prefix, |line, dir| {
                                                    line.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .text_color(palette.muted)
                                                            .truncate()
                                                            .child(dir),
                                                    )
                                                }),
                                        )
                                    })
                                    .child(div().text_xs().text_color(tint).truncate().child(said)),
                            )
                            .children(
                                menu.as_ref()
                                    .map(|menu| menu.button(format!("past-menu-{index}").into())),
                            );
                        let row = v_flex()
                            .w_full()
                            .h(px(row_h))
                            .overflow_hidden()
                            .when(index > 0, |wrap| wrap.child(divider(palette).ml_4()))
                            .child(match menu {
                                Some(menu) => entry
                                    .id(SharedString::from(format!("past-{index}")))
                                    .context_menu(move |popup, _, _| menu.fill(popup))
                                    .into_any_element(),
                                None => entry.into_any_element(),
                            });
                        rows.push(row.into_any_element());
                    }
                    rows
                },
            )
            .track_scroll(&self.activity_ui.recent_scroll);
            recent = recent.flex_1().min_h_0().child(
                div()
                    .id("activity-recent-viewport")
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(vlist)
                    .vertical_scrollbar(&self.activity_ui.recent_scroll),
            );
        }
        if activity.recent.is_empty() {
            let state = self.state.read(cx);
            let folder_ready = state.sync.folder_enabled == Some(true);
            let busy = state.busy;
            recent = recent.child(
                empty_state(
                    IconName::Activity,
                    text(t!("activity.nothing_yet")),
                    text(t!("activity.nothing_yet_detail")),
                    palette,
                )
                .when(folder_ready || !paused, |row| {
                    row.child(
                        actions()
                            .when(folder_ready, |bar| {
                                bar.child(
                                    btn_secondary("activity-empty-open")
                                        .label(text(t!("folder.open")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.open_folder(cx))
                                        })),
                                )
                            })
                            .when(!paused, |bar| {
                                bar.child(
                                    btn_ghost("activity-empty-refresh", palette, cx)
                                        .disabled_cursor(busy)
                                        .label(text(t!("folder.refresh")))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh(cx))),
                                        ),
                                )
                            }),
                    )
                }),
            );
        } else if !has_filtered {
            recent = recent.child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted)
                            .child(text(t!("activity.no_matches"))),
                    )
                    .child(
                        btn_ghost("activity-filter-reset", palette, cx)
                            .label(text(t!("activity.filter_all")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activity_ui.filter = ActivityFilter::All;
                                this.activity_ui.this_account = false;
                                if let Some((input, _)) = &this.inputs.activity_search {
                                    input.update(cx, |input, cx| input.set_value("", window, cx));
                                }
                                this.activity_ui.recent_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    ),
            );
        }
        let errors_label: SharedString = if error_count > 0 {
            format!("{} ({error_count})", t!("activity.filter_errors")).into()
        } else {
            text(t!("activity.filter_errors"))
        };
        let recent_header_row = h_flex()
            .px_1()
            .gap_2()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.muted)
                    .child(text(t!("activity.recent"))),
            )
            .when(!activity.recent.is_empty(), |bar| {
                bar.child(
                    btn_ghost("activity-clear", palette, cx)
                        .label(text(t!("refusals.clear")))
                        .on_click(cx.listener(|this, _, _, cx| this.accounts.update(cx, |a, cx| a.clear_activity(cx)))),
                )
            });

        let recent_toolbar = (!activity.recent.is_empty()).then(|| {
            let view_filter = cx.entity().clone();
            let mut bar = h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(190.))
                        .font_weight(FontWeight::NORMAL)
                        .text_xs()
                        .child(
                            Input::new(&activity_search_input)
                                .cleanable(true)
                                .h(rems(2.125))
                                .rounded(px(8.)),
                        ),
                )
                .child(segmented(
                    "activity-filter",
                    vec![
                        ("activity-filter-all", text(t!("activity.filter_all"))),
                        ("activity-filter-errors", errors_label),
                    ],
                    if filter == ActivityFilter::Errors { 1 } else { 0 },
                    palette,
                    window,
                    cx,
                    move |index, _, cx| {
                        view_filter.update(cx, |this, cx| {
                            this.activity_ui.filter = match index {
                                1 => ActivityFilter::Errors,
                                _ => ActivityFilter::All,
                            };
                            this.activity_ui.recent_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        });
                    },
                ));
            if several {
                let view_account = cx.entity().clone();
                bar = bar.child(filter_toggle(
                    "activity-filter-account",
                    text(if active_account_only {
                        t!("activity.this_account")
                    } else {
                        t!("activity.all_accounts")
                    }),
                    active_account_only,
                    palette,
                    window,
                    cx,
                    move |_, cx| {
                        view_account.update(cx, |this, cx| {
                            this.activity_ui.this_account = !this.activity_ui.this_account;
                            this.activity_ui.recent_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        });
                    },
                ));
            }
            bar
        });

        let recent_section = v_flex()
            .gap_2()
            .when(has_filtered, |col| col.flex_1().min_h_0())
            .when(!has_filtered, |col| col.flex_none())
            .child(recent_header_row)
            .children(recent_toolbar)
            .child(recent);
        vec![
            section(heading(text(t!("activity.now")), palette), now)
                .flex_none()
                .into_any_element(),
            recent_section.into_any_element(),
        ]
    }
}
