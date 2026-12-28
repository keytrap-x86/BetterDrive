//! Onboarding wizard Review & Finish step.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, IntoElement, ParentElement as _, SharedString,
    Styled as _, Window,
};
use rust_i18n::t;

use crate::host::{DetectedDrive, DetectedDriveKind, OneDriveFound, SelectiveSyncExclusion};
use crate::theme::Tokens;
use crate::ui::{animated_switch, card, detail, divider, row, ButtonCursorExt as _};

use super::components::text;
use super::setup::WizardCtx;
use super::setup_visuals::{pill, step_intro, wizard_primary, wizard_secondary};
use super::{MainView, WizardStep};

/// Aggregated importable OneDrive / Linux profile settings shown on the Review step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReviewImportSummary {
    pub(super) download_limit_kbps: u64,
    pub(super) upload_limit_kbps: u64,
    pub(super) exclude_count: usize,
    pub(super) has_sync_list: bool,
    pub(super) hidden_import_count: usize,
}

/// Aggregates selective sync exclusions and Linux profile settings across all
/// `selected_drives`, falling back to `selected_drive` / top-level `OneDriveFound`
/// settings when no per-profile metadata is present.
pub(super) fn summarize_review_imports(
    found: Option<&OneDriveFound>,
    selected_drives: &[DetectedDrive],
    selected_drive: Option<&DetectedDrive>,
    signed_in_email: Option<&str>,
    signed_in_personal: Option<bool>,
    secondary: bool,
) -> Option<ReviewImportSummary> {
    if secondary {
        return None;
    }
    let found = found?;

    let non_sp_drives: Vec<&DetectedDrive> = selected_drives
        .iter()
        .filter(|d| d.kind != Some(DetectedDriveKind::SharePointLibrary))
        .collect();

    let hidden_import_count = if !non_sp_drives.is_empty() {
        let mut seen: Vec<&SelectiveSyncExclusion> = Vec::new();
        for drive in &non_sp_drives {
            let email = drive
                .email
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
                .or_else(|| (non_sp_drives.len() == 1).then_some(signed_in_email).flatten());
            let personal = match drive.kind {
                Some(DetectedDriveKind::Personal) => Some(true),
                Some(DetectedDriveKind::Business) => Some(false),
                _ => (non_sp_drives.len() == 1).then_some(signed_in_personal).flatten(),
            };
            for ex in found.selective_sync_exclusions_for(email, personal) {
                if !seen.contains(&ex) {
                    seen.push(ex);
                }
            }
        }
        seen.len()
    } else if selected_drives.is_empty() {
        found
            .selective_sync_exclusions_for(signed_in_email, signed_in_personal)
            .len()
    } else {
        // Only SharePoint libraries selected: skip OneDrive-specific selective sync exclusions.
        0
    };

    let linux_profiles: Vec<&DetectedDrive> = {
        let from_batch: Vec<&DetectedDrive> = non_sp_drives.iter().copied().filter(|d| d.confdir.is_some()).collect();
        if !from_batch.is_empty() {
            from_batch
        } else {
            selected_drive
                .filter(|d| d.confdir.is_some() && d.kind != Some(DetectedDriveKind::SharePointLibrary))
                .into_iter()
                .collect()
        }
    };

    let (download_limit_kbps, upload_limit_kbps, exclude_count, has_sync_list) = if !linux_profiles.is_empty() {
        let kbps = linux_profiles
            .iter()
            .map(|d| d.rate_limit.saturating_add(1023) / 1024)
            .max()
            .unwrap_or(0);
        let excl_count: usize = linux_profiles
            .iter()
            .map(|d| d.skip_file.len() + d.skip_dir.len())
            .sum();
        let has_sync_list = linux_profiles.iter().any(|d| d.sync_list.is_some());
        (kbps, kbps, excl_count, has_sync_list)
    } else {
        (
            found.download_limit_kbps,
            found.upload_limit_kbps,
            found.exclude.len(),
            false,
        )
    };

    if download_limit_kbps > 0 || upload_limit_kbps > 0 || exclude_count > 0 || has_sync_list || hidden_import_count > 0
    {
        Some(ReviewImportSummary {
            download_limit_kbps,
            upload_limit_kbps,
            exclude_count,
            has_sync_list,
            hidden_import_count,
        })
    } else {
        None
    }
}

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

        let replaceable = found.as_ref().filter(|f| !secondary && (f.running || f.autostart));
        let signed_in_email = account.map(|a| a.email.as_ref()).filter(|e| !e.is_empty());
        let signed_in_personal = account.map(|a| a.personal);
        let import_summary = summarize_review_imports(
            found.as_ref(),
            selected_drives,
            selected_drive.as_ref(),
            signed_in_email,
            signed_in_personal,
            secondary,
        );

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
        let primary_takeover_drive = takeover_drive.as_ref().or_else(|| w.takeover_eligible_drives.first());
        let folder_summary: SharedString = if let Some(drive) = primary_takeover_drive.filter(|_| using_takeover) {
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

        if choices.folder && self.state.read(cx).supports_profile_import() {
            summary = summary.child(divider(palette)).child(row(
                IconName::FolderInput,
                text(t!("profile.title")),
                detail(text(t!("profile.next")), palette.muted),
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
                                this.accounts
                                    .update(cx, |a, cx| a.set_confirm_stop_with_unselected(next, cx));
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
                                this.state
                                    .update(cx, |s, cx| s.toggle_setup(|c| c.stop_onedrive = next, cx));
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
                            this.state
                                .update(cx, |s, cx| s.toggle_setup(|c| c.launch_at_login = next, cx));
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
                            this.state
                                .update(cx, |s, cx| s.toggle_setup(|c| c.copy_unsynced_files = next, cx));
                        });
                    },
                )),
            );
        }

        if let Some(import_summary) = import_summary {
            let mut parts = Vec::new();
            if import_summary.download_limit_kbps > 0 {
                parts.push(t!("setup.import_download", limit = import_summary.download_limit_kbps).into_owned());
            }
            if import_summary.upload_limit_kbps > 0 {
                parts.push(t!("setup.import_upload", limit = import_summary.upload_limit_kbps).into_owned());
            }
            if import_summary.exclude_count > 0 {
                parts.push(t!("setup.import_exclude", count = import_summary.exclude_count).into_owned());
            }
            if import_summary.has_sync_list {
                parts.push(t!("setup.import_sync_list").into_owned());
            }
            if import_summary.hidden_import_count > 0 {
                parts.push(t!("setup.import_hidden", count = import_summary.hidden_import_count).into_owned());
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
                            this.state
                                .update(cx, |s, cx| s.toggle_setup(|c| c.import_settings = next, cx));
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

        let cta_label = if using_takeover || (!secondary && replaceable.is_some() && will_stop_onedrive) {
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
                                this.accounts.update(cx, |a, cx| a.finish_batch_migration(name, cx))
                            })),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{summarize_review_imports, ReviewImportSummary};
    use crate::host::{DetectedDrive, DetectedDriveKind, OneDriveFound, SelectiveSyncExclusion};

    #[test]
    fn summarize_review_imports_aggregates_exclusions_across_all_selected_drives() {
        let personal = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            folder: PathBuf::from("/tmp/OneDrive"),
            ..DetectedDrive::default()
        };
        let business = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/tmp/OneDrive - Contoso"),
            ..DetectedDrive::default()
        };
        let sp = DetectedDrive {
            kind: Some(DetectedDriveKind::SharePointLibrary),
            label: "Engineering - Documents".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/tmp/Contoso/Engineering"),
            ..DetectedDrive::default()
        };
        let found = OneDriveFound {
            drives: vec![personal.clone(), business.clone(), sp.clone()],
            selective_sync_exclusions: vec![
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: None,
                    relative_path: Some("Photos".into()),
                },
                SelectiveSyncExclusion {
                    account_email: Some("alice@contoso.com".into()),
                    account_kind: Some(DetectedDriveKind::Business),
                    item_id: None,
                    relative_path: Some("Archive".into()),
                },
                SelectiveSyncExclusion {
                    account_email: Some("alice@contoso.com".into()),
                    account_kind: Some(DetectedDriveKind::Business),
                    item_id: None,
                    relative_path: Some("Old".into()),
                },
            ],
            ..OneDriveFound::default()
        };

        let summary = summarize_review_imports(
            Some(&found),
            &[personal, business, sp.clone()],
            None,
            Some("alice@outlook.com"),
            Some(true),
            false,
        )
        .unwrap();
        assert_eq!(summary.hidden_import_count, 3);

        // SharePoint-only selection skips OneDrive-specific selective sync exclusions.
        assert!(
            summarize_review_imports(Some(&found), &[sp], None, Some("alice@contoso.com"), Some(false), false,)
                .is_none()
        );

        // Secondary account never shows app-wide import toggle.
        assert!(
            summarize_review_imports(Some(&found), &[], None, Some("alice@outlook.com"), Some(true), true,).is_none()
        );
    }

    #[test]
    fn summarize_review_imports_aggregates_multi_profile_linux_settings() {
        let p1 = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive Personal".into(),
            folder: PathBuf::from("/home/alice/OneDrive"),
            confdir: Some(PathBuf::from("/home/alice/.config/onedrive")),
            rate_limit: 512 * 1024,
            skip_file: vec!["*.tmp".into()],
            skip_dir: vec!["Cache".into()],
            sync_list: Some(PathBuf::from("/home/alice/.config/onedrive/sync_list")),
            ..DetectedDrive::default()
        };
        let p2 = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive Work".into(),
            folder: PathBuf::from("/home/alice/OneDrive-Work"),
            confdir: Some(PathBuf::from("/home/alice/.config/onedrive-work")),
            rate_limit: 1024 * 1024,
            skip_file: vec!["*.bak".into(), "*.log".into()],
            skip_dir: Vec::new(),
            sync_list: None,
            ..DetectedDrive::default()
        };
        // Mirrors onedrive_linux::find_in when matched_profiles > 1 (top-level settings zeroed).
        let found = OneDriveFound {
            drives: vec![p1.clone(), p2.clone()],
            download_limit_kbps: 0,
            upload_limit_kbps: 0,
            exclude: Vec::new(),
            ..OneDriveFound::default()
        };

        let summary = summarize_review_imports(Some(&found), &[p1, p2], None, None, None, false).unwrap();
        assert_eq!(
            summary,
            ReviewImportSummary {
                download_limit_kbps: 1024,
                upload_limit_kbps: 1024,
                exclude_count: 4,
                has_sync_list: true,
                hidden_import_count: 0,
            }
        );
    }
}
