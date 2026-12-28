//! The window: it shows the state and triggers its actions, nothing else.
//!
//! Until the computer is set up, the window is the first-run setup. After
//! that it is the settings: sections on the left, cards on the right.

mod activity;
mod chrome;
mod components;
mod inputs;
mod logs;
mod profiles;
mod settings;
mod setup;
mod setup_detected;
mod setup_migration;
mod setup_review;
mod setup_steps;
mod setup_visuals;
mod sidebar;
mod sync;
mod sync_migration;
mod sync_overview;
mod sync_rules;
mod sync_storage;

#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use gpui_kit::component::{
    h_flex, input::InputState, scroll::ScrollableElement as _, v_flex, ActiveTheme, TitleBar, VirtualListScrollHandle,
};
use gpui_kit::{
    div, image_cache, prelude::FluentBuilder as _, px, AppContext as _, AsyncApp, Context, Entity, FocusHandle,
    Focusable, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render, RetainAllImageCache,
    SharedString, Styled as _, Subscription, WeakEntity, Window, WindowBounds,
};
use rust_i18n::t;

use crate::accounts::Accounts;
use crate::i18n::Language;
use crate::settings::SavedWindowBounds;
use crate::state::{AppState, Status};
use crate::theme::Tokens;
use crate::ui::{sample_entrance, segmented};

use components::{login_prompt, logo, text, titlebar_wordmark};
use sidebar::TelemetryFooter;

pub(super) const SHORT_VIEWPORT_HEIGHT: f32 = 560.0;

/// Responsive layout metrics derived from the current window dimensions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Layout {
    /// Narrow desktop / half-screen split (< 860 px).
    pub(super) compact: bool,
    /// Wide enough for a single-line status hero with 3 trailing actions (>= 980 px).
    pub(super) wide_hero: bool,
    /// Short viewport (< 560 px height) where vertical chrome compacts.
    pub(super) short: bool,
    /// Sidebar rail width.
    pub(super) sidebar_w: f32,
    /// Horizontal content column padding.
    pub(super) content_px: f32,
}

impl Layout {
    /// Viewport width below which the layout switches to compact mode.
    pub(crate) const COMPACT_THRESHOLD_PX: f32 = 860.0;
    /// Viewport width at or above which the status hero uses a single-line wide layout.
    pub(crate) const WIDE_HERO_THRESHOLD_PX: f32 = 980.0;
    /// Sidebar width in compact mode.
    pub(crate) const SIDEBAR_COMPACT_W: f32 = 212.0;
    /// Sidebar width in standard and wide modes.
    pub(crate) const SIDEBAR_DEFAULT_W: f32 = 248.0;
    /// Horizontal content padding in compact mode.
    pub(crate) const CONTENT_PAD_COMPACT_PX: f32 = 16.0;
    /// Horizontal content padding in standard and wide modes.
    pub(crate) const CONTENT_PAD_DEFAULT_PX: f32 = 24.0;
    /// Maximum outer width of the main content column.
    pub(crate) const CONTENT_MAX_W: f32 = 760.0;

    /// Pure responsive layout calculation from a logical viewport width.
    #[cfg(test)]
    pub(crate) fn from_width(width: f32) -> Self {
        Self::from_size(width, SHORT_VIEWPORT_HEIGHT)
    }

    #[cfg(test)]
    pub(super) fn from_size(w: f32, h: f32) -> Self {
        Self::from_size_with_rem(w, h, crate::scale::BASE_REM_PX)
    }

    pub(super) fn from_size_with_rem(w: f32, h: f32, rem_px: f32) -> Self {
        let (compact, wide_hero, sidebar_w) = crate::scale::layout_metrics(w, rem_px);
        Self {
            compact,
            wide_hero,
            short: h < SHORT_VIEWPORT_HEIGHT,
            sidebar_w,
            content_px: if compact {
                Self::CONTENT_PAD_COMPACT_PX
            } else {
                Self::CONTENT_PAD_DEFAULT_PX
            },
        }
    }

