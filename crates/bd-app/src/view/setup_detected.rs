//! Onboarding wizard Detected OneDrive accounts & folders step.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, FontWeight, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::state::{group_thousands, human_size};
use crate::theme::Tokens;
use crate::ui::{animated_checkbox, btn_ghost, btn_secondary, card, divider, ButtonCursorExt as _};

use super::components::{service_hero_badge, text};
use super::setup::WizardCtx;
use super::setup_visuals::{pill, step_intro, wizard_primary};
use super::{MainView, WizardStep};

impl MainView {
    pub(super) fn render_setup_detected(
        &mut self,
        w: &WizardCtx,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let busy = w.busy;
        let detected_drives = &w.detected_drives;
        let all_drives_selected = w.all_drives_selected;
        let needs_folder_access = w.needs_folder_access;
        let settings_import_unavailable = w.settings_import_unavailable;

        let groups = crate::accounts::group_detected_drives(detected_drives);
        let mut warnings: Vec<String> = Vec::new();
        let mut groups_col = v_flex().gap_3();

        if needs_folder_access && detected_drives.is_empty() {
            groups_col = groups_col.child(
                card(palette).child(
                    v_flex()
                        .px_4()
                        .py_5()
                        .gap_3()
                        .items_start()
                        .child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .child(service_hero_badge(false, 36., palette))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(palette.fg)
                                                .child(text(t!("wizard.macos_grant_title"))),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .child(text(t!("wizard.macos_grant_detail"))),
                                        ),
                                ),
                        )
                        .child(
                            wizard_primary("wizard-macos-grant-access", palette)
                                .px_4()
                                .label(text(t!("wizard.macos_grant_button")))
                                .disabled_cursor(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.request_onedrive_folder_access(cx));
                                })),
                        ),
                ),
            );
        } else {
            if !all_drives_selected {
                warnings.push(t!("wizard.warn_partial_selection").into_owned());
            }
            let mut drive_row_idx: usize = 0;

            for (group_idx, group) in groups.into_iter().enumerate() {
                let group_signed_in = group
                    .email
                    .as_deref()
                    .map(|email| self.accounts.read(cx).is_email_signed_in(email, cx))
                    .unwrap_or(true);
                let group_has_sp = group
                    .drives
                    .iter()
                    .any(|d| d.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary));
                let header_label: SharedString = group
                    .email
                    .clone()
                    .map(Into::into)
                    .unwrap_or_else(|| text(t!("wizard.group_local")));
                let sign_in_email = group.email.clone();

                let mut group_card = card(palette).child(
                    h_flex()
                        .px_4()
                        .py_2p5()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .bg(palette.surface_subtle.opacity(0.6))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.muted)
                                .truncate()
                                .child(header_label),
                        )
                        .child(if group_signed_in {
                            pill(
                                text(t!("wizard.group_signed_in")),
                                palette.success,
                                palette.success.opacity(0.14),
                            )
                            .into_any_element()
                        } else {
                            btn_secondary(("wizard-group-signin", group_idx))
                                .label(text(t!("wizard.group_sign_in")))
                                .disabled_cursor(busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.accounts.update(cx, |a, cx| {
                                        a.sign_in_for_migration(sign_in_email.clone(), group_has_sp, cx);
                                    });
                                }))
                                .into_any_element()
                        }),
                );

                for drive in group.drives {
                    let idx = drive_row_idx;
                    drive_row_idx += 1;
                    group_card = group_card.child(divider(palette));
                    for warning in &drive.warnings {
                        if !warnings.contains(warning) {
                            warnings.push(warning.clone());
                        }
                    }
                    let is_sp = drive.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary);
                    let is_checked = self.accounts.read(cx).is_drive_selected(&drive.folder);
                    let folder_path = drive.folder.clone();
                    let view = cx.entity().clone();

                    let mut badges = h_flex().gap_1p5().items_center().flex_wrap();
                    if !group_signed_in {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_needs_signin")),
                            palette.warning,
                            palette.warning.opacity(0.14),
                        ));
                    } else if drive.can_take_over_in_place {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_ready_inplace")),
                            palette.success,
                            palette.success.opacity(0.14),
                        ));
                    } else {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_parallel_mount")),
                            palette.muted,
                            palette.surface_subtle,
                        ));
                    }
                    if drive.audit_pending {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_scanning")),
                            palette.muted,
                            palette.surface_subtle,
                        ));
                    }
                    if drive.hydrated_bytes > 0 {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_local", size = human_size(drive.hydrated_bytes))),
                            palette.active_text,
                            palette.primary_soft,
                        ));
                    }
                    if drive.dehydrated_files > 0 {
                        badges = badges.child(pill(
                            text(t!(
                                "wizard.badge_cloud",
                                count = group_thousands(drive.dehydrated_files)
                            )),
                            palette.muted,
                            palette.surface_subtle,
                        ));
                    }
                    if drive.modified_local_count > 0 {
                        badges = badges.child(pill(
                            text(t!(
                                "wizard.badge_unsynced",
                                count = group_thousands(drive.modified_local_count)
                            )),
                            palette.warning,
                            palette.warning.opacity(0.14),
                        ));
                    }
                    if drive.pinned_count > 0 {
                        badges = badges.child(pill(
                            text(t!("setup.drive_pinned_count", count = drive.pinned_count)),
                            palette.muted,
                            palette.surface_subtle,
                        ));
                    }
                    group_card = group_card.child(
                        h_flex()
                            .px_4()
                            .py_3p5()
                            .gap_3()
                            .items_center()
                            .child(animated_checkbox(
                                ("wizard-drive-check", idx),
                                is_checked,
                                busy,
                                None::<SharedString>,
                                palette,
                                window,
                                cx,
                                move |_, _, cx| {
                                    let folder = folder_path.clone();
                                    view.update(cx, |this, cx| {
                                        this.accounts.update(cx, |a, cx| {
                                            a.toggle_detected_drive(&folder, cx);
                                        });
                                    });
                                },
                            ))
                            .child(service_hero_badge(is_sp, 36., palette))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.fg)
                                            .truncate()
                                            .child(drive.label.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(palette.muted)
                                            .truncate()
                                            .child(drive.folder.display().to_string()),
                                    )
                                    .child(badges),
                            ),
                    );
                }
                groups_col = groups_col.child(group_card);
            }
        }

        v_flex()
            .gap_4()
            .child(step_intro(
                text(t!("wizard.detected_title")),
                text(t!("wizard.detected_subtitle")),
                palette,
            ))
            .child(groups_col)
            .when(settings_import_unavailable, |col| {
                col.child(
                    h_flex()
                        .px_3p5()
                        .py_2p5()
                        .gap_2()
                        .items_start()
                        .rounded(px(10.))
                        .bg(palette.surface_subtle)
                        .border_1()
                        .border_color(palette.border)
                        .text_xs()
                        .child(
                            Icon::new(IconName::CircleAlert)
                                .small()
                                .text_color(palette.muted)
                                .flex_none(),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_color(palette.muted)
                                .child(text(t!("wizard.macos_settings_unavailable"))),
                        ),
                )
            })
            .children(warnings.into_iter().map(|warning| {
                h_flex()
                    .px_3p5()
                    .py_2p5()
                    .gap_2()
                    .items_start()
                    .rounded(px(10.))
                    .bg(palette.warning.opacity(0.12))
                    .border_1()
                    .border_color(palette.warning.opacity(0.28))
                    .text_xs()
                    .child(
                        Icon::new(IconName::TriangleAlert)
                            .small()
                            .text_color(palette.warning)
                            .flex_none(),
                    )
                    .child(div().flex_1().min_w_0().text_color(palette.fg).child(warning))
            }))
            .child(
                h_flex()
                    .pt_2()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        btn_ghost("wizard-switch-account", palette, cx)
                            .disabled_cursor(busy)
                            .label(text(t!("setup.switch_account")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.sign_out(cx));
                            })),
                    )
                    .child(
                        wizard_primary("wizard-detected-next", palette)
                            .px_5()
                            .label(text(t!("wizard.continue")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_wizard_step(WizardStep::Mode, cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}
