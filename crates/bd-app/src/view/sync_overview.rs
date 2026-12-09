//! Cloud and local storage summary cards for the Sync page.

use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::{h_flex, progress::Progress, scroll::ScrollableElement as _, v_flex, v_virtual_list, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, size, AnyElement, Context, Div, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, SharedString, Size,
    Styled as _, Window,
};
use rust_i18n::t;

use crate::state::{group_thousands, human_size, DiskUsage, FolderList};
use crate::theme::Tokens;
use crate::ui::{animated_checkbox, btn_icon_compact, btn_secondary, card, detail, divider, row};

use super::components::{animated_disclosure, text};
use super::sync::SyncSnap;
use super::{Layout, MainView};

impl MainView {
    pub(super) fn sync_storage_strip(
        &self,
        snap: &SyncSnap,
        palette: Tokens,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let has_cloud = snap.account_info.quota_total > 0;
        let show_disk =
            snap.folder_enabled == Some(true) || matches!(snap.disk_usage, DiskUsage::Ready { .. });
        if !has_cloud && !show_disk {
            return None;
        }
        let mut strip = if layout.compact {
            v_flex().w_full()
        } else {
            h_flex().w_full().items_stretch()
        };
        if has_cloud {
            strip = strip.child(self.sync_cloud_storage_col(snap, palette, window, cx));
        }
        if has_cloud && show_disk {
            let sep = if layout.compact {
                div().h(px(1.)).w_full().bg(palette.border_subtle)
            } else {
                div().w(px(1.)).self_stretch().bg(palette.border_subtle)
            };
            strip = strip.child(sep);
        }
        if show_disk {
            strip = strip.child(self.sync_local_storage_col(snap, palette, window, cx));
        }
        Some(card(palette).child(strip).into_any_element())
    }

