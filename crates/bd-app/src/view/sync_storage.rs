//! Offline storage controls, bulk Download/Free-space confirmations, and top-folder selection.


use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, progress::Progress, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, Div, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};
use rust_i18n::t;

use crate::state::{group_thousands, human_size, DownloadCheck};
use crate::theme::Tokens;
use crate::ui::{
    actions, btn_danger, btn_ghost, btn_primary, btn_secondary, card, detail, divider,
    row, state_detail, ButtonCursorExt as _,
};

use super::components::{animated_disclosure, text};
use super::sync::SyncSnap;
use super::MainView;

impl MainView {
    pub(super) fn sync_offline_section(
        &mut self,
        snap: &SyncSnap,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let folder_enabled = snap.folder_enabled;
        let folder_path = snap.folder_path.clone();
        // Progressive-disclosure Accordion 1: Folders & offline storage (collapsed by default).
        let open_offline = self.sync_ui.open_offline;
        let confirming_download_all = self.sync_ui.confirming_download_all;
        let confirming_free_space = self.sync_ui.confirming_free_space;
        let state = self.state.read(cx);
        let offline_summary: SharedString = match (folder_enabled, &folder_path) {
            (Some(true), Some(path)) => format!("{} · {path}", t!("folder.enabled")).into(),
            (Some(true), None) => text(t!("folder.enabled")),
            (Some(false), _) => text(t!("folder.disabled")),
            (None, _) => text(t!("folder.unknown")),
        };
        let enabled_detail = match (folder_enabled, &folder_path) {
            (Some(true), Some(path)) => state_detail(
                SharedString::from(format!("{} · {path}", t!("folder.enabled"))),
                palette.success,
                palette,
            ),
            (Some(true), None) => state_detail(text(t!("folder.enabled")), palette.success, palette),
            (Some(false), _) => state_detail(text(t!("folder.disabled")), palette.muted.opacity(0.6), palette),
            (None, _) => state_detail(text(t!("folder.unknown")), palette.muted.opacity(0.6), palette),
        };
        let folder_name_present = state.sync.folder_name.is_some();
        let on_demand_actions = state.storage.on_demand_actions;
        let choosing_folders = self.sync_ui.choosing_folders;

        let mut offline_card = card(palette).child(
            h_flex()
                .id("acc-offline")
                .px_4()
                .py_3()
                .gap_3()
                .items_center()
                .cursor_pointer()
                .rounded_t(px(11.))
                .when(!open_offline, |el| el.rounded_b(px(11.)))
                .hover(|s| s.bg(palette.row_hover))
                .child(Icon::new(IconName::Folder).small().flex_none().text_color(palette.icon))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .truncate()
                        .child(text(t!("section.offline"))),
                )
                .child(
                    div()
                        .max_w(px(260.))
                        .text_xs()
                        .text_color(palette.muted)
                        .truncate()
                        .child(offline_summary),
                )
                .child(
                    Icon::new(if open_offline {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .xsmall()
                    .flex_none()
                    .text_color(palette.muted),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.sync_ui.open_offline = !this.sync_ui.open_offline;
                    cx.notify();
                })),
        );

        let mut folder = self.sync_offline_folder_controls(snap, enabled_detail, folder_name_present, palette, cx);
        if on_demand_actions && folder_enabled == Some(true) {
            folder = self.sync_offline_free_space_row(folder, snap, confirming_free_space, palette, cx);
            folder = self.sync_offline_download_all_row(folder, snap, confirming_download_all, palette, cx);
        }
        folder = self.sync_top_folders_section(folder, choosing_folders, palette, window, cx);
        if let Some(offline_panel) = animated_disclosure("panel-offline", open_offline, window, cx, |_| {
            folder.into_any_element()
        }) {
            offline_card = offline_card.child(offline_panel);
        }

