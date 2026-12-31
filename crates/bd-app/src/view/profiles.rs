//! The same optional screen follows setup and opens from the Overview header.
use std::sync::atomic::Ordering;

use bd_ffi::known_folders::{Folder, MoveState};
use gpui_kit::assets::IconName;
use gpui_kit::component::{h_flex, progress::Progress, scroll::ScrollableElement as _, v_flex, Icon, Sizable as _};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, relative, rems, AnyElement, Context, Div, FontWeight, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::profile_import::{Availability, ImportMode, Preview, Row, SpaceCheck};
use crate::state::profiles::{MoveTracker, Step};
use crate::state::{group_thousands, human_size, profile_folder_label};
use crate::theme::Tokens;
use crate::ui::{animated_checkbox, btn_secondary, card, divider, ButtonCursorExt as _};

use super::components::text;
use super::setup_visuals::{pill, step_intro, wizard_primary, wizard_secondary};
use super::{MainView, Page};

fn folder_icon(folder: Folder) -> IconName {
    match folder {
        Folder::Desktop => IconName::Folder,
        Folder::Documents => IconName::FileText,
        Folder::Pictures => IconName::FileImage,
        Folder::Music => IconName::FileMusic,
        Folder::Videos => IconName::FileVideoCamera,
        Folder::Downloads => IconName::ArrowDown,
    }
}

fn caption(value: impl Into<SharedString>, palette: Tokens) -> Div {
    div().text_xs().text_color(palette.muted).child(value.into())
}

fn move_label(state: &MoveState) -> String {
    match state {
        MoveState::Keep => t!("profile.kept"),
        MoveState::Pending(_) => t!("profile.pending"),
        MoveState::Removing(_) => t!("profile.removing"),
        MoveState::Progressive { .. } => t!("profile.progressive"),
        MoveState::Switching { .. } => t!("profile.switching"),
        MoveState::Complete { leftovers: false } => t!("profile.active"),
        MoveState::Complete { leftovers: true } => t!("profile.partial"),
    }
    .into_owned()
}

fn progress_label(moves: &MoveTracker, folder: Folder) -> Option<String> {
    let report = moves.progress(folder)?;
    if report.total_files == 0 {
        return None;
    }
    Some(
        t!(
            "profile.progressive_progress",
            done = group_thousands(report.files_done),
            total = group_thousands(report.total_files),
            name = report.current_name
        )
        .into_owned(),
    )
}

// Make long folder paths wrap at component boundaries on smaller windows.
fn display_path(path: &std::path::Path) -> String {
    path.display().to_string().replace('\\', "\\\u{200b}")
}

fn file_count(files: u64, bytes: u64) -> SharedString {
    let size = human_size(bytes);
    text(if files == 1 {
        t!("profile.counts_one", size = size)
    } else {
        t!("profile.counts", files = group_thousands(files), size = size)
    })
}

fn space_figure(label: SharedString, value: String, palette: Tokens) -> Div {
    v_flex()
        .flex_1()
        .min_w(rems(7.5))
        .justify_between()
        .gap_0p5()
        .child(caption(label, palette))
        .child(
            div()
                .text_sm()
                .font_family(Tokens::mono_font())
                .font_weight(FontWeight::MEDIUM)
                .child(value),
        )
}

