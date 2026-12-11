//! Sync overview page: hero status card, write refusals, and recent files.

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    h_flex, menu::ContextMenuExt, progress::Progress, scroll::ScrollableElement as _, v_flex, ActiveTheme, Icon,
    Sizable as _,
};
use gpui_kit::{
    div, prelude::FluentBuilder as _, px, AnyElement, Context, Div, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::host::TaskProgressSnapshot;
use crate::state::{human_size, Account, DiskUsage, DownloadCheck, SyncOverview};
use crate::theme::Tokens;
use crate::ui::{
    actions, alert_card, btn_ghost, btn_icon, btn_primary, btn_secondary, card, divider, divider_inset, heading,
    hero_card, section, ButtonCursorExt as _,
};

use super::components::{
    activity_item_icon, login_prompt, refusal_hint, service_hero_badge, source_url, text, ItemMenu,
};
use super::{ActivityTab, Layout, LoginPrompt, MainView, Page};

pub(super) struct SyncSnap {
    pub(super) mono_font: SharedString,
    pub(super) busy: bool,
    pub(super) paused: bool,
    pub(super) folder_enabled: Option<bool>,
    pub(super) prefs: bd_ffi::prefs::Prefs,
    pub(super) file_manager: &'static str,
    pub(super) folder_place: Option<SharedString>,
    pub(super) folder_path: Option<SharedString>,
    pub(super) login_prompt_now: Option<LoginPrompt>,
    pub(super) account_identity: Option<SharedString>,
    pub(super) signed_in: bool,
    pub(super) is_library: bool,
    pub(super) has_local: bool,
    pub(super) download_check: DownloadCheck,
    pub(super) downloading_all: bool,
    pub(super) cancelling_download_all: bool,
    pub(super) freeing_space: bool,
    pub(super) op_progress: TaskProgressSnapshot,
    pub(super) disk_usage: DiskUsage,
    pub(super) account_info: Account,
    pub(super) sync_overview: Option<SyncOverview>,
}

impl MainView {
    pub(super) fn page_sync(
        &mut self,
        palette: Tokens,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let mono_font = cx.theme().mono_font_family.clone();
        let busy = state.busy;
        let paused = state.transfers.prefs.paused;
        let folder_enabled = state.sync.folder_enabled;
        let prefs = (*state.transfers.prefs).clone();
        let file_manager = state.file_manager();
        let folder_place = state.sync.folder_place.clone();
        let folder_path = state.folder_path_display();
        let login_prompt_now = login_prompt(state);
        let account_identity: Option<SharedString> = state.auth.account.as_ref().and_then(|a| {
            let who = if !a.email.is_empty() {
                a.email.as_ref()
            } else if !a.name.is_empty() {
                a.name.as_ref()
            } else {
                return None;
            };
            let kind = if state.auth.library {
                t!("account.type_library")
            } else if a.personal {
                t!("account.type_personal")
            } else {
                t!("account.type_work")
            };
            Some(format!("{who} · {kind}").into())
        });
        let signed_in = state.auth.signed_in;
        let is_library = state.auth.library;
        let has_local = state.folder_path_display().is_some();
        let download_check = state.storage.download_check.clone();
        let downloading_all = state.storage.downloading_all;
        let cancelling_download_all = state.storage.cancelling_download_all;
        let freeing_space = state.storage.freeing_space;
        let op_progress = state.storage.op_progress.clone();
        let disk_usage = state.storage.disk_usage;
        let account_info = state.auth.account.clone().unwrap_or_default();
        let sync_overview = state.sync_overview();

        let snap = SyncSnap {
            mono_font,
            busy,
            paused,
            folder_enabled,
            prefs,
            file_manager,
            folder_place,
            folder_path,
            login_prompt_now,
            account_identity,
            signed_in,
            is_library,
            has_local,
            download_check,
            downloading_all,
            cancelling_download_all,
            freeing_space,
            op_progress,
            disk_usage,
            account_info,
            sync_overview,
        };
        let mut sections: Vec<AnyElement> = Vec::new();
        sections.push(self.sync_hero_section(&snap, palette, layout, window, cx));
        if let Some(crash) = self.sync_crash_banner_section(palette, cx) {
            sections.push(crash);
        }
        if let Some(el) = self.sync_overview_migration_section(palette, cx) {
            sections.push(el);
        }
        if let Some(refusals) = self.sync_refusals_section(&snap, palette, cx) {
            sections.push(refusals);
        }
        if let Some(strip) = self.sync_storage_strip(&snap, palette, layout, window, cx) {
            sections.push(strip);
        }
        if let Some(recent) = self.sync_recent_files_section(&snap, palette, cx) {
            sections.push(recent);
        }
        sections.push(self.sync_offline_section(&snap, palette, window, cx));
        sections.push(self.sync_transfer_rules_section(&snap, palette, window, cx));
        sections.push(self.sync_account_section(&snap, palette, window, cx));
        sections
    }

    fn sync_crash_banner_section(&mut self, palette: Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let crash_name = self.app.read(cx).updates.unseen_crash.clone()?;
        let banner = alert_card(palette.warning, palette)
            .child(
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
                            .child(text(t!("crash.banner_title"))),
                    )
                    .child(
                        btn_icon("dismiss-crash-banner", IconName::Close, text(t!("action.dismiss")))
                            .size(px(24.))
                            .rounded(px(6.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |a, cx| a.dismiss_crash_banner(cx));
                            })),
                    ),
            )
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(220.))
                            .text_xs()
                            .text_color(palette.fg)
                            .child(text(t!("crash.banner_detail", file = crash_name))),
                    )
                    .child(
                        actions()
                            .gap_1p5()
                            .child(
                                btn_ghost("crash-open-logs", palette, cx)
                                    .label(text(t!("about.open_logs_folder")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.app.update(cx, |a, cx| a.open_logs_folder(cx));
                                    })),
                            )
                            .child(
                                btn_secondary("crash-export-bundle")
                                    .label(text(t!("about.export_bundle")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        let snapshots = this.accounts.read(cx).debug_account_snapshots(cx);
                                        this.app.update(cx, |a, cx| {
                                            a.export_debug_bundle(snapshots, cx);
                                            a.dismiss_crash_banner(cx);
                                        });
                                    })),
                            ),
                    ),
            );
        Some(banner.into_any_element())
    }

    fn sync_hero_section(
        &mut self,
        snap: &SyncSnap,
        palette: Tokens,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let signed_in = snap.signed_in;
        let paused = snap.paused;
        let busy = snap.busy;
        let folder_enabled = snap.folder_enabled;
        let is_library = snap.is_library;
        let login_prompt_now = snap.login_prompt_now.clone();
        let account_identity = snap.account_identity.clone();
        let sync_overview = snap.sync_overview.clone();
        let cancelling_download_all = snap.cancelling_download_all;
        let state = self.state.read(cx);
        // What is going on, and the two things done most often.
        let hero_dot = if !signed_in {
            palette.danger
        } else if paused {
            palette.warning
        } else {
            palette.success
        };
        let hero_title = if !signed_in {
            t!("hero.session_expired")
        } else if paused {
            t!("hero.paused")
        } else if is_library {
            t!("hero.connected_sharepoint")
        } else {
            t!("hero.connected")
        };
        // Natural descending type scale: 18px status title → 14px live status → 12px account identity.
        let hero_identity = h_flex()
            .flex_1()
            .min_w_0()
            .gap_3p5()
            .items_center()
            .child(service_hero_badge(
                is_library,
                if layout.wide_hero { 48. } else { 44. },
                palette,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().size(px(9.)).flex_none().rounded_full().bg(hero_dot))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .truncate()
                                    .child(text(hero_title)),
                            ),
                    )
                    .when(!signed_in && !busy && !state.status.failed, |col| {
                        col.child(
                            div()
                                .text_sm()
                                .text_color(palette.danger)
                                .child(text(t!("hero.session_expired_detail"))),
                        )
                    })
                    .when(
                        (signed_in || busy || state.status.failed) && (sync_overview.is_none() || state.status.failed),
                        |col| col.child(self.status_line(palette, cx)),
                    )
                    .when_some(account_identity, |col, identity| {
                        col.child(div().text_xs().text_color(palette.muted).truncate().child(identity))
                    }),
            );
        let hero_actions: Div = if !signed_in {
            let requesting_code = busy && login_prompt_now.is_none();
            actions()
                .when(requesting_code, |bar| {
                    bar.child(
                        btn_ghost("hero-cancel-sign-in", palette, cx)
                            .label(text(t!("action.cancel")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.cancel_sign_in(cx));
                            })),
                    )
                })
                .child(
                    btn_primary("hero-sign-in-again")
                        .label(text(t!("account.sign_in_again")))
                        .disabled_cursor(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.sign_in(cx));
                        })),
                )
                .when(!busy, |bar| {
                    bar.child(
                        btn_ghost("hero-sign-in-device-code", palette, cx)
                            .label(text(t!("account.sign_in_device_code")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.sign_in_with_device_code(cx));
                            })),
                    )
                })
        } else {
            let primary_cta = if folder_enabled == Some(true) {
                btn_primary("hero-open-folder")
                    .icon(Icon::new(IconName::FolderOpen))
                    .label(text(t!("folder.open_folder")))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.open_folder(cx));
                    }))
            } else {
                btn_primary("hero-enable-folder")
                    .icon(Icon::new(IconName::Folder))
                    .label(text(t!("folder.enable")))
                    .disabled_cursor(busy)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.set_folder(true, cx));
                    }))
            };
            actions()
                .gap_1p5()
                .child(primary_cta)
                .child(
                    btn_secondary("pause")
                        .icon(Icon::new(if paused { IconName::Play } else { IconName::Pause }))
                        .label(text(if paused { t!("sync.resume") } else { t!("sync.pause") }))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.state.update(cx, |s, cx| s.set_paused(!paused, cx))),
                        ),
                )
                .child(
                    btn_icon("refresh", IconName::RefreshCw, text(t!("folder.refresh")))
                        .disabled_cursor(busy || paused)
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh(cx)))),
                )
                .child(
                    btn_icon("hero-open-online", IconName::ExternalLink, text(t!("item.view_online"))).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.view_online("", cx));
                        }),
                    ),
                )
        };
        let hero_body: AnyElement = if layout.wide_hero {
            h_flex()
                .gap_4()
                .items_center()
                .justify_between()
                .child(hero_identity)
                .child(hero_actions)
                .into_any_element()
        } else {
            v_flex()
                .gap_3()
                .child(hero_identity)
                .child(
                    div()
                        .pt_2p5()
                        .border_t_1()
                        .border_color(palette.border_subtle)
                        .child(hero_actions),
                )
                .into_any_element()
        };
        // Live sync progress bar inside the hero card for every active sync action (no dumb spinners).
        let sync_progress_strip =
            sync_overview.map(|overview| self.sync_hero_progress_strip(overview, cancelling_download_all, palette, cx));
        let hero = hero_card(palette)
            .p_4()
            .gap_4()
            .child(hero_body)
            .children(sync_progress_strip)
            .children(self.render_login_box("sync-login-code-presence", login_prompt_now, palette, false, window, cx));

        hero.into_any_element()
    }

    fn sync_hero_progress_strip(
        &self,
        overview: SyncOverview,
        cancelling_download_all: bool,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let bar = match overview.percent {
            Some(pct) => Progress::new("hero-sync-progress")
                .small()
                .value(pct)
                .color(palette.primary),
            None => Progress::new("hero-sync-progress")
                .small()
                .loading(true)
                .color(palette.primary),
        };
        v_flex()
            .pt_3()
            .border_t_1()
            .border_color(palette.border_subtle)
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.fg)
                            .truncate()
                            .child(overview.title),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_2()
                            .items_center()
                            .when_some(overview.detail, |row, detail_text| {
                                row.child(
                                    div()
                                        .text_xs()
                                        .font_family(Tokens::mono_font())
                                        .text_color(palette.muted)
                                        .child(detail_text),
                                )
                            })
                            .when(overview.cancellable, |row| {
                                row.child(
                                    btn_secondary("hero-cancel-download-all")
                                        .label(text(t!("action.cancel")))
                                        .disabled_cursor(cancelling_download_all)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.cancel_download_all(cx));
                                        })),
                                )
                            })
                            .when(overview.show_activity_link, |row| {
                                row.child(
                                    btn_ghost("hero-sync-activity", palette, cx)
                                        .label(text(t!("sync.view_activity")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.activity_ui.tab = ActivityTab::Feed;
                                            this.show(Page::Activity, cx);
                                        })),
                                )
                            }),
                    ),
            )
            .child(bar)
            .into_any_element()
    }

    fn sync_refusals_section(&self, snap: &SyncSnap, palette: Tokens, cx: &mut Context<Self>) -> Option<AnyElement> {
        let has_local = snap.has_local;
        let file_manager = snap.file_manager;
        let mono_font = snap.mono_font.clone();
        let refusals = {
            let state = self.state.read(cx);
            let rules_url = format!("{}/blob/main/docs/engine.md", source_url());
            (!state.sync.refusals.is_empty()).then(|| {
                section(
                    heading(text(t!("refusals.title", count = state.sync.refusals.len())), palette)
                        .text_color(palette.danger)
                        .justify_between()
                        .flex_wrap()
                        .gap_y_1p5()
                        .child(
                            actions()
                                .child(
                                    btn_ghost("refusals-rules", palette, cx)
                                        .label(text(t!("refusals.rules")))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.app.update(cx, |s, cx| s.open_url(&rules_url, cx));
                                        })),
                                )
                                .child(
                                    btn_ghost("clear-refusals", palette, cx)
                                        .label(text(t!("refusals.clear")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.clear_refusals(cx))
                                        })),
                                ),
                        ),
                    alert_card(palette.danger, palette).child(
                        v_flex().max_h(px(260.)).py_1().overflow_y_scrollbar().children(
                            state.sync.refusals.iter().take(50).enumerate().map(|(idx, refusal)| {
                                let what = refusal.what().to_owned();
                                let code = refusal.code().to_owned();
                                let hint = refusal_hint(&code);
                                let can_reveal = has_local
                                    && !what.is_empty()
                                    && matches!(
                                        code.as_str(),
                                        "bad_name" | "name_taken" | "changed" | "access_denied" | "locked"
                                    );
                                let entry = h_flex()
                                    .id(refusal.key.clone())
                                    .px_4()
                                    .py_2p5()
                                    .gap_x_3()
                                    .gap_y_2()
                                    .items_center()
                                    .flex_wrap()
                                    .text_sm()
                                    .hover(|s| s.bg(palette.row_hover))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w(px(220.))
                                            .gap_2p5()
                                            .items_start()
                                            .child(div().mt_0p5().flex_none().child(
                                                Icon::new(IconName::CircleAlert).small().text_color(palette.danger),
                                            ))
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_0p5()
                                                    .child(
                                                        h_flex()
                                                            .gap_2()
                                                            .items_baseline()
                                                            .flex_wrap()
                                                            .child(
                                                                div()
                                                                    .flex_1()
                                                                    .min_w(px(160.))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .child(refusal.text()),
                                                            )
                                                            .child(
                                                                div()
                                                                    .flex_none()
                                                                    .whitespace_nowrap()
                                                                    .text_xs()
                                                                    .font_family(mono_font.clone())
                                                                    .text_color(palette.muted)
                                                                    .child(refusal.time.clone()),
                                                            ),
                                                    )
                                                    .when_some(hint, |col, guide| {
                                                        col.child(
                                                            div().text_xs().text_color(palette.muted).child(guide),
                                                        )
                                                    }),
                                            ),
                                    )
                                    .when(can_reveal, |row| {
                                        let target = what.clone();
                                        row.child(
                                            btn_secondary(("refusal-reveal", idx))
                                                .label(text(t!("item.reveal", app = file_manager)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| s.reveal_item(&target, cx));
                                                })),
                                        )
                                    });
                                v_flex()
                                    .when(idx > 0, |wrap| wrap.child(divider(palette).ml_4()))
                                    .child(entry)
                            }),
                        ),
                    ),
                )
            })
        };

        refusals.map(IntoElement::into_any_element)
    }

    fn sync_recent_files_section(
        &self,
        snap: &SyncSnap,
        palette: Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let has_local = snap.has_local;
        let file_manager = snap.file_manager;
        let mono_font = snap.mono_font.clone();
        let mut sections: Vec<AnyElement> = Vec::new();
        // Glanceable Recent Files card (top 3 named recent file operations for this account).
        {
            let state = self.state.read(cx);
            let acct_data = state.auth.data_path.as_ref();
            let frees_files = state.storage.frees_files;
            let recent_files: Vec<bd_activity::Past> = state
                .sync
                .activity
                .recent
                .iter()
                .filter(|p| !p.what.is_empty() && (p.account.is_empty() || p.account == acct_data))
                .take(3)
                .cloned()
                .collect();
            if !recent_files.is_empty() {
                let total_recent = recent_files.len();
                let mut recent_card = card(palette);
                for (idx, entry) in recent_files.into_iter().enumerate() {
                    if idx > 0 {
                        recent_card = recent_card.child(divider_inset(palette, 44.));
                    }
                    let (icon, tint) = activity_item_icon(&entry.what, entry.kind, entry.outcome, palette);
                    let file_name = entry.what.rsplit(['/', '\\']).next().unwrap_or(&entry.what).to_owned();
                    let action_line: SharedString = match (entry.kind, entry.outcome) {
                        (bd_activity::Kind::Download, bd_activity::Outcome::Done) if entry.amount > 0 => {
                            text(t!("activity.downloaded", size = human_size(entry.amount)))
                        }
                        (bd_activity::Kind::Upload, bd_activity::Outcome::Done) if entry.amount > 0 => {
                            text(t!("activity.uploaded", size = human_size(entry.amount)))
                        }
                        (bd_activity::Kind::CreateFolder, bd_activity::Outcome::Done) => {
                            text(t!("activity.folder_created"))
                        }
                        (bd_activity::Kind::Move, bd_activity::Outcome::Done) => text(t!("activity.moved")),
                        (bd_activity::Kind::Delete, bd_activity::Outcome::Done) => text(t!("activity.deleted")),
                        (bd_activity::Kind::Remote, bd_activity::Outcome::Done) => text(t!("activity.remote")),
                        (bd_activity::Kind::RemoteDeleted, bd_activity::Outcome::Done) => {
                            text(t!("activity.remote_deleted"))
                        }
                        (_, bd_activity::Outcome::Refused) => text(t!("activity.refused")),
                        (bd_activity::Kind::Download, bd_activity::Outcome::Failed) => {
                            text(t!("activity.download_failed"))
                        }
                        _ => text(t!("activity.failed")),
                    };
                    let today = chrono::Local::now().date_naive();
                    let time_text = chrono::DateTime::from_timestamp(entry.time as i64, 0)
                        .map(|dt| {
                            let local = dt.with_timezone(&chrono::Local);
                            if local.date_naive() == today {
                                local.format("%H:%M").to_string()
                            } else {
                                local.format("%d/%m %H:%M").to_string()
                            }
                        })
                        .unwrap_or_default();
                    let menu = ItemMenu {
                        state: self.state.clone(),
                        what: entry.what.clone().into(),
                        exists: !matches!(entry.kind, bd_activity::Kind::Delete | bd_activity::Kind::RemoteDeleted),
                        has_local,
                        file_manager,
                        frees_files,
                    };
                    let menu_ctx = menu.clone();
                    let is_first = idx == 0;
                    let is_last = idx + 1 == total_recent;
                    recent_card = recent_card.child(
                        h_flex()
                            .id(("overview-recent", idx))
                            .px_4()
                            .py_2p5()
                            .gap_3()
                            .items_center()
                            .when(is_first, |el| el.rounded_t(px(11.)))
                            .when(is_last, |el| el.rounded_b(px(11.)))
                            .hover(|s| s.bg(palette.row_hover))
                            .context_menu(move |popup, _, _| menu_ctx.fill(popup))
                            .child(Icon::new(icon).small().flex_none().text_color(tint))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(file_name),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(if entry.outcome != bd_activity::Outcome::Done {
                                        palette.danger
                                    } else {
                                        palette.muted
                                    })
                                    .whitespace_nowrap()
                                    .child(action_line),
                            )
                            .child(
                                div()
                                    .min_w(px(58.))
                                    .flex_none()
                                    .text_right()
                                    .text_xs()
                                    .font_family(mono_font.clone())
                                    .text_color(palette.muted)
                                    .whitespace_nowrap()
                                    .child(time_text),
                            )
                            .child(menu.button(SharedString::from(format!("overview-recent-menu-{idx}")))),
                    );
                }
                let recent_header = heading(text(t!("section.recent_files")), palette)
                    .justify_between()
                    .child(
                        btn_ghost("overview-see-all", palette, cx)
                            .h(px(26.))
                            .px_2()
                            .label(text(t!("section.see_all")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.activity_ui.tab = ActivityTab::Feed;
                                this.show(Page::Activity, cx);
                            })),
                    );
                sections.push(section(recent_header, recent_card).into_any_element());
            }
        }

        sections.into_iter().next()
    }
}
