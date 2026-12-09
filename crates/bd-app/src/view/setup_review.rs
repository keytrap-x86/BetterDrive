//! Onboarding wizard Review & Finish step.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, IntoElement, ParentElement as _,
    SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::theme::Tokens;
use crate::ui::{animated_switch, card, detail, divider, row, ButtonCursorExt as _};

use super::components::text;
use super::setup::WizardCtx;
use super::setup_visuals::{pill, step_intro, wizard_primary, wizard_secondary};
use super::{MainView, WizardStep};

impl MainView {
    pub(super) fn render_setup_review(
        &mut self,
        w: &WizardCtx,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let step_intro_p = |title, subtitle| step_intro(title, subtitle, palette);
        let wizard_primary_p = |id| wizard_primary(id, palette);
        let wizard_secondary_p = |id| wizard_secondary(id, palette);
        let (
            busy,
            secondary,
            library,
            file_manager,
            nameable,
            choices,
            using_takeover,
            can_migrate_setup,
            all_drives_selected,
            confirm_stop_partial,
            needs_folder_access,
            settings_import_unavailable,
        ) = (
            w.busy,
            w.secondary,
            w.library,
            w.file_manager,
            w.nameable,
            w.choices,
            w.using_takeover,
            w.can_migrate_setup,
            w.all_drives_selected,
            w.confirm_stop_partial,
            w.needs_folder_access,
            w.settings_import_unavailable,
        );
        let place = w.place.clone();
        let found = w.found.clone();
        let takeover_drive = w.takeover_drive.clone();
        let selected_drive = w.selected_drive.clone();
        let detected_drives = &w.detected_drives;
        let selected_drives = &w.selected_drives;
        let account = w.account.as_ref();

        let replaceable = found
            .as_ref()
            .filter(|f| !secondary && (f.running || f.autostart));
        let signed_in_email = account
            .map(|a| a.email.as_ref())
            .filter(|e| !e.is_empty());
        let signed_in_personal = account.map(|a| a.personal);
        let hidden_import_count = found
            .as_ref()
            .filter(|_| !secondary)
            .map(|f| {
                f.selective_sync_exclusions_for(signed_in_email, signed_in_personal)
                    .len()
            })
            .unwrap_or(0);
        let importable_profile = selected_drive.as_ref().filter(|d| {
            !secondary
                && d.confdir.is_some()
                && (d.rate_limit > 0
                    || !d.skip_file.is_empty()
                    || !d.skip_dir.is_empty()
                    || d.sync_list.is_some())
        });
        let importable = if importable_profile.is_some() {
            found.as_ref().filter(|_| !secondary)
        } else {
            found
                .as_ref()
                .filter(|_| !secondary)
                .filter(|f| {
                    f.download_limit_kbps > 0
                        || f.upload_limit_kbps > 0
                        || !f.exclude.is_empty()
                        || hidden_import_count > 0
                })
        };

        let typed_name = self
            .inputs
            .folder_name
            .as_ref()
            .map(|(i, _)| i.read(cx).value().trim().to_string())
            .unwrap_or_else(|| {
                self.inputs
                    .synced_folder_name
                    .clone()
                    .unwrap_or_else(|| "BetterDrive".into())
                    .to_string()
            });
        let folder_summary: SharedString =
            if let Some(drive) = takeover_drive.as_ref().filter(|_| using_takeover) {
                drive.folder.display().to_string().into()
            } else if !choices.folder {
                text(t!("folder.disabled"))
            } else if nameable {
                match (&place, typed_name.is_empty()) {
                    (Some(p), false) => {
                        let sep = if cfg!(windows) { "\\" } else { "/" };
                        format!("{p}{sep}{typed_name}").into()
                    }
                    (_, false) => typed_name.into(),
                    (Some(p), true) => p.clone(),
                    (None, true) => text(t!("setup.folder_title", app = file_manager)),
                }
            } else {
                text(t!("setup.folder_title", app = file_manager))
            };

        let mut summary = card(palette).child(
            row(
                IconName::Folder,
                text(t!("wizard.review_folder")),
                detail(folder_summary, palette.muted),
                palette,
            )
            .when(choices.folder, |r| {
                r.child(if using_takeover {
                    pill(
                        text(t!("wizard.pill_inplace")),
                        palette.active_text,
                        palette.primary_soft,
                    )
                } else {
                    pill(
                        text(t!("wizard.pill_new_folder")),
                        palette.muted,
                        palette.surface_subtle,
                    )
                })
            }),
        );

        let is_multi_drive_batch = selected_drives.len() > 1
            || selected_drives
                .iter()
                .any(|d| d.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary));
        if is_multi_drive_batch {
            let names = selected_drives
                .iter()
                .map(|d| d.label.as_str())
                .collect::<Vec<_>>()
                .join(" · ");
            summary = summary.child(divider(palette)).child(
                row(
                    IconName::HardDrive,
                    text(t!("wizard.review_selected_drives")),
                    detail(names, palette.muted),
                    palette,
                )
                .child(pill(
                    text(t!("wizard.review_drives_count", count = selected_drives.len())),
                    palette.active_text,
                    palette.primary_soft,
                )),
            );
        }