fn space_summary(check: Option<&SpaceCheck>, review: Option<&Preview>, library: bool, palette: Tokens) -> Div {
    let selection = text(match review {
        Some(plan) if plan.files == 1 => t!("profile.file_one"),
        Some(plan) => t!("profile.files", files = group_thousands(plan.files)),
        None => t!("profile.selection_size"),
    });
    let available = check.and_then(|c| if c.full { Some(0) } else { c.cloud_free });
    let free = match check {
        None => "—".into(),
        Some(c) if c.full => t!("profile.cloud_full").into_owned(),
        Some(_) => available
            .map(human_size)
            .unwrap_or_else(|| t!("profile.unknown").into_owned()),
    };
    let figures = h_flex()
        .flex_wrap()
        .items_stretch()
        .gap_x_3()
        .gap_y_2()
        .child(space_figure(
            selection,
            check.map_or_else(|| "—".into(), |c| human_size(c.bytes)),
            palette,
        ))
        .child(space_figure(
            text(t!("profile.upload_size")),
            check.map_or_else(|| "—".into(), |c| human_size(c.upload)),
            palette,
        ))
        .child(space_figure(text(t!("profile.cloud_free")), free, palette))
        .when_some(review, |row, plan| {
            row.child(space_figure(
                text(t!("profile.disk_free")),
                human_size(plan.disk_free),
                palette,
            ))
        });
    let mut panel = card(palette).px_4().py_3().gap_2().child(figures);
    let Some(check) = check.filter(|c| !c.measuring) else {
        let short = check.is_some_and(SpaceCheck::insufficient);
        let label = text(match check {
            Some(c) if c.full => t!("profile.full_hint"),
            Some(c) if short => t!(
                "profile.measuring_shortfall",
                size = human_size(c.upload.saturating_sub(c.cloud_free.unwrap_or_default()))
            ),
            _ => t!("profile.checking_space"),
        });
        return panel
            .child(
                Progress::new("profile-space-check")
                    .xsmall()
                    .color(if short { palette.danger } else { palette.primary })
                    .loading(true)
                    .accessibility_label(label.clone()),
            )
            .child(caption(label, palette).when(short, |c| c.text_color(palette.danger_text)));
    };
    let (icon, tone, message) = match available {
        Some(_) if check.full && check.upload > 0 => (
            IconName::CircleAlert,
            palette.danger_text,
            t!("profile.full_shortfall", size = human_size(check.upload)),
        ),
        Some(_) if check.full => (IconName::CircleAlert, palette.danger_text, t!("profile.full_hint")),
        Some(free) if check.insufficient() => (
            IconName::CircleAlert,
            palette.danger_text,
            t!(
                "profile.shortfall",
                size = human_size(check.upload.saturating_sub(free))
            ),
        ),
        Some(free) => (
            IconName::CircleCheck,
            palette.success_text,
            t!(
                "profile.remaining",
                size = human_size(free.saturating_sub(check.upload))
            ),
        ),
        None => (
            IconName::TriangleAlert,
            palette.warning_text,
            if library {
                t!("profile.library_unknown")
            } else {
                t!("profile.unknown_hint")
            },
        ),
    };
    // Indigo is the upload that fits. The rest is spare space or a red shortfall.
    // An unknown quota has no meaningful scale.
    if let Some(free) = available.filter(|&free| free > 0 || check.upload > 0) {
        let fraction = free.min(check.upload) as f64 / free.max(check.upload) as f64;
        panel = panel.child(
            div()
                .h(px(5.))
                .rounded_full()
                .overflow_hidden()
                .bg(if check.insufficient() {
                    palette.danger
                } else {
                    palette.primary_soft
                })
                .child(div().h_full().w(relative(fraction as f32)).bg(palette.primary)),
        );
    }
    if check.upload < check.bytes && review.is_none() {
        panel = panel.child(caption(
            text(t!("profile.local_size", size = human_size(check.bytes - check.upload))),
            palette,
        ));
    }
    panel.child(
        h_flex()
            .gap_1p5()
            .items_start()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(tone)
            .child(Icon::new(icon).xsmall().mt_0p5().flex_none())
            .child(div().flex_1().min_w_0().child(text(message))),
    )
}

fn plan_details(plan: &Preview, palette: Tokens) -> Div {
    let mut list = card(palette);
    for (index, item) in plan.items.iter().enumerate() {
        let record = &item.record;
        let summary = &item.summary;
        let alternate = record.target.file_name().is_none_or(|name| name != record.folder.id());
        list = list.when(index > 0, |c| c.child(divider(palette))).child(
            v_flex()
                .px_4()
                .py_3()
                .gap_1()
                .child(
                    h_flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            Icon::new(folder_icon(record.folder))
                                .small()
                                .text_color(palette.primary),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(profile_folder_label(record.folder.id())),
                        )
                        .child(caption(file_count(summary.files, summary.bytes), palette)),
                )
                .child(caption(display_path(&record.original), palette))
                .child(div().text_sm().child(format!("→ {}", display_path(&record.target))))
                .when(alternate, |c| {
                    c.child(caption(text(t!("profile.alternate")), palette).text_color(palette.warning))
                })
                .when(summary.local_only > 0, |c| {
                    c.child(caption(
                        text(if summary.local_only == 1 {
                            t!("profile.local_only_one")
                        } else {
                            t!("profile.local_only", count = group_thousands(summary.local_only))
                        }),
                        palette,
                    ))
                })
                .when(summary.system_links > 0, |c| {
                    c.child(caption(
                        text(if summary.system_links == 1 {
                            t!("profile.links_one")
                        } else {
                            t!("profile.links", count = summary.system_links)
                        }),
                        palette,
                    ))
                }),
        );
    }
    v_flex()
        .gap_3()
        .child(space_summary(Some(&plan.space_check()), Some(plan), false, palette))
        .child(list)
        .child(caption(
            text(if plan.mode == ImportMode::Progressive {
                t!("profile.progressive_warning")
            } else {
                t!("profile.before_commit")
            }),
            palette,
        ))
}