    pub(super) fn from_window(window: &Window) -> Self {
        let viewport = window.viewport_size();
        Self::from_size_with_rem(viewport.width.into(), viewport.height.into(), window.rem_size().into())
    }

    /// Available inner width of the main content column (excluding sidebar and horizontal padding).
    #[cfg(test)]
    pub(super) fn content_inner_width(self, window_w: f32) -> f32 {
        (window_w - self.sidebar_w).min(Self::CONTENT_MAX_W) - 2.0 * self.content_px
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Page {
    Sync,
    Activity,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivityTab {
    Feed,
    Logs,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivityFilter {
    All,
    Errors,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LogFilter {
    All,
    Warnings,
    Errors,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WizardStep {
    Welcome,
    SignIn,
    Detected,
    Mode,
    Review,
}

impl WizardStep {
    pub(super) fn ordinal(self) -> usize {
        match self {
            Self::Welcome => 0,
            Self::SignIn => 1,
            Self::Detected => 2,
            Self::Mode => 3,
            Self::Review => 4,
        }
    }

    pub(super) fn label_key(self) -> &'static str {
        match self {
            Self::Welcome | Self::SignIn => "wizard.step_signin",
            Self::Detected => "wizard.step_onedrive",
            Self::Mode => "wizard.step_folder",
            Self::Review => "wizard.step_ready",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum LoginPrompt {
    Browser,
    DeviceCode(SharedString),
}

/// Lazily instantiated text inputs and their last-synced values.
pub(super) struct InputBindings {
    pub(super) folder_name: Option<(Entity<InputState>, Subscription)>,
    pub(super) exclusion: Option<(Entity<InputState>, Subscription)>,
    pub(super) download_limit: Option<(Entity<InputState>, Subscription)>,
    pub(super) upload_limit: Option<(Entity<InputState>, Subscription)>,
    pub(super) activity_search: Option<(Entity<InputState>, Subscription)>,
    pub(super) logs_search: Option<(Entity<InputState>, Subscription)>,
    /// Language the placeholders were last written in.
    pub(super) placeholder_language: Language,
    /// Last synced input values so external updates sync cleanly without clobbering active typing.
    pub(super) synced_folder_name: Option<SharedString>,
    pub(super) synced_download_limit: u64,
    pub(super) synced_upload_limit: u64,
    /// Live validation flags for bandwidth limit inputs.
    pub(super) download_limit_invalid: bool,
    pub(super) upload_limit_invalid: bool,
}

/// Progressive-disclosure accordions, inline confirmations, and folder list scroll state.
pub(super) struct SyncPageUi {
    pub(super) open_offline: bool,
    pub(super) open_rules: bool,
    pub(super) open_account: bool,
    pub(super) open_diagnostics: bool,
    /// Session-scoped dismissal of the Overview OneDrive migration warning card.
    pub(super) onedrive_migration_dismissed: bool,
    /// The list of top folders is open inside Folders & offline storage.
    pub(super) choosing_folders: bool,
    /// Transfer rule editors expanded on the Overview page.
    pub(super) editing_exclusions: bool,
    pub(super) editing_limits: bool,
    /// Inline confirmation states for high-impact actions.
    pub(super) confirming_unlink: bool,
    pub(super) confirming_remove: bool,
    pub(super) confirming_download_all: bool,
    pub(super) confirming_free_space: bool,
    pub(super) folders_scroll: VirtualListScrollHandle,
}

/// Activity page tab, filter toggles, and virtualized list scroll handle.
pub(super) struct ActivityPageUi {
    pub(super) tab: ActivityTab,
    pub(super) filter: ActivityFilter,
    pub(super) this_account: bool,
    pub(super) recent_scroll: VirtualListScrollHandle,
}

/// Live logs panel filter, pause/freeze buffer, copied indicator, and scroll handle.
pub(super) struct LogsPageUi {
    pub(super) filter: LogFilter,
    pub(super) paused: bool,
    pub(super) frozen: Vec<bd_activity::LogEntry>,
    pub(super) copied_log_id: Option<u64>,
    pub(super) scroll: VirtualListScrollHandle,
}

/// Navigation, directional entrance transitions, wizard step motion, and exit caches.
pub(super) struct MotionState {
    pub(super) page: Page,
    pub(super) page_enter_at: Instant,
    pub(super) page_dir: f32,
    pub(super) activity_tab_enter_at: Instant,
    pub(super) activity_tab_dir: f32,
    pub(super) wizard_step: WizardStep,
    pub(super) wizard_enter_at: Instant,
    pub(super) wizard_dir: f32,
    pub(super) wizard_last_signed_in: bool,
    pub(super) wizard_seen_detected: bool,
    pub(super) wizard_bg_started_at: Instant,
    pub(super) wizard_theme_hover: Option<usize>,
    pub(super) hovered_account: Option<usize>,
    /// Cached values so notice banners and sign-in panels can animate out cleanly.
    pub(super) last_notice: Option<Status>,
    pub(super) last_login_prompt: Option<LoginPrompt>,
}

/// Entity observation subscriptions owned by [`MainView`].
pub(super) struct ViewSubscriptions {
    /// Follows the account shown.
    pub(super) shown: Subscription,
    pub(super) _all: Vec<Subscription>,
}

pub struct MainView {
    accounts: Entity<Accounts>,
    /// The account shown.
    state: Entity<AppState>,
    /// The first account: the app-wide choices (language, appearance,
    /// notifications, updates) are made with it.
    app: Entity<AppState>,
    /// Window-scoped image cache so decoded PNGs drop from RAM & GPU atlas when the window closes.
    image_cache: Entity<RetainAllImageCache>,
    focus_handle: FocusHandle,
    /// Isolated sidebar telemetry footer (its 1 Hz timer notifies only itself, not MainView).
    telemetry_footer: Entity<TelemetryFooter>,
    inputs: InputBindings,
    sync_ui: SyncPageUi,
    activity_ui: ActivityPageUi,
    logs_ui: LogsPageUi,
    motion: MotionState,
    bounds_save_gen: u64,
    subscriptions: ViewSubscriptions,
}

impl Focusable for MainView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MainView {
    pub fn new(accounts: Entity<Accounts>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = accounts.read(cx).shown();
        let app = accounts.read(cx).first();
        let initial_folder_name = state.read(cx).sync.folder_name.clone();
        let prefs = state.read(cx).transfers.prefs.clone();
        let image_cache = RetainAllImageCache::new(cx);
        let telemetry_footer = cx.new(|cx| TelemetryFooter::new(accounts.clone(), window, cx));
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let shown = cx.observe_in(&state, window, |this, _, window, cx| {
            this.follow(window, cx);
            this.sync_inputs(window, cx);
            this.sync_state_caches(cx);
            cx.notify();
        });
        let mut subscriptions = vec![
            cx.observe_in(&accounts, window, |this, _, window, cx| {
                this.follow(window, cx);
                this.sync_inputs(window, cx);
                cx.notify();
            }),
            cx.observe_in(&app, window, |this, _, window, cx| {
                this.sync_language(window, cx);
                this.sync_app_caches(cx);
                cx.notify();
            }),
        ];
        // Follow the system when it switches between light and dark or updates accessibility scaling.
        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            let (appearance, ui_zoom) = {
                let s = &this.app.read(cx).settings;
                (s.appearance, s.ui_zoom)
            };
            crate::apply_appearance(appearance, Some(window), cx);
            gpui_kit::base::apply_system_reduce_motion(cx);
            crate::scale::refresh_system_text_scale(ui_zoom, Some(window), cx);
        }));
        subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                gpui_kit::base::apply_system_reduce_motion(cx);
                let ui_zoom = this.app.read(cx).settings.ui_zoom;
                crate::scale::refresh_system_text_scale(ui_zoom, Some(window), cx);
                cx.notify();
            }
        }));
        subscriptions.push(cx.observe_window_bounds(window, |this, window, cx| {
            this.on_window_bounds_changed(window, cx);
        }));

        let settings = app.read(cx).settings.clone();
        let initial_notice = state
            .read(cx)
            .sync
            .notice
            .clone()
            .or_else(|| app.read(cx).sync.notice.clone());
        let initial_login_prompt = login_prompt(state.read(cx));
        crate::apply_appearance(settings.appearance, Some(window), cx);
        crate::scale::refresh_system_text_scale(settings.ui_zoom, Some(window), cx);
        let env_page = std::env::var("BD_PAGE").ok();
        let page = match env_page.as_deref() {
            Some("activity" | "logs") => Page::Activity,
            Some("settings" | "notifications" | "general" | "about") => Page::Settings,
            _ => Page::Sync,
        };
        let activity_tab = if env_page.as_deref() == Some("logs") {
            ActivityTab::Logs
        } else {
            ActivityTab::Feed
        };
        let now = Instant::now();
        let (initial_signed_in, initial_first_run, initial_has_drives) = {
            let s = state.read(cx);
            let first_run = !s.auth.secondary && !s.auth.library;
            (
                s.auth.signed_in,
                first_run,
                first_run && s.migration.onedrive.as_ref().is_some_and(|f| !f.drives.is_empty()),
            )
        };
        let initial_wizard_step = if !initial_signed_in {
            if initial_first_run {
                WizardStep::Welcome
            } else {
                WizardStep::SignIn
            }
        } else if initial_has_drives {
            WizardStep::Detected
        } else {
            WizardStep::Mode
        };
        Self {
            accounts,
            state,
            app,
            image_cache,
            focus_handle,
            telemetry_footer,
            inputs: InputBindings {
                folder_name: None,
                exclusion: None,
                download_limit: None,
                upload_limit: None,
                activity_search: None,
                logs_search: None,
                placeholder_language: settings.language,
                synced_folder_name: initial_folder_name,
                synced_download_limit: prefs.download_limit_kbps,
                synced_upload_limit: prefs.upload_limit_kbps,
                download_limit_invalid: false,
                upload_limit_invalid: false,
            },
            sync_ui: SyncPageUi {
                open_offline: env_page.as_deref() == Some("account"),
                open_rules: false,
                open_account: false,
                open_diagnostics: env_page.as_deref() == Some("about"),
                onedrive_migration_dismissed: false,
                choosing_folders: env_page.as_deref() == Some("account"),
                editing_exclusions: false,
                editing_limits: false,
                confirming_unlink: false,
                confirming_remove: false,
                confirming_download_all: false,
                confirming_free_space: false,
                folders_scroll: VirtualListScrollHandle::new(),
            },
            activity_ui: ActivityPageUi {
                tab: activity_tab,
                filter: ActivityFilter::All,
                this_account: false,
                recent_scroll: VirtualListScrollHandle::new(),
            },
            logs_ui: LogsPageUi {
                filter: LogFilter::All,
                paused: false,
                frozen: Vec::new(),
                copied_log_id: None,
                scroll: VirtualListScrollHandle::new(),
            },
            motion: MotionState {
                page,
                page_enter_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
                page_dir: 1.0,
                activity_tab_enter_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
                activity_tab_dir: 1.0,
                wizard_step: initial_wizard_step,
                wizard_enter_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
                wizard_dir: 1.0,
                wizard_last_signed_in: initial_signed_in,
                wizard_seen_detected: initial_has_drives,
                wizard_bg_started_at: now,
                wizard_theme_hover: None,
                hovered_account: None,
                last_notice: initial_notice,
                last_login_prompt: initial_login_prompt,
            },
            bounds_save_gen: 0,
            subscriptions: ViewSubscriptions {
                shown,
                _all: subscriptions,
            },
        }
    }

    fn on_window_bounds_changed(&mut self, window: &Window, cx: &mut Context<Self>) {
        let wb = window.window_bounds();
        let (bounds, maximized) = match wb {
            WindowBounds::Windowed(b) => (b, false),
            WindowBounds::Maximized(b) => (b, true),
            WindowBounds::Fullscreen(b) => (b, false),
        };
        let saved = SavedWindowBounds {
            x: bounds.origin.x.into(),
            y: bounds.origin.y.into(),
            width: bounds.size.width.into(),
            height: bounds.size.height.into(),
            maximized,
        };
        // Ignore transient minimized/degenerate OS geometry reports.
        if !saved.is_valid() || saved.width < 100.0 || saved.height < 100.0 {
            return;
        }
        if self.app.read(cx).settings.window_bounds == Some(saved) {
            return;
        }
        self.app.update(cx, |app, _| {
            app.settings.window_bounds = Some(saved);
        });
        crate::mark_window_bounds_dirty(true, cx);

        self.bounds_save_gen = self.bounds_save_gen.wrapping_add(1);
        let gen = self.bounds_save_gen;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor().timer(Duration::from_millis(400)).await;
            let settings_to_save = this
                .update(cx, |this, cx| {
                    if this.bounds_save_gen == gen {
                        crate::mark_window_bounds_dirty(false, cx);
                        Some(this.app.read(cx).settings.clone())
                    } else {
                        None
                    }
                })
                .ok()
                .flatten();
            if let Some(settings) = settings_to_save {
                cx.background_spawn(async move {
                    settings.save();
                })
                .await;
            }
        })
        .detach();
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Tokens::from_theme(cx.theme());
        let layout = Layout::from_window(window);
        let (needs_setup, folder_enabled) = {
            let s = self.state.read(cx);
            (s.needs_setup(), s.sync.folder_enabled)
        };
        let renaming_folder =
            !needs_setup && self.motion.page == Page::Sync && self.sync_ui.open_offline && folder_enabled != Some(true);
        if !needs_setup && !renaming_folder && self.inputs.folder_name.is_some() {
            self.inputs.folder_name = None;
        }

