//! Multi-step onboarding and migration wizard (Welcome, Sign-In, Detected OneDrive).

use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, scroll::ScrollableElement as _, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use rust_i18n::t;

use crate::settings::Appearance;
use crate::state::human_size;
use crate::theme::Tokens;
use crate::ui::{
    animated_switch, btn_ghost, btn_secondary, card, divider, hero_card, sample_entrance, ButtonCursorExt as _,
};

use super::components::{login_prompt, logo, service_hero_badge, service_icon, text, wordmark};
use super::setup_visuals::{pill, render_shiny_logo, wizard_primary};
use super::{MainView, WizardStep};

/// Returns all drives eligible for in-place takeover on this host by combining the
/// primary `takeover_drive` (if any) with `selected_drives` that have
/// `can_take_over_in_place`, deduplicated by normalized folder path.
/// Returns an empty list on hosts where `supports_in_place_takeover` is false (e.g. macOS).
pub(crate) fn compute_takeover_eligible_drives(
    supports_in_place_takeover: bool,
    takeover_drive: Option<&crate::host::DetectedDrive>,
    selected_drives: &[crate::host::DetectedDrive],
) -> Vec<crate::host::DetectedDrive> {
    if !supports_in_place_takeover {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    if let Some(drive) = takeover_drive.filter(|d| d.can_take_over_in_place) {
        if seen.insert(crate::accounts::folder_key(&drive.folder)) {
            out.push(drive.clone());
        }
    }
    for drive in selected_drives {
        if drive.can_take_over_in_place && seen.insert(crate::accounts::folder_key(&drive.folder)) {
            out.push(drive.clone());
        }
    }
    out
}

pub(super) struct WizardCtx {
    pub(super) busy: bool,
    pub(super) secondary: bool,
    pub(super) library: bool,
    pub(super) show_detected: bool,
    pub(super) file_manager: &'static str,
    pub(super) place: Option<SharedString>,
    pub(super) nameable: bool,
    pub(super) choices: crate::state::SetupChoices,
    pub(super) account: Option<crate::state::Account>,
    pub(super) found: Option<crate::host::OneDriveFound>,
    pub(super) selected_drive: Option<crate::host::DetectedDrive>,
    pub(super) takeover_drive: Option<crate::host::DetectedDrive>,
    pub(super) takeover_eligible_drives: Vec<crate::host::DetectedDrive>,
    pub(super) detected_drives: Vec<crate::host::DetectedDrive>,
    pub(super) selected_drives: Vec<crate::host::DetectedDrive>,
    pub(super) all_drives_selected: bool,
    pub(super) confirm_stop_partial: bool,
    pub(super) needs_folder_access: bool,
    pub(super) settings_import_unavailable: bool,
    pub(super) using_takeover: bool,
    pub(super) can_migrate_setup: bool,
}

impl MainView {
    pub(super) fn set_wizard_step(&mut self, next: WizardStep, cx: &mut Context<Self>) {
        if self.motion.wizard_step != next {
            self.motion.wizard_dir = if next.ordinal() >= self.motion.wizard_step.ordinal() {
                1.0
            } else {
                -1.0
            };
            self.motion.wizard_step = next;
            let now = Instant::now();
            self.motion.wizard_enter_at = now;
            if next == WizardStep::Welcome {
                self.motion.wizard_bg_started_at = now;
            }
            cx.notify();
        }
    }

    pub(super) fn render_setup(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (active_auth_entity, active_auth_email, migration_running) = {
            let accounts_ref = self.accounts.read(cx);
            let active = accounts_ref.migration.active_auth.as_ref();
            (
                active.map(|a| a.entity.clone()),
                active.and_then(|a| a.expected_email.clone()),
                accounts_ref.migration.running,
            )
        };
        let (active_auth_busy, active_auth_prompt, active_auth_failed) = active_auth_entity
            .as_ref()
            .map(|entity| {
                let auth_state = entity.read(cx);
                (auth_state.busy, login_prompt(auth_state), auth_state.status.failed)
            })
            .unwrap_or((false, None, false));
        if let Some(ref prompt) = active_auth_prompt {
            self.motion.last_login_prompt = Some(prompt.clone());
        }

        let state = self.state.read(cx);
        let busy = state.busy || active_auth_busy || migration_running;
        let signed_in = state.auth.signed_in;
        let found = state.migration.onedrive.clone();
        let selected_drive = state.selected_migration_drive();
        let takeover_drive = state.matching_takeover_drive();
        let supports_in_place_takeover = state.migration.supports_in_place_takeover;
        let choices = state.migration.setup;
        let place = state.sync.folder_place.clone();
        let library = state.auth.library;
        let secondary = state.auth.secondary;
        let supports_profile_migration = state.migration.supports_profile_migration;
        let nameable = state.sync.folder_name.is_some();
        let account = state.auth.account.clone();
        let file_manager = state.file_manager();
        let login_hint = state.preferred_login_hint();
        let login_prompt_now = login_prompt(state).or_else(|| active_auth_prompt.clone());
        let show_status = busy || state.status.failed || active_auth_failed;

        let detected_drives = found
            .as_ref()
            .map(|f| self.accounts.read(cx).unmigrated_detected_drives(f, cx))
            .unwrap_or_default();
        let (selected_drives, all_drives_selected, confirm_stop_partial) = {
            let accounts_ref = self.accounts.read(cx);
            let selected = accounts_ref.migration.selected_drives(&detected_drives);
            let all_sel = accounts_ref.migration.all_selected(&detected_drives);
            (selected, all_sel, accounts_ref.migration.confirm_stop_with_unselected)
        };
        let needs_folder_access = found.as_ref().is_some_and(|f| f.needs_folder_access);
        let settings_import_unavailable = !secondary && found.as_ref().is_some_and(|f| f.settings_import_unavailable);
        let show_detected = !library && (!detected_drives.is_empty() || (!secondary && needs_folder_access));

        // Keep wizard step synced with sign-in transitions (e.g. completing OAuth in browser).
        if !signed_in {
            self.motion.wizard_seen_detected = false;
            if !matches!(self.motion.wizard_step, WizardStep::Welcome | WizardStep::SignIn) {
                self.motion.wizard_dir = -1.0;
                self.motion.wizard_step = WizardStep::SignIn;
                self.motion.wizard_enter_at = Instant::now();
            } else if self.motion.wizard_step == WizardStep::Welcome && (secondary || library) {
                self.motion.wizard_step = WizardStep::SignIn;
            }
        } else if !self.motion.wizard_last_signed_in
            || matches!(self.motion.wizard_step, WizardStep::Welcome | WizardStep::SignIn)
        {
            self.motion.wizard_dir = 1.0;
            self.motion.wizard_step = if show_detected {
                WizardStep::Detected
            } else {
                WizardStep::Mode
            };
            self.motion.wizard_enter_at = Instant::now();
        } else if self.motion.wizard_step == WizardStep::Detected && !show_detected {
            self.motion.wizard_step = WizardStep::Mode;
        } else if self.motion.wizard_step == WizardStep::Mode && show_detected && !self.motion.wizard_seen_detected {
            // If OneDrive/SharePoint discovery finished right after sign-in landed on Mode,
            // bring the user to the Detected step once so they can review all discovered drives.
            self.motion.wizard_dir = 1.0;
            self.motion.wizard_step = WizardStep::Detected;
            self.motion.wizard_enter_at = Instant::now();
        }
        if self.motion.wizard_step == WizardStep::Detected {
            self.motion.wizard_seen_detected = true;
        }
        self.motion.wizard_last_signed_in = signed_in;

        let steps: Vec<WizardStep> = if show_detected {
            vec![
                WizardStep::SignIn,
                WizardStep::Detected,
                WizardStep::Mode,
                WizardStep::Review,
            ]
        } else {
            vec![WizardStep::SignIn, WizardStep::Mode, WizardStep::Review]
        };
        let active_idx = steps.iter().position(|&s| s == self.motion.wizard_step).unwrap_or(0);

        let takeover_eligible_drives =
            compute_takeover_eligible_drives(supports_in_place_takeover, takeover_drive.as_ref(), &selected_drives);
        let using_takeover = choices.folder && choices.take_over_in_place && !takeover_eligible_drives.is_empty();
        let can_migrate_setup = !using_takeover
            && supports_profile_migration
            && !secondary
            && !library
            && choices.folder
            && found.as_ref().is_some_and(|f| !f.redirected.is_empty());

        // Compact header: brand logo + title + signed-in account pill.
        let account_email: Option<SharedString> = account.as_ref().and_then(|a| {
            if !a.email.is_empty() {
                Some(a.email.clone())
            } else if !a.name.is_empty() {
                Some(a.name.clone())
            } else {
                None
            }
        });
        let header = h_flex()
            .w_full()
            .gap_3()
            .items_center()
            .justify_between()
            .child(
                h_flex().gap_3().items_center().child(logo(36.)).child(
                    div()
                        .text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.fg)
                        .child(text(if library {
                            t!("library.add")
                        } else if secondary {
                            t!("accounts.add")
                        } else {
                            t!("setup.title")
                        })),
                ),
            )
            .when_some(account_email.filter(|_| signed_in), |bar, email| {
                bar.child(
                    h_flex()
                        .max_w(px(230.))
                        .px_2p5()
                        .py_1()
                        .gap_1p5()
                        .items_center()
                        .rounded_full()
                        .bg(palette.surface)
                        .border_1()
                        .border_color(palette.border_subtle)
                        .child(
                            Icon::new(IconName::CircleCheck)
                                .xsmall()
                                .text_color(palette.success)
                                .flex_none(),
                        )
                        .child(div().text_xs().text_color(palette.muted).truncate().child(email)),
                )
            });

        // Clean horizontal progress stepper with clickable back-navigation for completed steps.
        let mut stepper = h_flex().w_full().items_center().gap_2();
        for (idx, &step_kind) in steps.iter().enumerate() {
            let completed = idx < active_idx;
            let active = idx == active_idx;
            let clickable = completed && step_kind != WizardStep::SignIn && !busy;
            let circle = div()
                .size(px(22.))
                .flex_none()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .when(completed || active, |c| {
                    c.bg(palette.primary).text_color(gpui_kit::white())
                })
                .when(!completed && !active, |c| {
                    c.bg(palette.surface_subtle)
                        .border_1()
                        .border_color(palette.border)
                        .text_color(palette.muted)
                })
                .child(if completed {
                    Icon::new(IconName::Check)
                        .xsmall()
                        .text_color(gpui_kit::white())
                        .into_any_element()
                } else {
                    div().child(format!("{}", idx + 1)).into_any_element()
                });

            let step_item = h_flex()
                .id(("wizard-stepper", idx))
                .gap_1p5()
                .items_center()
                .flex_none()
                .when(clickable, |el| {
                    el.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| {
                        this.set_wizard_step(step_kind, cx);
                    }))
                })
                .child(circle)
                .child(
                    div()
                        .text_xs()
                        .whitespace_nowrap()
                        .when(active, |l| l.font_weight(FontWeight::SEMIBOLD).text_color(palette.fg))
                        .when(!active, |l| l.font_weight(FontWeight::MEDIUM).text_color(palette.muted))
                        .child(text(t!(step_kind.label_key()))),
                );
            stepper = stepper.child(step_item);

            if idx + 1 < steps.len() {
                stepper = stepper.child(div().flex_1().h(px(2.)).rounded_full().bg(if completed {
                    palette.primary.opacity(0.65)
                } else {
                    palette.border_subtle
                }));
            }
        }

        let wizard_primary = |id: &'static str| wizard_primary(id, palette);
        let wizard_ctx = WizardCtx {
            busy,
            secondary,
            library,
            show_detected,
            file_manager,
            place: place.clone(),
            nameable,
            choices,
            account: account.clone(),
            found: found.clone(),
            selected_drive: selected_drive.clone(),
            takeover_drive: takeover_drive.clone(),
            takeover_eligible_drives,
            detected_drives: detected_drives.clone(),
            selected_drives: selected_drives.clone(),
            all_drives_selected,
            confirm_stop_partial,
            needs_folder_access,
            settings_import_unavailable,
            using_takeover,
            can_migrate_setup,
        };
        // ---- Step body --------------------------------------------------
        let is_welcome = self.motion.wizard_step == WizardStep::Welcome;
        let reduce_motion = cx.reduce_motion();
        let started_at = self.motion.wizard_bg_started_at;
        let step_content: AnyElement = match self.motion.wizard_step {
            WizardStep::Welcome => {
                let greeting = if show_detected {
                    text(t!("wizard.welcome_detected"))
                } else {
                    text(t!("wizard.welcome_subtitle"))
                };

                let icon_side: f32 = if show_detected { 68. } else { 78. };
                let shiny_logo = render_shiny_logo(icon_side, palette, started_at, reduce_motion);

                let emblem: AnyElement = if show_detected {
                    h_flex()
                        .gap_4()
                        .items_center()
                        .child(div().opacity(0.72).child(service_hero_badge(false, 52., palette)))
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(div().size(px(4.)).rounded_full().bg(palette.muted.opacity(0.35)))
                                .child(div().size(px(4.)).rounded_full().bg(palette.muted.opacity(0.60)))
                                .child(Icon::new(IconName::ChevronRight).small().text_color(palette.muted)),
                        )
                        .child(shiny_logo)
                        .into_any_element()
                } else {
                    shiny_logo.into_any_element()
                };

                let mut drive_chips = h_flex().gap_2().items_center().justify_center().flex_wrap();
                for drive in detected_drives.iter().take(3) {
                    let is_sp = drive.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary);
                    drive_chips = drive_chips.child(
                        h_flex()
                            .px_3()
                            .py_1p5()
                            .gap_2()
                            .items_center()
                            .rounded(px(9.))
                            .bg(palette.surface)
                            .border_1()
                            .border_color(palette.border)
                            .when(!palette.dark, |el| el.shadow_xs())
                            .child(service_icon(is_sp, 16.))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.fg)
                                    .child(drive.label.clone()),
                            )
                            .when(drive.hydrated_bytes > 0, |chip| {
                                chip.child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.muted)
                                        .child(human_size(drive.hydrated_bytes)),
                                )
                            }),
                    );
                }

                v_flex()
                    .w_full()
                    .gap_6()
                    .items_center()
                    .child(emblem)
                    .child(
                        v_flex()
                            .max_w(px(400.))
                            .gap_3()
                            .items_center()
                            .child(wordmark(32., palette))
                            .child(
                                div()
                                    .text_base()
                                    .text_color(palette.muted)
                                    .text_center()
                                    .child(greeting),
                            ),
                    )
                    .when(show_detected, |col| col.child(drive_chips))
                    .child(
                        v_flex().pt_2().gap_2().items_center().child(
                            wizard_primary("wizard-welcome-start")
                                .h(px(40.))
                                .px_8()
                                .rounded(px(10.))
                                .label(text(t!("wizard.get_started")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_wizard_step(WizardStep::SignIn, cx);
                                })),
                        ),
                    )
                    .into_any_element()
            }

            WizardStep::SignIn => {
                let requesting_code = busy && login_prompt_now.is_none();
                let sign_in_label = match login_hint.as_deref() {
                    Some(email) => text(t!("wizard.signin_hint_btn", email = email)),
                    None => text(t!("account.sign_in")),
                };
                v_flex()
                    .gap_4()
                    .child(
                        hero_card(palette)
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_6()
                                    .py_8()
                                    .gap_5()
                                    .items_center()
                                    .child(service_hero_badge(library, 56., palette))
                                    .child(
                                        div()
                                            .text_lg()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(palette.fg)
                                            .child(text(t!("wizard.signin_title"))),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .flex_wrap()
                                            .justify_center()
                                            .when(requesting_code, |bar| {
                                                bar.child(
                                                    btn_ghost("setup-cancel-request", palette, cx)
                                                        .label(text(t!("action.cancel")))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.state.update(cx, |s, cx| s.cancel_sign_in(cx));
                                                        })),
                                                )
                                            })
                                            .child(
                                                wizard_primary("setup-sign-in")
                                                    .px_6()
                                                    .label(sign_in_label)
                                                    .disabled_cursor(busy)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.update(cx, |s, cx| s.sign_in(cx))
                                                    })),
                                            )
                                            .when(!busy, |bar| {
                                                bar.child(
                                                    btn_ghost("setup-sign-in-device-code", palette, cx)
                                                        .label(text(t!("account.sign_in_device_code")))
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            this.state
                                                                .update(cx, |s, cx| s.sign_in_with_device_code(cx))
                                                        })),
                                                )
                                            }),
                                    )
                                    .when(login_hint.is_some() && !requesting_code, |col| {
                                        col.child(
                                            btn_ghost("setup-sign-in-different", palette, cx)
                                                .label(text(t!("wizard.signin_different")))
                                                .disabled_cursor(busy)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| s.sign_in_different_account(cx))
                                                })),
                                        )
                                    }),
                            )
                            .children(self.render_login_box(
                                "setup-login-code-presence",
                                login_prompt_now,
                                palette,
                                true,
                                window,
                                cx,
                            )),
                    )
                    .when(secondary && !library, |col| {
                        let (staged_import, import_err, discovered_folders, signed_owner_email) = {
                            let accounts_ref = self.accounts.read(cx);
                            let owner_email = accounts_ref
                                .list
                                .iter()
                                .filter_map(|e| {
                                    let s = e.read(cx);
                                    (!s.auth.library && s.auth.signed_in)
                                        .then(|| s.auth.account.as_ref().map(|a| a.email.to_string()))
                                        .flatten()
                                })
                                .next();
                            (
                                accounts_ref.folder_import.clone(),
                                accounts_ref.folder_import_error.clone(),
                                accounts_ref.importable_db_folders.clone(),
                                owner_email,
                            )
                        };
                        let mut import_body = v_flex().w_full().p_4().gap_3().child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(palette.fg)
                                        .child(text(t!("import_folder.title"))),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.muted)
                                        .child(text(t!("import_folder.subtitle"))),
                                ),
                        );

                        if let Some(candidate) = staged_import {
                            let is_sp = candidate.is_sharepoint_library;
                            let can_confirm = !busy && candidate.has_cloud_target();
                            let show_in_place_toggle = supports_in_place_takeover && candidate.folder.is_dir() && is_sp;
                            let mut pills_row = h_flex().gap_1p5().items_center().flex_wrap();
                            if candidate.db_path.is_some() {
                                pills_row = pills_row.child(pill(
                                    text(t!("import_folder.db_matched")),
                                    palette.success,
                                    palette.success.opacity(0.14),
                                ));
                            } else {
                                pills_row = pills_row.child(pill(
                                    text(t!("import_folder.db_missing")),
                                    palette.warning,
                                    palette.warning.opacity(0.14),
                                ));
                            }
                            if let Some(ref email) = signed_owner_email {
                                if is_sp {
                                    pills_row = pills_row.child(pill(
                                        text(t!("import_folder.via_account", email = email.as_str())),
                                        palette.muted,
                                        palette.surface_subtle,
                                    ));
                                }
                            }
                            import_body = import_body
                                .child(divider(palette))
                                .child(
                                    h_flex()
                                        .gap_3()
                                        .items_start()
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
                                                        .child(candidate.label.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.muted)
                                                        .truncate()
                                                        .child(candidate.folder.display().to_string()),
                                                )
                                                .when_some(candidate.web_url.clone(), |c, url| {
                                                    c.child(
                                                        div().text_xs().text_color(palette.muted).truncate().child(url),
                                                    )
                                                })
                                                .child(pills_row),
                                        ),
                                )
                                .when(show_in_place_toggle, |c| {
                                    let accounts = self.accounts.clone();
                                    c.child(
                                        h_flex()
                                            .pt_1()
                                            .gap_3()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.fg)
                                                    .child(text(t!("import_folder.in_place_toggle"))),
                                            )
                                            .child(animated_switch(
                                                "import-folder-inplace-switch",
                                                candidate.in_place,
                                                busy,
                                                palette,
                                                window,
                                                cx,
                                                move |next, _, cx| {
                                                    accounts.update(cx, |a, cx| {
                                                        a.toggle_folder_import_in_place(next, cx);
                                                    });
                                                },
                                            )),
                                    )
                                })
                                .when_some(import_err, |c, err| {
                                    c.child(div().text_xs().text_color(palette.danger).child(err))
                                })
                                .child(
                                    h_flex()
                                        .pt_1()
                                        .gap_2()
                                        .items_center()
                                        .flex_wrap()
                                        .child(
                                            wizard_primary("import-confirm")
                                                .px_4()
                                                .label(text(t!("import_folder.confirm")))
                                                .disabled_cursor(!can_confirm)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.accounts.update(cx, |a, cx| a.confirm_folder_import(cx));
                                                })),
                                        )
                                        .when(candidate.db_path.is_none(), |bar| {
                                            bar.child(
                                                btn_secondary("import-pick-db")
                                                    .label(text(t!("import_folder.pick_db")))
                                                    .disabled_cursor(busy)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.accounts.update(cx, |a, cx| a.pick_onedrive_db_file(cx));
                                                    })),
                                            )
                                        })
                                        .child(
                                            btn_ghost("import-cancel", palette, cx)
                                                .label(text(t!("action.cancel")))
                                                .disabled_cursor(busy)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.accounts.update(cx, |a, cx| a.cancel_folder_import(cx));
                                                })),
                                        ),
                                );
                        } else {
                            for (idx, cand) in discovered_folders.into_iter().take(4).enumerate() {
                                let select_cand = cand.clone();
                                let is_sp = cand.is_sharepoint_library;
                                import_body = import_body.child(divider(palette)).child(
                                    h_flex()
                                        .gap_3()
                                        .items_center()
                                        .child(service_hero_badge(is_sp, 32., palette))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(palette.fg)
                                                        .truncate()
                                                        .child(cand.label.clone()),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(palette.muted)
                                                        .truncate()
                                                        .child(cand.folder.display().to_string()),
                                                ),
                                        )
                                        .when(cand.db_path.is_some(), |r| {
                                            r.child(pill(
                                                text(t!("import_folder.db_badge")),
                                                palette.success,
                                                palette.success.opacity(0.14),
                                            ))
                                        })
                                        .child(
                                            btn_secondary(("import-select-candidate", idx))
                                                .label(text(t!("import_folder.select")))
                                                .disabled_cursor(busy)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let c = select_cand.clone();
                                                    this.accounts.update(cx, |a, cx| a.select_importable_folder(c, cx));
                                                })),
                                        ),
                                );
                            }
                            if let Some(err) = import_err {
                                import_body = import_body.child(div().text_xs().text_color(palette.danger).child(err));
                            }
                            import_body = import_body.child(
                                h_flex().pt_1().child(
                                    btn_secondary("import-pick-folder")
                                        .label(text(t!("import_folder.pick_folder")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts.update(cx, |a, cx| a.pick_existing_onedrive_folder(cx));
                                        })),
                                ),
                            );
                        }

                        col.child(card(palette).child(import_body))
                    })
                    .when(!secondary && !library, |col| {
                        col.child(
                            h_flex().pt_1().child(
                                btn_ghost("wizard-signin-back", palette, cx)
                                    .disabled_cursor(busy)
                                    .label(text(t!("wizard.back")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_wizard_step(WizardStep::Welcome, cx);
                                    })),
                            ),
                        )
                    })
                    .into_any_element()
            }

            WizardStep::Detected => self.render_setup_detected(&wizard_ctx, palette, window, cx),

            WizardStep::Mode => self.render_setup_mode(&wizard_ctx, palette, window, cx),
            WizardStep::Review => self.render_setup_review(&wizard_ctx, palette, window, cx),
        };

        let eased = sample_entrance(self.motion.wizard_enter_at, 180, window, cx);
        let slide_x = (1.0 - eased) * 14.0 * self.motion.wizard_dir;

        if is_welcome {
            let appearance_idx = match self.app.read(cx).settings.appearance {
                Appearance::System => 0,
                Appearance::Light => 1,
                Appearance::Dark => 2,
            };
            let theme_chooser = self.render_icon_theme_picker(appearance_idx, palette, window, cx);

            return v_flex()
                .flex_1()
                .min_h_0()
                .size_full()
                .overflow_y_scrollbar()
                .child(
                    v_flex()
                        .w_full()
                        .min_h_full()
                        .items_center()
                        .justify_center()
                        .px_6()
                        .py_6()
                        .gap_6()
                        .child(
                            v_flex()
                                .w_full()
                                .max_w(px(520.))
                                .opacity(eased)
                                .ml(px(slide_x))
                                .child(step_content),
                        )
                        .child(
                            h_flex()
                                .flex_none()
                                .justify_center()
                                .items_center()
                                .child(theme_chooser),
                        ),
                )
                .into_any_element();
        }

        let show_migration_auth_step = matches!(self.motion.wizard_step, WizardStep::Detected | WizardStep::Review);
        let migration_auth_panel: Option<AnyElement> = if show_migration_auth_step {
            let login_box_target = active_auth_entity.as_ref().unwrap_or(&self.state);
            let login_box = self.render_login_box_for(
                login_box_target,
                "wizard-migration-login-box",
                active_auth_prompt.clone(),
                palette,
                false,
                window,
                cx,
            );
            let auth_requesting = active_auth_entity.is_some() && active_auth_busy && active_auth_prompt.is_none();
            if login_box.is_some() || auth_requesting {
                let cancel_target = active_auth_entity.clone();
                Some(
                    v_flex()
                        .gap_2()
                        .when(auth_requesting, |col| {
                            col.child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .px_1()
                                    .child(
                                        div().flex_1().min_w_0().text_xs().text_color(palette.muted).children(
                                            active_auth_email
                                                .as_deref()
                                                .map(|email| text(t!("wizard.batch_sign_in_required", email = email))),
                                        ),
                                    )
                                    .when_some(cancel_target.clone(), |bar, target| {
                                        bar.child(
                                            btn_ghost("wizard-migration-cancel-request", palette, cx)
                                                .label(text(t!("action.cancel")))
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    target.update(cx, |s, cx| s.cancel_sign_in(cx));
                                                })),
                                        )
                                    }),
                            )
                        })
                        .children(login_box)
                        .into_any_element(),
                )
            } else {
                None
            }
        } else {
            None
        };
        let status_source = match (&active_auth_entity, show_migration_auth_step) {
            (Some(auth_entity), true) if active_auth_busy || active_auth_failed => auth_entity.clone(),
            _ => self.state.clone(),
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(520.))
                    .px_6()
                    .pt_8()
                    .pb_6()
                    .gap_6()
                    .child(header)
                    .child(stepper)
                    .child(div().opacity(eased).ml(px(slide_x)).child(step_content))
                    .children(migration_auth_panel)
                    .when(show_status, |column| {
                        column.child(self.status_line_for(&status_source, palette, cx).px_1())
                    })
                    .when(!secondary && !library && signed_in, |column| {
                        column.child(
                            h_flex().w_full().justify_center().pt_1().child(
                                btn_ghost("wizard-skip", palette, cx)
                                    .disabled_cursor(busy)
                                    .label(text(t!("wizard.skip")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.skip_setup(cx));
                                    })),
                            ),
                        )
                    })
                    .when(secondary, |column| {
                        column.child(
                            h_flex().child(
                                btn_ghost("setup-cancel", palette, cx)
                                    .disabled_cursor(busy)
                                    .label(text(if library {
                                        t!("library.cancel_add")
                                    } else {
                                        t!("accounts.cancel_add")
                                    }))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        // Signed in or not, nothing of it is kept.
                                        this.accounts.update(cx, |accounts, cx| {
                                            let index = accounts.current;
                                            accounts.forget(index, cx)
                                        });
                                    })),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }
}
