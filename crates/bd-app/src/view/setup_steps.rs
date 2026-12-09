//! Onboarding wizard Mode and Review steps.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, input::Input, v_flex};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window,
};
use rust_i18n::t;

use crate::state::human_size;
use crate::theme::Tokens;
use crate::ui::{
    animated_switch, btn_ghost, card, detail, divider, row, ButtonCursorExt as _,
};

use super::components::{animated_disclosure, text};
use super::setup::WizardCtx;
use super::setup_visuals::{pill, step_intro, wizard_primary, wizard_secondary};
use super::{MainView, WizardStep};

impl MainView {
    pub(super) fn render_setup_mode(
        &mut self,
        w: &WizardCtx,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let step_intro_p = |title, subtitle| step_intro(title, subtitle, palette);
        let wizard_primary_p = |id| wizard_primary(id, palette);
        let wizard_secondary_p = |id| wizard_secondary(id, palette);
        let (busy, _secondary, library, show_detected, file_manager, nameable, choices, can_migrate_setup) = (
            w.busy, w.secondary, w.library, w.show_detected, w.file_manager, w.nameable, w.choices, w.can_migrate_setup,
        );
        let place = w.place.clone();
        let found = w.found.clone();
        let takeover_drive = w.takeover_drive.clone();
                let radio_dot = |selected: bool| {
                    div()
                        .size(px(18.))
                        .mt_0p5()
                        .flex_none()
                        .rounded_full()
                        .border_2()
                        .border_color(if selected { palette.primary } else { palette.border_strong })
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |dot| {
                            dot.child(div().size(px(8.)).rounded_full().bg(palette.primary))
                        })
                };