impl MainView {
    pub(super) fn profile_panel_open(&self, cx: &Context<Self>) -> bool {
        !matches!(self.state.read(cx).migration.profiles.step, Step::Closed)
    }

    pub(super) fn profile_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.state.read(cx);
        if self.motion.page != Page::Sync || !state.can_view_profiles() {
            return None;
        }
        let label = if state.auth.library {
            t!("profile.compare")
        } else if state.auth.signed_in {
            t!("profile.button")
        } else {
            t!("profile.manage")
        };
        Some(
            btn_secondary("open-profile-folders")
                .icon(Icon::new(IconName::FolderInput))
                .label(text(label))
                .disabled_cursor(state.busy)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.state.update(cx, |s, cx| s.profile_step(Step::Open, cx));
                }))
                .into_any_element(),
        )
    }

    fn profile_choices(
        &self,
        rows: Vec<Row>,
        selected: Vec<Folder>,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let mut list = card(palette);
        let signed_in = self.state.read(cx).auth.signed_in;
        for (index, entry) in rows.iter().enumerate() {
            let folder = entry.folder;
            let name = profile_folder_label(folder.id());
            let path = entry
                .path
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let state = self.state.clone();
            let mut line = h_flex()
                .gap_3()
                .items_center()
                .px_4()
                .py_2p5()
                .flex_wrap()
                .child(Icon::new(folder_icon(folder)).small().text_color(palette.icon));
            let reason = match &entry.availability {
                Availability::Imported(record) | Availability::Moving(record) => {
                    Some(SharedString::from(move_label(&record.movement)))
                }
                Availability::Detached(_) => Some(text(t!("profile.detached"))),
                Availability::Blocked(reason) => Some(SharedString::from(reason.clone())),
                Availability::Local => None,
            };
            match reason {
                None => {
                    let checked = selected.contains(&folder);
                    let size = self
                        .state
                        .read(cx)
                        .migration
                        .profiles
                        .space
                        .as_ref()
                        .and_then(|result| result.as_ref().ok())
                        .and_then(|check| check.folders.iter().find(|(id, ..)| checked && *id == folder))
                        .map(|(_, bytes, ..)| human_size(*bytes));
                    let checkbox = animated_checkbox(
                        ("profile-folder", index),
                        checked,
                        false,
                        Some(name.into()),
                        palette,
                        window,
                        cx,
                        move |next, _, cx| state.update(cx, |s, cx| s.select_profile_folder(folder, next, cx)),
                    );
                    line = line
                        .child(
                            h_flex()
                                .items_center()
                                .flex_wrap()
                                .gap_x_2()
                                .w(rems(15.5))
                                .child(div().w(rems(10.)).child(checkbox))
                                .when_some(size, |row, size| {
                                    row.child(
                                        caption(size, palette)
                                            .font_family(Tokens::mono_font())
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.active_text)
                                            .whitespace_nowrap(),
                                    )
                                }),
                        )
                        .child(caption(path, palette).flex_1().min_w(rems(8.)).truncate());
                }
                Some(reason) => {
                    let availability = &entry.availability;
                    line = line.child(
                        v_flex()
                            .flex_1()
                            .min_w(px(180.))
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_wrap()
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(name))
                                    .child(
                                        caption(reason, palette)
                                            .when(matches!(availability, Availability::Imported(r) if matches!(r.movement,MoveState::Complete{leftovers:false})), |c| {
                                                c.text_color(palette.success)
                                            }),
                                    ),
                            )
                            .when(!path.is_empty(), |c| c.child(caption(path, palette).truncate())),
                    );
                    if let Availability::Imported(record)
                    | Availability::Moving(record)
                    | Availability::Detached(record) = availability
                    {
                        let record = record.clone();
                        let active = matches!(availability, Availability::Imported(_));
                        let moving = matches!(availability, Availability::Moving(_));
                        if moving {
                            let source = record.original.clone();
                            let destination = record.target.clone();
                            line = line.child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .flex_wrap()
                                    .gap_2()
                                    .child(
                                        btn_secondary(("profile-source", index))
                                            .label(text(t!("profile.open_source")))
                                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&source))),
                                    )
                                    .child(
                                        btn_secondary(("profile-target", index))
                                            .label(text(t!("profile.open_target")))
                                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&destination))),
                                    ),
                            );
                        }
                        if active && matches!(record.movement, MoveState::Keep) && signed_in {
                            let backup = record.clone();
                            line = line.child(
                                btn_secondary(("profile-finish-backup", index))
                                    .label(text(t!("profile.finish_backup")))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state
                                            .update(cx, |s, cx| s.profile_step(Step::FinishBackup(backup.clone()), cx))
                                    })),
                            );
                        }
                        if active && matches!(record.movement, MoveState::Complete { leftovers: true }) {
                            let source = record.original.clone();
                            line = line.child(
                                btn_secondary(("profile-leftovers", index))
                                    .label(text(t!("profile.show_remaining")))
                                    .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&source))),
                            );
                        }
                        let needs_login = active && !signed_in && !record.movement.can_use_original();
                        let message = self
                            .state
                            .read(cx)
                            .migration
                            .profiles
                            .moves
                            .reports
                            .iter()
                            .find(|r| r.record == record && (active || moving) && record.movement.pending())
                            .and_then(|r| r.waiting.clone());
                        let progress = progress_label(&self.state.read(cx).migration.profiles.moves, folder);
                        if needs_login {
                            line = line.child(caption(text(t!("profile.reconnect_restore")), palette));
                        } else {
                            line = line.child(
                                btn_secondary(("profile-manage", index))
                                    .label(text(if moving {
                                        t!("profile.stop_move")
                                    } else if active && !signed_in {
                                        t!("profile.use_original")
                                    } else if active {
                                        t!("profile.restore")
                                    } else {
                                        t!("profile.inspect")
                                    }))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.update(cx, |s, cx| {
                                            s.profile_step(
                                                if active && !s.auth.signed_in {
                                                    Step::UseOriginal(record.clone())
                                                } else if active {
                                                    Step::Restore(record.clone())
                                                } else {
                                                    Step::Forget(record.clone())
                                                },
                                                cx,
                                            )
                                        });
                                    })),
                            );
                        }
                        if let Some(progress) = progress {
                            line = line.child(caption(progress, palette).w_full().truncate());
                        } else if let Some(message) = message {
                            line = line.child(caption(message, palette).w_full().text_color(palette.warning));
                        }
                    }
                }
            }
            list = list.when(index > 0, |c| c.child(divider(palette))).child(line);
        }
        list
    }

    pub(super) fn render_profile_folders(
        &self,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.state.read(cx);
        if matches!(state.migration.profiles.step, Step::Open) && !state.busy && state.can_view_profiles() {
            self.state.update(cx, |s, cx| s.run_profile_step(cx));
        }
        let state = self.state.read(cx);
        let profile = &state.migration.profiles;
        let onboarding = profile.onboarding;
        let signed_in = state.auth.signed_in;
        let can_manage = state.can_view_profiles();
        let compare = state.auth.library;
        let account = match &profile.step {
            Step::Review(plan) => SharedString::from(plan.account.clone()),
            _ => state
                .auth
                .account
                .as_ref()
                .map(|a| {
                    if a.email.is_empty() || (compare && !a.name.is_empty()) {
                        a.name.clone()
                    } else {
                        a.email.clone()
                    }
                })
                .unwrap_or_default(),
        };
        let mut footer = h_flex().w_full().items_center().justify_between().flex_wrap().gap_2();
        let mut body = v_flex().gap_4();
        let mut capacity = None;
        let mut recheck = false;
        if let Some(task) = &profile.running {
            let progress = task.progress.snapshot();
            let cancelled = task.cancel.load(Ordering::Relaxed);
            let mut bar = Progress::new("profile-progress").small().color(palette.primary);
            let done = file_count(progress.files_done, progress.bytes_done);
            let detail = match progress.percent() {
                Some(percent) => {
                    bar = bar.value(percent);
                    format!("{percent:.0}%").into()
                }
                None => {
                    bar = bar.loading(true);
                    done
                }
            };
            body = body
                .child(step_intro(task.label.clone().into(), text(t!("profile.wait")), palette))
                .child(
                    card(palette)
                        .p_4()
                        .gap_3()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .truncate()
                                        .child(progress.current_name),
                                )
                                .child(caption(detail, palette)),
                        )
                        .child(bar),
                );
            footer = footer.justify_end().child(
                wizard_secondary("profile-cancel", palette)
                    .label(text(if cancelled {
                        t!("profile.cancelling")
                    } else {
                        t!("action.cancel")
                    }))
                    .disabled_cursor(cancelled)
                    .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.cancel_profile_step(cx)))),
            );
        } else if !signed_in
            && !matches!(
                profile.step,
                Step::Choose
                    | Step::Forget(_)
                    | Step::UseOriginal(_)
                    | Step::Restored(_)
                    | Step::UsedOriginal
                    | Step::Imported(_)
                    | Step::Failed(_)
                    | Step::Open
            )
        {
            body = body.child(step_intro(
                text(t!("profile.title")),
                text(t!("profile.recovery")),
                palette,
            ));
            footer = footer.justify_end().child(
                wizard_secondary("profile-exit", palette)
                    .label(text(t!("action.dismiss")))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.profile_step(Step::Closed, cx))),
                    ),
            );
        } else {
            // A stale event from "Review" must never confirm the next screen.
            let expected = std::mem::discriminant(&profile.step);
            let id = match &profile.step {
                Step::Review(_) => "profile-confirm-import",
                Step::Restore(_) => "profile-confirm-restore",
                Step::Resume(_) => "profile-confirm-resume",
                Step::FinishBackup(_) => "profile-confirm-finish-backup",
                Step::UseOriginal(_) => "profile-confirm-local",
                Step::Forget(_) => "profile-confirm-forget",
                _ => "profile-continue",
            };
            let mut primary = None;
            let mut back = false;
            let mut done = false;
            let busy = state.busy;
            let mut disabled = busy;
            match &profile.step {
                Step::Inactive => {
                    body = body
                        .child(step_intro(
                            text(if compare {
                                t!("profile.compare")
                            } else {
                                t!("profile.title")
                            }),
                            text(if compare {
                                t!("profile.library_enable")
                            } else {
                                t!("profile.enable_first")
                            }),
                            palette,
                        ))
                        .when(state.status.failed, |c| {
                            c.child(caption(state.status.text.clone(), palette).text_color(palette.danger))
                        });
                    primary = Some(text(t!("folder.enable")));
                }
                Step::Choose => {
                    disabled |= profile.selected.is_empty() || !profile.space_ready();
                    body = body.child(step_intro(
                        text(if compare {
                            t!("profile.compare")
                        } else {
                            t!("profile.title")
                        }),
                        text(if compare {
                            t!("profile.library_hint")
                        } else if signed_in {
                            t!("profile.intro")
                        } else {
                            t!("profile.recovery")
                        }),
                        palette,
                    ));
                    for (index, path) in profile.incomplete.iter().cloned().enumerate() {
                        body = body.child(
                            card(palette)
                                .p_3()
                                .gap_2()
                                .child(caption(text(t!("profile.incomplete")), palette).text_color(palette.warning))
                                .child(caption(display_path(&path), palette))
                                .child(
                                    h_flex().child(
                                        btn_secondary(("profile-show-copy", index))
                                            .label(text(t!("profile.reveal_copy")))
                                            .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path))),
                                    ),
                                ),
                        );
                    }
                    let mut rows = profile.rows.clone();
                    if !signed_in {
                        rows.retain(|row| {
                            matches!(row.availability, Availability::Imported(_) | Availability::Detached(_))
                        });
                    } else if !profile.selected.is_empty() {
                        let panel = match &profile.space {
                            Some(Err(error)) => card(palette)
                                .px_4()
                                .py_3()
                                .gap_2()
                                .child(
                                    caption(text(t!("profile.check_failed")), palette).text_color(palette.danger_text),
                                )
                                .child(caption(error.replace('\\', "\\\u{200b}"), palette)),
                            Some(Ok(check)) => space_summary(Some(check), None, compare, palette),
                            None => space_summary(None, None, compare, palette),
                        };
                        recheck = matches!(&profile.space, Some(Err(_)))
                            || matches!(&profile.space, Some(Ok(c)) if !c.measuring);
                        // Keep the figures in view while scrolling and leave the
                        // checkboxes in place as the first result comes in.
                        // Long errors and small windows need the scroll area.
                        if super::Layout::from_window(window).short || matches!(&profile.space, Some(Err(_))) {
                            body = body.child(panel);
                        } else {
                            capacity = Some(panel);
                        }
                    }
                    body = body
                        .child(self.profile_choices(rows, profile.selected.clone(), palette, window, cx))
                        .when(onboarding && signed_in, |c| {
                            c.child(caption(text(t!("profile.later_hint")), palette))
                        });
                    if signed_in && !compare {
                        primary = Some(text(t!("profile.preview")));
                    }
                }
                Step::Review(plan) => {
                    let progressive = plan.mode == ImportMode::Progressive;
                    body = body
                        .child(step_intro(
                            text(if progressive {
                                t!("profile.progressive")
                            } else {
                                t!("profile.review")
                            }),
                            text(if progressive {
                                t!("profile.progressive_hint")
                            } else {
                                t!("profile.review_hint")
                            }),
                            palette,
                        ))
                        .child(plan_details(plan, palette));
                    primary = Some(text(t!("profile.confirm")));
                    back = true;
                }
                Step::Restore(record) | Step::Forget(record) => {
                    let restore = matches!(profile.step, Step::Restore(_));
                    let moving = !restore && record.movement.progressive();
                    let name = profile_folder_label(record.folder.id());
                    let title = if restore {
                        t!("profile.restore_title", folder = name)
                    } else if moving {
                        t!("profile.stop_title", folder = name)
                    } else {
                        t!("profile.forget_title", folder = name)
                    };
                    let subtitle = if restore {
                        t!("profile.restore_hint")
                    } else if moving {
                        t!("profile.stop_hint")
                    } else {
                        t!("profile.forget_hint")
                    };
                    body = body.child(step_intro(text(title), text(subtitle), palette)).child(
                        card(palette)
                            .p_4()
                            .gap_1()
                            .child(caption(display_path(&record.target), palette))
                            .when(moving, |c| c.child(caption(display_path(&record.original), palette)))
                            .when(restore, |c| {
                                c.child(div().text_sm().child(format!("→ {}", display_path(&record.original))))
                            }),
                    );
                    if restore && record.movement.can_use_original() {
                        let record = record.clone();
                        body = body.child(
                            h_flex()
                                .flex_wrap()
                                .gap_2()
                                .items_center()
                                .child(caption(text(t!("profile.no_download")), palette))
                                .child(
                                    btn_secondary("profile-local-recovery")
                                        .label(text(t!("profile.use_original")))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.update(cx, |s, cx| {
                                                s.profile_step(Step::UseOriginal(record.clone()), cx)
                                            });
                                        })),
                                ),
                        );
                    } else if !restore
                        && !moving
                        && signed_in
                        && profile
                            .rows
                            .iter()
                            .any(|r| r.folder == record.folder && r.path.as_ref() == Some(&record.original))
                    {
                        let record = record.clone();
                        body = body.child(
                            h_flex()
                                .flex_wrap()
                                .gap_2()
                                .items_center()
                                .child(caption(text(t!("profile.interrupted")), palette))
                                .child(
                                    btn_secondary("profile-check-interrupted")
                                        .label(text(t!("profile.resume")))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state
                                                .update(cx, |s, cx| s.profile_step(Step::Resume(record.clone()), cx));
                                        })),
                                ),
                        );
                    }
                    let stopping = moving && profile.moves.progress(record.folder).is_some();
                    disabled |= stopping;
                    primary = Some(text(if stopping {
                        t!("profile.cancelling")
                    } else if restore {
                        t!("profile.restore")
                    } else if moving {
                        t!("profile.stop_move")
                    } else {
                        t!("profile.forget")
                    }));
                    back = true;
                }
                Step::FinishBackup(record) => {
                    body = body
                        .child(step_intro(
                            text(t!(
                                "profile.finish_backup_title",
                                folder = profile_folder_label(record.folder.id())
                            )),
                            text(t!("profile.finish_backup_hint")),
                            palette,
                        ))
                        .child(
                            card(palette)
                                .p_4()
                                .gap_1()
                                .child(caption(display_path(&record.original), palette))
                                .child(div().text_sm().child(format!("→ {}", display_path(&record.target)))),
                        );
                    primary = Some(text(t!("profile.finish_backup")));
                    back = true;
                }
                Step::Resume(record) => {
                    body = body
                        .child(step_intro(
                            text(t!("profile.resume")),
                            text(t!("profile.resume_hint")),
                            palette,
                        ))
                        .child(
                            card(palette)
                                .p_4()
                                .gap_1()
                                .child(caption(display_path(&record.original), palette))
                                .child(div().text_sm().child(format!("→ {}", display_path(&record.target)))),
                        )
                        .child(caption(text(t!("profile.before_commit")), palette));
                    primary = Some(text(t!("profile.finish_switch")));
                    back = true;
                }
                Step::UseOriginal(record) => {
                    body = body
                        .child(step_intro(
                            text(t!("profile.use_original")),
                            text(t!("profile.use_original_hint")),
                            palette,
                        ))
                        .child(
                            card(palette)
                                .p_4()
                                .gap_1()
                                .child(caption(display_path(&record.target), palette))
                                .child(div().text_sm().child(format!("→ {}", display_path(&record.original)))),
                        )
                        .child(caption(text(t!("profile.use_original_warning")), palette).text_color(palette.warning));
                    primary = Some(text(t!("profile.return_local")));
                    back = true;
                }
                Step::UsedOriginal => {
                    body = body.child(step_intro(
                        text(t!("profile.restored")),
                        text(t!("profile.returned_local")),
                        palette,
                    ));
                    done = true;
                }
                Step::Imported(outcomes) => {
                    let any = outcomes.iter().any(|o| o.result.is_ok());
                    let progressive = outcomes
                        .iter()
                        .any(|o| o.result.is_ok() && o.mode == ImportMode::Progressive);
                    let mut list = card(palette);
                    for (index, outcome) in outcomes.iter().enumerate() {
                        let report = profile.moves.reports.iter().find(|r| r.record.folder == outcome.folder);
                        let live_progress = progress_label(&profile.moves, outcome.folder);
                        let (icon, color, detail) = match &outcome.result {
                            Ok(()) if live_progress.is_some() => {
                                (IconName::Folder, palette.primary, live_progress.unwrap_or_default())
                            }
                            Ok(()) => match report {
                                Some(report) => {
                                    let status = move_label(&report.record.movement);
                                    if report.record.movement.pending() {
                                        (
                                            IconName::Folder,
                                            palette.primary,
                                            report.waiting.clone().unwrap_or(status),
                                        )
                                    } else if matches!(report.record.movement, MoveState::Complete { leftovers: true })
                                    {
                                        (IconName::CircleAlert, palette.warning, status)
                                    } else {
                                        (IconName::CircleCheck, palette.success, status)
                                    }
                                }
                                None if progressive => (
                                    IconName::Folder,
                                    palette.primary,
                                    t!("profile.progressive").into_owned(),
                                ),
                                None => (IconName::Folder, palette.primary, t!("profile.pending").into_owned()),
                            },
                            Err(e) => (IconName::CircleAlert, palette.danger, e.clone()),
                        };
                        list = list.when(index > 0, |c| c.child(divider(palette))).child(
                            h_flex()
                                .items_start()
                                .gap_3()
                                .px_4()
                                .py_3()
                                .child(Icon::new(icon).small().text_color(color))
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .child(profile_folder_label(outcome.folder.id())),
                                        )
                                        .child(caption(detail, palette)),
                                ),
                        );
                    }
                    body = body
                        .child(step_intro(
                            text(t!("profile.result")),
                            text(if progressive {
                                t!("profile.progressive_result")
                            } else if any {
                                t!("profile.sync_hint")
                            } else {
                                t!("profile.retry_hint")
                            }),
                            palette,
                        ))
                        .child(list);
                    done = true;
                }
                Step::Restored(archive) => {
                    body = body
                        .child(step_intro(
                            text(t!("profile.restored")),
                            text(t!("profile.remains")),
                            palette,
                        ))
                        .when_some(archive.as_ref(), |c, path| {
                            c.child(
                                card(palette)
                                    .p_4()
                                    .gap_1()
                                    .child(caption(text(t!("profile.archive")), palette))
                                    .child(div().text_sm().child(display_path(path))),
                            )
                        });
                    done = true;
                }
                Step::Failed(error) => {
                    body = body
                        .child(step_intro(
                            text(t!("profile.stopped")),
                            text(t!("profile.retry_hint")),
                            palette,
                        ))
                        .child(
                            card(palette)
                                .p_4()
                                .text_sm()
                                .text_color(palette.danger)
                                .child(error.clone()),
                        );
                    if can_manage {
                        primary = Some(text(t!("profile.choose_again")));
                    }
                }
                Step::Open | Step::Closed => {
                    body = body.child(caption(text(t!("profile.loading")), palette));
                }
            }
            let secondary = if done {
                t!("profile.manage")
            } else if back {
                t!("wizard.back")
            } else if onboarding {
                t!("profile.later")
            } else {
                t!("action.dismiss")
            };
            footer = footer.when(!done || can_manage, |footer| {
                footer.child(
                    wizard_secondary("profile-back", palette)
                        .label(text(secondary))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let next = match &this.state.read(cx).migration.profiles.step {
                                Step::UseOriginal(record) if signed_in => Step::Restore(record.clone()),
                                Step::Resume(record) => Step::Forget(record.clone()),
                                _ if back => Step::Choose,
                                _ if done => Step::Open,
                                _ => Step::Closed,
                            };
                            this.state.update(cx, |s, cx| s.profile_step(next, cx));
                        })),
                )
            });
            if recheck {
                footer = footer.child(
                    btn_secondary("profile-recheck-space")
                        .icon(Icon::new(IconName::RefreshCw))
                        .label(text(t!("profile.recheck_space")))
                        .disabled_cursor(busy)
                        .on_click(
                            cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh_profile_space(cx))),
                        ),
                );
            }
            if done {
                footer = footer.child(
                    wizard_primary("profile-done", palette)
                        .label(text(t!("action.done")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.profile_step(Step::Closed, cx))
                        })),
                );
            } else if let Some(label) = primary {
                footer = footer.child(
                    wizard_primary(id, palette)
                        .label(label)
                        .disabled_cursor(disabled)
                        .on_click(cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                            this.state.update(cx, |s, cx| {
                                if event.click_count() > 1
                                    || std::mem::discriminant(&s.migration.profiles.step) != expected
                                {
                                    return;
                                }
                                if matches!(s.migration.profiles.step, Step::Inactive) {
                                    s.set_folder(true, cx);
                                } else {
                                    s.run_profile_step(cx);
                                }
                            })
                        })),
                );
            }
        }
        let header = h_flex()
            .gap_2()
            .items_center()
            .flex_wrap()
            .child(Icon::new(IconName::FolderInput).small().text_color(palette.primary))
            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(account))
            .when(onboarding, |h| {
                h.child(pill(
                    text(t!("profile.optional")),
                    palette.active_text,
                    palette.primary_soft,
                ))
            });
        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .max_w(px(680.))
                    .px_5()
                    .py_4()
                    .gap_4()
                    .child(header)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .child(body.flex_none().px_1().pb_2()),
                    )
                    .when_some(capacity, |column, panel| {
                        column.child(div().flex_none().px_1().child(panel))
                    })
                    .child(footer.flex_none().px_1()),
            )
            .into_any_element()
    }
}