        if !secondary && can_migrate_setup && choices.migrate_folders && !using_takeover {
            let kfm_folders = found
                .as_ref()
                .map(|f| crate::state::format_profile_folders(&f.redirected))
                .unwrap_or_default();
            summary = summary.child(divider(palette)).child(row(
                IconName::FolderInput,
                text(t!("wizard.review_kfm")),
                detail(text(t!("wizard.move_kfm_short", folders = kfm_folders)), palette.muted),
                palette,
            ));
        }

        let will_stop_onedrive = crate::accounts::should_stop_onedrive(
            all_drives_selected,
            confirm_stop_partial,
            using_takeover || choices.stop_onedrive,
        );
        if !secondary && (using_takeover || replaceable.is_some()) {
            summary = summary.child(divider(palette));
            if using_takeover && all_drives_selected {
                summary = summary.child(
                    row(
                        IconName::Power,
                        text(t!("wizard.review_onedrive")),
                        detail(text(t!("wizard.review_od_auto")), palette.muted),
                        palette,
                    )
                    .child(pill(
                        text(t!("wizard.pill_disabled")),
                        palette.success,
                        palette.success.opacity(0.14),
                    )),
                );
            } else if !all_drives_selected {
                let view = cx.entity().clone();
                summary = summary.child(
                    row(
                        IconName::Power,
                        text(t!("wizard.review_onedrive")),
                        detail(
                            text(if confirm_stop_partial {
                                t!("wizard.confirm_stop_partial")
                            } else {
                                t!("wizard.review_od_keep_running")
                            }),
                            palette.muted,
                        ),
                        palette,
                    )
                    .child(animated_switch(
                        "wizard-review-confirm-stop-partial",
                        confirm_stop_partial,
                        busy,
                        palette,
                        window,
                        cx,
                        move |next, _, cx| {
                            view.update(cx, |this, cx| {
                                this.accounts.update(cx, |a, cx| {
                                    a.set_confirm_stop_with_unselected(next, cx)
                                });
                            });
                        },
                    )),
                );
            } else {
                let view = cx.entity().clone();
                summary = summary.child(
                    row(
                        IconName::Power,
                        text(t!("wizard.review_onedrive")),
                        detail(text(t!("wizard.review_od_optional")), palette.muted),
                        palette,
                    )
                    .child(animated_switch(
                        "wizard-review-stop-od",
                        choices.stop_onedrive,
                        busy,
                        palette,
                        window,
                        cx,
                        move |next, _, cx| {
                            view.update(cx, |this, cx| {
                                this.state.update(cx, |s, cx| {
                                    s.toggle_setup(|c| c.stop_onedrive = next, cx)
                                });
                            });
                        },
                    )),
                );
            }
        }

        if !secondary {
            let view = cx.entity().clone();
            summary = summary.child(divider(palette)).child(
                row(
                    IconName::Play,
                    text(t!("settings.launch_at_login")),
                    detail(text(t!("setup.login_detail")), palette.muted),
                    palette,
                )
                .child(animated_switch(
                    "wizard-review-login",
                    choices.launch_at_login,
                    busy,
                    palette,
                    window,
                    cx,
                    move |next, _, cx| {
                        view.update(cx, |this, cx| {
                            this.state.update(cx, |s, cx| {
                                s.toggle_setup(|c| c.launch_at_login = next, cx)
                            });
                        });
                    },
                )),
            );
        }