        offline_card.into_any_element()
    }

    fn sync_offline_folder_controls(
        &self,
        snap: &SyncSnap,
        enabled_detail: Option<AnyElement>,
        folder_name_present: bool,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let folder_enabled = snap.folder_enabled;
        let folder_place = snap.folder_place.clone();
        let file_manager = snap.file_manager;
        let busy = snap.busy;
        let confirming_remove = self.sync_ui.confirming_remove;
        let mut folder = v_flex()
            .rounded_b(px(11.))
            .border_t_1()
            .border_color(palette.border_subtle)
            .child(
                row(
                    IconName::Folder,
                    text(t!("folder.title", app = file_manager)),
                    enabled_detail,
                    palette,
                )
                .when(folder_enabled == Some(true) && !confirming_remove, |row| {
                    row.child(
                        actions()
                            .child(
                                btn_secondary("folder-open")
                                    .label(text(t!("folder.open")))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_folder(cx))),
                                    ),
                            )
                            .child(
                                btn_ghost("folder-off", palette, cx)
                                    .label(text(t!("folder.remove")))
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sync_ui.confirming_remove = true;
                                        cx.notify();
                                    })),
                            ),
                    )
                })
                .when(folder_enabled == Some(true) && confirming_remove, |row| {
                    row.child(
                        actions()
                            .child(
                                btn_secondary("folder-off-cancel")
                                    .label(text(t!("action.cancel")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sync_ui.confirming_remove = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                btn_danger("folder-off-confirm")
                                    .label(text(t!("folder.remove_confirm")))
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.sync_ui.confirming_remove = false;
                                        this.state.update(cx, |s, cx| s.set_folder(false, cx));
                                    })),
                            ),
                    )
                })
                .when(folder_enabled != Some(true), |row| {
                    row.child(
                        btn_primary("folder-on")
                            .label(text(t!("folder.enable")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(true, cx)))),
                    )
                }),
            );
        if folder_name_present && folder_enabled != Some(true) {
            if let Some(place) = folder_place {
                folder = folder.child(divider(palette)).child(
                    row(
                        IconName::FolderOpen,
                        text(t!("setup.folder_location")),
                        detail(place, palette.muted),
                        palette,
                    )
                    .child(
                        btn_secondary("folder-place")
                            .label(text(t!("setup.change_place")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.choose_folder_place(cx));
                            })),
                    ),
                );
            }
        }

        folder
    }

    fn sync_offline_free_space_row(
        &self,
        folder: Div,
        snap: &SyncSnap,
        confirming_free_space: bool,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let freeing_space = snap.freeing_space;
        let busy = snap.busy;
        let op_progress = &snap.op_progress;
        folder
                .child(divider(palette))
                .child(
                    row(
                        IconName::HardDrive,
                        text(t!("ondemand.free_title")),
                        detail(text(t!("ondemand.free_detail")), palette.muted),
                        palette,
                    )
                    .when(!freeing_space && !confirming_free_space, |row| {
                        row.child(
                            btn_secondary("free-space")
                                .label(text(t!("ondemand.free")))
                                .disabled_cursor(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sync_ui.confirming_free_space = true;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!freeing_space && confirming_free_space, |row| {
                        row.child(
                            actions()
                                .child(
                                    btn_secondary("free-space-cancel")
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sync_ui.confirming_free_space = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    btn_primary("free-space-confirm")
                                        .label(text(t!("ondemand.free_confirm")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.sync_ui.confirming_free_space = false;
                                            this.state.update(cx, |s, cx| s.free_space(cx));
                                        })),
                                ),
                        )
                    }),
                )
                .when(freeing_space, |card| {
                    let bar = match op_progress.percent() {
                        Some(pct) => Progress::new("row-free-space-progress")
                            .small()
                            .value(pct)
                            .color(palette.primary),
                        None => Progress::new("row-free-space-progress")
                            .small()
                            .loading(true)
                            .color(palette.primary),
                    };
                    card.child(div().pl(px(60.)).pr_4().pb_3().child(bar))
                })

    }

    fn sync_offline_download_all_row(
        &self,
        folder: Div,
        snap: &SyncSnap,
        confirming_download_all: bool,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let downloading_all = snap.downloading_all;
        let cancelling_download_all = snap.cancelling_download_all;
        let busy = snap.busy;
        let paused = snap.paused;
        let op_progress = &snap.op_progress;
        let folder = folder
                .child(divider(palette))
                .child(
                    row(
                        IconName::ArrowDown,
                        text(t!("ondemand.download_title")),
                        detail(text(t!("ondemand.download_detail")), palette.muted),
                        palette,
                    )
                    .when(downloading_all, |row| {
                        row.child(
                            btn_secondary("cancel-download-all")
                                .label(text(t!("action.cancel")))
                                .disabled_cursor(cancelling_download_all)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.cancel_download_all(cx));
                                })),
                        )
                    })
                    .when(!downloading_all && !confirming_download_all, |row| {
                        row.child(
                            btn_secondary("download-all")
                                .label(text(t!("ondemand.download")))
                                .disabled_cursor(busy || paused)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.sync_ui.confirming_download_all = true;
                                    this.state.update(cx, |s, cx| s.check_download_all(cx));
                                    cx.notify();
                                })),
                        )
                    }),
                )
                .when(downloading_all, |card| {
                    let bar = match op_progress.percent() {
                        Some(pct) => Progress::new("row-download-all-progress")
                            .small()
                            .value(pct)
                            .color(palette.primary),
                        None => Progress::new("row-download-all-progress")
                            .small()
                            .loading(true)
                            .color(palette.primary),
                    };
                    card.child(div().pl(px(60.)).pr_4().pb_3().child(bar))
                })
