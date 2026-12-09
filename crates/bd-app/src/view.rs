//! The window: it shows the state and triggers its actions, nothing else.
//!
//! Until the computer is set up, the window is the first-run setup. After
//! that it is the settings: sections on the left, cards on the right.

use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::base::motion::transition;
use gpui_kit::component::{
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
    progress::Progress,
    scroll::ScrollableElement as _,
    v_flex, v_virtual_list, ActiveTheme, Icon, Sizable as _, TitleBar, VirtualListScrollHandle,
};
use gpui_kit::{
    canvas, div, image_cache, img, linear_color_stop, linear_gradient, point, prelude::FluentBuilder as _, px, rgb,
    size, AnyElement, AppContext as _, Bounds, BoxShadow, Context, Corners, Div, Entity, FocusHandle, Focusable,
    FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, PathBuilder, Pixels, Render,
    RetainAllImageCache, SharedString, Size, StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity,
    Window,
};
use rust_i18n::t;

use crate::accounts::Accounts;
use crate::i18n::Language;
use crate::settings::Appearance;
use crate::state::{group_thousands, human_size, AppState, DiskUsage, DownloadCheck, FolderList, Status};
use crate::telemetry::{format_net_rate, TelemetrySampler};
use crate::theme::Tokens;
use crate::ui::{
    actions, alert_card, animated_checkbox, animated_switch, btn_danger, btn_ghost, btn_icon, btn_icon_compact,
    btn_primary, btn_primary_lg, btn_secondary, btn_secondary_lg, card, count_badge, detail, disclosure_header,
    divider, divider_inset, empty_state, filter_toggle, focus_handle, heading, hero_card, icon_tile, row,
    sample_entrance, section, segmented, severity_tag, state_detail, status_pill, telemetry_chip, tinted_row,
    ButtonCursorExt as _, SemanticTone,
};

/// Concise, localized recovery guidance shown inline beneath a write refusal.
fn refusal_hint(code: &str) -> Option<SharedString> {
    let key = match code {
        "bad_name" => "hint.bad_name",
        "name_taken" => "hint.name_taken",
        "locked" => "hint.locked",
        "quota_exceeded" => "hint.quota_exceeded",
        "access_denied" => "hint.access_denied",
        "changed" => "hint.changed",
        "read_only" => "hint.read_only",
        "out_of_scope" => "hint.out_of_scope",
        _ => return None,
    };
    Some(text(t!(key)))
}

/// Translates common structured English engine log lines for French UI display while
/// leaving the underlying raw entry untouched when copied for diagnostics.
fn localize_log_message(raw: &str, fr: bool) -> SharedString {
    if !fr {
        if let Some(rest) = raw.strip_prefix("Refreshed folder: -") {
            return format!("Refreshed folder: {rest}").into();
        }
        return SharedString::from(raw.to_owned());
    }
    if let Some(inner) = raw
        .strip_prefix("Refreshed file list (")
        .and_then(|s| s.strip_suffix(" items)"))
    {
        return format!("Liste des fichiers actualisée ({inner} éléments)").into();
    }
    if let Some(rest) = raw.strip_prefix("Refreshed folder: ") {
        let cleaned = rest
            .trim_start_matches('-')
            .replace(" added", " ajouté(s)")
            .replace(" removed", " supprimé(s)")
            .replace(" updated", " mis à jour");
        return format!("Dossier actualisé : {cleaned}").into();
    }
    if let Some(rest) = raw.strip_prefix("Move/rename failed: ") {
        return format!("Déplacement/renommage impossible : {rest}").into();
    }
    SharedString::from(raw.to_owned())
}

/// Responsive layout metrics derived from the current window width.
#[derive(Clone, Copy)]
struct Layout {
    /// Narrow desktop / half-screen split (< 860 px).
    compact: bool,
    /// Wide enough for a single-line status hero with 3 trailing actions (>= 980 px).
    wide_hero: bool,
    /// Sidebar rail width.
    sidebar_w: f32,
}

impl Layout {
    fn from_window(window: &Window) -> Self {
        let w: f32 = window.viewport_size().width.into();
        let compact = w < 860.;
        Self {
            compact,
            wide_hero: w >= 980.,
            sidebar_w: if compact { 212. } else { 248. },
        }
    }
}

fn source_url() -> String {
    format!("https://github.com/{}", crate::REPOSITORY)
}

fn issues_url() -> String {
    format!("https://github.com/{}/issues", crate::REPOSITORY)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Sync,
    Activity,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivityTab {
    Feed,
    Logs,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivityFilter {
    All,
    Errors,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogFilter {
    All,
    Warnings,
    Errors,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WizardStep {
    Welcome,
    SignIn,
    Detected,
    Mode,
    Review,
}

impl WizardStep {
    fn ordinal(self) -> usize {
        match self {
            Self::Welcome => 0,
            Self::SignIn => 1,
            Self::Detected => 2,
            Self::Mode => 3,
            Self::Review => 4,
        }
    }

    fn label_key(self) -> &'static str {
        match self {
            Self::Welcome | Self::SignIn => "wizard.step_signin",
            Self::Detected => "wizard.step_onedrive",
            Self::Mode => "wizard.step_folder",
            Self::Review => "wizard.step_ready",
        }
    }
}

pub struct MainView {
    accounts: Entity<Accounts>,
    /// The account shown.
    state: Entity<AppState>,
    /// The first account: the app-wide choices (language, appearance,
    /// notifications, updates) are made with it.
    app: Entity<AppState>,
    /// Follows the account shown.
    _shown: Subscription,
    /// Window-scoped image cache so decoded PNGs drop from RAM & GPU atlas when the window closes.
    image_cache: Entity<RetainAllImageCache>,
    focus_handle: FocusHandle,
    page: Page,
    /// Lazily instantiated inputs (created only when their wizard step, accordion, or tab is open,
    /// and dropped once unused so InputState buffers/subscriptions stay off the heap).
    folder_name: Option<(Entity<InputState>, Subscription)>,
    exclusion: Option<(Entity<InputState>, Subscription)>,
    download_limit: Option<(Entity<InputState>, Subscription)>,
    upload_limit: Option<(Entity<InputState>, Subscription)>,
    activity_search: Option<(Entity<InputState>, Subscription)>,
    logs_search: Option<(Entity<InputState>, Subscription)>,
    /// Progressive-disclosure accordions on Overview & Settings (all collapsed by default).
    open_offline: bool,
    open_rules: bool,
    open_account: bool,
    open_diagnostics: bool,
    /// Session-scoped dismissal of the Overview OneDrive migration warning card.
    onedrive_migration_dismissed: bool,
    /// The list of top folders is open inside Folders & offline storage.
    choosing_folders: bool,
    /// Transfer rule editors expanded on the Overview page.
    editing_exclusions: bool,
    editing_limits: bool,
    /// Isolated sidebar telemetry footer (its 1 Hz timer notifies only itself, not MainView).
    telemetry_footer: Entity<TelemetryFooter>,
    /// Directional page & Activity tab entrance timestamps.
    page_enter_at: Instant,
    page_dir: f32,
    activity_tab_enter_at: Instant,
    activity_tab_dir: f32,
    /// Multi-step onboarding & migration wizard state.
    wizard_step: WizardStep,
    wizard_enter_at: Instant,
    wizard_dir: f32,
    wizard_last_signed_in: bool,
    wizard_bg_started_at: Instant,
    wizard_theme_hover: Option<usize>,
    /// Live validation flags for bandwidth limit inputs.
    download_limit_invalid: bool,
    upload_limit_invalid: bool,
    /// Inline confirmation states for high-impact actions.
    confirming_unlink: bool,
    confirming_remove: bool,
    confirming_download_all: bool,
    confirming_free_space: bool,
    /// Activity page tab and filters (errors vs all, and optional current-account filter).
    activity_tab: ActivityTab,
    activity_filter: ActivityFilter,
    activity_this_account: bool,
    /// Live logs panel filter, pause/freeze state, and most recently copied row.
    log_filter: LogFilter,
    logs_paused: bool,
    logs_frozen: Vec<bd_activity::LogEntry>,
    copied_log_id: Option<u64>,
    /// Language the placeholders were last written in.
    placeholder_language: Language,
    /// Last synced input values so external updates sync cleanly without clobbering active typing.
    synced_folder_name: Option<SharedString>,
    synced_download_limit: u64,
    synced_upload_limit: u64,
    /// Cached values so notice banners and sign-in panels can animate out cleanly.
    last_notice: Option<Status>,
    last_login_prompt: Option<LoginPrompt>,
    /// Scroll handles for virtualized lists (Recent Activity, Live Logs & Choose folders).
    activity_recent_scroll: VirtualListScrollHandle,
    logs_scroll: VirtualListScrollHandle,
    folders_scroll: VirtualListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, PartialEq, Eq)]
enum LoginPrompt {
    Browser,
    DeviceCode(SharedString),
}

fn login_prompt(state: &AppState) -> Option<LoginPrompt> {
    if let Some(code) = &state.login_code {
        Some(LoginPrompt::DeviceCode(code.clone()))
    } else if state.login_uri.is_some() {
        Some(LoginPrompt::Browser)
    } else {
        None
    }
}

impl Focusable for MainView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn text(value: std::borrow::Cow<'_, str>) -> SharedString {
    value.into_owned().into()
}

/// The BetterDrive app icon mark clipped analytically by GPUI's rounded-rect shader (zero alpha fringe).
/// Uses a dedicated 40×40 optically downsampled asset at titlebar sizes (`<= 24px`) so 1× Windows DPI
/// displays stay crisp instead of mipmap-less 13× downsampling.
fn logo(side: f32) -> impl IntoElement {
    let radius = px(side * 0.224);
    let asset = if side <= 24.0 {
        "bd/app-icon-sm.png"
    } else {
        "bd/app-icon.png"
    };
    div()
        .size(px(side))
        .flex_none()
        .rounded(radius)
        .overflow_hidden()
        .border_1()
        .border_color(Hsla::from(rgb(0x2E2859)).opacity(0.18))
        .child(img(asset).size_full().rounded(radius))
}

/// Aspect ratio (`width / height`) of the outlined Featherweight Aero (Sora) wordmark assets (`710 × 113`).
const WORDMARK_ASPECT: f32 = 710.0 / 113.0;

/// The BetterDrive outlined Sora wordmark (Horizon Dusk gradient on `Drive`),
/// matched automatically to the active Light/Dark palette.
fn wordmark(height: f32, palette: Tokens) -> impl IntoElement {
    let asset = if palette.dark {
        "bd/wordmark-dark.png"
    } else {
        "bd/wordmark-light.png"
    };
    img(asset).w(px(height * WORDMARK_ASPECT)).h(px(height)).flex_none()
}

/// Crisp native-text titlebar wordmark ("Better" Semibold + "Drive" Regular),
/// shaped directly by DirectWrite / CoreText so hairlines never alias on 1× Windows DPI.
fn titlebar_wordmark(palette: Tokens) -> impl IntoElement {
    h_flex()
        .items_baseline()
        .text_size(px(14.))
        .line_height(px(16.))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.fg)
                .child("Better"),
        )
        .child(
            div()
                .font_weight(FontWeight::NORMAL)
                .text_color(palette.fg.opacity(0.72))
                .child("Drive"),
        )
}

/// Official OneDrive or SharePoint brand icon, optically centered in a square box.
fn service_icon(library: bool, side: f32) -> impl IntoElement {
    let asset = if library {
        "bd/sharepoint.png"
    } else {
        "bd/onedrive.png"
    };
    div()
        .size(px(side))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .child(img(asset).size_full())
}

/// Picks a color-coded file-type icon for an activity entry based on its filename/extension,
/// falling back to the operation icon for system/drive-level events (`what` empty).
fn activity_item_icon(
    what: &str,
    kind: bd_activity::Kind,
    outcome: bd_activity::Outcome,
    tokens: Tokens,
) -> (IconName, Hsla) {
    use bd_activity::{Kind, Outcome};
    let wrong = outcome != Outcome::Done;
    if what.is_empty() {
        let icon = match kind {
            Kind::Download => IconName::ArrowDown,
            Kind::Upload => IconName::ArrowUp,
            Kind::CreateFolder => IconName::Folder,
            Kind::Move => IconName::Replace,
            Kind::Delete | Kind::RemoteDeleted => IconName::Trash,
            Kind::Read | Kind::Remote => IconName::RefreshCw,
            Kind::Throttled => IconName::Timer,
        };
        return (icon, if wrong { tokens.danger } else { tokens.muted });
    }
    let name = what.rsplit(['/', '\\']).next().unwrap_or(what);
    let color = |light_hex: u32, dark_hex: u32| -> Hsla {
        rgb(if tokens.dark { dark_hex } else { light_hex }).into()
    };
    let (icon, mut tint) = if kind == Kind::CreateFolder
        || (!name.contains('.')
            && matches!(
                kind,
                Kind::Remote | Kind::Move | Kind::Delete | Kind::RemoteDeleted
            ))
    {
        (IconName::Folder, color(0xD97706, 0xFBBF24))
    } else {
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "pdf" => (IconName::FileText, color(0xDC2626, 0xF87171)),
            "doc" | "docx" | "docm" | "odt" | "rtf" | "pages" | "txt" | "md" | "markdown" => {
                (IconName::FileText, color(0x2563EB, 0x60A5FA))
            }
            "xls" | "xlsx" | "xlsm" | "xlsb" | "csv" | "tsv" | "ods" | "numbers" => {
                (IconName::FileSpreadsheet, color(0x16A34A, 0x4ADE80))
            }
            "ppt" | "pptx" | "pptm" | "odp" | "key" => (IconName::Presentation, color(0xEA580C, 0xFB923C)),
            "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico" | "tif" | "tiff" | "heic" | "heif"
            | "avif" | "psd" | "ai" | "fig" => (IconName::FileImage, color(0x7C3AED, 0xA78BFA)),
            "mp4" | "mov" | "mkv" | "avi" | "webm" | "wmv" | "m4v" | "flv" | "mpg" | "mpeg" => {
                (IconName::FileVideoCamera, color(0xDB2777, 0xF472B6))
            }
            "mp3" | "wav" | "flac" | "aac" | "ogg" | "m4a" | "wma" | "opus" => {
                (IconName::FileMusic, color(0x0891B2, 0x22D3EE))
            }
            "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "iso" | "dmg" | "cab" => {
                (IconName::FileArchive, color(0xB45309, 0xF59E0B))
            }
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "kt" | "kts" | "java" | "class" | "c"
            | "cc" | "cpp" | "h" | "hpp" | "cs" | "go" | "rb" | "php" | "swift" | "html" | "htm" | "css" | "scss"
            | "less" | "json" | "yml" | "yaml" | "toml" | "xml" | "sql" | "sh" | "bash" | "zsh" | "ps1" | "bat"
            | "cmd" | "ini" | "cfg" | "env" | "lock" => (IconName::FileCode, color(0x0D9488, 0x2DD4BF)),
            "exe" | "msi" | "msix" | "appx" | "apk" | "ipa" | "deb" | "rpm" | "pkg" | "appimage" | "dll" | "so"
            | "dylib" => (IconName::Package, color(0x4F46E5, 0x818CF8)),
            _ => (IconName::File, tokens.icon),
        }
    };
    if wrong {
        tint = tokens.danger;
    }
    (icon, tint)
}

/// Framed OneDrive or SharePoint hero badge for the Sync status card.
fn service_hero_badge(library: bool, side: f32, tokens: Tokens) -> impl IntoElement {
    let radius = px(side * 0.224);
    let inner = (side * 0.68).round();
    div()
        .size(px(side))
        .flex_none()
        .rounded(radius)
        .bg(tokens.surface_subtle)
        .border_1()
        .border_color(tokens.border)
        .flex()
        .items_center()
        .justify_center()
        .child(service_icon(library, inner))
}

/// Interruptible height + opacity reveal for inline disclosure panels.
fn animated_disclosure(
    id: &'static str,
    open: bool,
    window: &mut Window,
    cx: &mut Context<MainView>,
    content: impl FnOnce(&mut Context<MainView>) -> AnyElement,
) -> Option<AnyElement> {
    let sample = gpui_kit::base::Presence::new(id, open)
        .transition(crate::motion::spatial(crate::motion::DURATION_NORMAL))
        .sample(window, cx);
    sample.should_render().then(|| {
        let child = div().opacity(sample.progress).child(content(cx)).into_any_element();
        gpui_kit::base::MotionReveal::new(
            gpui_kit::ElementId::NamedChild(gpui_kit::ElementId::from(id).into(), "reveal".into()),
            sample.progress,
            child,
        )
        .into_any_element()
    })
}

/// The digits of a limit field as kilobytes per second. `None`: not a usable number.
fn typed_limit(value: &str) -> Option<u64> {
    let digits: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    digits.parse::<u64>().ok().filter(|&n| n > 0 && n <= 10_000_000)
}

/// What can be done with one item of OneDrive, from a row that names it.
#[derive(Clone)]
struct ItemMenu {
    state: Entity<AppState>,
    /// The item's path in OneDrive.
    what: SharedString,
    /// False once the item is gone (deleted): only its path is left to copy.
    exists: bool,
    /// True when the host exposes a local folder path for local file actions.
    has_local: bool,
    file_manager: &'static str,
    frees_files: bool,
}

impl ItemMenu {
    fn fill(&self, menu: PopupMenu) -> PopupMenu {
        let entry =
            |label: std::borrow::Cow<'_, str>, icon: IconName, act: fn(&mut AppState, &str, &mut Context<AppState>)| {
                let (state, what) = (self.state.clone(), self.what.clone());
                let title = text(label);
                let accessible = title.clone();
                PopupMenuItem::element(move |_, _| {
                    h_flex()
                        .h(px(26.))
                        .flex_1()
                        .items_center()
                        .whitespace_nowrap()
                        .cursor_pointer()
                        .child(title.clone())
                })
                .accessibility_label(accessible)
                .icon(icon)
                .on_click(move |_, _, cx| state.update(cx, |s, cx| act(s, &what, cx)))
            };
        if !self.exists {
            return menu.item(entry(t!("item.copy_path"), IconName::Copy, |s, what, cx| {
                s.copy_item_path(what, cx)
            }));
        }
        let filename = self.what.rsplit('/').next().unwrap_or(self.what.as_ref());
        let is_office = bd_ffi::office_integration::core::office_uri_scheme(filename).is_some();
        let mut menu = menu;
        if self.has_local {
            menu = menu.item(entry(t!("item.open"), IconName::ExternalLink, |s, what, cx| {
                s.open_item(what, cx)
            }));
            if is_office {
                menu = menu.item(entry(t!("item.open_office"), IconName::ExternalLink, |s, what, cx| {
                    s.open_office_item(what, cx)
                }));
            }
            menu = menu
                .item(entry(
                    t!("item.reveal", app = self.file_manager),
                    IconName::FolderOpen,
                    |s, what, cx| s.reveal_item(what, cx),
                ))
                .item(entry(t!("item.copy_path"), IconName::Copy, |s, what, cx| {
                    s.copy_item_path(what, cx)
                }))
                .separator();
        } else if is_office {
            menu = menu
                .item(entry(t!("item.open_office"), IconName::ExternalLink, |s, what, cx| {
                    s.open_office_item(what, cx)
                }))
                .separator();
        }
        menu = menu
            .item(entry(t!("item.view_online"), IconName::Globe, |s, what, cx| {
                s.view_online(what, cx)
            }))
            .item(entry(t!("item.copy_link"), IconName::Link, |s, what, cx| {
                s.copy_share_link(what, cx)
            }));
        if !self.frees_files || !self.has_local {
            return menu;
        }
        menu.separator()
            .item(entry(t!("item.free"), IconName::HardDriveDownload, |s, what, cx| {
                s.free_item(what, cx)
            }))
    }

    /// The "…" button of a row.
    fn button(&self, id: SharedString) -> impl IntoElement {
        let menu = self.clone();
        btn_icon(
            id,
            IconName::Ellipsis,
            text(t!(
                "item.more",
                name = self.what.rsplit('/').next().unwrap_or_default()
            )),
        )
        .dropdown_menu(move |popup, _, _| menu.fill(popup))
    }
}

