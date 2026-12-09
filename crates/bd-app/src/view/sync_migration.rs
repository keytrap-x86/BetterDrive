//! Sync overview OneDrive migration attention banner.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, FontWeight,
    IntoElement, ParentElement as _, Styled as _,
};
use rust_i18n::t;

use crate::theme::Tokens;
use crate::ui::{
    actions, alert_card, btn_ghost, btn_icon, btn_secondary, divider_inset, icon_tile,
    ButtonCursorExt as _,
};

use super::components::text;
use super::{MainView, Page};

impl MainView {
    pub(super) fn sync_overview_migration_section(
        &mut self,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let app_state = self.app.read(cx);
        let show_card = crate::state::show_overview_onedrive_card(
            app_state.migration.onedrive.as_ref(),
            app_state.migration.supports_profile_migration,
            self.sync_ui.onedrive_migration_dismissed,
        );
        if !show_card {
            return None;
        }
        let app_busy = app_state.busy;
        let app_onedrive_stopped = app_state.migration.onedrive_stopped;
        let supports_migration = app_state.migration.supports_profile_migration;
        let found = app_state.migration.onedrive.clone();
        let onedrive_active = found.as_ref().is_some_and(|f| f.running || f.autostart);
        let redirected = found.as_ref().map(|f| f.redirected.clone()).unwrap_or_default();
        let redirected_owners: Vec<String> = found
            .as_ref()
            .map(|f| {
                f.redirected_folders
                    .iter()
                    .filter_map(|pf| pf.account.clone())
                    .collect()
            })
            .unwrap_or_default();
        let has_redirected = supports_migration && !redirected.is_empty();
        let migration_target = has_redirected
            .then(|| self.profile_migration_target(&redirected_owners, cx))
            .flatten();

        let mut migration_card = alert_card(palette.warning, palette).child(
            h_flex()
                .px_4()
                .py_2p5()
                .gap_2()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(palette.warning.opacity(if palette.dark { 0.22 } else { 0.18 }))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.warning)
                        .child(text(t!("onedrive.attention_title"))),
                )
                .child(
                    btn_icon(
                        "dismiss-onedrive-migration",
                        IconName::Close,
                        text(t!("action.dismiss")),
                    )
                    .size(px(24.))
                    .rounded(px(6.))
                    .tooltip(text(t!("onedrive.dismiss")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sync_ui.onedrive_migration_dismissed = true;
                        cx.notify();
                    })),
                ),
        );

        if onedrive_active {
            let detail_text = if app_onedrive_stopped {
                t!("onedrive.restarted")
            } else {
                t!("onedrive.active")
            };
            migration_card = migration_card.child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_x_3()
                    .gap_y_2p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(210.))
                            .gap_3()
                            .items_center()
                            .child(
                                icon_tile(
                                    IconName::Replace,
                                    palette.warning,
                                    palette.warning.opacity(0.12),
                                    34.,
                                )
                                .border_1()
                                .border_color(palette.warning.opacity(0.22)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(text(t!("onedrive.title"))),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(palette.warning)
                                            .child(text(detail_text)),
                                    ),
                            ),
                    )
                    .child(
                        actions()
                            .when(!has_redirected, |bar| {
                                bar.child(
                                    btn_ghost("overview-open-settings", palette, cx)
                                        .label(text(t!("onedrive.review_settings")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show(Page::Settings, cx);
                                        })),
                                )
                            })
                            .child(
                                btn_secondary("overview-stop-onedrive")
                                    .label(text(t!("onedrive.stop")))
                                    .disabled_cursor(app_busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.app.update(cx, |s, cx| s.stop_onedrive(cx));
                                    })),
                            ),
                    ),
            );
        }

        if has_redirected {
            if onedrive_active {
                migration_card = migration_card.child(divider_inset(palette, 0.));
            }
            let folders_text = crate::state::format_profile_folders(&redirected);
            let desc = if migration_target.is_some() {
                t!("onedrive.profile_in_onedrive", folders = folders_text)
            } else {
                t!("onedrive.profile_enable_folder", folders = folders_text)
            };
            migration_card = migration_card.child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_x_3()
                    .gap_y_2p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(210.))
                            .gap_3()
                            .items_center()
                            .child(
                                icon_tile(
                                    IconName::Folder,
                                    palette.warning,
                                    palette.warning.opacity(0.12),
                                    34.,
                                )
                                .border_1()
                                .border_color(palette.warning.opacity(0.22)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(text(t!("onedrive.profile_title"))),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(palette.warning)
                                            .child(text(desc)),
                                    ),
                            ),
                    )
                    .child(
                        actions()
                            .child(
                                btn_ghost("overview-open-settings", palette, cx)
                                    .label(text(t!("onedrive.review_settings")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show(Page::Settings, cx);
                                    })),
                            )
                            .child(
                                btn_secondary("overview-migrate-profile-folders")
                                    .label(text(t!("onedrive.profile_migrate")))
                                    .disabled_cursor(app_busy || migration_target.is_none())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some((data_dir, folder, email)) = migration_target.clone() {
                                            this.app.update(cx, |s, cx| {
                                                s.migrate_profile_folders(data_dir, folder, email, cx)
                                            });
                                        }
                                    })),
                            ),
                    ),
            );
        }

        Some(migration_card.into_any_element())
    }
}