;
        if !downloading_all && confirming_download_all {
            folder.child(self.sync_download_all_confirm_box(snap, palette, cx))
        } else {
            folder
        }
    }

    fn sync_download_all_confirm_box(
        &self,
        snap: &SyncSnap,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let download_check = &snap.download_check;
        let busy = snap.busy;
        let paused = snap.paused;
                    let estimate = match &download_check {
                        DownloadCheck::Ready(est) => Some(*est),
                        _ => None,
                    };
                    let loading_check = matches!(download_check, DownloadCheck::Loading | DownloadCheck::Idle);
                    let fits = estimate.and_then(|e| e.fits());
                    let wont_fit = fits == Some(false);
                    let tight = estimate.is_some_and(|e| e.low_margin());
                    let tone = if wont_fit { palette.danger } else { palette.warning };
                    let headline = if wont_fit {
                        text(t!("ondemand.download_warning_no_space"))
                    } else if tight {
                        text(t!("ondemand.download_warning_tight"))
                    } else {
                        text(t!("ondemand.download_warning_title"))
                    };
                    let confirm_label = if wont_fit {
                        text(t!("ondemand.download_anyway"))
                    } else if let Some(est) = estimate.filter(|e| e.total_bytes > 0) {
                        text(t!("ondemand.download_confirm_size", size = human_size(est.total_bytes)))
                    } else {
                        text(t!("ondemand.download_confirm"))
                    };
                    let confirm_btn: AnyElement = if wont_fit {
                        btn_danger("download-all-confirm")
                            .label(confirm_label)
                            .disabled_cursor(busy || paused || loading_check)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_ui.confirming_download_all = false;
                                this.state.update(cx, |s, cx| s.download_all(cx));
                            }))
                            .into_any_element()
                    } else {
                        btn_primary("download-all-confirm")
                            .label(confirm_label)
                            .disabled_cursor(busy || paused || loading_check)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.sync_ui.confirming_download_all = false;
                                this.state.update(cx, |s, cx| s.download_all(cx));
                            }))
                            .into_any_element()
                    };
                    let check_details: AnyElement = if let Some(est) = estimate {
                        let size_value: SharedString = if est.total_bytes == 0 && est.file_count == 0 {
                            text(t!("ondemand.download_size_unknown"))
                        } else if est.file_count > 0 {
                            text(t!(
                                "ondemand.download_size_files",
                                size = human_size(est.total_bytes),
                                count = group_thousands(est.file_count)
                            ))
                        } else {
                            SharedString::from(human_size(est.total_bytes))
                        };
                        let disk_value: SharedString = match est.disk_free {
                            Some(free) => SharedString::from(human_size(free)),
                            None => text(t!("ondemand.download_size_unknown")),
                        };
                        let (verdict_icon, verdict_color, verdict_text) = match est.fits() {
                            Some(false) => {
                                let missing = human_size(est.shortage().unwrap_or(0));
                                (
                                    IconName::CircleAlert,
                                    palette.danger,
                                    text(t!("ondemand.download_wont_fit", missing = missing)),
                                )
                            }
                            Some(true) if est.low_margin() => {
                                let remaining = human_size(est.remaining_after().unwrap_or(0));
                                (
                                    IconName::TriangleAlert,
                                    palette.warning,
                                    text(t!("ondemand.download_fits_tight", remaining = remaining)),
                                )
                            }
                            Some(true) => match est.remaining_after() {
                                Some(rem) => (
                                    IconName::CircleCheck,
                                    palette.success,
                                    text(t!("ondemand.download_fits", remaining = human_size(rem))),
                                ),
                                None => (
                                    IconName::TriangleAlert,
                                    palette.muted,
                                    text(t!("ondemand.download_disk_unknown")),
                                ),
                            },
                            None => (
                                IconName::TriangleAlert,
                                palette.muted,
                                text(t!("ondemand.download_disk_unknown")),
                            ),
                        };
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_4()
                                    .flex_wrap()
                                    .px_3()
                                    .py_2()
                                    .rounded(px(8.))
                                    .bg(palette.surface.opacity(if palette.dark { 0.7 } else { 0.85 }))
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_size_label"))),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(Tokens::mono_font())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(palette.fg)
                                                    .child(size_value),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_disk_label"))),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(Tokens::mono_font())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if wont_fit { palette.danger } else { palette.fg })
                                                    .child(disk_value),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_start()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(verdict_color)
                                    .child(Icon::new(verdict_icon).xsmall().mt_0p5().flex_none())
                                    .child(div().flex_1().min_w_0().child(verdict_text)),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("ondemand.download_checking"))),
                            )
                            .child(
                                Progress::new("download-check-loading")
                                    .xsmall()
                                    .loading(true)
                                    .color(palette.warning),
                            )
                            .into_any_element()
                    };
                    v_flex()
                            .mx_4()
                            .mb_3p5()
                            .p_3p5()
                            .gap_3()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(tone.opacity(if palette.dark { 0.45 } else { 0.35 }))
                            .bg(tone.opacity(if palette.dark { 0.11 } else { 0.06 }))
                            .child(
                                h_flex()
                                    .gap_2p5()
                                    .items_start()
                                    .child(Icon::new(IconName::TriangleAlert).small().mt_0p5().flex_none().text_color(tone))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if wont_fit { palette.danger } else { palette.fg })
                                                    .child(headline),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_warning_detail"))),
                                            ),
                                    ),
                            )
                            .child(check_details)
                            .child(
                                h_flex()
                                    .justify_end()
                                    .child(
                                        actions()
                                            .child(
                                                btn_secondary("download-all-cancel")
                                                    .label(text(t!("action.cancel")))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.sync_ui.confirming_download_all = false;
                                                        this.state.update(cx, |s, cx| s.clear_download_check(cx));
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(confirm_btn),
                                    ),
                            )
    }

}