    fn sync_cloud_storage_col(
        &self,
        snap: &SyncSnap,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let account_info = &snap.account_info;
                    let fraction = account_info.used_fraction();
                    let smooth_cloud_pct = transition(
                        "storage-cloud-pct",
                        (fraction * 100.0).clamp(0.0, 100.0),
                        crate::motion::spatial(Duration::from_millis(220)),
                        window,
                        cx,
                    );
                    let cloud_col = v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.muted)
                                        .truncate()
                                        .child(text(t!("storage.cloud_short"))),
                                )
                                .child(
                                    h_flex()
                                        .flex_none()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(Tokens::mono_font())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.fg)
                                                .whitespace_nowrap()
                                                .child(format!(
                                                    "{} / {}",
                                                    human_size(account_info.quota_used),
                                                    human_size(account_info.quota_total)
                                                )),
                                        )
                                        .when(account_info.personal, |row| {
                                            row.child(
                                                btn_icon_compact(
                                                    "manage-storage",
                                                    IconName::ExternalLink,
                                                    text(t!("storage.manage")),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| s.manage_storage(cx))
                                                })),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            Progress::new("sync-cloud-storage")
                                .xsmall()
                                .value(smooth_cloud_pct)
                                .color(if fraction > 0.9 {
                                    palette.danger
                                } else {
                                    palette.primary
                                }),
                        );
                    cloud_col
    }

    fn sync_local_storage_col(
        &self,
        snap: &SyncSnap,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let account_info = &snap.account_info;
        let disk_usage = snap.disk_usage;
                    let disk_col: Div = match disk_usage {
                        DiskUsage::Ready { files, bytes } => {
                            let local_pct_target = if account_info.quota_used > 0 {
                                (bytes as f64 / account_info.quota_used as f64 * 100.0).clamp(0.0, 100.0) as f32
                            } else if bytes > 0 {
                                100.0
                            } else {
                                0.0
                            };
                            let smooth_local_pct = transition(
                                "storage-local-pct",
                                local_pct_target,
                                crate::motion::spatial(Duration::from_millis(220)),
                                window,
                                cx,
                            );
                            let sub_hint: Option<SharedString> = if bytes == 0 {
                                Some(format!("· {}", t!("storage.disk_online_short")).into())
                            } else if account_info.quota_used > bytes {
                                let saved = human_size(account_info.quota_used.saturating_sub(bytes));
                                Some(format!("· {}", t!("storage.disk_saved", saved = saved)).into())
                            } else {
                                None
                            };
                            let value_label: SharedString = if bytes == 0 {
                                human_size(0).into()
                            } else {
                                format!("{} ({})", human_size(bytes), group_thousands(files)).into()
                            };
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .px_4()
                                .py_3()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .gap_1p5()
                                                .items_baseline()
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.muted)
                                                        .whitespace_nowrap()
                                                        .child(text(t!("storage.local_short"))),
                                                )
                                                .when_some(sub_hint, |row, hint| {
                                                    row.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_size(px(11.))
                                                            .text_color(palette.muted.opacity(0.8))
                                                            .truncate()
                                                            .child(hint),
                                                    )
                                                }),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_none()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_family(Tokens::mono_font())
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.fg)
                                                        .whitespace_nowrap()
                                                        .child(value_label),
                                                )
                                                .child(
                                                    btn_icon_compact(
                                                        "refresh-disk-usage",
                                                        IconName::RefreshCw,
                                                        text(t!("storage.disk_refresh")),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.update(cx, |s, cx| s.refresh_disk_usage(cx));
                                                    })),
                                                ),
                                        ),
                                )
                                .child(
                                    Progress::new("sync-disk-usage")
                                        .xsmall()
                                        .value(smooth_local_pct)
                                        .color(palette.orchid),
                                )
                        }
                        DiskUsage::Idle | DiskUsage::Loading => v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .px_4()
                            .py_3()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.muted)
                                            .whitespace_nowrap()
                                            .child(text(t!("storage.local_short"))),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_right()
                                            .text_xs()
                                            .text_color(palette.muted)
                                            .truncate()
                                            .child(text(t!("storage.disk_calculating"))),
                                    ),
                            )
                            .child(
                                Progress::new("disk-usage-loading")
                                    .xsmall()
                                    .loading(true)
                                    .color(palette.orchid),
                            ),
                        DiskUsage::Unavailable => v_flex()
                            .flex_1()
                            .min_w_0()
                            .px_4()
                            .py_3()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.muted)
                                            .child(text(t!("storage.local_short"))),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_size_unknown"))),
                                            )
                                            .child(
                                                btn_icon_compact(
                                                    "refresh-disk-usage",
                                                    IconName::RefreshCw,
                                                    text(t!("storage.disk_refresh")),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| s.refresh_disk_usage(cx));
                                                })),
                                            ),
                                    ),
                            ),
                    };
                    disk_col
    }

    pub(super) fn sync_top_folders_section(
        &self,
        mut folder: Div,
        choosing_folders: bool,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        folder = folder.child(divider(palette)).child(
            row(
                IconName::FolderOpen,
                text(t!("folders.title")),
                detail(text(t!("folders.detail")), palette.muted),
                palette,
            )
            .child(
                btn_secondary("choose-folders")
                    .label(text(if choosing_folders {
                        t!("action.done")
                    } else {
                        t!("folders.choose")
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sync_ui.choosing_folders = !this.sync_ui.choosing_folders;
                        if this.sync_ui.choosing_folders {
                            this.state.update(cx, |s, cx| s.load_top_folders(cx));
                        }
                        cx.notify();
                    })),
            ),
        );
        if let Some(panel) = animated_disclosure("disclosure-folders", choosing_folders, window, cx, |cx| {
            let body = match &self.state.read(cx).transfers.top_folders {
                FolderList::Idle | FolderList::Loading => v_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(text(t!("folders.loading"))),
                    )
                    .child(
                        Progress::new("folders-loading")
                            .xsmall()
                            .loading(true)
                            .color(palette.primary),
                    )
                    .into_any_element(),
                FolderList::Failed(err) => h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(palette.danger)
                            .child(err.clone()),
                    )
                    .child(
                        btn_secondary("retry-folders")
                            .label(text(t!("folders.retry")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.load_top_folders(cx));
                            })),
                    )
                    .into_any_element(),
                FolderList::Loaded(list) if list.is_empty() => div()
                    .px_4()
                    .py_3()
                    .text_xs()
                    .text_color(palette.muted)
                    .child(text(t!("folders.none")))
                    .into_any_element(),
                FolderList::Loaded(list) => {
                    const FOLDER_ROW_H: f32 = 34.;
                    let count = list.len();
                    let item_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(vec![size(px(0.), px(FOLDER_ROW_H)); count]);
                    let viewport_h = ((count as f32) * FOLDER_ROW_H).min(252.);
                    let view_entity = cx.entity().clone();
                    let vlist = v_virtual_list(
                        view_entity,
                        "account-folders-list",
                        item_sizes,
                        move |this, range, window, cx| {
                            let FolderList::Loaded(list) = &this.state.read(cx).transfers.top_folders else {
                                return Vec::new();
                            };
                            let entries: Vec<(usize, SharedString, bool, SharedString)> = range
                                .filter_map(|index| {
                                    let folder = list.get(index)?;
                                    Some((index, folder.id.clone(), folder.shown, folder.name.clone()))
                                })
                                .collect();
                            entries
                                .into_iter()
                                .map(|(index, id, shown, name)| {
                                    let view = cx.entity().clone();
                                    h_flex()
                                        .w_full()
                                        .h(px(FOLDER_ROW_H))
                                        .px_4()
                                        .min_w_0()
                                        .items_center()
                                        .hover(|s| s.bg(palette.row_hover))
                                        .child(animated_checkbox(
                                            ("top-folder", index),
                                            shown,
                                            false,
                                            Some(name),
                                            palette,
                                            window,
                                            cx,
                                            move |next, _, cx| {
                                                let id = id.clone();
                                                view.update(cx, |this, cx| {
                                                    this.state
                                                        .update(cx, |s, cx| s.set_folder_shown(&id, next, cx));
                                                });
                                            },
                                        ))
                                        .into_any_element()
                                })
                                .collect()
                        },
                    )
                    .track_scroll(&self.sync_ui.folders_scroll);
                    div()
                        .py_1()
                        .child(
                            div()
                                .id("account-folders-viewport")
                                .relative()
                                .w_full()
                                .h(px(viewport_h))
                                .child(vlist)
                                .vertical_scrollbar(&self.sync_ui.folders_scroll),
                        )
                        .into_any_element()
                }
            };
            v_flex()
                .rounded_b(px(11.))
                .child(divider(palette).ml_0())
                .child(body)
                .into_any_element()
        }) {
            folder = folder.child(panel);
        }

        folder
    }
}
