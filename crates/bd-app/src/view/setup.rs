//! Multi-step onboarding and migration wizard (Welcome, Sign-In, Detected OneDrive).

use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, scroll::ScrollableElement as _, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px,
    AnyElement, Context, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window,
};
use rust_i18n::t;

use crate::settings::Appearance;
use crate::state::{group_thousands, human_size};
use crate::theme::Tokens;
use crate::ui::{
    btn_ghost, card, divider_inset, hero_card, sample_entrance, ButtonCursorExt as _,
};

use super::components::{login_prompt, logo, service_hero_badge, service_icon, text, wordmark};
use super::setup_visuals::{render_shiny_logo, step_intro, wizard_primary};
use super::{MainView, WizardStep};

pub(super) struct WizardCtx {
    pub(super) busy: bool,
    pub(super) secondary: bool,
    pub(super) library: bool,
    pub(super) show_detected: bool,
    pub(super) file_manager: &'static str,
    pub(super) place: Option<SharedString>,
    pub(super) nameable: bool,
    pub(super) choices: crate::state::SetupChoices,
    pub(super) found: Option<crate::host::OneDriveFound>,
    pub(super) takeover_drive: Option<crate::host::DetectedDrive>,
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
            self.motion.wizard_enter_at = Instant::now();
            cx.notify();
        }
    }

    pub(super) fn render_setup(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let busy = state.busy;
        let signed_in = state.auth.signed_in;
        let found = state.migration.onedrive.clone();
        let takeover_drive = state.matching_takeover_drive();
        let choices = state.migration.setup;
        let place = state.sync.folder_place.clone();
        let library = state.auth.library;
        let secondary = state.auth.secondary;
        let supports_profile_migration = state.migration.supports_profile_migration;
        let nameable = state.sync.folder_name.is_some();
        let account = state.auth.account.clone();
        let file_manager = state.file_manager();
        let login_prompt_now = login_prompt(state);
        let show_status = busy || state.status.failed;

        let detected_drives = found.as_ref().map(|f| f.drives.clone()).unwrap_or_default();
        let show_detected = !secondary && !library && !detected_drives.is_empty();

        // Keep wizard step synced with sign-in transitions (e.g. completing OAuth in browser).
        if !signed_in {
            if !matches!(self.motion.wizard_step, WizardStep::Welcome | WizardStep::SignIn) {
                self.motion.wizard_dir = -1.0;
                self.motion.wizard_step = WizardStep::SignIn;
                self.motion.wizard_enter_at = Instant::now();
            } else if self.motion.wizard_step == WizardStep::Welcome && (secondary || library) {
                self.motion.wizard_step = WizardStep::SignIn;
            }
        } else if !self.motion.wizard_last_signed_in || matches!(self.motion.wizard_step, WizardStep::Welcome | WizardStep::SignIn) {
            self.motion.wizard_dir = 1.0;
            self.motion.wizard_step = if show_detected {
                WizardStep::Detected
            } else {
                WizardStep::Mode
            };
            self.motion.wizard_enter_at = Instant::now();
        } else if self.motion.wizard_step == WizardStep::Detected && !show_detected {
            self.motion.wizard_step = WizardStep::Mode;
        }
        self.motion.wizard_last_signed_in = signed_in;

        let steps: Vec<WizardStep> = if show_detected {
            vec![WizardStep::SignIn, WizardStep::Detected, WizardStep::Mode, WizardStep::Review]
        } else {
            vec![WizardStep::SignIn, WizardStep::Mode, WizardStep::Review]
        };
        let active_idx = steps
            .iter()
            .position(|&s| s == self.motion.wizard_step)
            .unwrap_or(0);

        let using_takeover = choices.folder && choices.take_over_in_place && takeover_drive.is_some();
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
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(logo(36.))
                    .child(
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
                        .child(
                            div()
                                .text_xs()
                                .text_color(palette.muted)
                                .truncate()
                                .child(email),
                        ),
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
                stepper = stepper.child(
                    div()
                        .flex_1()
                        .h(px(2.))
                        .rounded_full()
                        .bg(if completed {
                            palette.primary.opacity(0.65)
                        } else {
                            palette.border_subtle
                        }),
                );
            }
        }

        // Helper for small scannable pill badges inside step cards.
        let pill = |label: SharedString, fg: Hsla, bg: Hsla| {
            div()
                .px_2()
                .py_0p5()
                .rounded(px(6.))
                .bg(bg)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .whitespace_nowrap()
                .child(label)
        };


        let step_intro = |title: SharedString, subtitle: SharedString| step_intro(title, subtitle, palette);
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
            found: found.clone(),
            takeover_drive: takeover_drive.clone(),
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
                                .child(
                                    Icon::new(IconName::ChevronRight)
                                        .small()
                                        .text_color(palette.muted),
                                ),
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
                    .pb_8()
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
                        v_flex()
                            .pt_2()
                            .gap_2()
                            .items_center()
                            .child(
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
                                                    .label(text(t!("account.sign_in")))
                                                    .disabled_cursor(busy)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.update(cx, |s, cx| s.sign_in(cx))
                                                    })),
                                            ),
                                    ),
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

            WizardStep::Detected => {
                let mut list = card(palette);
                let mut warnings: Vec<String> = Vec::new();
                for (idx, drive) in detected_drives.iter().enumerate() {
                    if idx > 0 {
                        list = list.child(divider_inset(palette, 64.));
                    }
                    for w in &drive.warnings {
                        if !warnings.contains(w) {
                            warnings.push(w.clone());
                        }
                    }
                    let is_sp = drive.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary);
                    let mut badges = h_flex().gap_1p5().items_center().flex_wrap();
                    if drive.hydrated_bytes > 0 {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_local", size = human_size(drive.hydrated_bytes))),
                            palette.active_text,
                            palette.primary_soft,
                        ));
                    }
                    if drive.dehydrated_files > 0 {
                        badges = badges.child(pill(
                            text(t!("wizard.badge_cloud", count = group_thousands(drive.dehydrated_files))),
                            palette.muted,
                            palette.surface_subtle,
                        ));
                    }
                    if drive.pinned_count > 0 {
                        badges = badges.child(pill(
                            text(t!("setup.drive_pinned_count", count = drive.pinned_count)),
                            palette.muted,
                            palette.surface_subtle,
                        ));
                    }
                    list = list.child(
                        h_flex()
                            .px_4()
                            .py_3p5()
                            .gap_3()
                            .items_center()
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

                v_flex()
                    .gap_4()
                    .child(step_intro(
                        text(t!("wizard.detected_title")),
                        text(t!("wizard.detected_subtitle")),
                    ))
                    .child(list)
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
                                wizard_primary("wizard-detected-next")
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
                .relative()
                .flex_1()
                .min_h_0()
                .size_full()
                .overflow_hidden()
                .items_center()
                .justify_center()
                .child(
                    v_flex()
                        .w_full()
                        .max_w(px(520.))
                        .px_6()
                        .opacity(eased)
                        .ml(px(slide_x))
                        .child(step_content),
                )
                .child(
                    h_flex()
                        .absolute()
                        .bottom_5()
                        .left_0()
                        .right_0()
                        .justify_center()
                        .items_center()
                        .child(theme_chooser),
                )
                .into_any_element();
        }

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
                    .when(show_status, |column| column.child(self.status_line(palette, cx).px_1()))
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