        if !secondary
            && !library
            && !using_takeover
            && choices.folder
            && !detected_drives.is_empty()
            && !needs_folder_access
            && settings_import_unavailable
        {
            let view = cx.entity().clone();
            summary = summary.child(divider(palette)).child(
                row(
                    IconName::FolderInput,
                    text(t!("wizard.review_copy_unsynced")),
                    detail(text(t!("wizard.review_copy_unsynced_detail")), palette.muted),
                    palette,
                )
                .child(animated_switch(
                    "wizard-review-copy-unsynced",
                    choices.copy_unsynced_files,
                    busy,
                    palette,
                    window,
                    cx,
                    move |next, _, cx| {
                        view.update(cx, |this, cx| {
                            this.state.update(cx, |s, cx| {
                                s.toggle_setup(|c| c.copy_unsynced_files = next, cx)
                            });
                        });
                    },
                )),
            );
        }

        if let Some(found) = importable {
            let mut parts = Vec::new();
            if let Some(profile) = importable_profile {
                let kbps = profile.rate_limit.saturating_add(1023) / 1024;
                if kbps > 0 {
                    parts.push(t!("setup.import_download", limit = kbps).into_owned());
                    parts.push(t!("setup.import_upload", limit = kbps).into_owned());
                }
                let excl_count = profile.skip_file.len() + profile.skip_dir.len();
                if excl_count > 0 {
                    parts.push(t!("setup.import_exclude", count = excl_count).into_owned());
                }
                if profile.sync_list.is_some() {
                    parts.push(t!("setup.import_sync_list").into_owned());
                }
            } else {
                if found.download_limit_kbps > 0 {
                    parts.push(
                        t!("setup.import_download", limit = found.download_limit_kbps).into_owned(),
                    );
                }
                if found.upload_limit_kbps > 0 {
                    parts.push(
                        t!("setup.import_upload", limit = found.upload_limit_kbps).into_owned(),
                    );
                }
                if !found.exclude.is_empty() {
                    parts.push(t!("setup.import_exclude", count = found.exclude.len()).into_owned());
                }
            }
            if hidden_import_count > 0 {
                parts.push(t!("setup.import_hidden", count = hidden_import_count).into_owned());
            }
            let view = cx.entity().clone();
            summary = summary.child(divider(palette)).child(
                row(
                    IconName::SlidersHorizontal,
                    text(t!("setup.import_title")),
                    detail(parts.join(" · "), palette.muted),
                    palette,
                )
                .child(animated_switch(
                    "wizard-review-import",
                    choices.import_settings,
                    busy,
                    palette,
                    window,
                    cx,
                    move |next, _, cx| {
                        view.update(cx, |this, cx| {
                            this.state.update(cx, |s, cx| {
                                s.toggle_setup(|c| c.import_settings = next, cx)
                            });
                        });
                    },
                )),
            );
        } else if settings_import_unavailable {
            summary = summary.child(divider(palette)).child(
                row(
                    IconName::SlidersHorizontal,
                    text(t!("setup.import_title")),
                    detail(text(t!("wizard.macos_settings_unavailable_short")), palette.muted),
                    palette,
                )
                .child(pill(
                    text(t!("wizard.pill_unavailable")),
                    palette.muted,
                    palette.surface_subtle,
                )),
            );
        }

        let cta_label =
            if using_takeover || (!secondary && replaceable.is_some() && will_stop_onedrive) {
                text(t!("wizard.finish_switch"))
            } else {
                text(t!("setup.finish"))
            };

        v_flex()
            .gap_4()
            .child(step_intro_p(
                text(t!("wizard.review_title")),
                text(t!("wizard.review_subtitle")),
            ))
            .when(
                !all_drives_selected && (using_takeover || replaceable.is_some()),
                |col| {
                    col.child(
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
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_color(palette.fg)
                                    .child(text(t!("wizard.warn_partial_selection"))),
                            ),
                    )
                },
            )
            .child(summary)
            .child(
                h_flex()
                    .pt_2()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .child(
                        wizard_secondary_p("wizard-review-back")
                            .px_4()
                            .label(text(t!("wizard.back")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_wizard_step(WizardStep::Mode, cx);
                            })),
                    )
                    .child(
                        wizard_primary_p("setup-finish")
                            .px_5()
                            .label(cta_label)
                            .disabled_cursor(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let name = nameable.then(|| {
                                    this.inputs
                                        .folder_name
                                        .as_ref()
                                        .map(|(i, _)| i.read(cx).value().to_string())
                                        .unwrap_or_else(|| {
                                            this.inputs
                                                .synced_folder_name
                                                .clone()
                                                .unwrap_or_else(|| "BetterDrive".into())
                                                .to_string()
                                        })
                                });
                                this.accounts
                                    .update(cx, |a, cx| a.finish_batch_migration(name, cx))
                            })),
                    ),
            )
            .into_any_element()
    }
}