        // Unified zero-CLS floating snackbar visible across every screen (including setup).
        let active_notice = self
            .state
            .read(cx)
            .sync
            .notice
            .clone()
            .or_else(|| self.app.read(cx).sync.notice.clone())
            .or_else(|| {
                self.accounts
                    .read(cx)
                    .list
                    .iter()
                    .find_map(|a| a.read(cx).sync.notice.clone())
            });
        if active_notice.is_some() {
            self.motion.last_notice = active_notice.clone();
        }
        let snackbar = self.render_snackbar(
            "notice-global",
            active_notice,
            self.motion.last_notice.clone(),
            palette,
            window,
            cx,
        );

        let active_migration = {
            let accounts_ref = self.accounts.read(cx);
            accounts_ref
                .migration
                .running
                .then(|| accounts_ref.migration.progress.clone())
                .flatten()
        };

        let content = if let Some(progress) = active_migration {
            // Dedicated live migration progress screen: hides the sidebar switcher so newly
            // resolved libraries never expose half-configured "Add library" screens mid-batch.
            self.render_migration_progress(&progress, palette, window, cx)
        } else if !needs_setup && self.profile_panel_open(cx) {
            self.render_profile_folders(palette, window, cx)
        } else if needs_setup {
            // The other accounts stay within reach while one is being set up.
            let show_switcher = self.accounts.read(cx).list.len() > 1;
            match show_switcher
                .then(|| self.account_switcher(palette, window, cx))
                .flatten()
            {
                Some(switcher) => h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(layout.sidebar_w))
                            .flex_none()
                            .h_full()
                            .min_h_0()
                            .p_3()
                            .bg(palette.sidebar)
                            .border_r_1()
                            .border_color(palette.border)
                            .child(switcher.border_b_0()),
                    )
                    .child(self.render_setup(palette, window, cx))
                    .into_any_element(),
                None => self.render_setup(palette, window, cx),
            }
        } else {
            let (title, sections) = match self.motion.page {
                Page::Sync => (t!("page.sync"), self.page_sync(palette, layout, window, cx)),
                Page::Activity => {
                    let body = match self.activity_ui.tab {
                        ActivityTab::Feed => self.page_activity(palette, window, cx),
                        ActivityTab::Logs => self.page_logs(palette, window, cx),
                    };
                    (t!("page.activity"), body)
                }
                Page::Settings => (t!("page.settings"), self.page_settings(palette, window, cx)),
            };
            let activity_tabs = (self.motion.page == Page::Activity).then(|| {
                let tab = self.activity_ui.tab;
                let view_tab = cx.entity().clone();
                segmented(
                    "activity-tab-switch",
                    vec![
                        ("activity-tab-feed", text(t!("activity.tab_feed"))),
                        ("activity-tab-logs", text(t!("activity.tab_logs"))),
                    ],
                    if tab == ActivityTab::Logs { 1 } else { 0 },
                    palette,
                    window,
                    cx,
                    move |index, _, cx| {
                        view_tab.update(cx, |this, cx| {
                            let next = match index {
                                1 => ActivityTab::Logs,
                                _ => ActivityTab::Feed,
                            };
                            if this.activity_ui.tab != next {
                                this.motion.activity_tab_dir = if next == ActivityTab::Logs { 1.0 } else { -1.0 };
                                this.activity_ui.tab = next;
                                this.motion.activity_tab_enter_at = Instant::now();
                            }
                            cx.notify();
                        });
                    },
                )
            });
            // App-wide pages display status from the primary app state.
            let status_source = match self.motion.page {
                Page::Settings => self.app.clone(),
                _ => self.state.clone(),
            };
            let source_state = status_source.read(cx);
            let show_status = self.motion.page != Page::Sync && (source_state.busy || source_state.status.failed);
            let header_row = h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_x_3()
                .gap_y_2()
                .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(text(title)))
                .children(self.profile_button(cx))
                .children(activity_tabs);

            // Directional page entrance (170ms strong ease-out: 8px vertical glide + fade; instant under Reduce Motion).
            let page_p = sample_entrance(self.motion.page_enter_at, 170, window, cx);
            let page_shift_y = if cx.reduce_motion() {
                0.0
            } else {
                (1.0 - page_p) * 8.0 * self.motion.page_dir
            };
            let page_opacity = 0.20 + 0.80 * page_p;

            let content_px = px(layout.content_px);
            let page_body = if self.motion.page == Page::Activity {
                let tab_p = sample_entrance(self.motion.activity_tab_enter_at, 160, window, cx);
                let tab_shift_x = if cx.reduce_motion() {
                    0.0
                } else {
                    (1.0 - tab_p) * 10.0 * self.motion.activity_tab_dir
                };
                let tab_opacity = 0.25 + 0.75 * tab_p;
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(Layout::CONTENT_MAX_W))
                            .flex_1()
                            .min_h_0()
                            .px(content_px)
                            .pt(px(16. + page_shift_y))
                            .pb_5()
                            .gap_4()
                            .opacity(page_opacity)
                            .child(header_row)
                            .when(show_status, |page| {
                                page.child(self.status_line_for(&status_source, palette, cx).flex_none().px_1())
                            })
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_h_0()
                                    .gap_5()
                                    .pl(px(tab_shift_x.max(0.0)))
                                    .pr(px((-tab_shift_x).max(0.0)))
                                    .opacity(tab_opacity)
                                    .children(sections),
                            ),
                    )
                    .into_any_element()
            } else {
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(Layout::CONTENT_MAX_W))
                            .px(content_px)
                            .pt(px(16. + page_shift_y))
                            .pb_8()
                            .gap_4()
                            .opacity(page_opacity)
                            .child(header_row)
                            .when(show_status, |page| {
                                page.child(self.status_line_for(&status_source, palette, cx).px_1())
                            })
                            .children(sections),
                    )
                    .into_any_element()
            };
            h_flex()
                .flex_1()
                .min_h_0()
                .items_start()
                .child(self.render_sidebar(palette, layout, window, cx))
                .child(page_body)
                .into_any_element()
        };

        let pending_link_dialog = self.render_pending_link_dialog(palette, cx);

        image_cache(self.image_cache.clone()).size_full().child(
            v_flex()
                .relative()
                .size_full()
                .track_focus(&self.focus_handle)
                .font_family(Tokens::sans_font())
                .bg(palette.canvas)
                .text_color(palette.fg)
                .child(
                    TitleBar::new().bg(palette.canvas).border_color(palette.border).child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(logo(20.))
                            .child(titlebar_wordmark(palette)),
                    ),
                )
                .child(content)
                .children(pending_link_dialog)
                .children(snackbar),
        )
    }
}
