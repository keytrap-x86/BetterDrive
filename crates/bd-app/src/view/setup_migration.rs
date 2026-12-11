//! Dedicated live progress screen shown while a multi-drive OneDrive / SharePoint
//! batch migration is running.

use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, progress::Progress, scroll::ScrollableElement as _, v_flex, Icon, Sizable as _};
use gpui_kit::{div, px, AnyElement, Context, FontWeight, IntoElement, ParentElement as _, Styled as _, Window};
use rust_i18n::t;

use crate::accounts::{MigrationDriveStage, MigrationOverallPhase, MigrationProgress};
use crate::state::group_thousands;
use crate::theme::Tokens;
use crate::ui::{card, divider, ButtonCursorExt as _};

use super::components::{logo, service_hero_badge, text};
use super::setup_visuals::{pill, step_intro, wizard_secondary};
use super::MainView;

impl MainView {
    pub(super) fn render_migration_progress(
        &mut self,
        progress: &MigrationProgress,
        palette: Tokens,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title_key, subtitle_key, step_badge) = match progress.phase {
            MigrationOverallPhase::Resolving => (
                "wizard.mig_resolving_title",
                "wizard.mig_safe_subtitle",
                t!("wizard.mig_step_badge", step = 1, total = 3).into_owned(),
            ),
            MigrationOverallPhase::Indexing => (
                "wizard.mig_indexing_title",
                "wizard.mig_safe_subtitle",
                t!("wizard.mig_step_badge", step = 1, total = 3).into_owned(),
            ),
            MigrationOverallPhase::StoppingOneDrive => (
                "wizard.mig_stopping_title",
                "wizard.mig_switching_subtitle",
                t!("wizard.mig_step_badge", step = 2, total = 3).into_owned(),
            ),
            MigrationOverallPhase::TakingOver => (
                "wizard.mig_takeover_title",
                "wizard.mig_switching_subtitle",
                t!("wizard.mig_step_badge", step = 3, total = 3).into_owned(),
            ),
        };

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
                        .child(text(t!("wizard.mig_header"))),
                ),
            )
            .child(pill(step_badge.into(), palette.active_text, palette.primary_soft));

        let mut drives_card = card(palette);
        for (idx, drive) in progress.drives.iter().enumerate() {
            if idx > 0 {
                drives_card = drives_card.child(divider(palette));
            }
            let (status_pill, bar_value): (AnyElement, Option<Option<f32>>) = match &drive.stage {
                MigrationDriveStage::Pending => (
                    pill(
                        text(t!("wizard.mig_stage_pending")),
                        palette.muted,
                        palette.surface_subtle,
                    )
                    .into_any_element(),
                    None,
                ),
                MigrationDriveStage::Resolving => (
                    pill(
                        text(t!("wizard.mig_stage_resolving")),
                        palette.active_text,
                        palette.primary_soft,
                    )
                    .into_any_element(),
                    Some(None),
                ),
                MigrationDriveStage::Indexing { items, total } => {
                    let shown_total = (*total).max(*items);
                    let pct = (*total > 0 && *items > 0)
                        .then(|| ((*items as f64 / shown_total as f64) * 100.0).clamp(1.0, 99.0) as f32);
                    let label = match (pct, *items > 0) {
                        (Some(p), _) => format!(
                            "{} / {} · {:.0}%",
                            group_thousands(*items),
                            group_thousands(shown_total),
                            p
                        ),
                        (None, true) => {
                            t!("wizard.mig_stage_indexing_items", items = group_thousands(*items)).into_owned()
                        }
                        (None, false) => t!("wizard.mig_stage_indexing_start").into_owned(),
                    };
                    (
                        pill(label.into(), palette.active_text, palette.primary_soft).into_any_element(),
                        Some(pct),
                    )
                }
                MigrationDriveStage::Indexed => (
                    h_flex()
                        .gap_1()
                        .items_center()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(palette.success.opacity(0.14))
                        .child(Icon::new(IconName::Check).xsmall().text_color(palette.success))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.success)
                                .child(text(t!("wizard.mig_stage_indexed"))),
                        )
                        .into_any_element(),
                    Some(Some(100.0)),
                ),
                MigrationDriveStage::TakingOver { progress } => {
                    use crate::host::TakeoverStageProgress;
                    let (label, pct) = match progress {
                        Some(TakeoverStageProgress::Scanning { scanned }) if *scanned > 0 => (
                            t!("wizard.mig_stage_takeover_scanning", items = group_thousands(*scanned)).into_owned(),
                            None,
                        ),
                        Some(TakeoverStageProgress::Scanning { .. }) => {
                            (t!("wizard.mig_stage_takeover_scanning_start").into_owned(), None)
                        }
                        Some(TakeoverStageProgress::Preflight) => {
                            (t!("wizard.mig_stage_takeover_preflight").into_owned(), None)
                        }
                        Some(TakeoverStageProgress::Unregistering) => {
                            (t!("wizard.mig_stage_takeover_unregistering").into_owned(), None)
                        }
                        Some(TakeoverStageProgress::Scrubbing { done, total }) if *total > 0 => {
                            let pct = ((*done as f32 / *total as f32) * 100.0).clamp(0.0, 99.0);
                            (
                                t!(
                                    "wizard.mig_stage_takeover_scrubbing",
                                    done = group_thousands(*done),
                                    total = group_thousands(*total),
                                    pct = pct.round() as u32
                                )
                                .into_owned(),
                                Some(pct),
                            )
                        }
                        Some(TakeoverStageProgress::Mounting) => {
                            (t!("wizard.mig_stage_takeover_mounting").into_owned(), Some(99.0))
                        }
                        _ => (t!("wizard.mig_stage_takeover").into_owned(), None),
                    };
                    (
                        pill(label.into(), palette.active_text, palette.primary_soft).into_any_element(),
                        Some(pct),
                    )
                }
                MigrationDriveStage::Done => (
                    h_flex()
                        .gap_1()
                        .items_center()
                        .px_2()
                        .py_0p5()
                        .rounded_full()
                        .bg(palette.success.opacity(0.14))
                        .child(Icon::new(IconName::Check).xsmall().text_color(palette.success))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.success)
                                .child(text(t!("wizard.mig_stage_done"))),
                        )
                        .into_any_element(),
                    Some(Some(100.0)),
                ),
                MigrationDriveStage::Failed(_) => (
                    pill(
                        text(t!("wizard.mig_stage_failed")),
                        palette.danger,
                        palette.danger.opacity(0.14),
                    )
                    .into_any_element(),
                    None,
                ),
            };

            let progress_bar = bar_value.map(|maybe_pct| {
                let bar = match maybe_pct {
                    Some(p) => Progress::new(("mig-drive-progress", idx))
                        .xsmall()
                        .value(p)
                        .color(palette.primary),
                    None => Progress::new(("mig-drive-progress", idx))
                        .xsmall()
                        .loading(true)
                        .color(palette.primary),
                };
                div().w_full().pt_1().child(bar)
            });

            drives_card = drives_card.child(
                v_flex()
                    .px_4()
                    .py_3p5()
                    .gap_1p5()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(service_hero_badge(drive.is_sharepoint, 32., palette))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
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
                                    ),
                            )
                            .child(div().flex_none().child(status_pill)),
                    )
                    .children(progress_bar),
            );
        }

        let cancel_footer = progress.cancellable.then(|| {
            let label = if progress.cancelling {
                text(t!("wizard.batch_cancelling"))
            } else {
                text(t!("wizard.batch_cancel"))
            };
            h_flex().w_full().pt_2().justify_center().child(
                wizard_secondary("wizard-mig-cancel", palette)
                    .px_5()
                    .label(label)
                    .disabled_cursor(progress.cancelling)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.accounts.update(cx, |a, cx| a.cancel_batch_migration(cx));
                    })),
            )
        });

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
                    .child(step_intro(text(t!(title_key)), text(t!(subtitle_key)), palette))
                    .child(drives_card)
                    .children(cancel_footer),
            )
            .into_any_element()
    }
}