impl MainView {
    pub fn new(accounts: Entity<Accounts>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = accounts.read(cx).shown();
        let app = accounts.read(cx).first();
        let initial_folder_name = state.read(cx).folder_name.clone();
        let prefs = state.read(cx).prefs.clone();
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
        // Follow the system when it switches between light and dark.
        subscriptions.push(cx.observe_window_appearance(window, |this, window, cx| {
            let appearance = this.app.read(cx).settings.appearance;
            crate::apply_appearance(appearance, Some(window), cx);
            gpui_kit::base::apply_system_reduce_motion(cx);
        }));
        subscriptions.push(cx.observe_window_activation(window, |_, window, cx| {
            if window.is_window_active() {
                gpui_kit::base::apply_system_reduce_motion(cx);
                cx.notify();
            }
        }));

        let settings = app.read(cx).settings.clone();
        let initial_notice = state.read(cx).notice.clone().or_else(|| app.read(cx).notice.clone());
        let initial_login_prompt = login_prompt(state.read(cx));
        crate::apply_appearance(settings.appearance, Some(window), cx);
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
            let first_run = !s.secondary && !s.library;
            (
                s.signed_in,
                first_run,
                first_run && s.onedrive.as_ref().is_some_and(|f| !f.drives.is_empty()),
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
            _shown: shown,
            image_cache,
            focus_handle,
            page,
            folder_name: None,
            exclusion: None,
            download_limit: None,
            upload_limit: None,
            activity_search: None,
            logs_search: None,
            open_offline: env_page.as_deref() == Some("account"),
            open_rules: false,
            open_account: false,
            open_diagnostics: env_page.as_deref() == Some("about"),
            onedrive_migration_dismissed: false,
            choosing_folders: env_page.as_deref() == Some("account"),
            editing_exclusions: false,
            editing_limits: false,
            telemetry_footer,
            page_enter_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            page_dir: 1.0,
            activity_tab_enter_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            activity_tab_dir: 1.0,
            wizard_step: initial_wizard_step,
            wizard_enter_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            wizard_dir: 1.0,
            wizard_last_signed_in: initial_signed_in,
            wizard_bg_started_at: now,
            wizard_theme_hover: None,
            download_limit_invalid: false,
            upload_limit_invalid: false,
            confirming_unlink: false,
            confirming_remove: false,
            confirming_download_all: false,
            confirming_free_space: false,
            activity_tab,
            activity_filter: ActivityFilter::All,
            activity_this_account: false,
            log_filter: LogFilter::All,
            logs_paused: false,
            logs_frozen: Vec::new(),
            copied_log_id: None,
            placeholder_language: settings.language,
            synced_folder_name: initial_folder_name,
            synced_download_limit: prefs.download_limit_kbps,
            synced_upload_limit: prefs.upload_limit_kbps,
            last_notice: initial_notice,
            last_login_prompt: initial_login_prompt,
            activity_recent_scroll: VirtualListScrollHandle::new(),
            logs_scroll: VirtualListScrollHandle::new(),
            folders_scroll: VirtualListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn ensure_folder_name(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.folder_name {
            return input.clone();
        }
        let chosen = self
            .state
            .read(cx)
            .folder_name
            .clone()
            .unwrap_or_else(|| "BetterDrive".into());
        let input = cx.new(|cx| InputState::new(window, cx).default_value(chosen));
        let sub = cx.subscribe_in(&input, window, |_, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        self.folder_name = Some((input.clone(), sub));
        input
    }

    fn ensure_exclusion(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.exclusion {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("exclude.placeholder"))));
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.add_exclusion(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        self.exclusion = Some((input.clone(), sub));
        input
    }

    fn ensure_download_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.download_limit {
            return input.clone();
        }
        let limit = self.state.read(cx).prefs.download_limit_kbps;
        let initial = if limit > 0 { limit.to_string() } else { "1000".to_owned() };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("1–10000000").default_value(initial));
        let sub = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                let valid = typed_limit(&input.read(cx).value()).is_some();
                if this.download_limit_invalid == valid {
                    this.download_limit_invalid = !valid;
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                let typed = typed_limit(&input.read(cx).value());
                let active = this.state.read(cx).prefs.download_limit_kbps;
                if active > 0 {
                    match typed {
                        Some(limit) => {
                            this.download_limit_invalid = false;
                            this.synced_download_limit = limit;
                            this.state.update(cx, |s, cx| s.set_limits(Some(limit), None, cx));
                        }
                        None => {
                            this.download_limit_invalid = false;
                            input.update(cx, |i, cx| i.set_value(active.to_string(), window, cx));
                            cx.notify();
                        }
                    }
                }
            }
            _ => {}
        });
        self.download_limit = Some((input.clone(), sub));
        input
    }

    fn ensure_upload_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.upload_limit {
            return input.clone();
        }
        let limit = self.state.read(cx).prefs.upload_limit_kbps;
        let initial = if limit > 0 { limit.to_string() } else { "1000".to_owned() };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("1–10000000").default_value(initial));
        let sub = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::Change => {
                let valid = typed_limit(&input.read(cx).value()).is_some();
                if this.upload_limit_invalid == valid {
                    this.upload_limit_invalid = !valid;
                    cx.notify();
                }
            }
            InputEvent::PressEnter { .. } | InputEvent::Blur => {
                let typed = typed_limit(&input.read(cx).value());
                let active = this.state.read(cx).prefs.upload_limit_kbps;
                if active > 0 {
                    match typed {
                        Some(limit) => {
                            this.upload_limit_invalid = false;
                            this.synced_upload_limit = limit;
                            this.state.update(cx, |s, cx| s.set_limits(None, Some(limit), cx));
                        }
                        None => {
                            this.upload_limit_invalid = false;
                            input.update(cx, |i, cx| i.set_value(active.to_string(), window, cx));
                            cx.notify();
                        }
                    }
                }
            }
            _ => {}
        });
        self.upload_limit = Some((input.clone(), sub));
        input
    }

    fn ensure_activity_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.activity_search {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("activity.search_placeholder"))));
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        });
        self.activity_search = Some((input.clone(), sub));
        input
    }

    fn ensure_logs_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.logs_search {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("logs.search_placeholder"))));
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.logs_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        });
        self.logs_search = Some((input.clone(), sub));
        input
    }

    fn sync_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let language = self.app.read(cx).settings.language;
        if language != self.placeholder_language {
            self.placeholder_language = language;
            if let Some((input, _)) = &self.exclusion {
                input.update(cx, |input, cx| {
                    input.set_placeholder(text(t!("exclude.placeholder")), window, cx)
                });
            }
            if let Some((input, _)) = &self.activity_search {
                input.update(cx, |input, cx| {
                    input.set_placeholder(text(t!("activity.search_placeholder")), window, cx)
                });
            }
            if let Some((input, _)) = &self.logs_search {
                input.update(cx, |input, cx| {
                    input.set_placeholder(text(t!("logs.search_placeholder")), window, cx)
                });
            }
        }
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (folder_name, dl, ul) = {
            let s = self.state.read(cx);
            (
                s.folder_name.clone(),
                s.prefs.download_limit_kbps,
                s.prefs.upload_limit_kbps,
            )
        };
        if folder_name != self.synced_folder_name {
            self.synced_folder_name = folder_name.clone();
            if let Some((input, _)) = &self.folder_name {
                let value = folder_name.unwrap_or_default();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        if dl != self.synced_download_limit {
            self.synced_download_limit = dl;
            if dl > 0 {
                if let Some((input, _)) = &self.download_limit {
                    input.update(cx, |input, cx| input.set_value(dl.to_string(), window, cx));
                }
            }
        }
        if ul != self.synced_upload_limit {
            self.synced_upload_limit = ul;
            if ul > 0 {
                if let Some((input, _)) = &self.upload_limit {
                    input.update(cx, |input, cx| input.set_value(ul.to_string(), window, cx));
                }
            }
        }
    }

    fn sync_state_caches(&mut self, cx: &Context<Self>) {
        let s = self.state.read(cx);
        if let Some(notice) = &s.notice {
            self.last_notice = Some(notice.clone());
        }
        if let Some(prompt) = login_prompt(s) {
            self.last_login_prompt = Some(prompt);
        }
    }

    fn sync_app_caches(&mut self, cx: &Context<Self>) {
        if let Some(notice) = &self.app.read(cx).notice {
            self.last_notice = Some(notice.clone());
        }
    }

    fn clear_notices(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.notice = None;
            cx.notify();
        });
        if self.app != self.state {
            self.app.update(cx, |a, cx| {
                a.notice = None;
                cx.notify();
            });
        }
        let others: Vec<Entity<AppState>> = self.accounts.read(cx).list.clone();
        for acc in others {
            if acc.read(cx).notice.is_some() {
                acc.update(cx, |s, cx| {
                    s.notice = None;
                    cx.notify();
                });
            }
        }
    }

    fn add_exclusion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((exclusion, _)) = &self.exclusion else {
            return;
        };
        let typed = exclusion.read(cx).value().to_string();
        if self.state.update(cx, |s, cx| s.add_exclusion(&typed, cx)) {
            if let Some((exclusion, _)) = &self.exclusion {
                exclusion.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
    }

    fn commit_limits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (active_dl, active_ul) = {
            let p = &self.state.read(cx).prefs;
            (p.download_limit_kbps, p.upload_limit_kbps)
        };
        let mut next_dl = None;
        let mut next_ul = None;
        if active_dl > 0 {
            if let Some((download_limit, _)) = &self.download_limit {
                match typed_limit(&download_limit.read(cx).value()) {
                    Some(limit) if limit != active_dl => {
                        self.synced_download_limit = limit;
                        next_dl = Some(limit);
                    }
                    None => {
                        download_limit.update(cx, |i, cx| i.set_value(active_dl.to_string(), window, cx));
                    }
                    _ => {}
                }
            }
        }
        if active_ul > 0 {
            if let Some((upload_limit, _)) = &self.upload_limit {
                match typed_limit(&upload_limit.read(cx).value()) {
                    Some(limit) if limit != active_ul => {
                        self.synced_upload_limit = limit;
                        next_ul = Some(limit);
                    }
                    None => {
                        upload_limit.update(cx, |i, cx| i.set_value(active_ul.to_string(), window, cx));
                    }
                    _ => {}
                }
            }
        }
        if next_dl.is_some() || next_ul.is_some() {
            self.state.update(cx, |s, cx| s.set_limits(next_dl, next_ul, cx));
        }
    }

    /// Keeps the window on the account that is shown: after a switch, an
    /// addition, or the removal of the account it was on.
    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A further account that was unlinked leaves the list.
        let gone = {
            let accounts = self.accounts.read(cx);
            let shown = accounts.shown().read(cx);
            (shown.secondary && shown.unlinked && !shown.busy).then_some(accounts.current)
        };
        if let Some(index) = gone {
            self.accounts.update(cx, |accounts, cx| accounts.forget(index, cx));
        }
        let shown = self.accounts.read(cx).shown();
        if shown == self.state {
            return;
        }
        self._shown = cx.observe_in(&shown, window, |this, _, window, cx| {
            this.follow(window, cx);
            this.sync_inputs(window, cx);
            this.sync_state_caches(cx);
            cx.notify();
        });
        self.state = shown;
        self.confirming_unlink = false;
        self.confirming_remove = false;
        self.confirming_download_all = false;
        self.confirming_free_space = false;
        self.choosing_folders = false;
        self.editing_exclusions = false;
        self.editing_limits = false;
        self.download_limit_invalid = false;
        self.upload_limit_invalid = false;
        let (name, dl, ul, notice, login_prompt_now, next_signed_in, next_first_run, next_has_drives) = {
            let s = self.state.read(cx);
            let first_run = !s.secondary && !s.library;
            (
                s.folder_name.clone(),
                s.prefs.download_limit_kbps,
                s.prefs.upload_limit_kbps,
                s.notice.clone(),
                login_prompt(s),
                s.signed_in,
                first_run,
                first_run && s.onedrive.as_ref().is_some_and(|f| !f.drives.is_empty()),
            )
        };
        self.wizard_last_signed_in = next_signed_in;
        self.wizard_step = if !next_signed_in {
            if next_first_run {
                WizardStep::Welcome
            } else {
                WizardStep::SignIn
            }
        } else if next_has_drives {
            WizardStep::Detected
        } else {
            WizardStep::Mode
        };
        if notice.is_some() {
            self.last_notice = notice;
        }
        self.last_login_prompt = login_prompt_now;
        self.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
        self.folders_scroll.set_offset(point(px(0.), px(0.)));
        self.synced_folder_name = name;
        self.synced_download_limit = dl;
        self.synced_upload_limit = ul;
        // Drop per-account lazy inputs so they re-initialize cleanly if opened on the new account.
        self.folder_name = None;
        self.exclusion = None;
        self.download_limit = None;
        self.upload_limit = None;
        if matches!(self.page, Page::Sync | Page::Settings) {
            self.app.update(cx, |s, cx| s.refresh_onedrive(cx));
        }
    }

    fn profile_migration_target(
        &self,
        redirected_owners: &[String],
        cx: &Context<Self>,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf, Option<String>)> {
        let accounts = self.accounts.read(cx);
        let mut exact_target: Option<(std::path::PathBuf, std::path::PathBuf, Option<String>)> = None;
        let mut fallback_target: Option<(std::path::PathBuf, std::path::PathBuf, Option<String>)> = None;
        for entity in &accounts.list {
            let s = entity.read(cx);
            if s.library || s.folder_enabled != Some(true) {
                continue;
            }
            let (Ok(data_dir), Some(path)) = (s.host.data_dir(), s.host.folder_path()) else {
                continue;
            };
            let email = s.account.as_ref().map(|a| a.email.to_string()).filter(|e| !e.is_empty());
            if let Some(em) = &email {
                if redirected_owners.iter().any(|owner| owner.eq_ignore_ascii_case(em)) {
                    exact_target = Some((data_dir, path, email));
                    break;
                }
            }
            if fallback_target.is_none() {
                fallback_target = Some((data_dir, path, email));
            }
        }
        exact_target.or(fallback_target)
    }

    fn page_index(page: Page) -> usize {
        match page {
            Page::Sync => 0,
            Page::Activity => 1,
            Page::Settings => 2,
        }
    }

    fn show(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page != page {
            self.page_dir = if Self::page_index(page) >= Self::page_index(self.page) {
                1.0
            } else {
                -1.0
            };
            self.page_enter_at = Instant::now();
            if self.page == Page::Activity && page != Page::Activity {
                self.activity_search = None;
                self.logs_search = None;
                self.logs_paused = false;
                self.logs_frozen.clear();
            }
        }
        self.page = page;
        self.confirming_unlink = false;
        self.confirming_remove = false;
        self.confirming_download_all = false;
        self.confirming_free_space = false;
        if matches!(page, Page::Sync | Page::Settings) {
            self.app.update(cx, |s, cx| s.refresh_onedrive(cx));
        }
        cx.notify();
    }

    /// What is going on, with the code to type during a sign-in.
    fn status_line(&self, tokens: Tokens, cx: &Context<Self>) -> Div {
        self.status_line_for(&self.state, tokens, cx)
    }

    fn status_line_for(&self, source: &Entity<AppState>, tokens: Tokens, cx: &Context<Self>) -> Div {
        let state = source.read(cx);
        let overview = state.busy.then(|| state.sync_overview()).flatten();
        v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_1p5()
                    .items_start()
                    .text_sm()
                    .text_color(if state.status.failed {
                        tokens.danger
                    } else {
                        tokens.muted
                    })
                    .when(state.status.failed, |line| {
                        line.child(
                            div()
                                .h(px(20.))
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(IconName::CircleAlert).small()),
                        )
                    })
                    // The idle status only repeats the title above it.
                    .children(
                        match (&state.last_sync, state.is_idle()) {
                            _ if state.prefs.paused && !state.busy && !state.status.failed => {
                                Some(text(t!("sync.paused_detail")))
                            }
                            // Which files, not how many (scoped to the currently viewed account).
                            (_, true)
                                if state.activity.running.iter().any(|task| {
                                    !task.what.is_empty()
                                        && (task.account.is_empty() || task.account == state.data_path.as_ref())
                                }) =>
                            {
                                let named: Vec<&str> = state
                                    .activity
                                    .running
                                    .iter()
                                    .filter(|task| {
                                        !task.what.is_empty()
                                            && (task.account.is_empty() || task.account == state.data_path.as_ref())
                                    })
                                    .map(|task| task.what.rsplit('/').next().unwrap_or(&task.what))
                                    .collect();
                                Some(text(if named.len() == 1 {
                                    t!("activity.summary", what = named[0])
                                } else {
                                    t!("activity.summary_more", what = named[0], count = named.len() - 1)
                                }))
                            }
                            (Some(at), true) => Some(text(t!("menu.up_to_date", time = at))),
                            (None, true) => None,
                            _ => Some(state.status.text.clone()),
                        }
                        .map(|line| div().flex_1().min_w_0().child(line)),
                    ),
            )
            .when(state.busy, |col| {
                let bar = match overview.and_then(|o| o.percent) {
                    Some(pct) => Progress::new("status-line-progress")
                        .xsmall()
                        .value(pct)
                        .color(tokens.primary),
                    None => Progress::new("status-line-progress")
                        .xsmall()
                        .loading(true)
                        .color(tokens.primary),
                };
                col.child(bar)
            })
    }

    fn login_box(&self, prompt: LoginPrompt, tokens: Tokens, cx: &mut Context<Self>) -> Div {
        let mut panel = v_flex()
            .py_3()
            .px_4()
            .gap_2()
            .items_center()
            .rounded(px(10.))
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.surface_subtle);
        let mut buttons = h_flex().gap_2().pt_1();
        match prompt {
            LoginPrompt::DeviceCode(code) => {
                panel = panel
                    .child(
                        div()
                            .text_3xl()
                            .font_weight(FontWeight::BOLD)
                            .font_family(Tokens::mono_font())
                            .child(code),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(tokens.muted)
                            .child(text(t!("account.code_hint"))),
                    );
                buttons = buttons.child(
                    btn_secondary("login-copy-code")
                        .icon(Icon::new(IconName::Copy))
                        .label(text(t!("account.copy_code")))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.copy_login_code(cx))),
                        ),
                );
            }
            LoginPrompt::Browser => {
                panel = panel.child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted)
                        .child(text(t!("account.browser_hint"))),
                );
            }
        }
        buttons = buttons
            .child(
                btn_secondary("login-open-page")
                    .icon(Icon::new(IconName::ExternalLink))
                    .label(text(t!("account.open_page")))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_login_page(cx))),
                    ),
            )
            .child(
                btn_ghost("login-cancel", tokens, cx)
                    .label(text(t!("action.cancel")))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.cancel_sign_in(cx))),
                    ),
            );
        panel.child(buttons)
    }

    /// Modal confirmation prompt displayed before an `odopen://` SharePoint link
    /// can escalate OAuth scopes (`Files.ReadWrite.All`, `Sites.ReadWrite.All`) or
    /// add a SharePoint library.
    fn render_pending_link_dialog(
        &self,
        tokens: Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pending = self.accounts.read(cx).pending_link().cloned()?;
        let site_label = if pending.link.site.is_empty() {
            "—".to_owned()
        } else {
            pending.link.site.clone()
        };
        let library_label = if pending.link.library.is_empty() {
            "—".to_owned()
        } else {
            pending.link.library.clone()
        };
        let detail_row = |label: SharedString, value: String, mono: bool| {
            h_flex()
                .w_full()
                .justify_between()
                .items_start()
                .gap_3()
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(tokens.muted)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_right()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(tokens.fg)
                        .when(mono, |el| el.font_family(Tokens::mono_font()))
                        .child(value),
                )
        };

        let backdrop = if tokens.dark {
            Hsla::from(rgb(0x06050B)).opacity(0.72)
        } else {
            Hsla::from(rgb(0x16142A)).opacity(0.42)
        };

        Some(
            div()
                .id("pending-link-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .p_5()
                .bg(backdrop)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.accounts.update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                }))
                .on_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                    if ev.keystroke.key.as_str() == "escape" {
                        this.accounts.update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                    }
                }))
                .child(
                    v_flex()
                        .id("pending-link-dialog")
                        .w_full()
                        .max_w(px(460.))
                        .p_5()
                        .gap_4()
                        .rounded(px(14.))
                        .bg(tokens.surface)
                        .border_1()
                        .border_color(if tokens.dark { tokens.border_strong } else { tokens.border })
                        .shadow_lg()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            h_flex()
                                .items_start()
                                .justify_between()
                                .gap_3()
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .items_center()
                                        .gap_3()
                                        .child(service_hero_badge(true, 36., tokens))
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_0p5()
                                                .child(
                                                    div()
                                                        .text_base()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(tokens.fg)
                                                        .child(text(t!("library.confirm_title"))),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(tokens.muted)
                                                        .child(text(t!("library.confirm_detail"))),
                                                ),
                                        ),
                                )
                                .child(
                                    btn_icon("pending-link-close", IconName::Close, text(t!("action.dismiss")))
                                        .size(px(26.))
                                        .rounded(px(6.))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts
                                                .update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                                        })),
                                ),
                        )
                        .child(
                            v_flex()
                                .w_full()
                                .p_3()
                                .gap_2()
                                .rounded(px(10.))
                                .bg(tokens.surface_subtle)
                                .border_1()
                                .border_color(tokens.border_subtle)
                                .child(detail_row(
                                    text(t!("library.confirm_host")),
                                    pending.link.host.clone(),
                                    true,
                                ))
                                .child(divider(tokens))
                                .child(detail_row(
                                    text(t!("library.confirm_site")),
                                    site_label,
                                    false,
                                ))
                                .child(divider(tokens))
                                .child(detail_row(
                                    text(t!("library.confirm_library")),
                                    library_label,
                                    false,
                                ))
                                .child(divider(tokens))
                                .child(detail_row(
                                    text(t!("library.confirm_account")),
                                    pending.account_email.clone(),
                                    false,
                                )),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .p_3()
                                .gap_2p5()
                                .items_start()
                                .rounded(px(10.))
                                .bg(tokens.warning.opacity(if tokens.dark { 0.12 } else { 0.10 }))
                                .border_1()
                                .border_color(tokens.warning.opacity(if tokens.dark { 0.34 } else { 0.28 }))
                                .child(
                                    Icon::new(IconName::CircleAlert)
                                        .small()
                                        .flex_none()
                                        .mt(px(1.))
                                        .text_color(tokens.warning),
                                )
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(tokens.fg)
                                                .child(text(t!("library.confirm_permissions_title"))),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(tokens.muted)
                                                .child(text(t!(
                                                    "library.confirm_permissions_detail",
                                                    account = pending.account_email
                                                ))),
                                        ),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .justify_end()
                                .gap_2()
                                .child(
                                    btn_secondary("pending-link-cancel")
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts
                                                .update(cx, |accounts, cx| accounts.cancel_pending_link(cx));
                                        })),
                                )
                                .child(
                                    btn_primary("pending-link-confirm")
                                        .label(text(t!("library.confirm_action")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.accounts
                                                .update(cx, |accounts, cx| accounts.confirm_pending_link(cx));
                                        })),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Zero-CLS floating bottom-right snackbar / toast (slides up 12px + fades in over 200ms;
    /// snaps cleanly when OS Reduce Motion is enabled).
    fn render_snackbar(
        &self,
        id: &'static str,
        active: Option<Status>,
        fallback: Option<Status>,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let present = active.is_some();
        let sample = gpui_kit::base::Presence::new(id, present)
            .transition(crate::motion::spatial(crate::motion::DURATION_REVEAL))
            .sample(window, cx);
        if !sample.should_render() {
            return None;
        }
        let notice = active.or(fallback)?;
        let p = sample.progress;
        let slide_y = if cx.reduce_motion() { 0.0 } else { (1.0 - p) * 12.0 };
        let tint = if notice.failed { tokens.danger } else { tokens.success };
        Some(
            div()
                .absolute()
                .bottom(px(20. - slide_y))
                .right(px(20.))
                .opacity(p)
                .child(
                    h_flex()
                        .max_w(px(440.))
                        .pl_3p5()
                        .pr_2()
                        .py_2p5()
                        .gap_2p5()
                        .items_center()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(if notice.failed {
                            tint.opacity(if tokens.dark { 0.50 } else { 0.35 })
                        } else if tokens.dark {
                            tokens.border_strong
                        } else {
                            tokens.border
                        })
                        .bg(if tokens.dark { rgb(0x211F33).into() } else { tokens.surface })
                        .shadow_lg()
                        .child(
                            Icon::new(if notice.failed {
                                IconName::CircleAlert
                            } else {
                                IconName::CircleCheck
                            })
                            .small()
                            .flex_none()
                            .text_color(tint),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if notice.failed { tint } else { tokens.fg })
                                .child(notice.text),
                        )
                        .child(
                            btn_icon_compact("dismiss-notice", IconName::Close, text(t!("action.dismiss")))
                                .on_click(cx.listener(|this, _, _, cx| this.clear_notices(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    fn render_login_box(
        &self,
        id: &'static str,
        active: Option<LoginPrompt>,
        tokens: Tokens,
        padded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let present = active.is_some();
        let sample = gpui_kit::base::Presence::new(id, present)
            .transition(crate::motion::spatial(crate::motion::DURATION_REVEAL))
            .sample(window, cx);
        let opacity = gpui_kit::base::transition(
            (id, "fade"),
            if present { 1.0_f32 } else { 0.0_f32 },
            crate::motion::fade(crate::motion::DURATION_FADE),
            window,
            cx,
        );
        if !(sample.should_render() || opacity > 0.001) {
            return None;
        }
        let prompt = active.or_else(|| self.last_login_prompt.clone())?;
        let content = self.login_box(prompt, tokens, cx);
        let wrapped = if padded {
            div().px_4().pb_4().opacity(opacity).child(content).into_any_element()
        } else {
            div().opacity(opacity).child(content).into_any_element()
        };
        if cx.reduce_motion() {
            Some(wrapped)
        } else {
            Some(
                gpui_kit::base::MotionReveal::new(
                    gpui_kit::ElementId::NamedChild(gpui_kit::ElementId::from(id).into(), "reveal".into()),
                    sample.progress,
                    wrapped,
                )
                .into_any_element(),
            )
        }
    }

    // ---- First-run setup wizard -----------------------------------------

    fn set_wizard_step(&mut self, next: WizardStep, cx: &mut Context<Self>) {
        if self.wizard_step != next {
            self.wizard_dir = if next.ordinal() >= self.wizard_step.ordinal() {
                1.0
            } else {
                -1.0
            };
            self.wizard_step = next;
            self.wizard_enter_at = Instant::now();
            cx.notify();
        }
    }

    fn render_setup(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let busy = state.busy;
        let signed_in = state.signed_in;
        let found = state.onedrive.clone();
        let selected_drive = state.selected_migration_drive();
        let takeover_drive = state.matching_takeover_drive();
        let choices = state.setup;
        let place = state.folder_place.clone();
        let library = state.library;
        let secondary = state.secondary;
        let supports_profile_migration = state.supports_profile_migration;
        let nameable = state.folder_name.is_some();
        let account = state.account.clone();
        let file_manager = state.file_manager();
        let login_hint = state.preferred_login_hint();
        let login_prompt_now = login_prompt(state);
        let show_status = busy || state.status.failed;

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
        let settings_import_unavailable = !secondary
            && found
                .as_ref()
                .is_some_and(|f| f.settings_import_unavailable);
        let show_detected = !library && (!detected_drives.is_empty() || (!secondary && needs_folder_access));

        // Keep wizard step synced with sign-in transitions (e.g. completing OAuth in browser).
        if !signed_in {
            if !matches!(self.wizard_step, WizardStep::Welcome | WizardStep::SignIn) {
                self.wizard_dir = -1.0;
                self.wizard_step = WizardStep::SignIn;
                self.wizard_enter_at = Instant::now();
            } else if self.wizard_step == WizardStep::Welcome && (secondary || library) {
                self.wizard_step = WizardStep::SignIn;
            }
        } else if !self.wizard_last_signed_in || matches!(self.wizard_step, WizardStep::Welcome | WizardStep::SignIn) {
            self.wizard_dir = 1.0;
            self.wizard_step = if show_detected {
                WizardStep::Detected
            } else {
                WizardStep::Mode
            };
            self.wizard_enter_at = Instant::now();
        } else if self.wizard_step == WizardStep::Detected && !show_detected {
            self.wizard_step = WizardStep::Mode;
        }
        self.wizard_last_signed_in = signed_in;

        let steps: Vec<WizardStep> = if show_detected {
            vec![WizardStep::SignIn, WizardStep::Detected, WizardStep::Mode, WizardStep::Review]
        } else {
            vec![WizardStep::SignIn, WizardStep::Mode, WizardStep::Review]
        };
        let active_idx = steps
            .iter()
            .position(|&s| s == self.wizard_step)
            .unwrap_or(0);

        let using_takeover = choices.folder
            && choices.take_over_in_place
            && (takeover_drive.is_some()
                || selected_drives.iter().any(|d| d.can_take_over_in_place));
        let replaceable = found.as_ref().filter(|f| !secondary && (f.running || f.autostart));
        let signed_in_email = account
            .as_ref()
            .map(|a| a.email.as_ref())
            .filter(|e| !e.is_empty());
        let signed_in_personal = account.as_ref().map(|a| a.personal);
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

        // Helper for step heading + concise 1-line subtitle.
        let step_intro = |title: SharedString, subtitle: SharedString| {
            v_flex()
                .gap_1()
                .px_0p5()
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.fg)
                        .child(title),
                )
                .child(div().text_sm().text_color(palette.muted).child(subtitle))
        };

        // Shared beveled ("biseau") primary & secondary button styles across every wizard step.
        let wizard_primary = |id: &'static str| {
            btn_primary_lg(id)
                .rounded(px(9.))
                .font_weight(FontWeight::SEMIBOLD)
                .border_1()
                .border_color(gpui_kit::white().opacity(if palette.dark { 0.18 } else { 0.22 }))
                .shadow(vec![
                    BoxShadow {
                        color: gpui_kit::white().opacity(if palette.dark { 0.34 } else { 0.38 }),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(1.5),
                        spread_radius: px(0.),
                        inset: true,
                    },
                    BoxShadow {
                        color: gpui_kit::black().opacity(if palette.dark { 0.32 } else { 0.24 }),
                        offset: point(px(0.), px(-1.5)),
                        blur_radius: px(2.),
                        spread_radius: px(0.),
                        inset: true,
                    },
                    BoxShadow {
                        color: gpui_kit::white().opacity(0.10),
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(3.),
                        spread_radius: px(0.5),
                        inset: true,
                    },
                    BoxShadow {
                        color: gpui_kit::black().opacity(if palette.dark { 0.32 } else { 0.16 }),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(3.),
                        spread_radius: px(0.),
                        inset: false,
                    },
                    BoxShadow {
                        color: palette.primary.opacity(if palette.dark { 0.30 } else { 0.24 }),
                        offset: point(px(0.), px(6.)),
                        blur_radius: px(16.),
                        spread_radius: px(-3.),
                        inset: false,
                    },
                ])
        };

        let wizard_secondary = |id: &'static str| {
            btn_secondary_lg(id)
                .rounded(px(9.))
                .shadow(vec![
                    BoxShadow {
                        color: gpui_kit::white().opacity(if palette.dark { 0.11 } else { 0.85 }),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(1.),
                        spread_radius: px(0.),
                        inset: true,
                    },
                    BoxShadow {
                        color: gpui_kit::black().opacity(if palette.dark { 0.30 } else { 0.08 }),
                        offset: point(px(0.), px(-1.2)),
                        blur_radius: px(1.5),
                        spread_radius: px(0.),
                        inset: true,
                    },
                    BoxShadow {
                        color: gpui_kit::black().opacity(if palette.dark { 0.24 } else { 0.06 }),
                        offset: point(px(0.), px(1.)),
                        blur_radius: px(3.),
                        spread_radius: px(0.),
                        inset: false,
                    },
                ])
        };

        // ---- Step body --------------------------------------------------
        let is_welcome = self.wizard_step == WizardStep::Welcome;
        let reduce_motion = cx.reduce_motion();
        let started_at = self.wizard_bg_started_at;
        let step_content: AnyElement = match self.wizard_step {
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
                                                            this.state.update(cx, |s, cx| s.sign_in_with_device_code(cx))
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
                                                    this.state.update(cx, |s, cx| {
                                                        s.sign_in_different_account(cx)
                                                    })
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
                let groups = crate::accounts::group_detected_drives(&detected_drives);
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
                                    wizard_primary("wizard-macos-grant-access")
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
                        let group_has_sp = group.drives.iter().any(|d| {
                            d.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary)
                        });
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
                                                a.sign_in_for_migration(
                                                    sign_in_email.clone(),
                                                    group_has_sp,
                                                    cx,
                                                );
                                            });
                                        }))
                                        .into_any_element()
                                }),
                        );

                        for drive in group.drives {
                            let idx = drive_row_idx;
                            drive_row_idx += 1;
                            group_card = group_card.child(divider(palette));
                            for w in &drive.warnings {
                                if !warnings.contains(w) {
                                    warnings.push(w.clone());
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

            WizardStep::Mode => {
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
                                    wizard_secondary("setup-place")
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
                    wizard_secondary("wizard-mode-back")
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
                    .child(step_intro(intro_title, intro_sub))
                    .child(mode_cards)
                    .child(
                        h_flex()
                            .pt_2()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(back_button)
                            .child(
                                wizard_primary("wizard-mode-next")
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

            WizardStep::Review => {
                let typed_name = self
                    .folder_name
                    .as_ref()
                    .map(|(i, _)| i.read(cx).value().trim().to_string())
                    .unwrap_or_else(|| {
                        self.synced_folder_name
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
                    summary = summary.child(divider(palette)).child(
                        row(
                            IconName::FolderInput,
                            text(t!("wizard.review_kfm")),
                            detail(text(t!("wizard.move_kfm_short", folders = kfm_folders)), palette.muted),
                            palette,
                        ),
                    );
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
                            parts.push(t!("setup.import_download", limit = found.download_limit_kbps).into_owned());
                        }
                        if found.upload_limit_kbps > 0 {
                            parts.push(t!("setup.import_upload", limit = found.upload_limit_kbps).into_owned());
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

                let cta_label = if using_takeover || (!secondary && replaceable.is_some() && will_stop_onedrive) {
                    text(t!("wizard.finish_switch"))
                } else {
                    text(t!("setup.finish"))
                };

                v_flex()
                    .gap_4()
                    .child(step_intro(
                        text(t!("wizard.review_title")),
                        text(t!("wizard.review_subtitle")),
                    ))
                    .when(!all_drives_selected && (using_takeover || replaceable.is_some()), |col| {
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
                    })
                    .child(summary)
                    .child(
                        h_flex()
                            .pt_2()
                            .w_full()
                            .items_center()
                            .justify_between()
                            .child(
                                wizard_secondary("wizard-review-back")
                                    .px_4()
                                    .label(text(t!("wizard.back")))
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_wizard_step(WizardStep::Mode, cx);
                                    })),
                            )
                            .child(
                                wizard_primary("setup-finish")
                                    .px_5()
                                    .label(cta_label)
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let name = nameable.then(|| {
                                            this.folder_name
                                                .as_ref()
                                                .map(|(i, _)| i.read(cx).value().to_string())
                                                .unwrap_or_else(|| {
                                                    this.synced_folder_name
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
        };

        let eased = sample_entrance(self.wizard_enter_at, 180, window, cx);
        let slide_x = (1.0 - eased) * 14.0 * self.wizard_dir;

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

    /// Compact icon-only theme picker (System / Light / Dark) with a liquid-style
    /// toggle morph capsule that glides & stretches on click and softly tracks hover.
    fn render_icon_theme_picker(
        &mut self,
        active_idx: usize,
        palette: Tokens,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let slot_w: f32 = 34.0;
        let slot_h: f32 = 30.0;
        let gap: f32 = 2.0;
        let pad: f32 = 3.0;
        let stride = slot_w + gap;

        let target_x = pad + active_idx as f32 * stride;
        let active_x = transition(
            "wizard-theme-active-x",
            target_x,
            crate::motion::spatial(Duration::from_millis(220)),
            window,
            cx,
        );
        // Mid-flight liquid morph: capsule stretches horizontally while sliding and settles back.
        let travel = (target_x - active_x).abs();
        let hover_active = self.wizard_theme_hover == Some(active_idx);
        let hover_swell = transition(
            "wizard-theme-active-swell",
            if hover_active { 1.0_f32 } else { 0.0_f32 },
            crate::motion::spatial(Duration::from_millis(160)),
            window,
            cx,
        );
        let stretch_x = (travel * 0.34).min(14.0) + hover_swell * 2.0;
        let squish_y = (travel * 0.07).min(2.2);
        let pill_w = slot_w + stretch_x;
        let pill_h = slot_h - squish_y;
        let pill_left = active_x - stretch_x * 0.5;
        let pill_top = pad + squish_y * 0.5;

        // Soft hover-tracking capsule that glides smoothly to any hovered inactive icon.
        let hovered_inactive = self.wizard_theme_hover.filter(|&i| i != active_idx);
        let hover_target_x = pad + hovered_inactive.unwrap_or(active_idx) as f32 * stride;
        let hover_x = transition(
            "wizard-theme-hover-x",
            hover_target_x,
            crate::motion::spatial(Duration::from_millis(180)),
            window,
            cx,
        );
        let hover_opacity = transition(
            "wizard-theme-hover-op",
            if hovered_inactive.is_some() { 1.0_f32 } else { 0.0_f32 },
            crate::motion::fade(Duration::from_millis(140)),
            window,
            cx,
        );
        let hover_stretch = ((hover_target_x - hover_x).abs() * 0.25).min(10.0);

        let hover_capsule = div()
            .absolute()
            .top(px(pad + 1.0))
            .left(px(hover_x - hover_stretch * 0.5))
            .w(px(slot_w + hover_stretch))
            .h(px(slot_h - 2.0))
            .rounded_full()
            .bg(palette.hover_subtle.opacity(hover_opacity));

        let active_capsule = div()
            .absolute()
            .top(px(pill_top))
            .left(px(pill_left))
            .w(px(pill_w))
            .h(px(pill_h))
            .rounded_full()
            .bg(palette.surface)
            .border_1()
            .border_color(if palette.dark {
                gpui_kit::white().opacity(0.14)
            } else {
                palette.border
            })
            .shadow(vec![
                BoxShadow {
                    color: gpui_kit::white().opacity(if palette.dark { 0.14 } else { 0.90 }),
                    offset: point(px(0.), px(1.)),
                    blur_radius: px(1.),
                    spread_radius: px(0.),
                    inset: true,
                },
                BoxShadow {
                    color: gpui_kit::black().opacity(if palette.dark { 0.34 } else { 0.10 }),
                    offset: point(px(0.), px(1.5)),
                    blur_radius: px(4.),
                    spread_radius: px(0.),
                    inset: false,
                },
            ]);

        let items: [(usize, &'static str, IconName, Appearance, Hsla); 3] = [
            (0, "wizard-theme-sys", IconName::SunMoon, Appearance::System, palette.primary),
            (1, "wizard-theme-light", IconName::Sun, Appearance::Light, palette.apricot),
            (2, "wizard-theme-dark", IconName::Moon, Appearance::Dark, palette.primary),
        ];

        let mut row = h_flex().relative().gap(px(gap)).items_center();
        for (idx, id, icon, choice, active_tint) in items {
            let is_active = idx == active_idx;
            let is_hovered = self.wizard_theme_hover == Some(idx);
            let fh = focus_handle(id, window, cx);
            let lift = transition(
                (id, "lift"),
                if is_hovered && !is_active { -1.2_f32 } else { 0.0_f32 },
                crate::motion::spatial(Duration::from_millis(150)),
                window,
                cx,
            );
            let icon_color = if is_active {
                active_tint
            } else if is_hovered {
                palette.fg
            } else {
                palette.muted
            };

            row = row.child(
                div()
                    .id(id)
                    .w(px(slot_w))
                    .h(px(slot_h))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .track_focus(&fh)
                    .tab_stop(true)
                    .focus_visible(|s| s.border_color(palette.ring))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        let next = if *hovered {
                            Some(idx)
                        } else if this.wizard_theme_hover == Some(idx) {
                            None
                        } else {
                            this.wizard_theme_hover
                        };
                        if next != this.wizard_theme_hover {
                            this.wizard_theme_hover = next;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                        crate::apply_appearance(choice, Some(window), cx);
                    }))
                    .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, window, cx| {
                        if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                            this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                            crate::apply_appearance(choice, Some(window), cx);
                        }
                    }))
                    .child(
                        div()
                            .mt(px(lift))
                            .child(Icon::new(icon).small().text_color(icon_color)),
                    ),
            );
        }

        div()
            .id("wizard-theme-picker")
            .relative()
            .p(px(pad))
            .rounded_full()
            .bg(palette.segment_track)
            .border_1()
            .border_color(palette.border_subtle)
            .shadow(vec![BoxShadow {
                color: gpui_kit::black().opacity(if palette.dark { 0.28 } else { 0.06 }),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: true,
            }])
            .child(hover_capsule)
            .child(active_capsule)
            .child(row)
    }
}

/// Smoothly samples the BetterDrive cloud icon's 3-color palette
/// (Electric Indigo -> Orchid Pink -> Warm Apricot) along a cyclic phase `u` in `[0, 1)`.
fn icon_palette_color(u: f32) -> Hsla {
    let c0: Hsla = rgb(0x6366FF).into(); // Left cloud lobe — Indigo
    let c1: Hsla = rgb(0xF35AC4).into(); // Top cloud lobe — Orchid Pink
    let c2: Hsla = rgb(0xFFA048).into(); // Right cloud lobe — Warm Apricot
    let stops = [c0, c1, c2];
    let p = u.rem_euclid(1.0) * 3.0;
    let idx = (p.floor() as usize) % 3;
    let next = (idx + 1) % 3;
    let f = p - p.floor();
    let a = stops[idx];
    let b = stops[next];
    // Shortest-arc hue interpolation so Indigo <-> Orchid <-> Apricot never passes through green.
    let mut dh = b.h - a.h;
    if dh > 0.5 {
        dh -= 1.0;
    } else if dh < -0.5 {
        dh += 1.0;
    }
    Hsla {
        h: (a.h + dh * f).rem_euclid(1.0),
        s: a.s + (b.s - a.s) * f,
        l: a.l + (b.l - a.l) * f,
        a: 1.0,
    }
}

/// Maps an angle (radians, screen coords: 0=right, -PI/2=top, PI=left) to the
/// BetterDrive cloud icon's natural 3-color spatial palette:
/// Left = Electric Indigo, Top = Orchid Pink, Right = Warm Apricot.
fn icon_angle_color(ang: f32, color_shift: f32) -> Hsla {
    // Map angle so PI -> 0.0 (Indigo), -PI/2 -> 1/3 (Orchid), ~0.15 -> 2/3 (Apricot).
    let normalized = ((ang + std::f32::consts::PI) / (2.0 * std::f32::consts::PI) + color_shift).rem_euclid(1.0);
    icon_palette_color(normalized)
}

/// Renders the BetterDrive app icon surrounded by an organic, wavy solar-corona
/// glow whose individual rays vary in length, thickness, and sway speed — colored
/// from the icon's Indigo / Orchid Pink / Warm Apricot palette.
fn render_shiny_logo(side: f32, palette: Tokens, started_at: Instant, reduce_motion: bool) -> impl IntoElement {
    let stage: f32 = side + 200.0;
    let pad = (stage - side) * 0.5;
    let radius = side * 0.224;

    let indigo: Hsla = rgb(0x6366FF).into();
    let orchid: Hsla = rgb(0xF35AC4).into();
    let apricot: Hsla = rgb(0xFFA048).into();

    // GPU-native solar corona evaluated directly in the paint pass on every vsync
    // frame (true 60/120Hz without re-laying out MainView; static under Reduce Motion).
    let glow_canvas = canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let t = if reduce_motion {
                0.0_f32
            } else {
                if window.is_window_active() {
                    window.request_animation_frame();
                }
                started_at.elapsed().as_secs_f32()
            };

            let cx = f32::from(bounds.origin.x) + f32::from(bounds.size.width) * 0.5;
            let cy = f32::from(bounds.origin.y) + f32::from(bounds.size.height) * 0.5;
            let dark = palette.dark;
            let color_shift = if reduce_motion { 0.0 } else { t * 0.055 };
            let rim_color = icon_palette_color(if reduce_motion { 0.15 } else { t * 0.08 });

            // 1. Steady soft tri-color core glow hugging the icon squircle.
            let core_lobes: [(f32, Hsla, f32); 3] = [
                (std::f32::consts::PI, indigo, if dark { 0.36 } else { 0.25 }),
                (-std::f32::consts::FRAC_PI_2, orchid, if dark { 0.32 } else { 0.22 }),
                (0.15, apricot, if dark { 0.32 } else { 0.22 }),
            ];
            for (ang, color, alpha) in core_lobes {
                let off = side * 0.10;
                let sz = side * 0.80;
                let b = Bounds::new(
                    point(px(cx + ang.cos() * off - sz * 0.5), px(cy + ang.sin() * off - sz * 0.5)),
                    size(px(sz), px(sz)),
                );
                window.paint_drop_shadows(
                    b,
                    Corners::all(px(sz * 0.30)),
                    &[BoxShadow {
                        color: color.opacity(alpha),
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(18.),
                        spread_radius: px(0.),
                        inset: false,
                    }],
                );
            }

            // 2. 12 distinct, softly blurred wavy solar corona rays ("rayons") with uneven
            //    lengths, thicknesses, and lively independent undulation (no hard vector edges).
            //    Tuple: (angle_deg, base_length_factor, base_thickness_px, wave_freq, phase)
            const RAYS: [(f32, f32, f32, f32, f32); 12] = [
                (10.0, 1.50, 11.5, 1.65, 0.2),
                (42.0, 0.78, 6.0, 2.25, 1.8),
                (70.0, 1.66, 13.5, 1.40, 3.2),
                (102.0, 0.84, 6.8, 2.10, 0.9),
                (132.0, 1.48, 11.0, 1.55, 4.5),
                (165.0, 0.74, 5.8, 2.35, 2.4),
                (194.0, 1.68, 14.0, 1.35, 5.1),
                (226.0, 0.86, 6.6, 2.05, 1.2),
                (255.0, 1.54, 12.0, 1.50, 3.9),
                (288.0, 0.78, 6.0, 2.30, 0.6),
                (316.0, 1.62, 13.0, 1.45, 2.8),
                (344.0, 0.82, 6.5, 2.15, 4.9),
            ];

            let half = side * 0.5;
            let corona_spin = if reduce_motion { 0.0 } else { t * 0.18 };
            for (deg, len_fac, base_w, freq, phase) in RAYS {
                let base_ang = deg.to_radians() + corona_spin;
                let (sway, len_wave, thick_wave, shimmer) = if reduce_motion {
                    (0.0, 0.0, 1.0, 1.0)
                } else {
                    let s1 = (t * freq + phase).sin();
                    let s2 = (t * (freq * 0.63) + phase * 1.7).cos();
                    (
                        0.12 * (t * (freq * 0.72) + phase * 1.3).sin(),
                        0.46 * s1 + 0.18 * s2,
                        0.82 + 0.26 * (t * (freq * 0.85) + phase * 0.9).cos(),
                        0.68 + 0.44 * (0.5 + 0.5 * s1),
                    )
                };

                let ang = base_ang + sway;
                let dx = ang.cos();
                let dy = ang.sin();

                let reach = (side * 0.46) * (len_fac + len_wave).max(0.35);
                let ray_w = base_w * thick_wave;
                let color = icon_angle_color(ang, color_shift);

                // Step 3 tapering, softly blurred SDF light plumes outward along each ray:
                // tight enough blur (8-16px) so individual sunbeams read clearly as wavy rays,
                // yet 100% Gaussian-soft with zero visible lines.
                // Tuple: (fraction_along_ray, size_factor, blur_px, dark_alpha, light_alpha)
                let steps: [(f32, f32, f32, f32, f32); 3] = [
                    (0.24, 1.30, 8.0 + ray_w * 0.35, 0.34, 0.26),
                    (0.58, 0.92, 11.0 + ray_w * 0.45, 0.26, 0.20),
                    (0.92, 0.58, 14.5 + ray_w * 0.55, 0.18, 0.13),
                ];
                for (frac, sz_fac, blur, da, la) in steps {
                    let dist = half * 0.82 + reach * frac;
                    let sz = (ray_w * sz_fac).clamp(5.0, 20.0);
                    let b = Bounds::new(
                        point(px(cx + dx * dist - sz * 0.5), px(cy + dy * dist - sz * 0.5)),
                        size(px(sz), px(sz)),
                    );
                    let alpha = (if dark { da } else { la } * shimmer).clamp(0.0, 0.52);
                    window.paint_drop_shadows(
                        b,
                        Corners::all(px(sz * 0.5)),
                        &[BoxShadow {
                            color: color.opacity(alpha),
                            offset: point(px(0.), px(0.)),
                            blur_radius: px(blur),
                            spread_radius: px(0.),
                            inset: false,
                        }],
                    );
                }
            }

            // 3. Soft luminous rim hugging the icon squircle edge.
            let icon_bounds = Bounds::new(
                point(px(cx - side * 0.5), px(cy - side * 0.5)),
                size(px(side), px(side)),
            );
            window.paint_drop_shadows(
                icon_bounds,
                Corners::all(px(radius)),
                &[BoxShadow {
                    color: rim_color.opacity(if dark { 0.44 } else { 0.26 }),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(6.),
                    spread_radius: px(0.5),
                    inset: false,
                }],
            );
        },
    )
    .size_full();

    let stage_layer = div()
        .absolute()
        .top(px(-pad))
        .left(px(-pad))
        .size(px(stage))
        .child(glow_canvas);

    // Crisp luminous icon sitting cleanly inside its wavy solar corona.
    let crisp_icon = div()
        .relative()
        .size(px(side))
        .rounded(px(radius))
        .overflow_hidden()
        .border_1()
        .border_color(if palette.dark {
            orchid.opacity(0.38)
        } else {
            indigo.opacity(0.24)
        })
        .child(img("bd/app-icon.png").size_full().rounded(px(radius)));

    div()
        .relative()
        .size(px(side))
        .flex_none()
        .child(stage_layer)
        .child(crisp_icon)
}

/// Paints a smooth, GPU-accelerated Bezier line + soft vertical fill into `bounds`.
fn paint_series(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    values: &[f32],
    min_v: f32,
    max_v: f32,
    color: Hsla,
    fill_top_alpha: f32,
) {
    if values.len() < 2 {
        return;
    }
    let x0: f32 = bounds.origin.x.into();
    let y0: f32 = bounds.origin.y.into();
    let w: f32 = bounds.size.width.into();
    let h: f32 = bounds.size.height.into();
    if w <= 2.0 || h <= 2.0 {
        return;
    }
    let span = (max_v - min_v).max(0.001);
    let n = values.len();
    let pts: Vec<(f32, f32)> = values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let x = x0 + (i as f32 / (n - 1) as f32) * w;
            let norm = ((v - min_v) / span).clamp(0.05, 0.92);
            let y = y0 + h - norm * (h * 0.84) - 2.0;
            (x, y)
        })
        .collect();

    let mut area = PathBuilder::fill();
    area.move_to(point(px(pts[0].0), px(y0 + h)));
    area.line_to(point(px(pts[0].0), px(pts[0].1)));
    for pair in pts.windows(2) {
        let (ax, ay) = pair[0];
        let (bx, by) = pair[1];
        let mx = (ax + bx) * 0.5;
        area.cubic_bezier_to(point(px(bx), px(by)), point(px(mx), px(ay)), point(px(mx), px(by)));
    }
    area.line_to(point(px(pts[n - 1].0), px(y0 + h)));
    area.close();
    if let Ok(path) = area.build() {
        let fill = linear_gradient(
            180.0,
            linear_color_stop(color.opacity(fill_top_alpha), 0.0),
            linear_color_stop(color.opacity(0.0), 1.0),
        );
        window.paint_path(path, fill);
    }

    let mut stroke = PathBuilder::stroke(px(1.5));
    stroke.move_to(point(px(pts[0].0), px(pts[0].1)));
    for pair in pts.windows(2) {
        let (ax, ay) = pair[0];
        let (bx, by) = pair[1];
        let mx = (ax + bx) * 0.5;
        stroke.cubic_bezier_to(point(px(bx), px(by)), point(px(mx), px(ay)), point(px(mx), px(by)));
    }
    if let Ok(path) = stroke.build() {
        window.paint_path(path, color.opacity(0.92));
    }
}

/// Isolated sidebar telemetry sparkline entity.
///
/// Running the 1 Hz sampler in its own GPUI entity keeps `MainView` completely idle
/// between user interactions (no full-window re-render every second), borrows
/// `activity.recent` without cloning, and pauses sampling while the window is inactive.
struct TelemetryFooter {
    accounts: Entity<Accounts>,
    telemetry: TelemetrySampler,
    focused_metric: Option<u8>,
    window_active: bool,
    _activation_sub: Subscription,
}

impl TelemetryFooter {
    fn new(accounts: Entity<Accounts>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut telemetry = TelemetrySampler::new();
        {
            let shown = accounts.read(cx).shown();
            telemetry.sample(&shown.read(cx).activity.recent);
        }
        let activation_sub = cx.observe_window_activation(window, |this, window, cx| {
            this.window_active = window.is_window_active();
            if this.window_active {
                this.sample_now(cx);
            }
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| loop {
            cx.background_executor().timer(Duration::from_secs(1)).await;
            let alive = this.update(cx, |this, cx| {
                if this.window_active {
                    this.sample_now(cx);
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
        Self {
            accounts,
            telemetry,
            focused_metric: None,
            window_active: window.is_window_active(),
            _activation_sub: activation_sub,
        }
    }

    fn sample_now(&mut self, cx: &mut Context<Self>) {
        let shown = self.accounts.read(cx).shown();
        let state = shown.read(cx);
        self.telemetry.sample(&state.activity.recent);
        cx.notify();
    }
}

impl Render for TelemetryFooter {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tokens = Tokens::from_theme(cx.theme());
        let paused = self.accounts.read(cx).shown().read(cx).prefs.paused;
        let ram: Vec<f32> = self.telemetry.ram_mb.iter().copied().collect();
        let cpu: Vec<f32> = self.telemetry.cpu_pct.iter().copied().collect();
        let net: Vec<f32> = self.telemetry.net_kbps.iter().copied().collect();
        let last_ram = self.telemetry.last_ram();
        let last_cpu = self.telemetry.last_cpu();
        let last_net = self.telemetry.last_net();
        let focused = self.focused_metric;

        let ram_color = tokens.primary;
        let cpu_color = if paused { tokens.warning } else { tokens.orchid };
        let net_color = tokens.apricot;
        let base_fill = if tokens.dark { 0.20 } else { 0.14 };

        let ram_min = (ram
            .iter()
            .copied()
            .fold(f32::INFINITY, f32::min)
            .min(last_ram)
            - 8.0)
            .max(0.0);
        let ram_max = ram
            .iter()
            .copied()
            .fold(0.0_f32, f32::max)
            .max(ram_min + 24.0)
            + 8.0;
        let cpu_peak = cpu.iter().copied().fold(8.0_f32, f32::max).max(8.0);
        let net_peak = net.iter().copied().fold(1024.0_f32, f32::max).max(1024.0);

        let alpha_for = |idx: u8| -> (f32, f32) {
            match focused {
                None => (0.90, base_fill),
                Some(f) if f == idx => (1.0, base_fill * 1.35),
                Some(_) => (0.20, 0.03),
            }
        };
        let (ram_a, ram_f) = alpha_for(0);
        let (cpu_a, cpu_f) = alpha_for(1);
        let (net_a, net_f) = alpha_for(2);

        let chart_canvas = canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                paint_series(window, bounds, &ram, ram_min, ram_max, ram_color.opacity(ram_a), ram_f);
                paint_series(window, bounds, &cpu, 0.0, cpu_peak * 1.15, cpu_color.opacity(cpu_a), cpu_f);
                paint_series(window, bounds, &net, 0.0, net_peak * 1.15, net_color.opacity(net_a), net_f);
            },
        )
        .size_full();

        let top_fade = div()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(30.))
            .bg(linear_gradient(
                180.0,
                linear_color_stop(tokens.sidebar, 0.0),
                linear_color_stop(tokens.sidebar.opacity(0.0), 1.0),
            ));

        let footer = cx.entity().clone();
        let make_toggle = |idx: u8| {
            let footer = footer.clone();
            move |_: &mut Window, cx: &mut gpui_kit::App| {
                footer.update(cx, |this, cx| {
                    this.focused_metric = if this.focused_metric == Some(idx) {
                        None
                    } else {
                        Some(idx)
                    };
                    cx.notify();
                });
            }
        };
        let ram_chip = telemetry_chip(
            "m-ram",
            ram_color,
            format!("{:.0}M", last_ram),
            focused == Some(0),
            focused.is_some() && focused != Some(0),
            tokens,
            window,
            cx,
            make_toggle(0),
        );
        let cpu_chip = telemetry_chip(
            "m-cpu",
            cpu_color,
            format!("{:.1}%", last_cpu),
            focused == Some(1),
            focused.is_some() && focused != Some(1),
            tokens,
            window,
            cx,
            make_toggle(1),
        );
        let net_chip = telemetry_chip(
            "m-net",
            net_color,
            format_net_rate(last_net),
            focused == Some(2),
            focused.is_some() && focused != Some(2),
            tokens,
            window,
            cx,
            make_toggle(2),
        );

        v_flex()
            .mx(px(-12.))
            .mb(px(-12.))
            .pt_1()
            .gap_0p5()
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(58.))
                    .overflow_hidden()
                    .child(chart_canvas)
                    .child(top_fade),
            )
            .child(
                h_flex()
                    .px(px(15.))
                    .pb_2p5()
                    .pt_0p5()
                    .items_center()
                    .justify_between()
                    .gap_0p5()
                    .child(ram_chip)
                    .child(cpu_chip)
                    .child(net_chip),
            )
    }
}

impl MainView {

    // ---- Settings pages -------------------------------------------------

    /// The accounts of this computer, shown at the top of the sidebar on a crisp 9px left grid
    /// with a flush-right `+` trigger and smooth vertical sliding highlight plate.
    fn account_switcher(&self, tokens: Tokens, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let (account_list, shown, can_add) = {
            let accounts = self.accounts.read(cx);
            (accounts.list.clone(), accounts.current, accounts.can_add())
        };
        if account_list.is_empty() {
            return None;
        }
        let multiple = account_list.len() > 1;
        // Group SharePoint libraries directly beneath their owning OneDrive account
        // without horizontal indent so every drive icon stays locked to the 9px sidebar grid.
        let mut placed = vec![false; account_list.len()];
        let mut ordered: Vec<(usize, bool)> = Vec::with_capacity(account_list.len());
        for (index, account) in account_list.iter().enumerate() {
            if placed[index] {
                continue;
            }
            let read = account.read(cx);
            if read.library {
                continue;
            }
            placed[index] = true;
            ordered.push((index, false));
            let owner_email = read
                .account
                .as_ref()
                .map(|a| a.email.clone())
                .filter(|e| !e.is_empty());
            if let Some(email) = owner_email {
                for (lib_index, candidate) in account_list.iter().enumerate() {
                    if placed[lib_index] {
                        continue;
                    }
                    let cand = candidate.read(cx);
                    if cand.library
                        && cand
                            .account
                            .as_ref()
                            .is_some_and(|a| a.email.eq_ignore_ascii_case(&email))
                    {
                        placed[lib_index] = true;
                        ordered.push((lib_index, true));
                    }
                }
            }
        }
        for (index, was_placed) in placed.into_iter().enumerate() {
            if !was_placed {
                ordered.push((index, false));
            }
        }

        const BASE_ROW_H: f32 = 44.0;
        const PROGRESS_EXTRA_H: f32 = 24.0;
        const ROW_GAP: f32 = 4.0;

        let mut target_y = 0.0_f32;
        let mut target_h = BASE_ROW_H;
        let mut cursor_y = 0.0_f32;
        let mut rows_data = Vec::with_capacity(ordered.len());
        for (index, nested_library) in ordered {
            let account = account_list[index].read(cx);
            let is_library = account.library;
            let who = account
                .account
                .as_ref()
                .map(|a| {
                    if a.email.is_empty() {
                        a.name.clone()
                    } else {
                        a.email.clone()
                    }
                })
                .filter(|who| !who.is_empty())
                .unwrap_or_else(|| text(t!("accounts.new")));
            let folder = account.folder_name.clone().unwrap_or_default();
            let primary = if folder.is_empty() { who.clone() } else { folder };
            let subtitle: Option<SharedString> = if nested_library {
                Some(text(t!("account.type_library")))
            } else if is_library {
                if primary != who {
                    Some(format!("{} · {who}", t!("account.type_library")).into())
                } else {
                    Some(text(t!("account.type_library")))
                }
            } else {
                (primary != who).then_some(who)
            };
            let status_dot = if !account.refusals.is_empty() || account.status.failed {
                Some(tokens.danger)
            } else if account.prefs.paused {
                Some(tokens.warning)
            } else if account.sync_overview().is_some() {
                Some(tokens.primary)
            } else {
                None
            };
            let overview = account.sync_overview();
            let row_h = if overview.is_some() {
                BASE_ROW_H + PROGRESS_EXTRA_H
            } else {
                BASE_ROW_H
            };
            if index == shown {
                target_y = cursor_y;
                target_h = row_h;
            }
            cursor_y += row_h + ROW_GAP;
            rows_data.push((index, is_library, primary, subtitle, status_dot, overview, row_h));
        }

        let pill_y = transition(
            "sidebar-drive-pill-y",
            target_y,
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );
        let pill_h = transition(
            "sidebar-drive-pill-h",
            target_h,
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );
        let sliding_bg = div()
            .absolute()
            .top(px(pill_y))
            .left_0()
            .right_0()
            .h(px(pill_h))
            .rounded(px(9.))
            .bg(tokens.surface)
            .border_1()
            .border_color(tokens.border)
            .when(!tokens.dark, |el| el.shadow_xs());

        let mut drive_rows = v_flex().relative().gap(px(ROW_GAP));
        for (index, is_library, primary, subtitle, status_dot, sync_overview, row_h) in rows_data {
            let active = index == shown;
            let item_id = SharedString::from(format!("account-{index}"));
            let fh = focus_handle(item_id.clone(), window, cx);
            drive_rows = drive_rows.child(
                v_flex()
                    .id(item_id)
                    .h(px(row_h))
                    .px(px(9.))
                    .justify_center()
                    .gap_1()
                    .rounded(px(9.))
                    .cursor_pointer()
                    .track_focus(&fh)
                    .tab_stop(true)
                    .border_1()
                    .border_color(gpui_kit::transparent_black())
                    .when(!active, |item| {
                        item.hover(|style| style.bg(tokens.row_hover))
                            .active(|style| style.bg(tokens.active_subtle))
                    })
                    .focus_visible(|style| style.border_color(tokens.ring))
                    .child(
                        h_flex()
                            .gap_2p5()
                            .items_center()
                            .child(service_icon(is_library, 17.))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(if active {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(tokens.fg)
                                            .truncate()
                                            .child(primary),
                                    )
                                    .children(subtitle.map(|sub| {
                                        div()
                                            .text_size(px(11.))
                                            .text_color(tokens.muted)
                                            .truncate()
                                            .child(sub)
                                    })),
                            )
                            .when_some(status_dot, |item, color| {
                                item.child(div().size(px(6.)).flex_none().rounded_full().bg(color))
                            }),
                    )
                    .when_some(sync_overview, |item, overview| {
                        let bar = match overview.percent {
                            Some(pct) => Progress::new(("sidebar-account-progress", index))
                                .xsmall()
                                .value(pct)
                                .color(tokens.primary),
                            None => Progress::new(("sidebar-account-progress", index))
                                .xsmall()
                                .loading(true)
                                .color(tokens.primary),
                        };
                        item.child(
                            v_flex()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(tokens.active_text)
                                        .truncate()
                                        .child(overview.sidebar_label),
                                )
                                .child(bar),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if multiple {
                            this.accounts.update(cx, |accounts, cx| accounts.show(index, cx));
                        } else {
                            this.show(Page::Sync, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                        if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                            if multiple {
                                this.accounts.update(cx, |accounts, cx| accounts.show(index, cx));
                            } else {
                                this.show(Page::Sync, cx);
                            }
                        }
                    })),
            );
        }

        let header = h_flex()
            .pl(px(9.))
            .pr(px(1.))
            .pb_0p5()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted)
                    .child(text(t!("nav.drive"))),
            )
            .when(can_add, |bar| {
                bar.child(
                    btn_icon_compact("switcher-add-account", IconName::Plus, text(t!("accounts.add")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let added = this.accounts.update(cx, |accounts, cx| accounts.add(cx));
                            if let Err(e) = added {
                                this.state.update(cx, |s, cx| s.report(Err(e), cx));
                            }
                        })),
                )
            });

        Some(
            v_flex()
                .gap_1()
                .pb_3()
                .mb_2()
                .border_b_1()
                .border_color(tokens.border_subtle)
                .child(header)
                .child(div().relative().child(sliding_bg).child(drive_rows)),
        )
    }

    fn render_sidebar(&mut self, tokens: Tokens, layout: Layout, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let switcher = self.account_switcher(tokens, window, cx);
        let state = self.state.read(cx);
        let current = self.page;
        let refusal_count = state.refusals.len();
        let activity_error_count = state
            .activity
            .recent
            .iter()
            .filter(|p| p.outcome != bd_activity::Outcome::Done)
            .count();
        let settings_warning_count = self.app.read(cx).onedrive_warning_count();

        const NAV_ROW_H: f32 = 36.0;
        const NAV_GAP: f32 = 2.0;
        let nav_idx = Self::page_index(current);
        let nav_pill_y = transition(
            "sidebar-nav-pill-y",
            nav_idx as f32 * (NAV_ROW_H + NAV_GAP),
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );
        let nav_sliding_bg = div()
            .absolute()
            .top(px(nav_pill_y))
            .left_0()
            .right_0()
            .h(px(NAV_ROW_H))
            .rounded(px(8.))
            .bg(linear_gradient(
                90.0,
                linear_color_stop(tokens.primary.opacity(if tokens.dark { 0.19 } else { 0.11 }), 0.0),
                linear_color_stop(tokens.orchid.opacity(if tokens.dark { 0.11 } else { 0.06 }), 1.0),
            ));

        let mut item = |id: &'static str,
                        page: Page,
                        icon: IconName,
                        label: SharedString,
                        count: usize,
                        badge_tone: SemanticTone| {
            let active = current == page;
            let fh = focus_handle(id, window, cx);
            h_flex()
                .id(id)
                .h(px(NAV_ROW_H))
                .px(px(9.))
                .gap_2p5()
                .items_center()
                .rounded(px(8.))
                .text_sm()
                .cursor_pointer()
                .track_focus(&fh)
                .tab_stop(true)
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .when(active, |item| {
                    item.font_weight(FontWeight::MEDIUM).text_color(tokens.active_text)
                })
                .when(!active, |item| {
                    item.text_color(tokens.fg)
                        .hover(|style| style.bg(tokens.row_hover))
                        .active(|style| style.bg(tokens.active_subtle))
                })
                .focus_visible(|style| style.border_color(tokens.ring))
                .child(Icon::new(icon).small().flex_none().text_color(if active {
                    tokens.primary
                } else {
                    tokens.icon
                }))
                .child(div().flex_1().min_w_0().whitespace_nowrap().truncate().child(label))
                .when(count > 0, |item| item.child(count_badge(count, badge_tone, tokens)))
                .on_click(cx.listener(move |this, _, _, cx| this.show(page, cx)))
                .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                    if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                        this.show(page, cx);
                    }
                }))
        };
        let nav_sync = item(
            "nav-sync",
            Page::Sync,
            IconName::RefreshCw,
            text(t!("page.sync")),
            refusal_count,
            SemanticTone::Danger,
        );
        let nav_activity = item(
            "nav-activity",
            Page::Activity,
            IconName::Activity,
            text(t!("page.activity")),
            activity_error_count,
            SemanticTone::Warning,
        );
        let nav_settings = item(
            "nav-settings",
            Page::Settings,
            IconName::Settings,
            text(t!("page.settings")),
            settings_warning_count,
            SemanticTone::Warning,
        );

        let nav_group = div()
            .relative()
            .child(nav_sliding_bg)
            .child(
                v_flex()
                    .relative()
                    .gap(px(NAV_GAP))
                    .child(nav_sync)
                    .child(nav_activity)
                    .child(nav_settings),
            );

        v_flex()
            .w(px(layout.sidebar_w))
            .flex_none()
            .h_full()
            .p_3()
            .gap_0p5()
            .bg(tokens.sidebar)
            .border_r_1()
            .border_color(tokens.border)
            .children(switcher)
            .child(nav_group)
            .child(div().flex_1())
            .child(self.telemetry_footer.clone())
    }

    fn page_sync(
        &mut self,
        palette: Tokens,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let mono_font = cx.theme().mono_font_family.clone();
        let busy = state.busy;
        let paused = state.prefs.paused;
        let folder_enabled = state.folder_enabled;
        let prefs = state.prefs.clone();
        let file_manager = state.file_manager();
        let folder_place = state.folder_place.clone();
        let folder_path = state.folder_path_display();
        let login_prompt_now = login_prompt(state);
        let account_identity: Option<SharedString> = state.account.as_ref().and_then(|a| {
            let who = if !a.email.is_empty() {
                a.email.as_ref()
            } else if !a.name.is_empty() {
                a.name.as_ref()
            } else {
                return None;
            };
            let kind = if state.library {
                t!("account.type_library")
            } else if a.personal {
                t!("account.type_personal")
            } else {
                t!("account.type_work")
            };
            Some(format!("{who} · {kind}").into())
        });
        let signed_in = state.signed_in;
        let is_library = state.library;
        let has_local = state.folder_path_display().is_some();
        let download_check = state.download_check.clone();
        let downloading_all = state.downloading_all;
        let cancelling_download_all = state.cancelling_download_all;
        let freeing_space = state.freeing_space;
        let op_progress = state.op_progress.clone();
        let disk_usage = state.disk_usage;
        let account_info = state.account.clone().unwrap_or_default();
        let sync_overview = state.sync_overview();
        let mut sections: Vec<AnyElement> = Vec::new();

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
            .child(service_hero_badge(is_library, if layout.wide_hero { 48. } else { 44. }, palette))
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
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.set_paused(!paused, cx))
                        })),
                )
                .child(
                    btn_icon("refresh", IconName::RefreshCw, text(t!("folder.refresh")))
                        .disabled_cursor(busy || paused)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.refresh(cx))
                        })),
                )
                .child(
                    btn_icon("hero-open-online", IconName::ExternalLink, text(t!("item.view_online")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.view_online("", cx));
                        })),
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
        let sync_progress_strip: Option<AnyElement> = sync_overview.map(|overview| {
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
                                                this.activity_tab = ActivityTab::Feed;
                                                this.show(Page::Activity, cx);
                                            })),
                                    )
                                }),
                        ),
                )
                .child(bar)
                .into_any_element()
        });
        let hero = hero_card(palette)
            .p_4()
            .gap_4()
            .child(hero_body)
            .children(sync_progress_strip)
            .children(self.render_login_box(
                "sync-login-code-presence",
                login_prompt_now,
                palette,
                false,
                window,
                cx,
            ));
        sections.push(hero.into_any_element());

        let overview_migration = {
            let app_state = self.app.read(cx);
            let show_card = crate::state::show_overview_onedrive_card(
                app_state.onedrive.as_ref(),
                app_state.supports_profile_migration,
                self.onedrive_migration_dismissed,
            );
            if show_card {
                let app_busy = app_state.busy;
                let app_onedrive_stopped = app_state.onedrive_stopped;
                let supports_migration = app_state.supports_profile_migration;
                let found = app_state.onedrive.clone();
                let onedrive_active = found.as_ref().is_some_and(|f| f.running || f.autostart);
                let redirected = found.as_ref().map(|f| f.redirected.clone()).unwrap_or_default();
                let redirected_owners: Vec<String> = found
                    .as_ref()
                    .map(|f| {
                        f.redirected_folders
                            .iter()
                            .filter_map(|pf| pf.account.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                let has_redirected = supports_migration && !redirected.is_empty();
                let migration_target = has_redirected
                    .then(|| self.profile_migration_target(&redirected_owners, cx))
                    .flatten();

                let mut migration_card = alert_card(palette.warning, palette).child(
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
                                .child(text(t!("onedrive.attention_title"))),
                        )
                        .child(
                            btn_icon("dismiss-onedrive-migration", IconName::Close, text(t!("action.dismiss")))
                                .size(px(24.))
                                .rounded(px(6.))
                                .tooltip(text(t!("onedrive.dismiss")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.onedrive_migration_dismissed = true;
                                    cx.notify();
                                })),
                        ),
                );

                if onedrive_active {
                    let detail_text = if app_onedrive_stopped {
                        t!("onedrive.restarted")
                    } else {
                        t!("onedrive.active")
                    };
                    migration_card = migration_card.child(
                        h_flex()
                            .px_4()
                            .py_3()
                            .gap_x_3()
                            .gap_y_2p5()
                            .items_center()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w(px(210.))
                                    .gap_3()
                                    .items_center()
                                    .child(
                                        icon_tile(
                                            IconName::Replace,
                                            palette.warning,
                                            palette.warning.opacity(0.12),
                                            34.,
                                        )
                                        .border_1()
                                        .border_color(palette.warning.opacity(0.22)),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(text(t!("onedrive.title"))),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.warning)
                                                    .child(text(detail_text)),
                                            ),
                                    ),
                            )
                            .child(
                                actions()
                                    .when(!has_redirected, |bar| {
                                        bar.child(
                                            btn_ghost("overview-open-settings", palette, cx)
                                                .label(text(t!("onedrive.review_settings")))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.show(Page::Settings, cx);
                                                })),
                                        )
                                    })
                                    .child(
                                        btn_secondary("overview-stop-onedrive")
                                            .label(text(t!("onedrive.stop")))
                                            .disabled_cursor(app_busy)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.update(cx, |s, cx| s.stop_onedrive(cx));
                                            })),
                                    ),
                            ),
                    );
                }

                if has_redirected {
                    if onedrive_active {
                        migration_card = migration_card.child(divider_inset(palette, 0.));
                    }
                    let folders_text = crate::state::format_profile_folders(&redirected);
                    let desc = if migration_target.is_some() {
                        t!("onedrive.profile_in_onedrive", folders = folders_text)
                    } else {
                        t!("onedrive.profile_enable_folder", folders = folders_text)
                    };
                    migration_card = migration_card.child(
                        h_flex()
                            .px_4()
                            .py_3()
                            .gap_x_3()
                            .gap_y_2p5()
                            .items_center()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w(px(210.))
                                    .gap_3()
                                    .items_center()
                                    .child(
                                        icon_tile(
                                            IconName::Folder,
                                            palette.warning,
                                            palette.warning.opacity(0.12),
                                            34.,
                                        )
                                        .border_1()
                                        .border_color(palette.warning.opacity(0.22)),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(text(t!("onedrive.profile_title"))),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.warning)
                                                    .child(text(desc)),
                                            ),
                                    ),
                            )
                            .child(
                                actions()
                                    .child(
                                        btn_ghost("overview-open-settings", palette, cx)
                                            .label(text(t!("onedrive.review_settings")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.show(Page::Settings, cx);
                                            })),
                                    )
                                    .child(
                                        btn_secondary("overview-migrate-profile-folders")
                                            .label(text(t!("onedrive.profile_migrate")))
                                            .disabled_cursor(app_busy || migration_target.is_none())
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Some((data_dir, folder, email)) = migration_target.clone() {
                                                    this.app.update(cx, |s, cx| {
                                                        s.migrate_profile_folders(data_dir, folder, email, cx)
                                                    });
                                                }
                                            })),
                                    ),
                            ),
                    );
                }

                Some(migration_card.into_any_element())
            } else {
                None
            }
        };
        if let Some(el) = overview_migration {
            sections.push(el);
        }

        let refusals = {
            let state = self.state.read(cx);
            let rules_url = format!("{}/blob/main/docs/engine.md", source_url());
            (!state.refusals.is_empty()).then(|| {
                section(
                    heading(text(t!("refusals.title", count = state.refusals.len())), palette)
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
                    alert_card(palette.danger, palette)
                        .child(
                            v_flex()
                                .max_h(px(260.))
                                .py_1()
                                .overflow_y_scrollbar()
                                .children(state.refusals.iter().take(50).enumerate().map(|(idx, refusal)| {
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
                                                .child(
                                                    div()
                                                        .mt_0p5()
                                                        .flex_none()
                                                        .child(Icon::new(IconName::CircleAlert).small().text_color(palette.danger)),
                                                )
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
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(palette.muted)
                                                                    .child(guide),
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
                                })),
                        ),
                )
            })
        };
        sections.extend(refusals.map(IntoElement::into_any_element));

        // Compact 2-column Storage strip (stacks cleanly on narrow windows):
        // Cloud storage (Horizon Indigo) | Local device usage (Orchid Rose).
        {
            let has_cloud = account_info.quota_total > 0;
            let show_disk = folder_enabled == Some(true) || matches!(disk_usage, DiskUsage::Ready { .. });
            if has_cloud || show_disk {
                let mut strip = if layout.compact { v_flex() } else { h_flex() }
                    .rounded(px(12.))
                    .border_1()
                    .border_color(palette.border)
                    .bg(palette.surface)
                    .overflow_hidden();

                if has_cloud {
                    let fraction = account_info.used_fraction();
                    let smooth_cloud_pct = transition(
                        "storage-cloud-pct",
                        (fraction * 100.0).clamp(0.0, 100.0),
                        crate::motion::spatial(Duration::from_millis(220)),
                        window,
                        cx,
                    );
                    let cloud_col = v_flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .px_4()
                        .py_3()
                        .gap_2()
                        .child(
                            h_flex()
                                .min_w_0()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.muted)
                                        .truncate()
                                        .child(text(t!("storage.cloud_short"))),
                                )
                                .child(
                                    h_flex()
                                        .flex_none()
                                        .gap_1p5()
                                        .items_center()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_family(Tokens::mono_font())
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.fg)
                                                .whitespace_nowrap()
                                                .child(format!(
                                                    "{} / {}",
                                                    human_size(account_info.quota_used),
                                                    human_size(account_info.quota_total)
                                                )),
                                        )
                                        .when(account_info.personal, |row| {
                                            row.child(
                                                btn_icon_compact("manage-storage", IconName::ExternalLink, text(t!("storage.manage")))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.update(cx, |s, cx| s.manage_storage(cx))
                                                    })),
                                            )
                                        }),
                                ),
                        )
                        .child(
                            Progress::new("sync-cloud-storage")
                                .xsmall()
                                .value(smooth_cloud_pct)
                                .color(if fraction > 0.9 {
                                    palette.danger
                                } else {
                                    palette.primary
                                }),
                        );
                    strip = strip.child(cloud_col);
                }

                if has_cloud && show_disk {
                    let sep = if layout.compact {
                        div().h(px(1.)).w_full().bg(palette.border_subtle)
                    } else {
                        div().w(px(1.)).self_stretch().bg(palette.border_subtle)
                    };
                    strip = strip.child(sep);
                }

                if show_disk {
                    let disk_col: Div = match disk_usage {
                        DiskUsage::Ready { files, bytes } => {
                            let local_pct_target = if account_info.quota_used > 0 {
                                (bytes as f64 / account_info.quota_used as f64 * 100.0).clamp(0.0, 100.0) as f32
                            } else if bytes > 0 {
                                100.0
                            } else {
                                0.0
                            };
                            let smooth_local_pct = transition(
                                "storage-local-pct",
                                local_pct_target,
                                crate::motion::spatial(Duration::from_millis(220)),
                                window,
                                cx,
                            );
                            let sub_hint: Option<SharedString> = if bytes == 0 {
                                Some(format!("· {}", t!("storage.disk_online_short")).into())
                            } else if account_info.quota_used > bytes {
                                let saved = human_size(account_info.quota_used.saturating_sub(bytes));
                                Some(format!("· {}", t!("storage.disk_saved", saved = saved)).into())
                            } else {
                                None
                            };
                            let value_label: SharedString = if bytes == 0 {
                                human_size(0).into()
                            } else {
                                format!("{} ({})", human_size(bytes), group_thousands(files)).into()
                            };
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .px_4()
                                .py_3()
                                .gap_2()
                                .child(
                                    h_flex()
                                        .min_w_0()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            h_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .gap_1p5()
                                                .items_baseline()
                                                .child(
                                                    div()
                                                        .flex_none()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.muted)
                                                        .whitespace_nowrap()
                                                        .child(text(t!("storage.local_short"))),
                                                )
                                                .when_some(sub_hint, |row, hint| {
                                                    row.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_size(px(11.))
                                                            .text_color(palette.muted.opacity(0.8))
                                                            .truncate()
                                                            .child(hint),
                                                    )
                                                }),
                                        )
                                        .child(
                                            h_flex()
                                                .flex_none()
                                                .gap_1p5()
                                                .items_center()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_family(Tokens::mono_font())
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.fg)
                                                        .whitespace_nowrap()
                                                        .child(value_label),
                                                )
                                                .child(
                                                    btn_icon_compact(
                                                        "refresh-disk-usage",
                                                        IconName::RefreshCw,
                                                        text(t!("storage.disk_refresh")),
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.state.update(cx, |s, cx| s.refresh_disk_usage(cx));
                                                    })),
                                                ),
                                        ),
                                )
                                .child(
                                    Progress::new("sync-disk-usage")
                                        .xsmall()
                                        .value(smooth_local_pct)
                                        .color(palette.orchid),
                                )
                        }
                        DiskUsage::Idle | DiskUsage::Loading => v_flex()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .px_4()
                            .py_3()
                            .gap_2()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_none()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.muted)
                                            .whitespace_nowrap()
                                            .child(text(t!("storage.local_short"))),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_right()
                                            .text_xs()
                                            .text_color(palette.muted)
                                            .truncate()
                                            .child(text(t!("storage.disk_calculating"))),
                                    ),
                            )
                            .child(
                                Progress::new("disk-usage-loading")
                                    .xsmall()
                                    .loading(true)
                                    .color(palette.orchid),
                            ),
                        DiskUsage::Unavailable => v_flex()
                            .flex_1()
                            .min_w_0()
                            .px_4()
                            .py_3()
                            .gap_2()
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.muted)
                                            .child(text(t!("storage.local_short"))),
                                    )
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_size_unknown"))),
                                            )
                                            .child(
                                                btn_icon_compact(
                                                    "refresh-disk-usage",
                                                    IconName::RefreshCw,
                                                    text(t!("storage.disk_refresh")),
                                                )
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.state.update(cx, |s, cx| s.refresh_disk_usage(cx));
                                                })),
                                            ),
                                    ),
                            ),
                    };
                    strip = strip.child(disk_col);
                }

                sections.push(strip.into_any_element());
            }
        }

        // Glanceable Recent Files card (top 3 named recent file operations for this account).
        {
            let state = self.state.read(cx);
            let acct_data = state.data_path.as_ref();
            let frees_files = state.frees_files;
            let recent_files: Vec<bd_activity::Past> = state
                .activity
                .recent
                .iter()
                .filter(|p| {
                    !p.what.is_empty() && (p.account.is_empty() || p.account == acct_data)
                })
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
                    let file_name = entry
                        .what
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&entry.what)
                        .to_owned();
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
                                this.activity_tab = ActivityTab::Feed;
                                this.show(Page::Activity, cx);
                            })),
                    );
                sections.push(section(recent_header, recent_card).into_any_element());
            }
        }

        // Progressive-disclosure Accordion 1: Folders & offline storage (collapsed by default).
        let open_offline = self.open_offline;
        let confirming_remove = self.confirming_remove;
        let confirming_download_all = self.confirming_download_all;
        let confirming_free_space = self.confirming_free_space;
        let state = self.state.read(cx);
        let offline_summary: SharedString = match (folder_enabled, &folder_path) {
            (Some(true), Some(path)) => format!("{} · {path}", t!("folder.enabled")).into(),
            (Some(true), None) => text(t!("folder.enabled")),
            (Some(false), _) => text(t!("folder.disabled")),
            (None, _) => text(t!("folder.unknown")),
        };
        let enabled_detail = match (folder_enabled, &folder_path) {
            (Some(true), Some(path)) => state_detail(
                SharedString::from(format!("{} · {path}", t!("folder.enabled"))),
                palette.success,
                palette,
            ),
            (Some(true), None) => state_detail(text(t!("folder.enabled")), palette.success, palette),
            (Some(false), _) => state_detail(text(t!("folder.disabled")), palette.muted.opacity(0.6), palette),
            (None, _) => state_detail(text(t!("folder.unknown")), palette.muted.opacity(0.6), palette),
        };
        let folder_name_present = state.folder_name.is_some();
        let on_demand_actions = state.on_demand_actions;
        let choosing_folders = self.choosing_folders;

        let view_offline = cx.entity().clone();
        let mut offline_card = card(palette).child(disclosure_header(
            "acc-offline",
            IconName::Folder,
            text(t!("section.offline")),
            offline_summary,
            open_offline,
            true,
            palette,
            window,
            cx,
            move |_, cx| {
                view_offline.update(cx, |this, cx| {
                    this.open_offline = !this.open_offline;
                    cx.notify();
                });
            },
        ));

        let mut folder = v_flex()
            .rounded_b(px(11.))
            .border_t_1()
            .border_color(palette.border_subtle)
            .child(
                row(
                    IconName::Folder,
                    text(t!("folder.title", app = file_manager)),
                    enabled_detail,
                    palette,
                )
                .when(folder_enabled == Some(true) && !confirming_remove, |row| {
                    row.child(
                        actions()
                            .child(
                                btn_secondary("folder-open")
                                    .label(text(t!("folder.open")))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_folder(cx))),
                                    ),
                            )
                            .child(
                                btn_ghost("folder-off", palette, cx)
                                    .label(text(t!("folder.remove")))
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_remove = true;
                                        cx.notify();
                                    })),
                            ),
                    )
                })
                .when(folder_enabled == Some(true) && confirming_remove, |row| {
                    row.child(
                        actions()
                            .child(
                                btn_secondary("folder-off-cancel")
                                    .label(text(t!("action.cancel")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_remove = false;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                btn_danger("folder-off-confirm")
                                    .label(text(t!("folder.remove_confirm")))
                                    .disabled_cursor(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.confirming_remove = false;
                                        this.state.update(cx, |s, cx| s.set_folder(false, cx));
                                    })),
                            ),
                    )
                })
                .when(folder_enabled != Some(true), |row| {
                    row.child(
                        btn_primary("folder-on")
                            .label(text(t!("folder.enable")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(true, cx)))),
                    )
                }),
            );
        if folder_name_present && folder_enabled != Some(true) {
            if let Some(place) = folder_place {
                folder = folder.child(divider(palette)).child(
                    row(
                        IconName::FolderOpen,
                        text(t!("setup.folder_location")),
                        detail(place, palette.muted),
                        palette,
                    )
                    .child(
                        btn_secondary("folder-place")
                            .label(text(t!("setup.change_place")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.choose_folder_place(cx));
                            })),
                    ),
                );
            }
        }
        if on_demand_actions && folder_enabled == Some(true) {
            folder = folder
                .child(divider(palette))
                .child(
                    row(
                        IconName::HardDrive,
                        text(t!("ondemand.free_title")),
                        detail(text(t!("ondemand.free_detail")), palette.muted),
                        palette,
                    )
                    .when(!freeing_space && !confirming_free_space, |row| {
                        row.child(
                            btn_secondary("free-space")
                                .label(text(t!("ondemand.free")))
                                .disabled_cursor(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_free_space = true;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(!freeing_space && confirming_free_space, |row| {
                        row.child(
                            actions()
                                .child(
                                    btn_secondary("free-space-cancel")
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirming_free_space = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    btn_primary("free-space-confirm")
                                        .label(text(t!("ondemand.free_confirm")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirming_free_space = false;
                                            this.state.update(cx, |s, cx| s.free_space(cx));
                                        })),
                                ),
                        )
                    }),
                )
                .when(freeing_space, |card| {
                    let bar = match op_progress.percent() {
                        Some(pct) => Progress::new("row-free-space-progress")
                            .small()
                            .value(pct)
                            .color(palette.primary),
                        None => Progress::new("row-free-space-progress")
                            .small()
                            .loading(true)
                            .color(palette.primary),
                    };
                    card.child(div().pl(px(60.)).pr_4().pb_3().child(bar))
                })
                .child(divider(palette))
                .child(
                    row(
                        IconName::ArrowDown,
                        text(t!("ondemand.download_title")),
                        detail(text(t!("ondemand.download_detail")), palette.muted),
                        palette,
                    )
                    .when(downloading_all, |row| {
                        row.child(
                            btn_secondary("cancel-download-all")
                                .label(text(t!("action.cancel")))
                                .disabled_cursor(cancelling_download_all)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.cancel_download_all(cx));
                                })),
                        )
                    })
                    .when(!downloading_all && !confirming_download_all, |row| {
                        row.child(
                            btn_secondary("download-all")
                                .label(text(t!("ondemand.download")))
                                .disabled_cursor(busy || paused)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_download_all = true;
                                    this.state.update(cx, |s, cx| s.check_download_all(cx));
                                    cx.notify();
                                })),
                        )
                    }),
                )
                .when(downloading_all, |card| {
                    let bar = match op_progress.percent() {
                        Some(pct) => Progress::new("row-download-all-progress")
                            .small()
                            .value(pct)
                            .color(palette.primary),
                        None => Progress::new("row-download-all-progress")
                            .small()
                            .loading(true)
                            .color(palette.primary),
                    };
                    card.child(div().pl(px(60.)).pr_4().pb_3().child(bar))
                })
                .when(!downloading_all && confirming_download_all, |card| {
                    let estimate = match &download_check {
                        DownloadCheck::Ready(est) => Some(*est),
                        _ => None,
                    };
                    let loading_check = matches!(download_check, DownloadCheck::Loading | DownloadCheck::Idle);
                    let fits = estimate.and_then(|e| e.fits());
                    let wont_fit = fits == Some(false);
                    let tight = estimate.is_some_and(|e| e.low_margin());
                    let tone = if wont_fit { palette.danger } else { palette.warning };
                    let headline = if wont_fit {
                        text(t!("ondemand.download_warning_no_space"))
                    } else if tight {
                        text(t!("ondemand.download_warning_tight"))
                    } else {
                        text(t!("ondemand.download_warning_title"))
                    };
                    let confirm_label = if wont_fit {
                        text(t!("ondemand.download_anyway"))
                    } else if let Some(est) = estimate.filter(|e| e.total_bytes > 0) {
                        text(t!("ondemand.download_confirm_size", size = human_size(est.total_bytes)))
                    } else {
                        text(t!("ondemand.download_confirm"))
                    };
                    let confirm_btn: AnyElement = if wont_fit {
                        btn_danger("download-all-confirm")
                            .label(confirm_label)
                            .disabled_cursor(busy || paused || loading_check)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_download_all = false;
                                this.state.update(cx, |s, cx| s.download_all(cx));
                            }))
                            .into_any_element()
                    } else {
                        btn_primary("download-all-confirm")
                            .label(confirm_label)
                            .disabled_cursor(busy || paused || loading_check)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_download_all = false;
                                this.state.update(cx, |s, cx| s.download_all(cx));
                            }))
                            .into_any_element()
                    };
                    let check_details: AnyElement = if let Some(est) = estimate {
                        let size_value: SharedString = if est.total_bytes == 0 && est.file_count == 0 {
                            text(t!("ondemand.download_size_unknown"))
                        } else if est.file_count > 0 {
                            text(t!(
                                "ondemand.download_size_files",
                                size = human_size(est.total_bytes),
                                count = group_thousands(est.file_count)
                            ))
                        } else {
                            SharedString::from(human_size(est.total_bytes))
                        };
                        let disk_value: SharedString = match est.disk_free {
                            Some(free) => SharedString::from(human_size(free)),
                            None => text(t!("ondemand.download_size_unknown")),
                        };
                        let (verdict_icon, verdict_color, verdict_text) = match est.fits() {
                            Some(false) => {
                                let missing = human_size(est.shortage().unwrap_or(0));
                                (
                                    IconName::CircleAlert,
                                    palette.danger,
                                    text(t!("ondemand.download_wont_fit", missing = missing)),
                                )
                            }
                            Some(true) if est.low_margin() => {
                                let remaining = human_size(est.remaining_after().unwrap_or(0));
                                (
                                    IconName::TriangleAlert,
                                    palette.warning,
                                    text(t!("ondemand.download_fits_tight", remaining = remaining)),
                                )
                            }
                            Some(true) => match est.remaining_after() {
                                Some(rem) => (
                                    IconName::CircleCheck,
                                    palette.success,
                                    text(t!("ondemand.download_fits", remaining = human_size(rem))),
                                ),
                                None => (
                                    IconName::TriangleAlert,
                                    palette.muted,
                                    text(t!("ondemand.download_disk_unknown")),
                                ),
                            },
                            None => (
                                IconName::TriangleAlert,
                                palette.muted,
                                text(t!("ondemand.download_disk_unknown")),
                            ),
                        };
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_4()
                                    .flex_wrap()
                                    .px_3()
                                    .py_2()
                                    .rounded(px(8.))
                                    .bg(palette.surface.opacity(if palette.dark { 0.7 } else { 0.85 }))
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_size_label"))),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(Tokens::mono_font())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(palette.fg)
                                                    .child(size_value),
                                            ),
                                    )
                                    .child(
                                        v_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_disk_label"))),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(Tokens::mono_font())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if wont_fit { palette.danger } else { palette.fg })
                                                    .child(disk_value),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_start()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(verdict_color)
                                    .child(Icon::new(verdict_icon).xsmall().mt_0p5().flex_none())
                                    .child(div().flex_1().min_w_0().child(verdict_text)),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("ondemand.download_checking"))),
                            )
                            .child(
                                Progress::new("download-check-loading")
                                    .xsmall()
                                    .loading(true)
                                    .color(palette.warning),
                            )
                            .into_any_element()
                    };
                    card.child(
                        v_flex()
                            .mx_4()
                            .mb_3p5()
                            .p_3p5()
                            .gap_3()
                            .rounded(px(10.))
                            .border_1()
                            .border_color(tone.opacity(if palette.dark { 0.45 } else { 0.35 }))
                            .bg(tone.opacity(if palette.dark { 0.11 } else { 0.06 }))
                            .child(
                                h_flex()
                                    .gap_2p5()
                                    .items_start()
                                    .child(Icon::new(IconName::TriangleAlert).small().mt_0p5().flex_none().text_color(tone))
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if wont_fit { palette.danger } else { palette.fg })
                                                    .child(headline),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .child(text(t!("ondemand.download_warning_detail"))),
                                            ),
                                    ),
                            )
                            .child(check_details)
                            .child(
                                h_flex()
                                    .justify_end()
                                    .child(
                                        actions()
                                            .child(
                                                btn_secondary("download-all-cancel")
                                                    .label(text(t!("action.cancel")))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.confirming_download_all = false;
                                                        this.state.update(cx, |s, cx| s.clear_download_check(cx));
                                                        cx.notify();
                                                    })),
                                            )
                                            .child(confirm_btn),
                                    ),
                            ),
                    )
                });
        }
        folder = folder.child(divider(palette)).child(
            row(
                IconName::FolderOpen,
                text(t!("folders.title")),
                detail(text(t!("folders.detail")), palette.muted),
                palette,
            )
            .child(
                btn_secondary("choose-folders")
                    .label(text(if choosing_folders {
                        t!("action.done")
                    } else {
                        t!("folders.choose")
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.choosing_folders = !this.choosing_folders;
                        if this.choosing_folders {
                            this.state.update(cx, |s, cx| s.load_top_folders(cx));
                        }
                        cx.notify();
                    })),
            ),
        );
        if let Some(panel) = animated_disclosure("disclosure-folders", choosing_folders, window, cx, |cx| {
            let body = match &self.state.read(cx).top_folders {
                FolderList::Idle | FolderList::Loading => v_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(text(t!("folders.loading"))),
                    )
                    .child(
                        Progress::new("folders-loading")
                            .xsmall()
                            .loading(true)
                            .color(palette.primary),
                    )
                    .into_any_element(),
                FolderList::Failed(err) => h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(palette.danger)
                            .child(err.clone()),
                    )
                    .child(
                        btn_secondary("retry-folders")
                            .label(text(t!("folders.retry")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.load_top_folders(cx));
                            })),
                    )
                    .into_any_element(),
                FolderList::Loaded(list) if list.is_empty() => div()
                    .px_4()
                    .py_3()
                    .text_xs()
                    .text_color(palette.muted)
                    .child(text(t!("folders.none")))
                    .into_any_element(),
                FolderList::Loaded(list) => {
                    const FOLDER_ROW_H: f32 = 34.;
                    let count = list.len();
                    let item_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(vec![size(px(0.), px(FOLDER_ROW_H)); count]);
                    let viewport_h = ((count as f32) * FOLDER_ROW_H).min(252.);
                    let view_entity = cx.entity().clone();
                    let vlist = v_virtual_list(
                        view_entity,
                        "account-folders-list",
                        item_sizes,
                        move |this, range, window, cx| {
                            let FolderList::Loaded(list) = &this.state.read(cx).top_folders else {
                                return Vec::new();
                            };
                            let entries: Vec<(usize, SharedString, bool, SharedString)> = range
                                .filter_map(|index| {
                                    let folder = list.get(index)?;
                                    Some((index, folder.id.clone(), folder.shown, folder.name.clone()))
                                })
                                .collect();
                            entries
                                .into_iter()
                                .map(|(index, id, shown, name)| {
                                    let view = cx.entity().clone();
                                    h_flex()
                                        .w_full()
                                        .h(px(FOLDER_ROW_H))
                                        .px_4()
                                        .min_w_0()
                                        .items_center()
                                        .hover(|s| s.bg(palette.row_hover))
                                        .child(animated_checkbox(
                                            ("top-folder", index),
                                            shown,
                                            false,
                                            Some(name),
                                            palette,
                                            window,
                                            cx,
                                            move |next, _, cx| {
                                                let id = id.clone();
                                                view.update(cx, |this, cx| {
                                                    this.state
                                                        .update(cx, |s, cx| s.set_folder_shown(&id, next, cx));
                                                });
                                            },
                                        ))
                                        .into_any_element()
                                })
                                .collect()
                        },
                    )
                    .track_scroll(&self.folders_scroll);
                    div()
                        .py_1()
                        .child(
                            div()
                                .id("account-folders-viewport")
                                .relative()
                                .w_full()
                                .h(px(viewport_h))
                                .child(vlist)
                                .vertical_scrollbar(&self.folders_scroll),
                        )
                        .into_any_element()
                }
            };
            v_flex()
                .rounded_b(px(11.))
                .child(divider(palette).ml_0())
                .child(body)
                .into_any_element()
        }) {
            folder = folder.child(panel);
        }
        if let Some(offline_panel) = animated_disclosure("panel-offline", open_offline, window, cx, |_| {
            folder.into_any_element()
        }) {
            offline_card = offline_card.child(offline_panel);
        }
        sections.push(offline_card.into_any_element());

        // Progressive-disclosure Accordion 2: Transfer rules (exclusions + bandwidth limits).
        let open_rules = self.open_rules;
        let exclude_summary = match prefs.exclude.len() {
            0 => text(t!("exclude.summary_none")),
            1 => text(t!("exclude.summary_one")),
            count => text(t!("exclude.summary_many", count = count)),
        };
        let limits_summary: SharedString = {
            let mut parts = Vec::new();
            if prefs.download_limit_kbps > 0 {
                parts.push(
                    t!(
                        "limits.summary_down",
                        limit = crate::state::group_thousands(prefs.download_limit_kbps)
                    )
                    .into_owned(),
                );
            }
            if prefs.upload_limit_kbps > 0 {
                parts.push(
                    t!(
                        "limits.summary_up",
                        limit = crate::state::group_thousands(prefs.upload_limit_kbps)
                    )
                    .into_owned(),
                );
            }
            if parts.is_empty() {
                text(t!("limits.unlimited"))
            } else {
                parts.join(" · ").into()
            }
        };
        let rules_summary: SharedString = format!("{exclude_summary} · {limits_summary}").into();

        let view_rules = cx.entity().clone();
        let mut rules_card = card(palette).child(disclosure_header(
            "acc-rules",
            IconName::SlidersHorizontal,
            text(t!("section.transfer_rules")),
            rules_summary,
            open_rules,
            true,
            palette,
            window,
            cx,
            move |window, cx| {
                view_rules.update(cx, |this, cx| {
                    if this.open_rules {
                        this.commit_limits(window, cx);
                    }
                    this.open_rules = !this.open_rules;
                    cx.notify();
                });
            },
        ));

        // Build transfer rules controls lazily only while the disclosure is visible;
        // once fully collapsed, drop the 3 InputState entities to keep memory minimal.
        let rules_sample = gpui_kit::base::Presence::new("panel-rules", open_rules)
            .transition(crate::motion::spatial(crate::motion::DURATION_NORMAL))
            .sample(window, cx);
        if rules_sample.should_render() {
            let exclusion_input = self.ensure_exclusion(window, cx);
            let download_limit_input = self.ensure_download_limit(window, cx);
            let upload_limit_input = self.ensure_upload_limit(window, cx);
            let can_add_exclusion = exclusion_input
                .read(cx)
                .value()
                .split([',', ';', ' '])
                .any(|p| bd_ffi::prefs::normalize_pattern(p).is_some());
            let chips = h_flex()
                .pl(px(44.))
                .pr_4()
                .pb_3()
                .gap_1p5()
                .flex_wrap()
                .children(prefs.exclude.iter().enumerate().map(|(index, pattern)| {
                    let removed = pattern.clone();
                    h_flex()
                        .id(("exclusion", index))
                        .pl_2p5()
                        .pr_1()
                        .py(px(1.))
                        .gap_1()
                        .items_center()
                        .rounded_full()
                        .bg(palette.surface_subtle)
                        .border_1()
                        .border_color(palette.border)
                        .text_xs()
                        .font_family(mono_font.clone())
                        .child(SharedString::from(pattern.clone()))
                        .child(
                            btn_icon_compact(
                                ("remove-exclusion", index),
                                IconName::Close,
                                text(t!("exclude.remove", pattern = pattern.as_str())),
                            )
                            .rounded_full()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.remove_exclusion(&removed, cx))
                                })),
                        )
                }));
            let dl_invalid = self.download_limit_invalid;
            let ul_invalid = self.upload_limit_invalid;
            let mut limit_row = |id: &'static str,
                                 title: SharedString,
                                 limit: u64,
                                 input: &Entity<InputState>,
                                 invalid: bool,
                                 download: bool| {
                let field = input.clone();
                let view = cx.entity().clone();
                v_flex()
                    .pl(px(44.))
                    .pr_4()
                    .py_2()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .flex_wrap()
                            .child(div().flex_1().min_w(px(160.)).text_sm().child(title))
                            .when(limit > 0, |row| {
                                row.child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .child(div().w(px(96.)).child(Input::new(input)))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .child(text(t!("limits.unit"))),
                                        ),
                                )
                            })
                            .child(animated_switch(
                                id,
                                limit > 0,
                                false,
                                palette,
                                window,
                                cx,
                                move |on, _, cx| {
                                    let field = field.clone();
                                    view.update(cx, |this, cx| {
                                        let wanted = if on {
                                            typed_limit(&field.read(cx).value()).unwrap_or(1000)
                                        } else {
                                            0
                                        };
                                        if download {
                                            this.download_limit_invalid = false;
                                        } else {
                                            this.upload_limit_invalid = false;
                                        }
                                        this.state.update(cx, |s, cx| {
                                            if download {
                                                s.set_limits(Some(wanted), None, cx)
                                            } else {
                                                s.set_limits(None, Some(wanted), cx)
                                            }
                                        });
                                    });
                                },
                            )),
                    )
                    .when(limit > 0 && invalid, |col| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(palette.danger)
                                .child(text(t!("limits.invalid"))),
                        )
                    })
            };
            let dl_row = limit_row(
                "limit-download",
                text(t!("limits.download")),
                prefs.download_limit_kbps,
                &download_limit_input,
                dl_invalid,
                true,
            );
            let ul_row = limit_row(
                "limit-upload",
                text(t!("limits.upload")),
                prefs.upload_limit_kbps,
                &upload_limit_input,
                ul_invalid,
                false,
            );
            let rules_panel = v_flex()
                .rounded_b(px(11.))
                .border_t_1()
                .border_color(palette.border_subtle)
                .child(row(
                    IconName::Ban,
                    text(t!("section.excluded")),
                    detail(text(t!("exclude.detail")), palette.muted),
                    palette,
                ))
                .child(
                    h_flex()
                        .pl(px(44.))
                        .pr_4()
                        .pb_3()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&exclusion_input)))
                        .child(
                            btn_secondary("add-exclusion")
                                .disabled_cursor(!can_add_exclusion)
                                .label(text(t!("exclude.add")))
                                .on_click(cx.listener(|this, _, window, cx| this.add_exclusion(window, cx))),
                        ),
                )
                .when(!prefs.exclude.is_empty(), |panel| panel.child(chips))
                .child(divider(palette))
                .child(row(
                    IconName::ArrowDown,
                    text(t!("limits.title")),
                    detail(limits_summary, palette.muted),
                    palette,
                ))
                .child(v_flex().pb_2().child(dl_row).child(ul_row));
            let child = div().opacity(rules_sample.progress).child(rules_panel).into_any_element();
            rules_card = rules_card.child(
                gpui_kit::base::MotionReveal::new(
                    gpui_kit::ElementId::NamedChild(gpui_kit::ElementId::from("panel-rules").into(), "reveal".into()),
                    rules_sample.progress,
                    child,
                )
                .into_any_element(),
            );
        } else {
            self.exclusion = None;
            self.download_limit = None;
            self.upload_limit = None;
        }
        sections.push(rules_card.into_any_element());

        // Progressive-disclosure Accordion 3: Account & connection (collapsed by default).
        let open_account = self.open_account;
        let confirming_unlink = self.confirming_unlink;
        let account_display_name = if account_info.name.is_empty() {
            text(t!("account.title"))
        } else {
            account_info.name.clone()
        };
        let account_summary: SharedString = if !account_info.email.is_empty() {
            account_info.email.clone()
        } else {
            text(t!("header.connected"))
        };
        let view_account = cx.entity().clone();
        let mut account_card = card(palette).child(disclosure_header(
            "acc-account",
            IconName::CircleUser,
            text(t!("section.account_connection")),
            account_summary,
            open_account,
            true,
            palette,
            window,
            cx,
            move |_, cx| {
                view_account.update(cx, |this, cx| {
                    this.open_account = !this.open_account;
                    cx.notify();
                });
            },
        ));
        if let Some(panel) = animated_disclosure("panel-account", open_account, window, cx, |cx| {
            v_flex()
                .rounded_b(px(11.))
                .border_t_1()
                .border_color(palette.border_subtle)
                .child(
                    row(
                        IconName::CircleUser,
                        account_display_name.clone(),
                        if account_info.email.is_empty() {
                            state_detail(text(t!("header.connected")), palette.success, palette)
                        } else {
                            detail(account_info.email.clone(), palette.muted)
                        },
                        palette,
                    )
                    .child(
                        btn_secondary("sign-in-again")
                            .label(text(t!("account.sign_in_again")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.sign_in(cx));
                            })),
                    ),
                )
                .child(divider(palette))
                .child(
                    tinted_row(
                        IconName::CircleX,
                        palette.danger,
                        text(t!("account.unlink_title")),
                        detail(text(t!("account.unlink_detail")), palette.muted),
                        palette,
                    )
                    .when(!confirming_unlink, |row| {
                        row.child(
                            btn_secondary("unlink")
                                .label(text(t!("account.unlink")))
                                .disabled_cursor(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_unlink = true;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(confirming_unlink, |row| {
                        row.child(
                            actions()
                                .child(
                                    btn_secondary("unlink-cancel")
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirming_unlink = false;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    btn_danger("unlink-confirm")
                                        .label(text(t!("account.unlink_confirm")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.confirming_unlink = false;
                                            this.state.update(cx, |s, cx| s.sign_out(cx));
                                        })),
                                ),
                        )
                    }),
                )
                .into_any_element()
        }) {
            account_card = account_card.child(panel);
        }
        sections.push(account_card.into_any_element());
        sections
    }

    /// What is in progress, file by file, and what happened lately.
    fn page_activity(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use bd_activity::{Kind, Outcome, Wait};
        let state = self.state.read(cx);
        let tile_alpha = if palette.dark { 0.16 } else { 0.11 };
        let activity = state.activity.clone();
        let paused = state.prefs.paused;

        // Each entry belongs to an account: its menu acts in that account's
        // folder, and with several accounts the folder is named.
        let owners: Vec<(Entity<AppState>, SharedString, SharedString)> = self
            .accounts
            .read(cx)
            .list
            .iter()
            .map(|account| {
                let read = account.read(cx);
                (
                    account.clone(),
                    read.data_path.clone(),
                    read.folder_name.clone().unwrap_or_default(),
                )
            })
            .collect();
        let several = owners.len() > 1;
        let owner_of = {
            let (owners, shown) = (owners.clone(), self.state.clone());
            move |account: &str| {
                owners
                    .iter()
                    .find(|(_, data_path, _)| !account.is_empty() && data_path.as_ref() == account)
                    .map(|(state, _, _)| state.clone())
                    .unwrap_or_else(|| shown.clone())
            }
        };
        let named = move |account: &str, what: &str| -> SharedString {
            let folder = owners
                .iter()
                .find(|(_, data_path, _)| data_path.as_ref() == account)
                .map(|(_, _, folder)| folder.clone())
                .filter(|folder| several && !folder.is_empty());
            match folder {
                Some(folder) => format!("{folder} › {what}").into(),
                None => SharedString::from(what.to_owned()),
            }
        };
        let item_menu = {
            let (file_manager, frees_files) = (state.file_manager(), state.frees_files);
            let owner_has_local: Vec<(SharedString, bool)> = self
                .accounts
                .read(cx)
                .list
                .iter()
                .map(|a| {
                    let read = a.read(cx);
                    (read.data_path.clone(), read.folder_path_display().is_some())
                })
                .collect();
            let default_has_local = state.folder_path_display().is_some();
            move |account: &str, what: &str, exists: bool| {
                let has_local = owner_has_local
                    .iter()
                    .find(|(dp, _)| !account.is_empty() && dp.as_ref() == account)
                    .map(|(_, has)| *has)
                    .unwrap_or(default_has_local);
                ItemMenu {
                    state: owner_of(account),
                    what: SharedString::from(what.to_owned()),
                    exists,
                    has_local,
                    file_manager,
                    frees_files,
                }
            }
        };
        let mut now = card(palette);
        let mut lines = 0;
        let mut add = |card: Div, line: AnyElement| {
            lines += 1;
            if lines > 1 {
                card.child(divider(palette)).child(line)
            } else {
                card.child(line)
            }
        };
        if paused {
            now = add(
                now,
                tinted_row(
                    IconName::Pause,
                    palette.warning,
                    text(t!("hero.paused")),
                    detail(text(t!("sync.paused_detail")), palette.muted),
                    palette,
                )
                .into_any_element(),
            );
        }
        if let Some((why, seconds)) = activity.waiting {
            let (title, explanation) = match why {
                Wait::Throttled => (
                    t!("activity.throttled"),
                    t!("activity.throttled_detail", seconds = seconds),
                ),
                Wait::Network => (t!("activity.network"), t!("activity.network_detail", seconds = seconds)),
            };
            now = add(
                now,
                tinted_row(
                    IconName::Timer,
                    palette.warning,
                    text(title),
                    detail(text(explanation), palette.muted),
                    palette,
                )
                .into_any_element(),
            );
        }
        for task in &activity.running {
            let how_far = match task.kind {
                Kind::Read if task.total > 0 => t!(
                    "activity.read_progress_total",
                    done = crate::state::group_thousands(task.done),
                    total = crate::state::group_thousands(task.total.max(task.done))
                ),
                Kind::Read => t!(
                    "activity.read_progress",
                    items = crate::state::group_thousands(task.done)
                ),
                Kind::Download | Kind::Upload if task.total > 0 => t!(
                    "activity.bytes_progress",
                    done = human_size(task.done),
                    total = human_size(task.total)
                ),
                _ => "".into(),
            };
            let doing = match task.kind {
                Kind::Download => t!("activity.downloading"),
                Kind::Upload => t!("activity.uploading"),
                Kind::CreateFolder => t!("activity.creating_folder"),
                Kind::Move => t!("activity.moving"),
                Kind::Delete => t!("activity.deleting"),
                _ => t!("activity.reading"),
            };
            let explanation = if how_far.is_empty() {
                doing.into_owned()
            } else {
                format!("{doing} · {how_far}")
            };
            let full_title = if task.what.is_empty() {
                named(&task.account, &t!("activity.file_list"))
            } else {
                named(&task.account, &task.what)
            };
            let (task_name, task_dir) = match full_title.rsplit_once('/') {
                Some((dir, file)) => (SharedString::from(file.to_owned()), Some(SharedString::from(dir.to_owned()))),
                None => (full_title, None),
            };
            let menu = (!task.what.is_empty()).then(|| item_menu(&task.account, &task.what, true));
            let (task_icon, task_color) = activity_item_icon(&task.what, task.kind, Outcome::Done, palette);
            let mut line = v_flex().child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .child(icon_tile(
                        task_icon,
                        task_color,
                        if task.what.is_empty() {
                            palette.surface_subtle
                        } else {
                            task_color.opacity(tile_alpha)
                        },
                        32.,
                    ))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .min_w_0()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .truncate()
                                            .child(task_name),
                                    )
                                    .when_some(task_dir, |line, dir| {
                                        line.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(palette.muted)
                                                .truncate()
                                                .child(dir),
                                        )
                                    }),
                            )
                            .child(div().text_xs().text_color(palette.muted).truncate().child(explanation)),
                    )
                    .children(
                        menu.as_ref()
                            .map(|menu| menu.button(format!("task-menu-{}", task.id).into())),
                    ),
            );
            let bar = if task.total > 0 && matches!(task.kind, Kind::Download | Kind::Upload | Kind::Read) {
                let max_pct = if task.kind == Kind::Read { 99.0 } else { 100.0 };
                let pct = (task.done as f32 / task.total as f32 * 100.).clamp(0.0, max_pct);
                Progress::new(SharedString::from(format!("task-{}", task.id)))
                    .small()
                    .value(pct)
                    .color(palette.primary)
            } else {
                Progress::new(SharedString::from(format!("task-{}", task.id)))
                    .small()
                    .loading(true)
                    .color(palette.primary)
            };
            line = line.child(div().pl(px(60.)).pr_4().pb_3().child(bar));
            now = add(
                now,
                match menu {
                    Some(menu) => line
                        .id(SharedString::from(format!("task-{}", task.id)))
                        .context_menu(move |popup, _, _| menu.fill(popup))
                        .into_any_element(),
                    None => line.into_any_element(),
                },
            );
        }
        if lines == 0 {
            now = now.child(
                div()
                    .px_4()
                    .py_3()
                    .text_sm()
                    .text_color(palette.muted)
                    .child(text(t!("activity.idle"))),
            );
        }

        let filter = self.activity_filter;
        let current_data_path = self.state.read(cx).data_path.clone();
        let active_account_only = several && self.activity_this_account;
        let activity_search_input = self.ensure_activity_search(window, cx);
        let query = activity_search_input.read(cx).value().trim().to_lowercase();
        let filtered_indices: Vec<usize> = activity
            .recent
            .iter()
            .enumerate()
            .filter(|(_, past)| match filter {
                ActivityFilter::All => true,
                ActivityFilter::Errors => past.outcome != Outcome::Done,
            })
            .filter(|(_, past)| {
                if active_account_only {
                    past.account == current_data_path.as_ref()
                } else {
                    true
                }
            })
            .filter(|(_, past)| {
                if query.is_empty() {
                    true
                } else {
                    past.what.to_lowercase().contains(&query) || past.reason.to_lowercase().contains(&query)
                }
            })
            .map(|(idx, _)| idx)
            .collect();
        let error_count = activity
            .recent
            .iter()
            .filter(|p| {
                p.outcome != Outcome::Done
                    && (!active_account_only || p.account == current_data_path.as_ref())
            })
            .count();

        let today = chrono::Local::now().date_naive();
        let date_fmt = if self.app.read(cx).settings.language.code() == "fr" {
            "%d/%m %H:%M"
        } else {
            "%m/%d %H:%M"
        };
        let has_older_dates = filtered_indices.iter().any(|&src_idx| {
            let past = &activity.recent[src_idx];
            chrono::DateTime::from_timestamp(past.time as i64, 0)
                .map(|t| t.with_timezone(&chrono::Local).date_naive() != today)
                .unwrap_or(false)
        });
        let time_col_w = if has_older_dates { 84. } else { 42. };
        let mono_font = cx.theme().mono_font_family.clone();
        let has_filtered = !filtered_indices.is_empty();
        let mut recent = card(palette);
        if has_filtered {
            const ROW_TWO_LINE: f32 = 56.;
            const ROW_ONE_LINE: f32 = 38.;
            let item_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(
                filtered_indices
                    .iter()
                    .map(|&src_idx| {
                        let h = if activity.recent[src_idx].what.is_empty() {
                            ROW_ONE_LINE
                        } else {
                            ROW_TWO_LINE
                        };
                        size(px(0.), px(h))
                    })
                    .collect(),
            );
            let filtered_indices = Rc::new(filtered_indices);
            let view_entity = cx.entity().clone();
            let vlist = v_virtual_list(
                view_entity,
                "activity-recent-list",
                item_sizes,
                move |this, range, _, cx| {
                    let state = this.state.read(cx);
                    let list = &state.activity.recent;
                    let mut rows = Vec::with_capacity(range.len());
                    for index in range {
                        let Some(&src_idx) = filtered_indices.get(index) else {
                            continue;
                        };
                        let Some(past) = list.get(src_idx) else {
                            continue;
                        };
                        let row_h = if past.what.is_empty() {
                            ROW_ONE_LINE
                        } else {
                            ROW_TWO_LINE
                        };
                        let when = chrono::DateTime::from_timestamp(past.time as i64, 0)
                            .map(|t| t.with_timezone(&chrono::Local))
                            .map(|t| {
                                if t.date_naive() == today {
                                    t.format("%H:%M").to_string()
                                } else {
                                    t.format(date_fmt).to_string()
                                }
                            })
                            .unwrap_or_default();
                        let said = match (past.outcome, past.kind) {
                            (Outcome::Failed, Kind::Download) => t!("activity.download_failed"),
                            (Outcome::Failed, _) => t!("activity.failed"),
                            (Outcome::Refused, _) => t!("activity.refused"),
                            (_, Kind::Download) => t!("activity.downloaded", size = human_size(past.amount)),
                            (_, Kind::Upload) => t!("activity.uploaded", size = human_size(past.amount)),
                            (_, Kind::CreateFolder) => t!("activity.folder_created"),
                            (_, Kind::Move) => t!("activity.moved"),
                            (_, Kind::Delete) => t!("activity.deleted"),
                            (_, Kind::Remote) => t!("activity.remote"),
                            (_, Kind::RemoteDeleted) => t!("activity.remote_deleted"),
                            (_, Kind::Read) => t!("activity.read", items = crate::state::group_thousands(past.amount)),
                            (_, Kind::Throttled) => t!("activity.was_throttled", seconds = past.amount),
                        };
                        let wrong = past.outcome != Outcome::Done;
                        let deleted = matches!(past.kind, Kind::Delete | Kind::RemoteDeleted);
                        let said = if wrong && !past.reason.is_empty() {
                            format!("{said} · {}", past.reason)
                        } else {
                            said.into_owned()
                        };
                        let tint = if wrong { palette.danger } else { palette.muted };
                        let (item_icon, item_color) =
                            activity_item_icon(&past.what, past.kind, past.outcome, palette);
                        let menu = (!past.what.is_empty()).then(|| item_menu(&past.account, &past.what, !deleted));
                        let full_label = (!past.what.is_empty()).then(|| named(&past.account, &past.what));
                        let (file_name, parent_prefix) = match &full_label {
                            Some(label) => match label.rsplit_once('/') {
                                Some((dir, file)) => (
                                    Some(SharedString::from(file.to_owned())),
                                    Some(SharedString::from(dir.to_owned())),
                                ),
                                None => (Some(label.clone()), None),
                            },
                            None => (None, None),
                        };
                        let icon_el: AnyElement = if past.what.is_empty() {
                            div()
                                .w(px(28.))
                                .flex_none()
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(item_icon).small().text_color(item_color))
                                .into_any_element()
                        } else {
                            let bg = if deleted && !wrong {
                                palette.surface_subtle
                            } else {
                                item_color.opacity(tile_alpha)
                            };
                            let fg = if deleted && !wrong {
                                item_color.opacity(0.65)
                            } else {
                                item_color
                            };
                            div()
                                .size(px(28.))
                                .flex_none()
                                .rounded(px(7.))
                                .bg(bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Icon::new(item_icon).small().text_color(fg))
                                .into_any_element()
                        };
                        let entry = h_flex()
                            .flex_1()
                            .w_full()
                            .px_4()
                            .py_2()
                            .gap_3()
                            .items_center()
                            .hover(|s| s.bg(palette.row_hover))
                            .child(
                                div()
                                    .w(px(time_col_w))
                                    .flex_none()
                                    .whitespace_nowrap()
                                    .text_xs()
                                    .font_family(mono_font.clone())
                                    .text_color(palette.muted)
                                    .child(when),
                            )
                            .child(icon_el)
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .when_some(file_name, |column, name| {
                                        column.child(
                                            h_flex()
                                                .min_w_0()
                                                .gap_1p5()
                                                .child(
                                                    div()
                                                        .min_w_0()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .truncate()
                                                        .child(name),
                                                )
                                                .when_some(parent_prefix, |line, dir| {
                                                    line.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_xs()
                                                            .text_color(palette.muted)
                                                            .truncate()
                                                            .child(dir),
                                                    )
                                                }),
                                        )
                                    })
                                    .child(div().text_xs().text_color(tint).truncate().child(said)),
                            )
                            .children(
                                menu.as_ref()
                                    .map(|menu| menu.button(format!("past-menu-{index}").into())),
                            );
                        let row = v_flex()
                            .w_full()
                            .h(px(row_h))
                            .overflow_hidden()
                            .when(index > 0, |wrap| wrap.child(divider(palette).ml_4()))
                            .child(match menu {
                                Some(menu) => entry
                                    .id(SharedString::from(format!("past-{index}")))
                                    .context_menu(move |popup, _, _| menu.fill(popup))
                                    .into_any_element(),
                                None => entry.into_any_element(),
                            });
                        rows.push(row.into_any_element());
                    }
                    rows
                },
            )
            .track_scroll(&self.activity_recent_scroll);
            recent = recent.flex_1().min_h_0().child(
                div()
                    .id("activity-recent-viewport")
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(vlist)
                    .vertical_scrollbar(&self.activity_recent_scroll),
            );
        }
        if activity.recent.is_empty() {
            let state = self.state.read(cx);
            let folder_ready = state.folder_enabled == Some(true);
            let busy = state.busy;
            recent = recent.child(
                empty_state(
                    IconName::Activity,
                    text(t!("activity.nothing_yet")),
                    text(t!("activity.nothing_yet_detail")),
                    palette,
                )
                .when(folder_ready || !paused, |row| {
                    row.child(
                        actions()
                            .when(folder_ready, |bar| {
                                bar.child(
                                    btn_secondary("activity-empty-open")
                                        .label(text(t!("folder.open")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.open_folder(cx))
                                        })),
                                )
                            })
                            .when(!paused, |bar| {
                                bar.child(
                                    btn_ghost("activity-empty-refresh", palette, cx)
                                        .disabled_cursor(busy)
                                        .label(text(t!("folder.refresh")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.refresh(cx))
                                        })),
                                )
                            }),
                    )
                }),
            );
        } else if !has_filtered {
            recent = recent.child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .text_color(palette.muted)
                            .child(text(t!("activity.no_matches"))),
                    )
                    .child(
                        btn_ghost("activity-filter-reset", palette, cx)
                            .label(text(t!("activity.filter_all")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activity_filter = ActivityFilter::All;
                                this.activity_this_account = false;
                                if let Some((input, _)) = &this.activity_search {
                                    input.update(cx, |input, cx| input.set_value("", window, cx));
                                }
                                this.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    ),
            );
        }
        let errors_label: SharedString = if error_count > 0 {
            format!("{} ({error_count})", t!("activity.filter_errors")).into()
        } else {
            text(t!("activity.filter_errors"))
        };
        let recent_header_row = h_flex()
            .px_1()
            .gap_2()
            .items_center()
            .justify_between()
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(palette.muted)
                    .child(text(t!("activity.recent"))),
            )
            .when(!activity.recent.is_empty(), |bar| {
                bar.child(
                    btn_ghost("activity-clear", palette, cx)
                        .label(text(t!("refusals.clear")))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.accounts.update(cx, |a, cx| a.clear_activity(cx))),
                        ),
                )
            });

        let recent_toolbar = (!activity.recent.is_empty()).then(|| {
            let view_filter = cx.entity().clone();
            let mut bar = h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(190.))
                        .font_weight(FontWeight::NORMAL)
                        .text_xs()
                        .child(Input::new(&activity_search_input).cleanable(true).h(px(34.)).rounded(px(8.))),
                )
                .child(segmented(
                    "activity-filter",
                    vec![
                        ("activity-filter-all", text(t!("activity.filter_all"))),
                        ("activity-filter-errors", errors_label),
                    ],
                    if filter == ActivityFilter::Errors { 1 } else { 0 },
                    palette,
                    window,
                    cx,
                    move |index, _, cx| {
                        view_filter.update(cx, |this, cx| {
                            this.activity_filter = match index {
                                1 => ActivityFilter::Errors,
                                _ => ActivityFilter::All,
                            };
                            this.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        });
                    },
                ));
            if several {
                let view_account = cx.entity().clone();
                bar = bar.child(filter_toggle(
                    "activity-filter-account",
                    text(if active_account_only {
                        t!("activity.this_account")
                    } else {
                        t!("activity.all_accounts")
                    }),
                    active_account_only,
                    palette,
                    window,
                    cx,
                    move |_, cx| {
                        view_account.update(cx, |this, cx| {
                            this.activity_this_account = !this.activity_this_account;
                            this.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        });
                    },
                ));
            }
            bar
        });

        let recent_section = v_flex()
            .gap_2()
            .when(has_filtered, |col| col.flex_1().min_h_0())
            .when(!has_filtered, |col| col.flex_none())
            .child(recent_header_row)
            .children(recent_toolbar)
            .child(recent);
        vec![
            section(heading(text(t!("activity.now")), palette), now)
                .flex_none()
                .into_any_element(),
            recent_section.into_any_element(),
        ]
    }

    fn page_logs(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use bd_activity::LogLevel;

        let logs_search_input = self.ensure_logs_search(window, cx);
        let state = self.state.read(cx);
        let file_manager = state.file_manager();
        let is_fr = self.app.read(cx).settings.language.code() == "fr";
        let mono_font = cx.theme().mono_font_family.clone();
        let paused = self.logs_paused;
        let all_entries: &[bd_activity::LogEntry] = if paused {
            &self.logs_frozen
        } else {
            &state.logs
        };
        let warn_or_err_count = all_entries.iter().filter(|e| e.level != LogLevel::Info).count();
        let err_count = all_entries.iter().filter(|e| e.level == LogLevel::Error).count();
        let filter = self.log_filter;
        let query = logs_search_input.read(cx).value().trim().to_lowercase();
        let filtered_indices: Vec<usize> = all_entries
            .iter()
            .enumerate()
            .filter(|(_, e)| match filter {
                LogFilter::All => true,
                LogFilter::Warnings => e.level != LogLevel::Info,
                LogFilter::Errors => e.level == LogLevel::Error,
            })
            .filter(|(_, e)| {
                if query.is_empty() {
                    true
                } else {
                    e.message.to_lowercase().contains(&query)
                        || e.area.to_lowercase().contains(&query)
                        || e.account.to_lowercase().contains(&query)
                }
            })
            .map(|(idx, _)| idx)
            .collect();
        let has_any = !all_entries.is_empty();
        let has_filtered = !filtered_indices.is_empty();

        let area_label = |area: &str| -> SharedString {
            match area {
                "folder" => text(t!("logs.area_folder")),
                "sync" => text(t!("logs.area_sync")),
                "network" => text(t!("logs.area_network")),
                "app" => text(t!("logs.area_app")),
                other => SharedString::from(other.to_owned()),
            }
        };

        let warnings_label: SharedString = if warn_or_err_count > 0 {
            format!("{} ({warn_or_err_count})", t!("logs.filter_warnings")).into()
        } else {
            text(t!("logs.filter_warnings"))
        };
        let errors_label: SharedString = if err_count > 0 {
            format!("{} ({err_count})", t!("logs.filter_errors")).into()
        } else {
            text(t!("logs.filter_errors"))
        };

        let account_names: Rc<Vec<(SharedString, SharedString)>> = Rc::new(
            self.accounts
                .read(cx)
                .list
                .iter()
                .filter_map(|acc| {
                    let read = acc.read(cx);
                    let folder = read.folder_name.clone().filter(|f| !f.is_empty())?;
                    Some((read.data_path.clone(), folder))
                })
                .collect(),
        );
        let live_badge = status_pill(
            if paused {
                SemanticTone::Warning
            } else {
                SemanticTone::Success
            },
            text(if paused { t!("logs.paused") } else { t!("logs.live") }),
            palette,
        );
        let view_logs_filter = cx.entity().clone();
        let logs_filter_idx = match filter {
            LogFilter::All => 0,
            LogFilter::Warnings => 1,
            LogFilter::Errors => 2,
        };

        let toolbar = h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .justify_between()
            .flex_wrap()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(live_badge)
                    .child(segmented(
                        "logs-filter",
                        vec![
                            ("logs-filter-all", text(t!("logs.filter_all"))),
                            ("logs-filter-warnings", warnings_label),
                            ("logs-filter-errors", errors_label),
                        ],
                        logs_filter_idx,
                        palette,
                        window,
                        cx,
                        move |index, _, cx| {
                            view_logs_filter.update(cx, |this, cx| {
                                this.log_filter = match index {
                                    1 => LogFilter::Warnings,
                                    2 => LogFilter::Errors,
                                    _ => LogFilter::All,
                                };
                                this.logs_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            });
                        },
                    ))
                    .child(
                        div()
                            .w(px(188.))
                            .font_weight(FontWeight::NORMAL)
                            .text_xs()
                            .child(Input::new(&logs_search_input).cleanable(true).h(px(34.)).rounded(px(8.))),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        btn_ghost("logs-pause", palette, cx)
                            .icon(Icon::new(if paused { IconName::Play } else { IconName::Pause }))
                            .label(text(if paused { t!("logs.resume") } else { t!("logs.pause") }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.logs_paused {
                                    this.logs_paused = false;
                                    this.logs_frozen.clear();
                                    this.logs_frozen.shrink_to_fit();
                                } else {
                                    this.logs_paused = true;
                                    this.logs_frozen = (*this.state.read(cx).logs).clone();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        btn_ghost("logs-copy", palette, cx)
                            .disabled_cursor(!has_filtered)
                            .icon(Icon::new(IconName::Copy))
                            .label(text(t!("logs.copy")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let names: Vec<(SharedString, SharedString)> = this
                                    .accounts
                                    .read(cx)
                                    .list
                                    .iter()
                                    .filter_map(|acc| {
                                        let read = acc.read(cx);
                                        let folder = read.folder_name.clone().filter(|f| !f.is_empty())?;
                                        Some((read.data_path.clone(), folder))
                                    })
                                    .collect();
                                let query = this
                                    .logs_search
                                    .as_ref()
                                    .map(|(i, _)| i.read(cx).value().trim().to_lowercase())
                                    .unwrap_or_default();
                                let filter = this.log_filter;
                                let copy_entries: Vec<bd_activity::LogEntry> = {
                                    let state = this.state.read(cx);
                                    let source: &[bd_activity::LogEntry] = if this.logs_paused {
                                        &this.logs_frozen
                                    } else {
                                        &state.logs
                                    };
                                    source
                                        .iter()
                                        .filter(|e| match filter {
                                            LogFilter::All => true,
                                            LogFilter::Warnings => e.level != LogLevel::Info,
                                            LogFilter::Errors => e.level == LogLevel::Error,
                                        })
                                        .filter(|e| {
                                            query.is_empty()
                                                || e.message.to_lowercase().contains(&query)
                                                || e.area.to_lowercase().contains(&query)
                                                || e.account.to_lowercase().contains(&query)
                                        })
                                        .cloned()
                                        .map(|mut e| {
                                            if let Some((_, folder)) =
                                                names.iter().find(|(dp, _)| dp.as_ref() == e.account)
                                            {
                                                e.account = folder.to_string();
                                            }
                                            e
                                        })
                                        .collect()
                                };
                                this.state.update(cx, |s, cx| s.copy_logs(&copy_entries, cx));
                            })),
                    )
                    .child(
                        btn_ghost("logs-clear", palette, cx)
                            .disabled_cursor(!has_any)
                            .label(text(t!("refusals.clear")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.logs_frozen.clear();
                                this.logs_frozen.shrink_to_fit();
                                this.copied_log_id = None;
                                this.accounts.update(cx, |a, cx| a.clear_logs(cx));
                            })),
                    ),
            );

        let mut list_card = card(palette);
        if has_filtered {
            let row_h = 56.0_f32;
            let row_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(
                filtered_indices
                    .iter()
                    .map(|_| size(px(0.), px(row_h)))
                    .collect(),
            );
            let filtered_indices = Rc::new(filtered_indices);
            let mono = mono_font.clone();
            let copied_id = self.copied_log_id;
            let vlist = v_virtual_list(
                cx.entity().clone(),
                "live-logs-list",
                row_sizes,
                move |this, range, window, cx| {
                    let mut rows = Vec::with_capacity(range.len());
                    for index in range {
                        let Some(&src_idx) = filtered_indices.get(index) else {
                            continue;
                        };
                        let Some(entry) = ({
                            if this.logs_paused {
                                this.logs_frozen.get(src_idx).cloned()
                            } else {
                                this.state.read(cx).logs.get(src_idx).cloned()
                            }
                        }) else {
                            continue;
                        };
                        let entry = &entry;
                        let secs = (entry.time_ms / 1000) as i64;
                        let millis = entry.time_ms % 1000;
                        let ts: SharedString = chrono::DateTime::from_timestamp(secs, (millis * 1_000_000) as u32)
                            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                            .unwrap_or_default()
                            .into();
                        let (lvl_text, lvl_tone) = match entry.level {
                            LogLevel::Info => ("INFO", SemanticTone::Info),
                            LogLevel::Warn => ("WARN", SemanticTone::Warning),
                            LogLevel::Error => ("ERR", SemanticTone::Danger),
                        };
                        let area = area_label(&entry.area);
                        let account_label: &str = account_names
                            .iter()
                            .find(|(data_path, _)| data_path.as_ref() == entry.account)
                            .map(|(_, folder)| folder.as_ref())
                            .unwrap_or(&entry.account);
                        let source_label: SharedString = if account_label.is_empty() {
                            area
                        } else {
                            format!("{area} · {account_label}").into()
                        };
                        let msg = localize_log_message(&entry.message, is_fr);
                        let entry_id = entry.id;
                        let just_copied = copied_id == Some(entry_id);
                        let mut click_entry = entry.clone();
                        click_entry.account = account_label.to_owned();
                        let key_entry = click_entry.clone();
                        let row_id = SharedString::from(format!("log-row-{entry_id}"));
                        let fh = focus_handle(row_id.clone(), window, cx);
                        let row = v_flex()
                            .id(row_id)
                            .w_full()
                            .h(px(row_h))
                            .overflow_hidden()
                            .cursor_pointer()
                            .track_focus(&fh)
                            .tab_stop(true)
                            .border_1()
                            .border_color(gpui_kit::transparent_black())
                            .hover(|s| s.bg(palette.row_hover))
                            .focus_visible(|s| s.border_color(palette.ring))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copied_log_id = Some(entry_id);
                                this.state
                                    .update(cx, |s, cx| s.copy_logs(std::slice::from_ref(&click_entry), cx));
                                cx.notify();
                            }))
                            .on_key_down(cx.listener(move |this, ev: &gpui_kit::KeyDownEvent, _, cx| {
                                if matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                                    this.copied_log_id = Some(entry_id);
                                    this.state
                                        .update(cx, |s, cx| s.copy_logs(std::slice::from_ref(&key_entry), cx));
                                    cx.notify();
                                }
                            }))
                            .when(index > 0, |wrap| wrap.child(divider(palette).ml_4()))
                            .child(
                                v_flex()
                                    .w_full()
                                    .px_4()
                                    .py_2()
                                    .gap_0p5()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .text_color(palette.muted)
                                                    .flex_none()
                                                    .child(ts),
                                            )
                                            .child(severity_tag(lvl_text, lvl_tone, palette))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .truncate()
                                                    .child(source_label),
                                            )
                                            .when(just_copied, |bar| {
                                                bar.child(
                                                    h_flex()
                                                        .flex_none()
                                                        .gap_1()
                                                        .items_center()
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(palette.success)
                                                        .child(Icon::new(IconName::Check).xsmall())
                                                        .child(text(t!("logs.line_copied"))),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(if entry.level == LogLevel::Error {
                                                palette.danger
                                            } else {
                                                cx.theme().foreground
                                            })
                                            .truncate()
                                            .child(msg),
                                    ),
                            );
                        rows.push(row.into_any_element());
                    }
                    rows
                },
            )
            .track_scroll(&self.logs_scroll);
            list_card = list_card.flex_1().min_h_0().child(
                div()
                    .id("live-logs-viewport")
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(vlist)
                    .vertical_scrollbar(&self.logs_scroll),
            );
        } else if !has_any {
            list_card = list_card.child(empty_state(
                IconName::ScrollText,
                text(t!("logs.empty")),
                text(t!("logs.empty_detail", app = file_manager)),
                palette,
            ));
        } else {
            list_card = list_card.child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().text_color(palette.muted).child(text(t!("logs.no_matches"))))
                    .child(
                        btn_ghost("logs-filter-reset", palette, cx)
                            .label(text(t!("logs.filter_all")))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.log_filter = LogFilter::All;
                                if let Some((input, _)) = &this.logs_search {
                                    input.update(cx, |input, cx| input.set_value("", window, cx));
                                }
                                this.logs_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    ),
            );
        }

        vec![
            v_flex()
                .when(has_filtered, |col| col.flex_1().min_h_0())
                .gap_3()
                .child(toolbar.flex_none())
                .child(list_card)
                .child(
                    div()
                        .flex_none()
                        .px_1()
                        .text_xs()
                        .text_color(palette.muted)
                        .child(text(t!("logs.hint"))),
                )
                .into_any_element(),
        ]
    }

    /// Unified Settings page: Preferences, Notifications, and About (with collapsible
    /// Migration & diagnostics accordion for OneDrive migration & data folder tools).
    fn page_settings(&mut self, palette: Tokens, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut sections: Vec<AnyElement> = Vec::new();
        let (appearance, language, launch_at_login, settings) = {
            let state = self.app.read(cx);
            (
                state.settings.appearance,
                state.settings.language,
                state.launch_at_login,
                state.settings.clone(),
            )
        };

        let appearance_idx = match appearance {
            Appearance::System => 0,
            Appearance::Light => 1,
            Appearance::Dark => 2,
        };
        let view_appearance = cx.entity().clone();
        let appearance_choice = segmented(
            "appearance",
            vec![
                ("appearance-system", text(t!("theme.system"))),
                ("appearance-light", text(t!("theme.light"))),
                ("appearance-dark", text(t!("theme.dark"))),
            ],
            appearance_idx,
            palette,
            window,
            cx,
            move |index, window, cx| {
                let choice = match index {
                    0 => Appearance::System,
                    1 => Appearance::Light,
                    2 => Appearance::Dark,
                    _ => return,
                };
                view_appearance.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                });
                crate::apply_appearance(choice, Some(window), cx);
            },
        );

        let language_idx = match language {
            Language::Auto => 0,
            Language::En => 1,
            Language::Fr => 2,
        };
        let view_language = cx.entity().clone();
        let language_choice = segmented(
            "language",
            vec![
                ("language-auto", text(t!("language.auto"))),
                ("language-en", "English".into()),
                ("language-fr", "Français".into()),
            ],
            language_idx,
            palette,
            window,
            cx,
            move |index, _, cx| {
                let choice = match index {
                    0 => Language::Auto,
                    1 => Language::En,
                    2 => Language::Fr,
                    _ => return,
                };
                view_language.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_language(choice, cx));
                });
            },
        );

        let view_login = cx.entity().clone();
        let sw_login = animated_switch(
            "launch-at-login",
            launch_at_login,
            false,
            palette,
            window,
            cx,
            move |wanted, _, cx| {
                view_login.update(cx, |this, cx| {
                    this.app.update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                });
            },
        );

        let general_card = card(palette)
            .child(row(IconName::Power, text(t!("settings.launch_at_login")), None, palette).child(sw_login))
            .child(divider(palette))
            .child(row(IconName::SunMoon, text(t!("settings.theme")), None, palette).child(appearance_choice))
            .child(divider(palette))
            .child(row(IconName::Languages, text(t!("settings.language")), None, palette).child(language_choice));
        sections.push(section(heading(text(t!("section.preferences")), palette), general_card).into_any_element());

        let mut notif_toggle = |id: &'static str,
                                icon: IconName,
                                title: SharedString,
                                explanation: SharedString,
                                on: bool,
                                change: fn(&mut crate::settings::Settings, bool)| {
            let view = cx.entity().clone();
            row(icon, title, detail(explanation, palette.muted), palette).child(animated_switch(
                id,
                on,
                false,
                palette,
                window,
                cx,
                move |next, _, cx| {
                    view.update(cx, |this, cx| {
                        this.app.update(cx, |s, cx| s.set_notifications(|n| change(n, next), cx));
                    });
                },
            ))
        };
        let notif_card = card(palette)
            .child(notif_toggle(
                "notify-refused",
                IconName::CircleAlert,
                text(t!("notifications.refused")),
                text(t!("notifications.refused_detail")),
                settings.notify_refused,
                |n, on| n.notify_refused = on,
            ))
            .child(divider(palette))
            .child(notif_toggle(
                "notify-paused",
                IconName::Pause,
                text(t!("notifications.paused")),
                text(t!("notifications.paused_detail")),
                settings.notify_paused,
                |n, on| n.notify_paused = on,
            ))
            .child(divider(palette))
            .child(notif_toggle(
                "notify-sign-in",
                IconName::UserRound,
                text(t!("notifications.sign_in")),
                text(t!("notifications.sign_in_detail")),
                settings.notify_sign_in,
                |n, on| n.notify_sign_in = on,
            ));
        sections.push(section(heading(text(t!("page.notifications")), palette), notif_card).into_any_element());

        // Dedicated OneDrive migration section (above About) + About card with Diagnostics.
        let state = self.app.read(cx);
        let busy = state.busy;
        let version = state.version.clone();
        let new_version = state.new_version.clone();
        let update_note = state.update_note.clone();
        let show_updates = state.updates_available || state.manual_updates;
        let can_expedite = state.can_expedite_update();
        let update_disabled = state.is_checking_updates() || state.is_installing_update();
        let takeover_active = self.accounts.read(cx).any_takeover_active(cx);
        let onedrive_stopped = state.onedrive_stopped;
        let supports_migration = state.supports_profile_migration;
        let migrated_folders = state.migrated_folders.clone();
        let found_cloned = state.onedrive.clone();
        let data_path = state.data_path.clone();
        let open_diag = self.open_diagnostics;

        if crate::state::show_settings_onedrive_section(
            found_cloned.as_ref(),
            takeover_active,
            supports_migration,
            &migrated_folders,
        ) {
            let mut migration_card = card(palette);
            let mut has_prev = false;

            let show_onedrive_row = found_cloned.is_some() || takeover_active;
            if show_onedrive_row {
                let active = found_cloned.as_ref().is_some_and(|f| f.running || f.autostart);
                migration_card = migration_card.child(
                    row(
                        IconName::Replace,
                        text(t!("onedrive.title")),
                        if takeover_active && !active {
                            state_detail(text(t!("onedrive.takeover_active")), palette.success, palette)
                        } else if onedrive_stopped && !active {
                            if cfg!(target_os = "macos") {
                                detail(text(t!("onedrive.stopped_macos")), palette.muted)
                            } else {
                                state_detail(text(t!("onedrive.stopped")), palette.muted.opacity(0.6), palette)
                            }
                        } else if onedrive_stopped && active {
                            state_detail(text(t!("onedrive.restarted")), palette.warning, palette)
                        } else if active {
                            state_detail(text(t!("onedrive.active")), palette.warning, palette)
                        } else {
                            state_detail(text(t!("onedrive.idle")), palette.muted.opacity(0.6), palette)
                        },
                        palette,
                    )
                    .when(
                        (onedrive_stopped && cfg!(target_os = "macos")) || active || onedrive_stopped || takeover_active,
                        |r| {
                            r.child(
                                actions()
                                    .when(onedrive_stopped && cfg!(target_os = "macos"), |bar| {
                                        bar.child(
                                            btn_ghost("onedrive-login-items", palette, cx)
                                                .label(text(t!("onedrive.login_items")))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.app.read(cx).open_login_items();
                                                })),
                                        )
                                    })
                                    .when(active, |bar| {
                                        bar.child(
                                            btn_secondary("stop-onedrive")
                                                .label(text(t!("onedrive.stop")))
                                                .disabled_cursor(busy)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.app.update(cx, |s, cx| s.stop_onedrive(cx));
                                                })),
                                        )
                                    })
                                    .when(onedrive_stopped || takeover_active, |bar| {
                                        let btn = if active {
                                            btn_ghost("restore-onedrive", palette, cx)
                                        } else {
                                            btn_secondary("restore-onedrive")
                                        };
                                        bar.child(
                                            btn.label(text(if takeover_active {
                                                t!("onedrive.revert_takeover")
                                            } else {
                                                t!("onedrive.restore")
                                            }))
                                            .disabled_cursor(busy)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if takeover_active {
                                                    this.accounts.update(cx, |a, cx| a.revert_all_takeovers(cx));
                                                } else {
                                                    this.app.update(cx, |s, cx| s.restore_onedrive(cx));
                                                }
                                            })),
                                        )
                                    }),
                            )
                        },
                    ),
                );
                has_prev = true;
            }

            let redirected = found_cloned
                .as_ref()
                .map(|f| f.redirected.clone())
                .unwrap_or_default();
            let redirected_owners: Vec<String> = found_cloned
                .as_ref()
                .map(|f| {
                    f.redirected_folders
                        .iter()
                        .filter_map(|pf| pf.account.clone())
                        .collect()
                })
                .unwrap_or_default();

            if supports_migration && (!redirected.is_empty() || !migrated_folders.is_empty()) {
                let migration_target = self.profile_migration_target(&redirected_owners, cx);
                if has_prev {
                    migration_card = migration_card.child(divider(palette));
                }
                let profile_row = if !redirected.is_empty() {
                    let folders_text = crate::state::format_profile_folders(&redirected);
                    let desc = if migration_target.is_some() {
                        t!("onedrive.profile_in_onedrive", folders = folders_text)
                    } else {
                        t!("onedrive.profile_enable_folder", folders = folders_text)
                    };
                    row(
                        IconName::Folder,
                        text(t!("onedrive.profile_title")),
                        state_detail(text(desc), palette.warning, palette),
                        palette,
                    )
                    .child(
                        actions()
                            .child(
                                btn_secondary("migrate-profile-folders")
                                    .label(text(t!("onedrive.profile_migrate")))
                                    .disabled_cursor(busy || migration_target.is_none())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if let Some((data_dir, folder, email)) = migration_target.clone() {
                                            this.app.update(cx, |s, cx| {
                                                s.migrate_profile_folders(data_dir, folder, email, cx)
                                            });
                                        }
                                    })),
                            )
                            .when(!migrated_folders.is_empty(), |r| {
                                r.child(
                                    btn_ghost("restore-profile-folders", palette, cx)
                                        .label(text(t!("onedrive.profile_restore")))
                                        .disabled_cursor(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.app.update(cx, |s, cx| s.restore_profile_folders(cx));
                                        })),
                                )
                            }),
                    )
                } else {
                    let folders_text = crate::state::format_profile_folders(&migrated_folders);
                    row(
                        IconName::Folder,
                        text(t!("onedrive.profile_title")),
                        state_detail(
                            text(t!("onedrive.profile_in_betterdrive", folders = folders_text)),
                            palette.success,
                            palette,
                        ),
                        palette,
                    )
                    .child(
                        btn_secondary("restore-profile-folders")
                            .label(text(t!("onedrive.profile_restore")))
                            .disabled_cursor(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |s, cx| s.restore_profile_folders(cx));
                            })),
                    )
                };
                migration_card = migration_card.child(profile_row);
            }

            sections.push(
                section(heading(text(t!("section.onedrive_migration")), palette), migration_card).into_any_element(),
            );
        }

        let mut about_card = card(palette)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_x_3()
                    .gap_y_2p5()
                    .items_center()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w(px(210.))
                            .gap_3()
                            .items_center()
                            .child(logo(32.))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(wordmark(17., palette))
                                    .child(div().text_xs().text_color(palette.muted).child(text(
                                        match &new_version {
                                            Some(new) => t!("about.version_new", version = version, new = new),
                                            None => t!("about.version", version = version),
                                        },
                                    )))
                                    .when_some(update_note, |column, note| {
                                        column.child(
                                            div()
                                                .text_xs()
                                                .text_color(if note.failed {
                                                    palette.danger
                                                } else {
                                                    palette.primary
                                                })
                                                .child(note.text),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        actions()
                            .when(show_updates, |bar| {
                                let btn = if can_expedite {
                                    btn_primary("check-updates")
                                } else {
                                    btn_secondary("check-updates")
                                };
                                bar.child(
                                    btn.disabled_cursor(update_disabled)
                                        .label(text(if can_expedite {
                                            t!("about.install_now")
                                        } else {
                                            t!("about.check_updates")
                                        }))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.app.update(cx, |s, cx| s.check_updates(cx))
                                        })),
                                )
                            })
                            .child(
                                btn_ghost("report", palette, cx)
                                    .label(text(t!("about.report")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.app.update(cx, |s, cx| s.open_url(&issues_url(), cx))
                                    })),
                            )
                            .child(
                                btn_ghost("source", palette, cx)
                                    .icon(Icon::new(IconName::ExternalLink))
                                    .label("GitHub")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.app.update(cx, |s, cx| s.open_url(&source_url(), cx))
                                    })),
                            ),
                    ),
            );

        let show_diag_row = !data_path.is_empty();
        if show_diag_row {
            let view_diag = cx.entity().clone();
            about_card = about_card.child(divider(palette)).child(disclosure_header(
                "acc-diag",
                IconName::ScrollText,
                text(t!("section.diagnostics")),
                text(t!("section.diagnostics_summary")),
                open_diag,
                false,
                palette,
                window,
                cx,
                move |_, cx| {
                    view_diag.update(cx, |this, cx| {
                        this.open_diagnostics = !this.open_diagnostics;
                        cx.notify();
                    });
                },
            ));

            if let Some(panel) = animated_disclosure("panel-diag", open_diag, window, cx, |cx| {
                let mut inner = v_flex()
                    .rounded_b(px(11.))
                    .bg(palette.canvas.opacity(if palette.dark { 0.40 } else { 0.50 }))
                    .border_t_1()
                    .border_color(palette.border_subtle);

                if !data_path.is_empty() {
                    inner = inner.child(
                        h_flex()
                            .px_4()
                            .py_3()
                            .gap_x_2()
                            .gap_y_1p5()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(200.))
                                    .text_xs()
                                    .font_family(Tokens::mono_font())
                                    .text_color(palette.muted)
                                    .truncate()
                                    .child(data_path.clone()),
                            )
                            .child(
                                actions()
                                    .gap_1()
                                    .child(
                                        btn_ghost("about-open-data", palette, cx)
                                            .label(text(t!("folder.open")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.update(cx, |s, cx| s.open_data_folder(cx));
                                            })),
                                    )
                                    .child(
                                        btn_ghost("about-copy-data", palette, cx)
                                            .icon(Icon::new(IconName::Copy))
                                            .label(text(t!("item.copy_path")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.app.update(cx, |s, cx| s.copy_data_path(cx));
                                            })),
                                    )
                                    .child(
                                        btn_ghost("copy-diagnostics", palette, cx)
                                            .icon(Icon::new(IconName::Copy))
                                            .label(text(t!("about.copy_diagnostics")))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.state.update(cx, |s, cx| s.copy_diagnostics(cx));
                                                if this.app != this.state {
                                                    this.app.update(cx, |a, cx| {
                                                        a.show_notice(t!("about.diagnostics_copied"), cx)
                                                    });
                                                }
                                            })),
                                    ),
                            ),
                    );
                }
                inner.into_any_element()
            }) {
                about_card = about_card.child(panel);
            }
        }

        sections.push(section(heading(text(t!("page.about")), palette), about_card).into_any_element());
        sections
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Tokens::from_theme(cx.theme());
        let layout = Layout::from_window(window);
        let needs_setup = self.state.read(cx).needs_setup();
        if !needs_setup && self.folder_name.is_some() {
            self.folder_name = None;
        }

        // Unified zero-CLS floating snackbar visible across every screen (including setup).
        let active_notice = self
            .state
            .read(cx)
            .notice
            .clone()
            .or_else(|| self.app.read(cx).notice.clone())
            .or_else(|| {
                self.accounts
                    .read(cx)
                    .list
                    .iter()
                    .find_map(|a| a.read(cx).notice.clone())
            });
        if active_notice.is_some() {
            self.last_notice = active_notice.clone();
        }
        let snackbar = self.render_snackbar(
            "notice-global",
            active_notice,
            self.last_notice.clone(),
            palette,
            window,
            cx,
        );

        let content = if needs_setup {
            // The other accounts stay within reach while one is being set up.
            let show_switcher = self.accounts.read(cx).list.len() > 1;
            match show_switcher.then(|| self.account_switcher(palette, window, cx)).flatten() {
                Some(switcher) => h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(layout.sidebar_w))
                            .flex_none()
                            .h_full()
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
            let (title, sections) = match self.page {
                Page::Sync => (t!("page.sync"), self.page_sync(palette, layout, window, cx)),
                Page::Activity => {
                    let body = match self.activity_tab {
                        ActivityTab::Feed => self.page_activity(palette, window, cx),
                        ActivityTab::Logs => self.page_logs(palette, window, cx),
                    };
                    (t!("page.activity"), body)
                }
                Page::Settings => (t!("page.settings"), self.page_settings(palette, window, cx)),
            };
            let activity_tabs = (self.page == Page::Activity).then(|| {
                let tab = self.activity_tab;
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
                            if this.activity_tab != next {
                                this.activity_tab_dir = if next == ActivityTab::Logs { 1.0 } else { -1.0 };
                                this.activity_tab = next;
                                this.activity_tab_enter_at = Instant::now();
                            }
                            cx.notify();
                        });
                    },
                )
            });
            // App-wide pages display status from the primary app state.
            let status_source = match self.page {
                Page::Settings => self.app.clone(),
                _ => self.state.clone(),
            };
            let source_state = status_source.read(cx);
            let show_status = self.page != Page::Sync && (source_state.busy || source_state.status.failed);
            let header_row = h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_x_3()
                .gap_y_2()
                .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(text(title)))
                .children(activity_tabs);

            // Directional page entrance (170ms strong ease-out: 8px vertical glide + fade; instant under Reduce Motion).
            let page_p = sample_entrance(self.page_enter_at, 170, window, cx);
            let page_shift_y = if cx.reduce_motion() {
                0.0
            } else {
                (1.0 - page_p) * 8.0 * self.page_dir
            };
            let page_opacity = 0.20 + 0.80 * page_p;

            let content_px = if layout.compact { px(16.) } else { px(24.) };
            let page_body = if self.page == Page::Activity {
                let tab_p = sample_entrance(self.activity_tab_enter_at, 160, window, cx);
                let tab_shift_x = if cx.reduce_motion() {
                    0.0
                } else {
                    (1.0 - tab_p) * 10.0 * self.activity_tab_dir
                };
                let tab_opacity = 0.25 + 0.75 * tab_p;
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(760.))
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
                    .overflow_y_scrollbar()
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(px(760.))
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
                    TitleBar::new()
                        .bg(palette.canvas)
                        .border_color(palette.border)
                        .child(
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