                let new_folder_controls = |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    let has_kfm = can_migrate_setup;
                    let kfm_folders = found
                        .as_ref()
                        .map(|f| crate::state::format_profile_folders(&f.redirected))
                        .unwrap_or_default();
                    let mut box_col = v_flex().gap_3().pt_3();
                    if nameable {
                        let folder_name = this.ensure_folder_name(window, cx);
                        box_col = box_col.child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .child(
                                    div()
                                        .w(px(84.))
                                        .flex_none()
                                        .text_xs()
                                        .text_color(palette.muted)
                                        .child(text(t!("setup.folder_name"))),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&folder_name).disabled(busy)),
                                ),
                        );
                    }
                    if let Some(p) = place.as_ref().filter(|_| nameable) {
                        box_col = box_col.child(
                            h_flex()
                                .gap_3()
                                .items_center()
                                .child(
                                    div()
                                        .w(px(84.))
                                        .flex_none()
                                        .text_xs()
                                        .text_color(palette.muted)
                                        .child(text(t!("setup.folder_place"))),
                                )
                                .child(div().flex_1().min_w_0().text_sm().truncate().child(p.clone()))
                                .child(
                                    wizard_secondary_p("setup-place")
                                        .h(px(32.))
                                        .label(text(t!("setup.change_place")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.choose_folder_place(cx));
                                        })),
                                ),
                        );
                    }
                    if has_kfm {
                        let view = cx.entity().clone();
                        box_col = box_col.child(
                            h_flex()
                                .pt_1()
                                .gap_3()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.fg)
                                        .child(text(t!("wizard.move_kfm_short", folders = kfm_folders))),
                                )
                                .child(animated_switch(
                                    "wizard-kfm-switch",
                                    choices.migrate_folders,
                                    busy,
                                    palette,
                                    window,
                                    cx,
                                    move |next, _, cx| {
                                        view.update(cx, |this, cx| {
                                            this.state.update(cx, |s, cx| {
                                                s.toggle_setup(|c| c.migrate_folders = next, cx)
                                            });
                                        });
                                    },
                                )),
                        );
                    }
                    box_col.into_any_element()
                };

                let mode_cards: AnyElement = if let Some(ref drive) = takeover_drive {
                    let inplace_selected = choices.take_over_in_place;
                    let new_selected = !inplace_selected;
                    let has_extra_new_controls = nameable || can_migrate_setup;

                    let mut inplace_tags = h_flex().gap_1p5().items_center().flex_wrap().pt_1();
                    if cfg!(target_os = "linux") {
                        inplace_tags = inplace_tags.child(pill(
                            text(t!("wizard.tag_backup_safe")),
                            palette.active_text,
                            palette.primary_soft,
                        ));
                    } else if drive.hydrated_bytes > 0 {
                        inplace_tags = inplace_tags.child(pill(
                            text(t!("wizard.tag_keep_local", size = human_size(drive.hydrated_bytes))),
                            palette.active_text,
                            palette.primary_soft,
                        ));
                    }
                    inplace_tags = inplace_tags
                        .child(pill(
                            text(t!("wizard.tag_disables_od")),
                            palette.muted,
                            palette.surface_subtle,
                        ))
                        .child(pill(
                            text(t!("wizard.tag_reversible")),
                            palette.muted,
                            palette.surface_subtle,
                        ));

                    let card_inplace = div()
                        .id("wizard-mode-inplace")
                        .p_4()
                        .rounded(px(12.))
                        .border_1()
                        .cursor_pointer()
                        .when(inplace_selected, |c| {
                            c.border_color(palette.primary)
                                .bg(palette.primary.opacity(if palette.dark { 0.12 } else { 0.05 }))
                        })
                        .when(!inplace_selected, |c| {
                            c.border_color(palette.border)
                                .bg(palette.surface)
                                .hover(|s| s.border_color(palette.border_strong))
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| {
                                s.toggle_setup(
                                    |c| {
                                        c.folder = true;
                                        c.take_over_in_place = true;
                                    },
                                    cx,
                                )
                            });
                        }))
                        .child(
                            h_flex()
                                .gap_3()
                                .items_start()
                                .child(radio_dot(inplace_selected))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .flex_wrap()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(palette.fg)
                                                        .child(text(t!("wizard.mode_inplace_title"))),
                                                )
                                                .child(pill(
                                                    text(t!("wizard.recommended")),
                                                    palette.active_text,
                                                    palette.primary_soft,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .child(text(t!(
                                                    "wizard.mode_inplace_sub",
                                                    path = drive.folder.display().to_string()
                                                ))),
                                        )
                                        .child(inplace_tags),
                                ),
                        );

                    let extra_disclosure = if has_extra_new_controls {
                        let extra_el = new_folder_controls(self, window, cx);
                        animated_disclosure("wizard-new-folder-extra", new_selected, window, cx, move |_| extra_el)
                    } else {
                        None
                    };

                    let card_new = div()
                        .id("wizard-mode-new")
                        .p_4()
                        .rounded(px(12.))
                        .border_1()
                        .cursor_pointer()
                        .when(new_selected, |c| {
                            c.border_color(palette.primary)
                                .bg(palette.primary.opacity(if palette.dark { 0.12 } else { 0.05 }))
                        })
                        .when(!new_selected, |c| {
                            c.border_color(palette.border)
                                .bg(palette.surface)
                                .hover(|s| s.border_color(palette.border_strong))
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| {
                                s.toggle_setup(
                                    |c| {
                                        c.folder = true;
                                        c.take_over_in_place = false;
                                    },
                                    cx,
                                )
                            });
                        }))
                        .child(
                            h_flex()
                                .gap_3()
                                .items_start()
                                .child(radio_dot(new_selected))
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
                                                .child(text(t!("wizard.mode_new_title"))),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .child(text(t!("wizard.mode_new_sub"))),
                                        )
                                        .children(extra_disclosure),
                                ),
                        );

                    v_flex().gap_3().child(card_inplace).child(card_new).into_any_element()
                } else {
                    let view = cx.entity().clone();
                    let extra_el = (nameable || can_migrate_setup).then(|| new_folder_controls(self, window, cx));
                    card(palette)
                        .child(
                            row(
                                IconName::Folder,
                                text(t!("setup.folder_title", app = file_manager)),
                                detail(text(t!("setup.folder_detail")), palette.muted),
                                palette,
                            )
                            .child(animated_switch(
                                "wizard-simple-folder",
                                choices.folder,
                                busy,
                                palette,
                                window,
                                cx,
                                move |next, _, cx| {
                                    view.update(cx, |this, cx| {
                                        this.state.update(cx, |s, cx| s.toggle_setup(|c| c.folder = next, cx));
                                    });
                                },
                            )),
                        )
                        .when_some(extra_el.filter(|_| choices.folder), |c, el| {
                            c.child(divider(palette))
                                .child(div().px_4().pb_4().child(el))
                        })
                        .into_any_element()
                };

                let intro_title = if takeover_drive.is_some() {
                    text(t!("wizard.mode_title"))
                } else {
                    text(t!("wizard.mode_title_simple"))
                };
                let intro_sub = if takeover_drive.is_some() {
                    text(t!("wizard.mode_subtitle"))
                } else {
                    text(t!("wizard.mode_subtitle_simple"))
                };

                let back_button: AnyElement = if show_detected {
                    wizard_secondary_p("wizard-mode-back")
                        .px_4()
                        .label(text(t!("wizard.back")))
                        .disabled_cursor(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.set_wizard_step(WizardStep::Detected, cx);
                        }))
                        .into_any_element()
                } else if !library {
                    btn_ghost("wizard-mode-switch-account", palette, cx)
                        .disabled_cursor(busy)
                        .label(text(t!("setup.switch_account")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.sign_out(cx));
                        }))
                        .into_any_element()
                } else {
                    div().into_any_element()
                };

                v_flex()
                    .gap_4()
                    .child(step_intro_p(intro_title, intro_sub))
                    .child(mode_cards)
                    .child(
                        h_flex()
                            .pt_2()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(back_button)
                            .child(
                                wizard_primary_p("wizard-mode-next")
                                    .px_5()
                                    .label(text(t!("wizard.continue")))
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_wizard_step(WizardStep::Review, cx);
                                    })),
                            ),
                    )
                    .into_any_element()
    }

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
        let (busy, secondary, _library, file_manager, nameable, choices, using_takeover, can_migrate_setup) = (
            w.busy, w.secondary, w.library, w.file_manager, w.nameable, w.choices, w.using_takeover, w.can_migrate_setup,
        );
        let place = w.place.clone();
        let found = w.found.clone();
        let takeover_drive = w.takeover_drive.clone();
        let replaceable = found.as_ref().filter(|f| !secondary && (f.running || f.autostart));
        let importable = found
            .as_ref()
            .filter(|_| !secondary)
            .filter(|f| f.download_limit_kbps > 0 || f.upload_limit_kbps > 0 || !f.exclude.is_empty());
                let typed_name = self
                    .inputs
                    .folder_name
                    .as_ref()
                    .map(|(i, _)| i.read(cx).value().trim().to_string())
                    .unwrap_or_else(|| {
                        self.inputs.synced_folder_name
                            .clone()
                            .unwrap_or_else(|| "BetterDrive".into())
                            .to_string()
                    });
                let folder_summary: SharedString = if let Some(drive) = takeover_drive.as_ref().filter(|_| using_takeover) {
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
                            pill(text(t!("wizard.pill_inplace")), palette.active_text, palette.primary_soft)
                        } else {
                            pill(text(t!("wizard.pill_new_folder")), palette.muted, palette.surface_subtle)
                        })
                    }),
                );

                if !secondary && can_migrate_setup && choices.migrate_folders && !using_takeover {
                    let kfm_folders = found
                        .as_ref()
                        .map(|f| crate::state::format_profile_folders(&f.redirected))
                        .unwrap_or_default();
                    summary = summary.child(divider(palette)).child(
                        row(
                            IconName::FolderInput,
                            text(t!("wizard.review_kfm")),
                            detail(text(t!("wizard.move_kfm_short", folders = kfm_folders)), palette.muted),
                            palette,
                        ),
                    );
                }

                if !secondary && (using_takeover || replaceable.is_some()) {
                    summary = summary.child(divider(palette));
                    if using_takeover {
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

                if let Some(found) = importable {
                    let mut parts = Vec::new();
                    if found.download_limit_kbps > 0 {
                        parts.push(t!("setup.import_download", limit = found.download_limit_kbps).into_owned());
                    }
                    if found.upload_limit_kbps > 0 {
                        parts.push(t!("setup.import_upload", limit = found.upload_limit_kbps).into_owned());
                    }
                    if !found.exclude.is_empty() {
                        parts.push(t!("setup.import_exclude", count = found.exclude.len()).into_owned());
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
                }

                let cta_label = if using_takeover || (!secondary && replaceable.is_some() && choices.stop_onedrive) {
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
                                            this.inputs.folder_name
                                                .as_ref()
                                                .map(|(i, _)| i.read(cx).value().to_string())
                                                .unwrap_or_else(|| {
                                                    this.inputs.synced_folder_name
                                                        .clone()
                                                        .unwrap_or_else(|| "BetterDrive".into())
                                                        .to_string()
                                                })
                                        });
                                        this.state.update(cx, |s, cx| s.finish_setup(name, cx))
                                    })),
                            ),
                    )
                    .into_any_element()
    }
}
