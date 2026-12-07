//! The window: it shows the state and triggers its actions, nothing else.
//!
//! Until the computer is set up, the window is the first-run setup. After
//! that it is the settings: sections on the left, cards on the right.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonGroup, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt, DropdownMenu, PopupMenu, PopupMenuItem},
    progress::Progress,
    scroll::ScrollableElement as _,
    spinner::Spinner,
    switch::Switch,
    v_flex, v_virtual_list, ActiveTheme, Disableable as _, Icon, Sizable as _, Theme, TitleBar,
    VirtualListScrollHandle,
};
use gpui_kit::{
    div, img, point, prelude::FluentBuilder as _, px, rgb, size, AnyElement, AppContext as _, Context, Div, Entity,
    FocusHandle, Focusable, FontWeight, Hsla, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render,
    SharedString, Size, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
};
use rust_i18n::t;

use crate::accounts::Accounts;
use crate::i18n::Language;
use crate::settings::Appearance;
use crate::state::{human_size, AppState, FolderList, Status};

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
    Account,
    Notifications,
    General,
    About,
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

pub struct MainView {
    accounts: Entity<Accounts>,
    /// The account shown.
    state: Entity<AppState>,
    /// The first account: the app-wide choices (language, appearance,
    /// notifications, updates) are made with it.
    app: Entity<AppState>,
    /// Follows the account shown.
    _shown: Subscription,
    focus_handle: FocusHandle,
    page: Page,
    folder_name: Entity<InputState>,
    exclusion: Entity<InputState>,
    download_limit: Entity<InputState>,
    upload_limit: Entity<InputState>,
    /// The list of top folders is open on the account page.
    choosing_folders: bool,
    /// Transfer rule editors expanded on the Sync page.
    editing_exclusions: bool,
    editing_limits: bool,
    /// Inline confirmation states for high-impact actions.
    confirming_unlink: bool,
    confirming_remove: bool,
    confirming_download_all: bool,
    /// Activity page tab and filters (errors vs all, and optional current-account filter).
    activity_tab: ActivityTab,
    activity_filter: ActivityFilter,
    activity_this_account: bool,
    /// Live logs panel filter and pause/freeze state.
    log_filter: LogFilter,
    logs_paused: bool,
    logs_frozen: Vec<bd_activity::LogEntry>,
    /// Language the placeholders were last written in.
    placeholder_language: Language,
    /// Last synced input values so external updates sync cleanly without clobbering active typing.
    synced_folder_name: Option<SharedString>,
    synced_download_limit: u64,
    synced_upload_limit: u64,
    /// Cached values so notice banners and device-code panels can animate out cleanly.
    last_notice_activity: Option<Status>,
    last_notice_logs: Option<Status>,
    last_notice_about: Option<Status>,
    last_login_code: Option<SharedString>,
    /// Scroll handles for virtualized lists (Recent Activity, Live Logs & Choose folders).
    activity_recent_scroll: VirtualListScrollHandle,
    logs_scroll: VirtualListScrollHandle,
    folders_scroll: VirtualListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for MainView {
    fn focus_handle(&self, _: &gpui_kit::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn text(value: std::borrow::Cow<'_, str>) -> SharedString {
    value.into_owned().into()
}

/// The colours the window derives from the theme.
#[derive(Clone, Copy)]
struct Palette {
    page: Hsla,
    side: Hsla,
    card: Hsla,
    line: Hsla,
    tile: Hsla,
    neutral_tile: Hsla,
    icon: Hsla,
    ring: Hsla,
    muted: Hsla,
    primary: Hsla,
    active_text: Hsla,
    danger: Hsla,
    success: Hsla,
    warning: Hsla,
}

impl Palette {
    fn new(theme: &Theme) -> Self {
        let dark = theme.is_dark();
        Self {
            page: if dark { theme.background } else { theme.muted },
            side: if dark {
                theme.foreground.opacity(0.025)
            } else {
                theme.foreground.opacity(0.035)
            },
            card: if dark {
                theme.foreground.opacity(0.068)
            } else {
                theme.background
            },
            line: theme.border.opacity(if dark { 0.85 } else { 0.8 }),
            tile: theme.primary.opacity(if dark { 0.16 } else { 0.10 }),
            neutral_tile: theme.foreground.opacity(if dark { 0.075 } else { 0.055 }),
            icon: theme.foreground.opacity(if dark { 0.78 } else { 0.68 }),
            ring: theme.ring,
            muted: theme.muted_foreground,
            primary: theme.primary,
            active_text: if dark { theme.foreground } else { rgb(0x0369A1).into() },
            danger: theme.danger,
            success: theme.success,
            warning: theme.warning,
        }
    }
}

/// The BetterDrive app icon mark clipped analytically by GPUI's rounded-rect shader (zero alpha fringe).
fn logo(side: f32) -> impl IntoElement {
    let radius = px(side * 0.224);
    div()
        .size(px(side))
        .flex_none()
        .rounded(radius)
        .overflow_hidden()
        .border_1()
        .border_color(gpui_kit::white().opacity(0.12))
        .child(img("bd/app-icon.png").size_full().rounded(radius))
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
    dark: bool,
    palette: Palette,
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
        return (icon, if wrong { palette.danger } else { palette.muted });
    }
    let name = what.rsplit(['/', '\\']).next().unwrap_or(what);
    let color = |light_hex: u32, dark_hex: u32| -> Hsla {
        rgb(if dark { dark_hex } else { light_hex }).into()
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
            _ => (IconName::File, palette.icon),
        }
    };
    if wrong {
        tint = palette.danger;
    }
    (icon, tint)
}

/// Framed OneDrive or SharePoint hero badge for the Sync status card.
fn service_hero_badge(library: bool, side: f32, palette: Palette) -> impl IntoElement {
    let radius = px(side * 0.224);
    let inner = (side * 0.68).round();
    div()
        .size(px(side))
        .flex_none()
        .rounded(radius)
        .bg(palette.neutral_tile)
        .border_1()
        .border_color(palette.line.opacity(0.65))
        .flex()
        .items_center()
        .justify_center()
        .child(service_icon(library, inner))
}

/// A small heading above a card.
fn heading(title: SharedString, palette: Palette) -> Div {
    h_flex()
        .px_1()
        .gap_2()
        .items_center()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(palette.muted)
        .child(title)
}

fn card(palette: Palette) -> Div {
    v_flex()
        .rounded(px(12.))
        .border_1()
        .border_color(palette.line)
        .bg(palette.card)
        .overflow_hidden()
}

/// A heading and its card: tighter below the heading than between sections.
fn section(heading: Div, card: Div) -> Div {
    v_flex().gap_1p5().child(heading).child(card)
}

/// One line of a card: a calm neutral icon, a title, a detail, and room for a control.
fn row(icon: IconName, title: SharedString, detail: Option<AnyElement>, palette: Palette) -> Div {
    h_flex()
        .px_4()
        .py_3()
        .gap_3()
        .child(
            div()
                .size(px(30.))
                .flex_none()
                .rounded(px(8.))
                .bg(palette.neutral_tile)
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).small().text_color(palette.icon)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .children(detail),
        )
}

/// A row whose icon carries semantic state colour (warning, danger, active).
fn tinted_row(icon: IconName, tint: Hsla, title: SharedString, detail: Option<AnyElement>, palette: Palette) -> Div {
    h_flex()
        .px_4()
        .py_3()
        .gap_3()
        .child(
            div()
                .size(px(30.))
                .flex_none()
                .rounded(px(8.))
                .bg(tint.opacity(palette.tile.a))
                .flex()
                .items_center()
                .justify_center()
                .child(Icon::new(icon).small().text_color(tint)),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                .children(detail),
        )
}

fn detail(value: impl Into<SharedString>, color: Hsla) -> Option<AnyElement> {
    Some(div().text_xs().text_color(color).child(value.into()).into_any_element())
}

/// A detail with a coloured dot in front of it.
fn state_detail(value: SharedString, dot: Hsla, palette: Palette) -> Option<AnyElement> {
    Some(
        h_flex()
            .min_w_0()
            .gap_1p5()
            .text_xs()
            .text_color(palette.muted)
            .child(div().size(px(7.)).flex_none().rounded_full().bg(dot))
            .child(div().flex_1().min_w_0().truncate().child(value))
            .into_any_element(),
    )
}

fn divider(palette: Palette) -> Div {
    div().h(px(1.)).ml(px(58.)).bg(palette.line)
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
                PopupMenuItem::new(text(label))
                    .icon(icon)
                    .on_click(move |_, _, cx| state.update(cx, |s, cx| act(s, &what, cx)))
            };
        if !self.exists {
            return menu.item(entry(t!("item.copy_path"), IconName::Copy, |s, what, cx| {
                s.copy_item_path(what, cx)
            }));
        }
        let mut menu = menu;
        if self.has_local {
            menu = menu
                .item(entry(t!("item.open"), IconName::ExternalLink, |s, what, cx| {
                    s.open_item(what, cx)
                }))
                .item(entry(
                    t!("item.reveal", app = self.file_manager),
                    IconName::FolderOpen,
                    |s, what, cx| s.reveal_item(what, cx),
                ))
                .item(entry(t!("item.copy_path"), IconName::Copy, |s, what, cx| {
                    s.copy_item_path(what, cx)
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
        Button::new(id)
            .ghost()
            .xsmall()
            .icon(Icon::new(IconName::Ellipsis))
            .tooltip(text(t!(
                "item.more",
                name = self.what.rsplit('/').next().unwrap_or_default()
            )))
            .dropdown_menu(move |popup, _, _| menu.fill(popup))
    }
}

impl MainView {
    pub fn new(accounts: Entity<Accounts>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = accounts.read(cx).shown();
        let app = accounts.read(cx).first();
        let exclusion = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("exclude.placeholder"))));
        let initial_folder_name = state.read(cx).folder_name.clone();
        let chosen_name = initial_folder_name
            .clone()
            .unwrap_or_else(|| "BetterDrive".into());
        let folder_name = cx.new(|cx| InputState::new(window, cx).default_value(chosen_name));
        let prefs = state.read(cx).prefs.clone();
        let limit_text = |limit: u64| {
            if limit > 0 {
                limit.to_string()
            } else {
                "1000".to_owned()
            }
        };
        let download_limit = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1–10000000")
                .default_value(limit_text(prefs.download_limit_kbps))
        });
        let upload_limit = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1–10000000")
                .default_value(limit_text(prefs.upload_limit_kbps))
        });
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
        subscriptions.push(
            cx.subscribe_in(&folder_name, window, |this, input, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let s = this.state.read(cx);
                    if !s.needs_setup() && s.folder_enabled != Some(true) && !s.busy {
                        let name = input.read(cx).value().to_string();
                        this.state.update(cx, |s, cx| s.rename_folder(name, cx));
                    }
                }
            }),
        );
        subscriptions.push(
            cx.subscribe_in(&exclusion, window, |this, _, event: &InputEvent, window, cx| {
                match event {
                    InputEvent::PressEnter { .. } => this.add_exclusion(window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                }
            }),
        );
        // A limit applies when its field is left or Enter is pressed, if it is switched on.
        // Invalid input reverts to the active limit so the field never disagrees with the engine.
        subscriptions.push(
            cx.subscribe_in(&download_limit, window, |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let typed = typed_limit(&input.read(cx).value());
                    let active = this.state.read(cx).prefs.download_limit_kbps;
                    if active > 0 {
                        match typed {
                            Some(limit) => {
                                this.synced_download_limit = limit;
                                this.state.update(cx, |s, cx| s.set_limits(Some(limit), None, cx));
                            }
                            None => {
                                input.update(cx, |i, cx| i.set_value(active.to_string(), window, cx));
                            }
                        }
                    }
                }
            }),
        );
        subscriptions.push(
            cx.subscribe_in(&upload_limit, window, |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let typed = typed_limit(&input.read(cx).value());
                    let active = this.state.read(cx).prefs.upload_limit_kbps;
                    if active > 0 {
                        match typed {
                            Some(limit) => {
                                this.synced_upload_limit = limit;
                                this.state.update(cx, |s, cx| s.set_limits(None, Some(limit), cx));
                            }
                            None => {
                                input.update(cx, |i, cx| i.set_value(active.to_string(), window, cx));
                            }
                        }
                    }
                }
            }),
        );

        let settings = app.read(cx).settings.clone();
        let initial_notice_activity = state.read(cx).notice.clone();
        let initial_notice_about = app.read(cx).notice.clone();
        let initial_login_code = state.read(cx).login_code.clone();
        crate::apply_appearance(settings.appearance, Some(window), cx);
        let env_page = std::env::var("BD_PAGE").ok();
        let page = match env_page.as_deref() {
            Some("activity" | "logs") => Page::Activity,
            Some("account") => Page::Account,
            Some("notifications") => Page::Notifications,
            Some("general") => Page::General,
            Some("about") => Page::About,
            _ => Page::Sync,
        };
        let activity_tab = if env_page.as_deref() == Some("logs") {
            ActivityTab::Logs
        } else {
            ActivityTab::Feed
        };
        Self {
            accounts,
            state,
            app,
            _shown: shown,
            focus_handle,
            page,
            folder_name,
            exclusion,
            download_limit,
            upload_limit,
            choosing_folders: env_page.as_deref() == Some("account"),
            editing_exclusions: false,
            editing_limits: false,
            confirming_unlink: false,
            confirming_remove: false,
            confirming_download_all: false,
            activity_tab,
            activity_filter: ActivityFilter::All,
            activity_this_account: false,
            log_filter: LogFilter::All,
            logs_paused: false,
            logs_frozen: Vec::new(),
            placeholder_language: settings.language,
            synced_folder_name: initial_folder_name,
            synced_download_limit: prefs.download_limit_kbps,
            synced_upload_limit: prefs.upload_limit_kbps,
            last_notice_activity: initial_notice_activity.clone(),
            last_notice_logs: initial_notice_activity,
            last_notice_about: initial_notice_about,
            last_login_code: initial_login_code,
            activity_recent_scroll: VirtualListScrollHandle::new(),
            logs_scroll: VirtualListScrollHandle::new(),
            folders_scroll: VirtualListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn sync_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let language = self.app.read(cx).settings.language;
        if language != self.placeholder_language {
            self.placeholder_language = language;
            self.exclusion.update(cx, |input, cx| {
                input.set_placeholder(text(t!("exclude.placeholder")), window, cx)
            });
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
            let value = folder_name.unwrap_or_default();
            self.folder_name
                .update(cx, |input, cx| input.set_value(value, window, cx));
        }
        if dl != self.synced_download_limit {
            self.synced_download_limit = dl;
            if dl > 0 {
                self.download_limit
                    .update(cx, |input, cx| input.set_value(dl.to_string(), window, cx));
            }
        }
        if ul != self.synced_upload_limit {
            self.synced_upload_limit = ul;
            if ul > 0 {
                self.upload_limit
                    .update(cx, |input, cx| input.set_value(ul.to_string(), window, cx));
            }
        }
    }

    fn sync_state_caches(&mut self, cx: &Context<Self>) {
        let s = self.state.read(cx);
        if let Some(notice) = &s.notice {
            self.last_notice_activity = Some(notice.clone());
        }
        if let Some(code) = &s.login_code {
            self.last_login_code = Some(code.clone());
        }
    }

    fn sync_app_caches(&mut self, cx: &Context<Self>) {
        if let Some(notice) = &self.app.read(cx).notice {
            self.last_notice_about = Some(notice.clone());
        }
    }

    fn add_exclusion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.exclusion.read(cx).value().to_string();
        if self.state.update(cx, |s, cx| s.add_exclusion(&typed, cx)) {
            self.exclusion.update(cx, |input, cx| input.set_value("", window, cx));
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
            match typed_limit(&self.download_limit.read(cx).value()) {
                Some(limit) if limit != active_dl => {
                    self.synced_download_limit = limit;
                    next_dl = Some(limit);
                }
                None => {
                    self.download_limit
                        .update(cx, |i, cx| i.set_value(active_dl.to_string(), window, cx));
                }
                _ => {}
            }
        }
        if active_ul > 0 {
            match typed_limit(&self.upload_limit.read(cx).value()) {
                Some(limit) if limit != active_ul => {
                    self.synced_upload_limit = limit;
                    next_ul = Some(limit);
                }
                None => {
                    self.upload_limit
                        .update(cx, |i, cx| i.set_value(active_ul.to_string(), window, cx));
                }
                _ => {}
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
        self.choosing_folders = false;
        self.editing_exclusions = false;
        self.editing_limits = false;
        let (name, dl, ul, notice, login_code) = {
            let s = self.state.read(cx);
            (
                s.folder_name.clone(),
                s.prefs.download_limit_kbps,
                s.prefs.upload_limit_kbps,
                s.notice.clone(),
                s.login_code.clone(),
            )
        };
        self.last_notice_activity = notice;
        self.last_login_code = login_code;
        self.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
        self.folders_scroll.set_offset(point(px(0.), px(0.)));
        self.synced_folder_name = name.clone();
        self.synced_download_limit = dl;
        self.synced_upload_limit = ul;
        self.folder_name
            .update(cx, |input, cx| input.set_value(name.unwrap_or_default(), window, cx));
        if dl > 0 {
            self.download_limit
                .update(cx, |input, cx| input.set_value(dl.to_string(), window, cx));
        }
        if ul > 0 {
            self.upload_limit
                .update(cx, |input, cx| input.set_value(ul.to_string(), window, cx));
        }
    }

    fn show(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.confirming_unlink = false;
        self.confirming_remove = false;
        self.confirming_download_all = false;
        if page == Page::About {
            self.app.update(cx, |s, cx| s.refresh_onedrive(cx));
        }
        cx.notify();
    }

    /// What is going on, with the code to type during a sign-in.
    fn status_line(&self, palette: Palette, cx: &Context<Self>) -> Div {
        self.status_line_for(&self.state, palette, cx)
    }

    fn status_line_for(&self, source: &Entity<AppState>, palette: Palette, cx: &Context<Self>) -> Div {
        let state = source.read(cx);
        h_flex()
            .gap_1p5()
            .items_start()
            .text_sm()
            .text_color(if state.status.failed {
                palette.danger
            } else {
                palette.muted
            })
            .when(state.busy, |line| {
                line.child(
                    div()
                        .h(px(20.))
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_center()
                        .child(Spinner::new().small().color(palette.muted).ease(gpui_kit::linear)),
                )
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
            )
    }

    fn code_box(&self, code: SharedString, palette: Palette, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        v_flex()
            .py_3()
            .px_4()
            .gap_2()
            .items_center()
            .rounded(px(10.))
            .border_1()
            .border_color(palette.line)
            .bg(theme.background.opacity(0.6))
            .child(
                div()
                    .text_3xl()
                    .font_weight(FontWeight::BOLD)
                    .font_family(theme.mono_font_family.clone())
                    .child(code),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(palette.muted)
                    .child(text(t!("account.code_hint"))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .pt_1()
                    .child(
                        Button::new("login-copy-code")
                            .small()
                            .icon(Icon::new(IconName::Copy))
                            .label(text(t!("account.copy_code")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.copy_login_code(cx))),
                            ),
                    )
                    .child(
                        Button::new("login-open-page")
                            .small()
                            .icon(Icon::new(IconName::ExternalLink))
                            .label(text(t!("account.open_page")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_login_page(cx))),
                            ),
                    )
                    .child(
                        Button::new("login-cancel")
                            .small()
                            .ghost()
                            .label(text(t!("action.cancel")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.cancel_sign_in(cx))),
                            ),
                    ),
            )
    }

    fn render_notice(
        &self,
        id: &'static str,
        active: Option<Status>,
        fallback: Option<Status>,
        palette: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let present = active.is_some();
        let sample = gpui_kit::base::Presence::new(id, present)
            .transition(crate::motion::spatial(crate::motion::DURATION_NORMAL))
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
        let notice = active.or(fallback)?;
        let banner = h_flex()
            .px_1()
            .gap_1p5()
            .text_sm()
            .text_color(if notice.failed { palette.danger } else { palette.success })
            .opacity(opacity)
            .child(
                Icon::new(if notice.failed {
                    IconName::CircleAlert
                } else {
                    IconName::CircleCheck
                })
                .small(),
            )
            .child(notice.text)
            .into_any_element();
        if cx.reduce_motion() {
            Some(banner)
        } else {
            Some(
                gpui_kit::base::MotionReveal::new(
                    gpui_kit::ElementId::NamedChild(gpui_kit::ElementId::from(id).into(), "reveal".into()),
                    sample.progress,
                    banner,
                )
                .into_any_element(),
            )
        }
    }

    fn render_code_box(
        &self,
        id: &'static str,
        active: Option<SharedString>,
        palette: Palette,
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
        let code = active.or_else(|| self.last_login_code.clone())?;
        let content = self.code_box(code, palette, cx);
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

    // ---- First-run setup ------------------------------------------------

    fn render_setup(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let busy = state.busy;
        let signed_in = state.signed_in;
        let found = state.onedrive.clone();
        let choices = state.setup;
        let place = state.folder_place.clone();
        let library = state.library;
        let secondary = state.secondary;
        let supports_profile_migration = state.supports_profile_migration;
        let nameable = state.folder_name.is_some();
        let account = state.account.clone();
        let file_manager = state.file_manager();
        let login_code = state.login_code.clone();
        let show_status = busy || state.status.failed;

        let step_opacity = gpui_kit::base::transition(
            "setup-step-2-opacity",
            if signed_in { 1.0_f32 } else { 0.0_f32 },
            crate::motion::fade(crate::motion::DURATION_FADE),
            window,
            cx,
        );
        let step_settle = gpui_kit::base::transition(
            "setup-step-2-settle",
            if signed_in { 0.0_f32 } else { 6.0_f32 },
            crate::motion::spatial(crate::motion::DURATION_NORMAL),
            window,
            cx,
        );

        let step = |number: usize| {
            div()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(palette.muted)
                .child(text(t!("setup.step", number = number, total = 2)))
        };

        let body = if !signed_in {
            let known = found
                .as_ref()
                .and_then(|f| f.accounts.first())
                .map(|account| text(t!("setup.onedrive_account", account = account)));
            let requesting_code = busy && login_code.is_none();
            v_flex()
                .gap_3()
                .child(step(1))
                .child(
                    card(palette)
                        .child(
                            row(
                                IconName::UserRound,
                                text(t!("setup.sign_in_title")),
                                detail(text(t!("setup.sign_in_detail")), palette.muted),
                                palette,
                            )
                            .when(requesting_code, |row| {
                                row.child(
                                    Button::new("setup-cancel-request")
                                        .small()
                                        .ghost()
                                        .label(text(t!("action.cancel")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.cancel_sign_in(cx));
                                        })),
                                )
                            })
                            .child(
                                Button::new("setup-sign-in")
                                    .primary()
                                    .label(text(t!("account.sign_in")))
                                    .disabled(busy)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.sign_in(cx))),
                                    ),
                            ),
                        )
                        .children(self.render_code_box(
                            "setup-login-code-presence",
                            login_code,
                            palette,
                            true,
                            window,
                            cx,
                        )),
                )
                .child(
                    h_flex()
                        .px_1()
                        .gap_2()
                        .items_start()
                        .text_xs()
                        .text_color(palette.muted)
                        .child(Icon::new(IconName::Lock).xsmall().mt_0p5().flex_none())
                        .child(div().flex_1().min_w_0().child(text(t!("setup.safe_note")))),
                )
                .children(known.map(|line| div().px_1().text_xs().text_color(palette.muted).child(line)))
        } else {
            let check = |id: &'static str,
                         checked: bool,
                         title: SharedString,
                         explanation: SharedString,
                         change: fn(&mut crate::state::SetupChoices, bool)| {
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .items_start()
                    .child(
                        div()
                            .mt_0p5()
                            .child(Checkbox::new(id).checked(checked).disabled(busy).on_click(cx.listener(
                                move |this, checked: &bool, _, cx| {
                                    let checked = *checked;
                                    this.state
                                        .update(cx, |s, cx| s.toggle_setup(|c| change(c, checked), cx));
                                },
                            ))),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
                            .child(div().text_xs().text_color(palette.muted).child(explanation)),
                    )
            };
            let replaceable = found.as_ref().filter(|f| !secondary && (f.running || f.autostart));
            let importable = found
                .as_ref()
                .filter(|_| !secondary)
                .filter(|f| f.download_limit_kbps > 0 || f.upload_limit_kbps > 0 || !f.exclude.is_empty());
            let mut list = card(palette)
                .child(check(
                    "setup-folder",
                    choices.folder,
                    text(t!("setup.folder_title", app = file_manager)),
                    text(t!("setup.folder_detail")),
                    |c, on| c.folder = on,
                ))
                .when(nameable && choices.folder, |list| {
                    list.child(
                        h_flex()
                            .pl(px(44.))
                            .pr_4()
                            .pb_3()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .w(px(96.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("setup.folder_name"))),
                            )
                            .child(div().flex_1().min_w_0().child(Input::new(&self.folder_name).disabled(busy))),
                    )
                })
                .when_some(place.filter(|_| nameable && choices.folder), |list, place| {
                    list.child(
                        h_flex()
                            .pl(px(44.))
                            .pr_4()
                            .pb_3()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .w(px(96.))
                                    .flex_none()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("setup.folder_place"))),
                            )
                            .child(div().flex_1().min_w_0().text_sm().truncate().child(place))
                            .child(
                                Button::new("setup-place")
                                    .small()
                                    .label(text(t!("setup.change_place")))
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.choose_folder_place(cx));
                                    })),
                            ),
                    )
                })
                // The app itself was set up with the first account.
                .when(!secondary, |list| {
                    list.child(divider(palette).ml(px(44.))).child(check(
                        "setup-login",
                        choices.launch_at_login,
                        text(t!("settings.launch_at_login")),
                        text(t!("setup.login_detail")),
                        |c, on| c.launch_at_login = on,
                    ))
                });
            let can_migrate_setup = supports_profile_migration
                && !secondary
                && !library
                && choices.folder
                && found.as_ref().is_some_and(|f| !f.redirected.is_empty());
            if let Some(found) = replaceable {
                list = list.child(divider(palette).ml(px(44.))).child(check(
                    "setup-onedrive",
                    choices.stop_onedrive,
                    text(t!("setup.onedrive_title")),
                    text(if cfg!(target_os = "macos") {
                        t!("setup.onedrive_detail_macos")
                    } else {
                        t!("setup.onedrive_detail")
                    }),
                    |c, on| c.stop_onedrive = on,
                ));
                if choices.stop_onedrive && !found.redirected.is_empty() && !(can_migrate_setup && choices.migrate_folders) {
                    list = list.child(
                        h_flex()
                            .mx_4()
                            .mb_3()
                            .ml(px(44.))
                            .p_2()
                            .gap_2()
                            .items_start()
                            .rounded(px(8.))
                            .bg(palette.warning.opacity(0.12))
                            .text_xs()
                            .child(Icon::new(IconName::TriangleAlert).small().text_color(palette.warning))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(text(t!(
                                        "setup.redirected",
                                        folders = crate::state::format_profile_folders(&found.redirected)
                                    ))),
                            ),
                    );
                }
            }
            if can_migrate_setup {
                if let Some(found) = &found {
                    let folders = crate::state::format_profile_folders(&found.redirected);
                    list = list.child(divider(palette).ml(px(44.))).child(check(
                        "setup-migrate-folders",
                        choices.migrate_folders,
                        text(t!("setup.migrate_title", folders = folders)),
                        text(t!("setup.migrate_detail")),
                        |c, on| c.migrate_folders = on,
                    ));
                }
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
                list = list.child(divider(palette).ml(px(44.))).child(check(
                    "setup-import",
                    choices.import_settings,
                    text(t!("setup.import_title")),
                    parts.join(" · ").into(),
                    |c, on| c.import_settings = on,
                ));
            }
            let signed_in_label: Option<SharedString> = account.as_ref().and_then(|a| {
                let who = if !a.email.is_empty() {
                    a.email.as_ref()
                } else if !a.name.is_empty() {
                    a.name.as_ref()
                } else {
                    return None;
                };
                let kind = if library {
                    t!("account.type_library")
                } else if a.personal {
                    t!("account.type_personal")
                } else {
                    t!("account.type_work")
                };
                Some(format!("{who} · {kind}").into())
            });
            let step_header = h_flex()
                .gap_3()
                .items_center()
                .justify_between()
                .child(step(2))
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .when_some(signed_in_label, |bar, label| {
                            bar.child(Icon::new(IconName::CircleCheck).xsmall().text_color(palette.success).flex_none())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(palette.muted)
                                        .truncate()
                                        .child(label),
                                )
                        })
                        .when(!library, |bar| {
                            bar.child(
                                Button::new("setup-switch-account")
                                    .ghost()
                                    .small()
                                    .px_2p5()
                                    .disabled(busy)
                                    .label(text(t!("setup.switch_account")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.sign_out(cx));
                                    })),
                            )
                        }),
                );
            v_flex()
                .gap_3()
                .opacity(step_opacity)
                .mt(px(step_settle))
                .child(step_header)
                .child(list)
                .child(
                h_flex()
                    .w_full()
                    .gap_4()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .children(detail(text(t!("setup.start_detail")), palette.muted)),
                    )
                    .child(
                        Button::new("setup-finish")
                            .primary()
                            .label(text(t!("setup.finish")))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let name = nameable.then(|| this.folder_name.read(cx).value().to_string());
                                this.state.update(cx, |s, cx| s.finish_setup(name, cx))
                            })),
                    ),
            )
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .items_center()
            .overflow_y_scrollbar()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(540.))
                    .px_6()
                    .pt_8()
                    .pb_6()
                    .gap_5()
                    .child(
                        h_flex().gap_4().child(logo(56.)).child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(text(if library {
                                    t!("library.add")
                                } else if secondary {
                                    t!("accounts.add")
                                } else {
                                    t!("setup.title")
                                })),
                        ),
                    )
                    .child(body)
                    .when(show_status, |column| column.child(self.status_line(palette, cx).px_1()))
                    .when(secondary, |column| {
                        column.child(
                            h_flex().child(
                                Button::new("setup-cancel")
                                    .ghost()
                                    .small()
                                    .disabled(busy)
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

    // ---- Settings pages -------------------------------------------------

    /// The accounts of this computer, to pick the one shown. `None` while
    /// there is only one.
    fn account_switcher(&self, palette: Palette, cx: &mut Context<Self>) -> Option<Div> {
        let accounts = self.accounts.read(cx);
        let shown = accounts.current;
        let can_add = accounts.can_add();
        (accounts.list.len() > 1).then(|| {
            let mut list = v_flex().gap_1().pb_2().mb_1().border_b_1().border_color(palette.line);
            if can_add {
                list = list.child(
                    h_flex()
                        .px_2p5()
                        .pb_0p5()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.muted)
                                .child(text(t!("accounts.heading"))),
                        )
                        .child(
                            Button::new("switcher-add-account")
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(IconName::Plus))
                                .tooltip(text(t!("accounts.add")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let added = this.accounts.update(cx, |accounts, cx| accounts.add(cx));
                                    if let Err(e) = added {
                                        this.state.update(cx, |s, cx| s.report(Err(e), cx));
                                    }
                                })),
                        ),
                );
            }
            // Group SharePoint libraries directly beneath their owning OneDrive account
            // (matched by email) so ownership is clear without repeating the email address.
            let mut placed = vec![false; accounts.list.len()];
            let mut ordered: Vec<(usize, bool)> = Vec::with_capacity(accounts.list.len());
            for (index, account) in accounts.list.iter().enumerate() {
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
                    for (lib_index, candidate) in accounts.list.iter().enumerate() {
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
            for (index, nested_library) in ordered {
                let account = accounts.list[index].read(cx);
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
                    Some(palette.danger)
                } else if account.prefs.paused {
                    Some(palette.warning)
                } else {
                    None
                };
                let active = index == shown;
                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("account-{index}")))
                        .px_2p5()
                        .py_1p5()
                        .gap_2p5()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .border_1()
                        .border_color(if active { palette.line } else { gpui_kit::transparent_black() })
                        .when(active, |item| item.bg(palette.card))
                        .when(!active, |item| item.hover(|style| style.bg(palette.line.opacity(0.5))))
                        .focus_visible(|style| style.border_color(palette.ring))
                        .child(service_icon(is_library, 20.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).truncate().child(primary))
                                .children(
                                    subtitle
                                        .map(|sub| div().text_xs().text_color(palette.muted).truncate().child(sub)),
                                ),
                        )
                        .when_some(status_dot, |item, color| {
                            item.child(div().size(px(7.)).flex_none().rounded_full().bg(color))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.accounts.update(cx, |accounts, cx| accounts.show(index, cx));
                        })),
                );
            }
            list
        })
    }

    fn render_sidebar(&mut self, palette: Palette, cx: &mut Context<Self>) -> Div {
        let switcher = self.account_switcher(palette, cx);
        let state = self.state.read(cx);
        let account = state.account.clone();
        let current = self.page;
        let refusal_count = state.refusals.len();
        let item = |id: &'static str, page: Page, icon: IconName, label: SharedString, count: usize| {
            let active = current == page;
            let badge = (count > 0).then(|| {
                if count > 99 {
                    SharedString::from("99+")
                } else {
                    SharedString::from(count.to_string())
                }
            });
            h_flex()
                .id(id)
                .px_2p5()
                .py_1p5()
                .gap_2()
                .items_center()
                .rounded(px(7.))
                .text_sm()
                .cursor_pointer()
                .border_1()
                .border_color(gpui_kit::transparent_black())
                .when(active, |item| {
                    item.bg(palette.tile)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.active_text)
                })
                .when(!active, |item| item.hover(|style| style.bg(palette.line.opacity(0.5))))
                .focus_visible(|style| style.border_color(palette.ring))
                .child(Icon::new(icon).small().flex_none().text_color(if active {
                    palette.primary
                } else {
                    palette.icon
                }))
                .child(div().flex_1().min_w_0().whitespace_nowrap().truncate().child(label))
                .when_some(badge, |item, count_text| {
                    item.child(
                        div()
                            .min_w(px(18.))
                            .h(px(18.))
                            .px_1p5()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(palette.danger)
                            .text_size(px(11.))
                            .line_height(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(gpui_kit::white())
                            .child(count_text),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| this.show(page, cx)))
        };
        let storage = (current != Page::Account)
            .then_some(account)
            .flatten()
            .filter(|a| a.quota_total > 0)
            .map(|account| {
                v_flex()
                    .id("sidebar-storage-link")
                    .px_3()
                    .py_2p5()
                    .gap_1p5()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(palette.line.opacity(0.55))
                    .bg(palette.card.opacity(0.65))
                    .cursor_pointer()
                    .hover(|style| style.bg(palette.card))
                    .on_click(cx.listener(|this, _, _, cx| this.show(Page::Account, cx)))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .child(Icon::new(IconName::HardDrive).small().text_color(palette.muted))
                            .child(text(t!("storage.title"))),
                    )
                    .child(
                        Progress::new("sidebar-storage")
                            .value(account.used_fraction() * 100.)
                            .color(if account.used_fraction() > 0.9 {
                                palette.danger
                            } else {
                                palette.primary
                            }),
                    )
                    .child(div().text_xs().text_color(palette.muted).child(text(t!(
                        "storage.used_of",
                        used = human_size(account.quota_used),
                        total = human_size(account.quota_total)
                    ))))
            });
        let group_label = |label: SharedString| {
            div()
                .px_2p5()
                .pt_1p5()
                .pb_0p5()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(palette.muted)
                .child(label)
        };
        v_flex()
            .w(px(264.))
            .flex_none()
            .h_full()
            .p_3()
            .gap_0p5()
            .bg(palette.side)
            .border_r_1()
            .border_color(palette.line)
            .children(switcher)
            .child(group_label(text(t!("nav.drive"))))
            .child(item(
                "nav-sync",
                Page::Sync,
                IconName::RefreshCw,
                text(t!("page.sync")),
                refusal_count,
            ))
            .child(item(
                "nav-account",
                Page::Account,
                IconName::CircleUser,
                text(t!("page.account")),
                0,
            ))
            .child(div().h(px(1.)).mx_2().my_1p5().bg(palette.line.opacity(0.6)))
            .child(group_label(text(t!("nav.app"))))
            .child(item(
                "nav-activity",
                Page::Activity,
                IconName::Activity,
                text(t!("page.activity")),
                0,
            ))
            .child(item(
                "nav-notifications",
                Page::Notifications,
                IconName::Bell,
                text(t!("page.notifications")),
                0,
            ))
            .child(item(
                "nav-general",
                Page::General,
                IconName::Settings,
                text(t!("page.general")),
                0,
            ))
            .child(item(
                "nav-about",
                Page::About,
                IconName::Info,
                text(t!("page.about")),
                0,
            ))
            .child(div().flex_1())
            .children(storage)
    }

    fn page_sync(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let mono_font = cx.theme().mono_font_family.clone();
        let busy = state.busy;
        let paused = state.prefs.paused;
        let folder_enabled = state.folder_enabled;
        let prefs = state.prefs.clone();
        let file_manager = state.file_manager();
        let folder_place = state.folder_place.clone();
        let folder_path = state.folder_path_display();
        let login_code = state.login_code.clone();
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
        let quota_used = state.account.as_ref().map(|a| a.quota_used).unwrap_or(0);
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
        let hero = card(palette)
            .p_4()
            .gap_4()
            .child(
                h_flex()
                    .gap_4()
                    .child(service_hero_badge(is_library, 48., palette))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().size(px(9.)).flex_none().rounded_full().bg(hero_dot))
                                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child(text(hero_title))),
                            )
                            .when_some(account_identity, |col, identity| {
                                col.child(div().text_xs().text_color(palette.muted).truncate().child(identity))
                            })
                            .when(!signed_in && !busy && !state.status.failed, |col| {
                                col.child(
                                    div()
                                        .text_sm()
                                        .text_color(palette.danger)
                                        .child(text(t!("hero.session_expired_detail"))),
                                )
                            })
                            .when(signed_in || busy || state.status.failed, |col| {
                                col.child(self.status_line(palette, cx))
                            }),
                    )
                    .when(!signed_in, |bar| {
                        let requesting_code = busy && login_code.is_none();
                        bar.when(requesting_code, |bar| {
                            bar.child(
                                Button::new("hero-cancel-sign-in")
                                    .small()
                                    .ghost()
                                    .label(text(t!("action.cancel")))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.cancel_sign_in(cx));
                                    })),
                            )
                        })
                        .child(
                            Button::new("hero-sign-in-again")
                                .small()
                                .primary()
                                .label(text(t!("account.sign_in_again")))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.sign_in(cx));
                                })),
                        )
                    })
                    .when(signed_in, |bar| {
                        bar.child(
                            h_flex()
                                .gap_1p5()
                                .flex_none()
                                .child(
                                    Button::new("hero-open-online")
                                        .small()
                                        .ghost()
                                        .icon(Icon::new(IconName::ExternalLink))
                                        .label(text(t!("sync.open_online")))
                                        .tooltip(text(t!("item.view_online")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.view_online("", cx));
                                        })),
                                )
                                .child(
                                    Button::new("pause")
                                        .small()
                                        .icon(Icon::new(if paused { IconName::Play } else { IconName::Pause }))
                                        .label(text(if paused { t!("sync.resume") } else { t!("sync.pause") }))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.set_paused(!paused, cx))
                                        })),
                                )
                                .child(
                                    Button::new("refresh")
                                        .small()
                                        .icon(Icon::new(IconName::RefreshCw))
                                        .label(text(t!("folder.refresh")))
                                        .disabled(busy || paused)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.refresh(cx))
                                        })),
                                ),
                        )
                    }),
            )
            .children(self.render_code_box(
                "sync-login-code-presence",
                login_code,
                palette,
                false,
                window,
                cx,
            ));
        sections.push(hero.into_any_element());

        let refusals = {
            let state = self.state.read(cx);
            let rules_url = format!("{}/blob/main/docs/engine.md", source_url());
            (!state.refusals.is_empty()).then(|| {
                section(
                    heading(text(t!("refusals.title", count = state.refusals.len())), palette)
                        .text_color(palette.danger)
                        .child(div().flex_1())
                        .child(
                            Button::new("refusals-rules")
                                .label(text(t!("refusals.rules")))
                                .small()
                                .ghost()
                                .px_2p5()
                                .font_weight(FontWeight::NORMAL)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.app.update(cx, |s, cx| s.open_url(&rules_url, cx));
                                })),
                        )
                        .child(
                            Button::new("clear-refusals")
                                .label(text(t!("refusals.clear")))
                                .small()
                                .ghost()
                                .px_2p5()
                                .font_weight(FontWeight::NORMAL)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.clear_refusals(cx))),
                                ),
                        ),
                    card(palette)
                        .border_color(palette.danger.opacity(0.35))
                        .child(
                            v_flex()
                                .max_h(px(220.))
                                .py_1()
                                .overflow_y_scrollbar()
                                .children(state.refusals.iter().take(50).enumerate().map(|(idx, refusal)| {
                                    let what = refusal.what().to_owned();
                                    let code = refusal.code().to_owned();
                                    let can_reveal = has_local
                                        && !what.is_empty()
                                        && matches!(
                                            code.as_str(),
                                            "bad_name" | "name_taken" | "changed" | "access_denied" | "locked"
                                        );
                                    let entry = h_flex()
                                        .id(refusal.key.clone())
                                        .px_4()
                                        .py_2()
                                        .gap_3()
                                        .items_start()
                                        .text_sm()
                                        .child(
                                            div()
                                                .w(px(64.))
                                                .mt_0p5()
                                                .flex_none()
                                                .whitespace_nowrap()
                                                .text_xs()
                                                .font_family(mono_font.clone())
                                                .text_color(palette.muted)
                                                .child(refusal.time.clone()),
                                        )
                                        .child(div().flex_1().min_w_0().child(refusal.text()))
                                        .when(can_reveal, |row| {
                                            let target = what.clone();
                                            row.child(
                                                Button::new(("refusal-reveal", idx))
                                                    .small()
                                                    .ghost()
                                                    .px_2p5()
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

        let confirming_remove = self.confirming_remove;
        let confirming_download_all = self.confirming_download_all;
        let state = self.state.read(cx);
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
        let mut folder = card(palette).child(
            row(
                IconName::Folder,
                text(t!("folder.title", app = file_manager)),
                enabled_detail,
                palette,
            )
            .when(folder_enabled == Some(true) && !confirming_remove, |row| {
                row.child(
                    Button::new("folder-open")
                        .small()
                        .label(text(t!("folder.open")))
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_folder(cx)))),
                )
                .child(
                    Button::new("folder-off")
                        .small()
                        .ghost()
                        .label(text(t!("folder.remove")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming_remove = true;
                            cx.notify();
                        })),
                )
            })
            .when(folder_enabled == Some(true) && confirming_remove, |row| {
                row.child(
                    Button::new("folder-off-cancel")
                        .small()
                        .label(text(t!("action.cancel")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming_remove = false;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("folder-off-confirm")
                        .small()
                        .danger()
                        .label(text(t!("folder.remove_confirm")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming_remove = false;
                            this.state.update(cx, |s, cx| s.set_folder(false, cx));
                        })),
                )
            })
            .when(folder_enabled != Some(true), |row| {
                row.child(
                    Button::new("folder-on")
                        .small()
                        .primary()
                        .label(text(t!("folder.enable")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.set_folder(true, cx)))),
                )
            }),
        );
        if let Some(current) = state.folder_name.clone() {
            // The name can change only while the folder is out of the file manager.
            let shown = folder_enabled == Some(true);
            folder = folder.child(divider(palette)).child(
                row(
                    IconName::Folder,
                    text(t!("folder.name_title", app = file_manager)),
                    detail(
                        if shown {
                            text(t!("folder.name_locked", name = current))
                        } else {
                            text(t!("folder.name_detail"))
                        },
                        palette.muted,
                    ),
                    palette,
                )
                .when(!shown, |row| {
                    row.child(div().w(px(180.)).child(Input::new(&self.folder_name).disabled(busy)))
                        .child(
                            Button::new("folder-rename")
                                .small()
                                .label(text(t!("folder.rename")))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let name = this.folder_name.read(cx).value().to_string();
                                    this.state.update(cx, |s, cx| s.rename_folder(name, cx));
                                })),
                        )
                }),
            );
            if let Some(place) = folder_place.filter(|_| !shown) {
                folder = folder.child(divider(palette)).child(
                    row(
                        IconName::FolderOpen,
                        text(t!("setup.folder_location")),
                        detail(place, palette.muted),
                        palette,
                    )
                    .child(
                        Button::new("folder-place")
                            .small()
                            .label(text(t!("setup.change_place")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.choose_folder_place(cx));
                            })),
                    ),
                );
            }
        }
        if state.on_demand_actions && folder_enabled == Some(true) {
            folder = folder
                .child(divider(palette))
                .child(
                    row(
                        IconName::HardDrive,
                        text(t!("ondemand.free_title")),
                        detail(text(t!("ondemand.free_detail")), palette.muted),
                        palette,
                    )
                    .child(
                        Button::new("free-space")
                            .small()
                            .label(text(t!("ondemand.free")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.free_space(cx)))),
                    ),
                )
                .child(divider(palette))
                .child(
                    row(
                        IconName::ArrowDown,
                        text(t!("ondemand.download_title")),
                        detail(text(t!("ondemand.download_detail")), palette.muted),
                        palette,
                    )
                    .when(!confirming_download_all, |row| {
                        row.child(
                            Button::new("download-all")
                                .small()
                                .label(text(t!("ondemand.download")))
                                .disabled(busy || paused)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_download_all = true;
                                    cx.notify();
                                })),
                        )
                    })
                    .when(confirming_download_all, |row| {
                        let confirm_label = if quota_used > 0 {
                            text(t!("ondemand.download_confirm_size", size = human_size(quota_used)))
                        } else {
                            text(t!("ondemand.download_confirm"))
                        };
                        row.child(
                            Button::new("download-all-cancel")
                                .small()
                                .label(text(t!("action.cancel")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_download_all = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new("download-all-confirm")
                                .small()
                                .primary()
                                .label(confirm_label)
                                .disabled(busy || paused)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirming_download_all = false;
                                    this.state.update(cx, |s, cx| s.download_all(cx));
                                })),
                        )
                    }),
                );
        }
        sections.push(section(heading(text(t!("section.files")), palette), folder).into_any_element());

        // Static transfer policy (exclusions + bandwidth limits) collapsed into one card
        // with live summaries so operational controls stay scannable above the fold.
        let editing_exclusions = self.editing_exclusions;
        let editing_limits = self.editing_limits;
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

        let mut rules = card(palette).child(
            row(
                IconName::Ban,
                text(t!("section.excluded")),
                detail(
                    if editing_exclusions {
                        text(t!("exclude.detail"))
                    } else {
                        exclude_summary
                    },
                    palette.muted,
                ),
                palette,
            )
            .child(
                Button::new("toggle-exclusions")
                    .small()
                    .label(text(if editing_exclusions {
                        t!("action.done")
                    } else {
                        t!("action.edit")
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.editing_exclusions = !this.editing_exclusions;
                        cx.notify();
                    })),
            ),
        );
        if let Some(panel) = animated_disclosure("disclosure-exclusions", editing_exclusions, window, cx, |cx| {
            let can_add_exclusion = self
                .exclusion
                .read(cx)
                .value()
                .split([',', ';', ' '])
                .any(|p| bd_ffi::prefs::normalize_pattern(p).is_some());
            let chips = h_flex()
                .pl(px(58.))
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
                        .py_0p5()
                        .gap_1()
                        .rounded_full()
                        .border_1()
                        .border_color(palette.line)
                        .text_xs()
                        .font_family(mono_font.clone())
                        .child(SharedString::from(pattern.clone()))
                        .child(
                            Button::new(("remove-exclusion", index))
                                .xsmall()
                                .ghost()
                                .icon(Icon::new(IconName::Close))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.remove_exclusion(&removed, cx))
                                })),
                        )
                }));
            v_flex()
                .child(
                    h_flex()
                        .pl(px(58.))
                        .pr_4()
                        .pb_3()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&self.exclusion)))
                        .child(
                            Button::new("add-exclusion")
                                .small()
                                .disabled(!can_add_exclusion)
                                .label(text(t!("exclude.add")))
                                .on_click(cx.listener(|this, _, window, cx| this.add_exclusion(window, cx))),
                        ),
                )
                .when(!prefs.exclude.is_empty(), |panel| panel.child(chips))
                .into_any_element()
        }) {
            rules = rules.child(panel);
        }
        rules = rules.child(divider(palette)).child(
            row(
                IconName::ArrowDown,
                text(t!("limits.title")),
                detail(limits_summary, palette.muted),
                palette,
            )
            .child(
                Button::new("toggle-limits")
                    .small()
                    .label(text(if editing_limits {
                        t!("action.done")
                    } else {
                        t!("action.edit")
                    }))
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.editing_limits {
                            this.commit_limits(window, cx);
                        }
                        this.editing_limits = !this.editing_limits;
                        cx.notify();
                    })),
            ),
        );
        if let Some(panel) = animated_disclosure("disclosure-limits", editing_limits, window, cx, |cx| {
            let limit_row = |id: &'static str,
                             title: SharedString,
                             limit: u64,
                             input: &Entity<InputState>,
                             download: bool| {
                let field = input.clone();
                h_flex()
                    .pl(px(58.))
                    .pr_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .child(div().flex_1().min_w_0().text_sm().child(title))
                    .when(limit > 0, |row| {
                        row.child(
                            h_flex()
                                .gap_1p5()
                                .child(div().w(px(96.)).child(Input::new(input)))
                                .child(div().text_xs().text_color(palette.muted).child(text(t!("limits.unit")))),
                        )
                    })
                    .child(
                        Switch::new(id)
                            .checked(limit > 0)
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                let wanted = if *on {
                                    typed_limit(&field.read(cx).value()).unwrap_or(1000)
                                } else {
                                    0
                                };
                                this.state.update(cx, |s, cx| {
                                    if download {
                                        s.set_limits(Some(wanted), None, cx)
                                    } else {
                                        s.set_limits(None, Some(wanted), cx)
                                    }
                                });
                            })),
                    )
            };
            v_flex()
                .pb_2()
                .child(limit_row(
                    "limit-download",
                    text(t!("limits.download")),
                    prefs.download_limit_kbps,
                    &self.download_limit,
                    true,
                ))
                .child(limit_row(
                    "limit-upload",
                    text(t!("limits.upload")),
                    prefs.upload_limit_kbps,
                    &self.upload_limit,
                    false,
                ))
                .into_any_element()
        }) {
            rules = rules.child(panel);
        }
        sections.push(section(heading(text(t!("section.transfer_rules")), palette), rules).into_any_element());
        sections
    }

    /// What is in progress, file by file, and what happened lately.
    fn page_activity(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use bd_activity::{Kind, Outcome, Wait};
        let state = self.state.read(cx);
        let dark = cx.theme().is_dark();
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
        let notice = state.notice.clone().or_else(|| {
            self.accounts
                .read(cx)
                .list
                .iter()
                .find_map(|a| a.read(cx).notice.clone())
        });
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
            let (task_icon, task_color) = activity_item_icon(&task.what, task.kind, Outcome::Done, dark, palette);
            let mut line = v_flex().child(
                h_flex()
                    .px_4()
                    .py_3()
                    .gap_3()
                    .child(
                        div()
                            .size(px(30.))
                            .flex_none()
                            .rounded(px(8.))
                            .bg(if task.what.is_empty() {
                                palette.neutral_tile
                            } else {
                                task_color.opacity(palette.tile.a)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(task_icon).small().text_color(task_color)),
                    )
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
            if task.total > 0 && matches!(task.kind, Kind::Download | Kind::Upload) {
                let pct = (task.done as f32 / task.total as f32 * 100.).clamp(0.0, 100.0);
                line = line.child(
                    div().pl(px(58.)).pr_4().pb_3().child(
                        Progress::new(SharedString::from(format!("task-{}", task.id)))
                            .value(pct)
                            .color(palette.primary),
                    ),
                );
            }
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
                            activity_item_icon(&past.what, past.kind, past.outcome, dark, palette);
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
                                palette.neutral_tile
                            } else {
                                item_color.opacity(palette.tile.a)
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
                h_flex()
                    .px_4()
                    .py_4()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .size(px(30.))
                            .flex_none()
                            .rounded(px(8.))
                            .bg(palette.neutral_tile)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::Activity).small().text_color(palette.icon)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(text(t!("activity.nothing_yet"))))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("activity.nothing_yet_detail"))),
                            ),
                    )
                    .when(folder_ready, |row| {
                        row.child(
                            Button::new("activity-empty-open")
                                .small()
                                .label(text(t!("folder.open")))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.open_folder(cx))),
                                ),
                        )
                    })
                    .when(!paused, |row| {
                        row.child(
                            Button::new("activity-empty-refresh")
                                .small()
                                .ghost()
                                .disabled(busy)
                                .label(text(t!("folder.refresh")))
                                .on_click(cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.refresh(cx)))),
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
                        Button::new("activity-filter-reset")
                            .small()
                            .ghost()
                            .px_2p5()
                            .label(text(t!("activity.filter_all")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.activity_filter = ActivityFilter::All;
                                this.activity_this_account = false;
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
        let recent_heading = heading(text(t!("activity.recent")), palette)
            .items_center()
            .justify_between()
            .when(!activity.recent.is_empty(), |heading| {
                let mut controls = h_flex().gap_2().items_center().child(
                    ButtonGroup::new("activity-filter")
                        .small()
                        .child(
                            Button::new("activity-filter-all")
                                .label(text(t!("activity.filter_all")))
                                .when(filter == ActivityFilter::All, |b| b.primary()),
                        )
                        .child(
                            Button::new("activity-filter-errors")
                                .label(errors_label)
                                .when(filter == ActivityFilter::Errors, |b| b.primary()),
                        )
                        .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                            this.activity_filter = match clicks.first() {
                                Some(1) => ActivityFilter::Errors,
                                _ => ActivityFilter::All,
                            };
                            this.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
                            cx.notify();
                        })),
                );
                if several {
                    controls = controls.child(
                        Button::new("activity-filter-account")
                            .small()
                            .px_2p5()
                            .when(active_account_only, |b| b.primary())
                            .when(!active_account_only, |b| b.ghost())
                            .label(text(if active_account_only {
                                t!("activity.this_account")
                            } else {
                                t!("activity.all_accounts")
                            }))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.activity_this_account = !this.activity_this_account;
                                this.activity_recent_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    );
                }
                heading.child(
                    controls.child(
                        Button::new("activity-clear")
                            .ghost()
                            .small()
                            .px_2p5()
                            .label(text(t!("refusals.clear")))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.clear_activity(cx))),
                            ),
                    ),
                )
            });
        let mut sections = Vec::new();
        if let Some(banner) = self.render_notice(
            "notice-activity",
            notice,
            self.last_notice_activity.clone(),
            palette,
            window,
            cx,
        ) {
            sections.push(banner);
        }
        let recent_section = if has_filtered {
            section(recent_heading, recent).flex_1().min_h_0()
        } else {
            section(recent_heading, recent).flex_none()
        };
        sections.extend([
            section(heading(text(t!("activity.now")), palette), now)
                .flex_none()
                .into_any_element(),
            recent_section.into_any_element(),
        ]);
        sections
    }

    fn page_logs(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        use bd_activity::LogLevel;

        let state = self.state.read(cx);
        let notice = state.notice.clone();
        if notice.is_some() {
            self.last_notice_logs = notice.clone();
        }
        let mono_font = cx.theme().mono_font_family.clone();
        let all_entries: Vec<bd_activity::LogEntry> = if self.logs_paused {
            self.logs_frozen.clone()
        } else {
            state.logs.clone()
        };
        let warn_or_err_count = all_entries.iter().filter(|e| e.level != LogLevel::Info).count();
        let err_count = all_entries.iter().filter(|e| e.level == LogLevel::Error).count();
        let filter = self.log_filter;
        let filtered: Vec<bd_activity::LogEntry> = all_entries
            .iter()
            .filter(|e| match filter {
                LogFilter::All => true,
                LogFilter::Warnings => e.level != LogLevel::Info,
                LogFilter::Errors => e.level == LogLevel::Error,
            })
            .cloned()
            .collect();
        let paused = self.logs_paused;
        let has_any = !all_entries.is_empty();
        let has_filtered = !filtered.is_empty();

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
        let resolve_account = |raw: &str| -> String {
            account_names
                .iter()
                .find(|(data_path, _)| data_path.as_ref() == raw)
                .map(|(_, folder)| folder.to_string())
                .unwrap_or_else(|| raw.to_owned())
        };
        let copy_entries: Vec<bd_activity::LogEntry> = filtered
            .iter()
            .cloned()
            .map(|mut e| {
                e.account = resolve_account(&e.account);
                e
            })
            .collect();
        let freeze_snapshot = all_entries.clone();
        let live_badge = h_flex()
            .gap_1p5()
            .items_center()
            .px_2()
            .py_1()
            .rounded(px(6.))
            .bg(if paused {
                palette.warning.opacity(0.14)
            } else {
                palette.success.opacity(0.14)
            })
            .child(
                div()
                    .size(px(7.))
                    .rounded_full()
                    .bg(if paused { palette.warning } else { palette.success }),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if paused { palette.warning } else { palette.success })
                    .child(text(if paused { t!("logs.paused") } else { t!("logs.live") })),
            );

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
                    .child(live_badge)
                    .child(
                        ButtonGroup::new("logs-filter")
                            .small()
                            .child(
                                Button::new("logs-filter-all")
                                    .label(text(t!("logs.filter_all")))
                                    .when(filter == LogFilter::All, |b| b.primary()),
                            )
                            .child(
                                Button::new("logs-filter-warnings")
                                    .label(warnings_label)
                                    .when(filter == LogFilter::Warnings, |b| b.primary()),
                            )
                            .child(
                                Button::new("logs-filter-errors")
                                    .label(errors_label)
                                    .when(filter == LogFilter::Errors, |b| b.primary()),
                            )
                            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                                this.log_filter = match clicks.first() {
                                    Some(1) => LogFilter::Warnings,
                                    Some(2) => LogFilter::Errors,
                                    _ => LogFilter::All,
                                };
                                this.logs_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Button::new("logs-pause")
                            .small()
                            .ghost()
                            .px_2p5()
                            .icon(Icon::new(if paused { IconName::Play } else { IconName::Pause }))
                            .label(text(if paused { t!("logs.resume") } else { t!("logs.pause") }))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.logs_paused {
                                    this.logs_paused = false;
                                    this.logs_frozen.clear();
                                } else {
                                    this.logs_paused = true;
                                    this.logs_frozen = freeze_snapshot.clone();
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("logs-copy")
                            .small()
                            .ghost()
                            .px_2p5()
                            .disabled(!has_filtered)
                            .icon(Icon::new(IconName::Copy))
                            .label(text(t!("logs.copy")))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.copy_logs(&copy_entries, cx));
                            })),
                    )
                    .child(
                        Button::new("logs-clear")
                            .small()
                            .ghost()
                            .px_2p5()
                            .disabled(!has_any)
                            .label(text(t!("refusals.clear")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.logs_frozen.clear();
                                this.state.update(cx, |s, cx| s.clear_logs(cx));
                            })),
                    ),
            );

        let mut list_card = card(palette);
        if has_filtered {
            let row_h = 56.0_f32;
            let row_sizes: Rc<Vec<Size<Pixels>>> = Rc::new(
                filtered
                    .iter()
                    .map(|_| size(px(0.), px(row_h)))
                    .collect(),
            );
            let entries = Rc::new(filtered);
            let mono = mono_font.clone();
            let vlist = v_virtual_list(
                cx.entity().clone(),
                "live-logs-list",
                row_sizes,
                move |_, range, _, cx| {
                    let mut rows = Vec::with_capacity(range.len());
                    for index in range {
                        let entry = &entries[index];
                        let secs = (entry.time_ms / 1000) as i64;
                        let millis = entry.time_ms % 1000;
                        let ts: SharedString = chrono::DateTime::from_timestamp(secs, (millis * 1_000_000) as u32)
                            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                            .unwrap_or_default()
                            .into();
                        let (lvl_text, lvl_color) = match entry.level {
                            LogLevel::Info => ("INFO", palette.primary),
                            LogLevel::Warn => ("WARN", palette.warning),
                            LogLevel::Error => ("ERR", palette.danger),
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
                        let msg: SharedString = entry.message.clone().into();
                        let mut click_entry = entry.clone();
                        click_entry.account = account_label.to_owned();
                        let row = v_flex()
                            .id(SharedString::from(format!("log-row-{}", entry.id)))
                            .w_full()
                            .h(px(row_h))
                            .overflow_hidden()
                            .cursor_pointer()
                            .hover(|s| s.bg(palette.neutral_tile.opacity(0.6)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.copy_logs(std::slice::from_ref(&click_entry), cx));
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
                                            .child(
                                                div()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded(px(4.))
                                                    .bg(lvl_color.opacity(0.14))
                                                    .text_xs()
                                                    .font_family(mono.clone())
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(lvl_color)
                                                    .flex_none()
                                                    .child(lvl_text),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(palette.muted)
                                                    .truncate()
                                                    .child(source_label),
                                            ),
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
            list_card = list_card.child(
                h_flex()
                    .px_4()
                    .py_4()
                    .gap_3()
                    .items_center()
                    .child(
                        div()
                            .size(px(30.))
                            .flex_none()
                            .rounded(px(8.))
                            .bg(palette.neutral_tile)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(Icon::new(IconName::ScrollText).small().text_color(palette.icon)),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(text(t!("logs.empty"))))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(palette.muted)
                                    .child(text(t!("logs.empty_detail"))),
                            ),
                    ),
            );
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
                        Button::new("logs-filter-reset")
                            .small()
                            .ghost()
                            .px_2p5()
                            .label(text(t!("logs.filter_all")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.log_filter = LogFilter::All;
                                this.logs_scroll.set_offset(point(px(0.), px(0.)));
                                cx.notify();
                            })),
                    ),
            );
        }

        let mut sections = Vec::new();
        if let Some(banner) = self.render_notice(
            "notice-logs",
            notice,
            self.last_notice_logs.clone(),
            palette,
            window,
            cx,
        ) {
            sections.push(banner);
        }
        sections.push(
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
        );
        sections
    }

    fn page_account(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let busy = state.busy;
        let account = state.account.clone().unwrap_or_default();
        let confirming = self.confirming_unlink;
        let mut sections: Vec<AnyElement> = Vec::new();

        let name = if account.name.is_empty() {
            text(t!("account.title"))
        } else {
            account.name.clone()
        };
        let who = card(palette)
            .child(
                row(
                    IconName::CircleUser,
                    name,
                    if account.email.is_empty() {
                        state_detail(text(t!("header.connected")), palette.success, palette)
                    } else {
                        detail(account.email.clone(), palette.muted)
                    },
                    palette,
                )
                .child(
                    Button::new("sign-in-again")
                        .small()
                        .label(text(t!("account.sign_in_again")))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show(Page::Sync, cx);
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
                .when(!confirming, |row| {
                    row.child(
                        Button::new("unlink")
                            .small()
                            .label(text(t!("account.unlink")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_unlink = true;
                                cx.notify();
                            })),
                    )
                })
                .when(confirming, |row| {
                    row.child(
                        Button::new("unlink-cancel")
                            .small()
                            .label(text(t!("action.cancel")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_unlink = false;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("unlink-confirm")
                            .small()
                            .danger()
                            .label(text(t!("account.unlink_confirm")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming_unlink = false;
                                this.state.update(cx, |s, cx| s.sign_out(cx));
                            })),
                    )
                }),
            );
        let can_add = self.accounts.read(cx).can_add();
        let who = who.when(can_add, |card| {
            card.child(divider(palette)).child(
                row(
                    IconName::UserRound,
                    text(t!("accounts.add_title")),
                    detail(text(t!("accounts.add_detail")), palette.muted),
                    palette,
                )
                .child(
                    Button::new("add-account")
                        .small()
                        .label(text(t!("accounts.add")))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let added = this.accounts.update(cx, |accounts, cx| accounts.add(cx));
                            if let Err(e) = added {
                                this.state.update(cx, |s, cx| s.report(Err(e), cx));
                            }
                        })),
                ),
            )
        });
        sections.push(who.into_any_element());

        if account.quota_total > 0 {
            let fraction = account.used_fraction();
            let storage = card(palette).child(
                v_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(text(t!(
                                        "storage.used_of",
                                        used = human_size(account.quota_used),
                                        total = human_size(account.quota_total)
                                    ))))
                                    .child(div().text_xs().text_color(palette.muted).child(text(t!(
                                        "storage.free",
                                        free = human_size(account.quota_total.saturating_sub(account.quota_used))
                                    )))),
                            )
                            .when(account.personal, |row| {
                                row.child(
                                    Button::new("manage-storage")
                                        .small()
                                        .icon(Icon::new(IconName::ExternalLink))
                                        .label(text(t!("storage.manage")))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |s, cx| s.manage_storage(cx))
                                        })),
                                )
                            }),
                    )
                    .child(
                        Progress::new("account-storage")
                            .value(fraction * 100.)
                            .color(if fraction > 0.9 {
                                palette.danger
                            } else {
                                palette.primary
                            }),
                    ),
            );
            sections.push(section(heading(text(t!("storage.title")), palette), storage).into_any_element());
        }

        let choosing = self.choosing_folders;
        let mut folders = card(palette).child(
            row(
                IconName::FolderOpen,
                text(t!("folders.title")),
                detail(text(t!("folders.detail")), palette.muted),
                palette,
            )
            .child(
                Button::new("choose-folders")
                    .small()
                    .label(text(if choosing {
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
        if let Some(panel) = animated_disclosure("disclosure-folders", choosing, window, cx, |cx| {
            let body = match &self.state.read(cx).top_folders {
                FolderList::Idle | FolderList::Loading => h_flex()
                    .px_4()
                    .py_3()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .size(px(16.))
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .child(Spinner::new().small().color(palette.muted).ease(gpui_kit::linear)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(palette.muted)
                            .child(text(t!("folders.loading"))),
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
                        Button::new("retry-folders")
                            .small()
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
                        move |this, range, _, cx| {
                            let FolderList::Loaded(list) = &this.state.read(cx).top_folders else {
                                return Vec::new();
                            };
                            range
                                .filter_map(|index| {
                                    let folder = list.get(index)?;
                                    let id = folder.id.clone();
                                    let shown = folder.shown;
                                    let name = folder.name.clone();
                                    Some(
                                        h_flex()
                                            .w_full()
                                            .h(px(FOLDER_ROW_H))
                                            .px_4()
                                            .min_w_0()
                                            .items_center()
                                            .child(Checkbox::new(("top-folder", index)).checked(shown).label(name).on_click(
                                                cx.listener(move |this, shown: &bool, _, cx| {
                                                    let shown = *shown;
                                                    this.state.update(cx, |s, cx| s.set_folder_shown(&id, shown, cx));
                                                }),
                                            ))
                                            .into_any_element(),
                                    )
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
                .child(divider(palette).ml_0())
                .child(body)
                .into_any_element()
        }) {
            folders = folders.child(panel);
        }
        sections.push(section(heading(text(t!("section.folders")), palette), folders).into_any_element());
        sections
    }

    fn page_notifications(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let settings = self.app.read(cx).settings.clone();
        let toggle = |id: &'static str,
                      icon: IconName,
                      title: SharedString,
                      explanation: SharedString,
                      on: bool,
                      change: fn(&mut crate::settings::Settings, bool)| {
            row(icon, title, detail(explanation, palette.muted), palette).child(Switch::new(id).checked(on).on_click(
                cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.app.update(cx, |s, cx| s.set_notifications(|n| change(n, on), cx));
                }),
            ))
        };
        let list = card(palette)
            .child(toggle(
                "notify-refused",
                IconName::CircleAlert,
                text(t!("notifications.refused")),
                text(t!("notifications.refused_detail")),
                settings.notify_refused,
                |n, on| n.notify_refused = on,
            ))
            .child(divider(palette))
            .child(toggle(
                "notify-paused",
                IconName::Pause,
                text(t!("notifications.paused")),
                text(t!("notifications.paused_detail")),
                settings.notify_paused,
                |n, on| n.notify_paused = on,
            ))
            .child(divider(palette))
            .child(toggle(
                "notify-sign-in",
                IconName::UserRound,
                text(t!("notifications.sign_in")),
                text(t!("notifications.sign_in_detail")),
                settings.notify_sign_in,
                |n, on| n.notify_sign_in = on,
            ));
        vec![list.into_any_element()]
    }

    fn page_general(&mut self, palette: Palette, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let state = self.app.read(cx);
        let appearance = state.settings.appearance;
        let language = state.settings.language;

        let appearance_choice = ButtonGroup::new("appearance")
            .small()
            .children(
                [
                    ("appearance-system", t!("theme.system"), Appearance::System),
                    ("appearance-light", t!("theme.light"), Appearance::Light),
                    ("appearance-dark", t!("theme.dark"), Appearance::Dark),
                ]
                .map(|(id, label, choice)| {
                    Button::new(id)
                        .label(text(label))
                        .when(appearance == choice, |b| b.primary())
                }),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, window, cx| {
                let choice = match clicks.first() {
                    Some(0) => Appearance::System,
                    Some(1) => Appearance::Light,
                    Some(2) => Appearance::Dark,
                    _ => return,
                };
                this.app.update(cx, |s, cx| s.set_appearance(choice, cx));
                crate::apply_appearance(choice, Some(window), cx);
            }));

        let language_choice = ButtonGroup::new("language")
            .small()
            .children(
                [
                    ("language-auto", text(t!("language.auto")), Language::Auto),
                    ("language-en", "English".into(), Language::En),
                    ("language-fr", "Français".into(), Language::Fr),
                ]
                .map(|(id, label, choice)| Button::new(id).label(label).when(language == choice, |b| b.primary())),
            )
            .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                let choice = match clicks.first() {
                    Some(0) => Language::Auto,
                    Some(1) => Language::En,
                    Some(2) => Language::Fr,
                    _ => return,
                };
                this.app.update(cx, |s, cx| s.set_language(choice, cx));
            }));

        let list = card(palette)
            .child(
                row(IconName::Power, text(t!("settings.launch_at_login")), None, palette).child(
                    Switch::new("launch-at-login")
                        .checked(state.launch_at_login)
                        .on_click(cx.listener(|this, wanted: &bool, _, cx| {
                            let wanted = *wanted;
                            this.app.update(cx, |s, cx| s.set_launch_at_login(wanted, cx));
                        })),
                ),
            )
            .child(divider(palette))
            .child(row(IconName::SunMoon, text(t!("settings.theme")), None, palette).child(appearance_choice))
            .child(divider(palette))
            .child(row(IconName::Languages, text(t!("settings.language")), None, palette).child(language_choice));
        vec![list.into_any_element()]
    }

    fn page_about(&mut self, palette: Palette, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let notice = self.app.read(cx).notice.clone();
        let mut sections: Vec<AnyElement> = Vec::new();
        if let Some(banner) = self.render_notice(
            "notice-about",
            notice,
            self.last_notice_about.clone(),
            palette,
            window,
            cx,
        ) {
            sections.push(banner);
        }
        let state = self.app.read(cx);
        let busy = state.busy;

        let about =
            card(palette)
                .child(
                    h_flex()
                        .px_4()
                        .py_3()
                        .gap_3()
                        .child(logo(30.))
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(div().text_sm().font_weight(FontWeight::MEDIUM).child("BetterDrive"))
                                .child(div().text_xs().text_color(palette.muted).child(text(
                                    match &state.new_version {
                                        Some(new) => t!("about.version_new", version = state.version, new = new),
                                        None => t!("about.version", version = state.version),
                                    },
                                )))
                                .when_some(state.update_note.clone(), |column, note| {
                                    column.child(
                                        div()
                                            .text_xs()
                                            .text_color(if note.failed { palette.danger } else { palette.primary })
                                            .child(note.text),
                                    )
                                }),
                        )
                        .when(state.updates_available || state.manual_updates, |row| {
                            let can_expedite = state.can_expedite_update();
                            let disabled = state.is_checking_updates() || state.is_installing_update();
                            row.child(
                                Button::new("check-updates")
                                    .small()
                                    .disabled(disabled)
                                    .label(text(if can_expedite {
                                        t!("about.install_now")
                                    } else {
                                        t!("about.check_updates")
                                    }))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.check_updates(cx))),
                                    ),
                            )
                        }),
                )
                .child(divider(palette))
                .child(
                    row(
                        IconName::Github,
                        text(t!("about.source")),
                        detail(text(t!("about.license")), palette.muted),
                        palette,
                    )
                    .child(Button::new("report").small().label(text(t!("about.report"))).on_click(
                        cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.open_url(&issues_url(), cx))),
                    ))
                    .child(
                        Button::new("source")
                            .small()
                            .icon(Icon::new(IconName::ExternalLink))
                            .label("GitHub")
                            .on_click(
                                cx.listener(|this, _, _, cx| this.app.update(cx, |s, cx| s.open_url(&source_url(), cx))),
                            ),
                    ),
                );
        sections.push(about.into_any_element());

        // The official app, when it is on this computer (or when folders were migrated from it).
        let has_migrated = !state.migrated_folders.is_empty();
        if state.onedrive.is_some() || has_migrated {
            let stopped = state.onedrive_stopped;
            let supports_migration = state.supports_profile_migration;
            let migrated_folders = state.migrated_folders.clone();
            let found_cloned = state.onedrive.clone();
            let mut onedrive_card = card(palette);

            if let Some(found) = &found_cloned {
                let active = found.running || found.autostart;
                onedrive_card = onedrive_card.child(
                    row(
                        IconName::Replace,
                        text(t!("onedrive.title")),
                        if stopped && !active {
                            if cfg!(target_os = "macos") {
                                detail(text(t!("onedrive.stopped_macos")), palette.muted)
                            } else {
                                state_detail(text(t!("onedrive.stopped")), palette.muted.opacity(0.6), palette)
                            }
                        } else if stopped && active {
                            state_detail(text(t!("onedrive.restarted")), palette.warning, palette)
                        } else if active {
                            state_detail(text(t!("onedrive.active")), palette.warning, palette)
                        } else {
                            state_detail(text(t!("onedrive.idle")), palette.muted.opacity(0.6), palette)
                        },
                        palette,
                    )
                    .when(stopped && cfg!(target_os = "macos"), |row| {
                        row.child(
                            Button::new("onedrive-login-items")
                                .small()
                                .ghost()
                                .px_2p5()
                                .label(text(t!("onedrive.login_items")))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.app.read(cx).open_login_items();
                                })),
                        )
                    })
                    .when(active, |row| {
                        row.child(
                            Button::new("stop-onedrive")
                                .small()
                                .label(text(t!("onedrive.stop")))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.app.update(cx, |s, cx| s.stop_onedrive(cx));
                                })),
                        )
                    })
                    .when(stopped, |row| {
                        let btn = Button::new("restore-onedrive")
                            .small()
                            .label(text(t!("onedrive.restore")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |s, cx| s.restore_onedrive(cx));
                            }));
                        row.child(if active { btn.ghost() } else { btn })
                    }),
                );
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
                // Find the best enabled non-library BetterDrive account folder to migrate into.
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
                let migration_target = exact_target.or(fallback_target);

                if found_cloned.is_some() {
                    onedrive_card = onedrive_card.child(divider(palette));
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
                        Button::new("migrate-profile-folders")
                            .small()
                            .label(text(t!("onedrive.profile_migrate")))
                            .disabled(busy || migration_target.is_none())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some((data_dir, folder, email)) = migration_target.clone() {
                                    this.app
                                        .update(cx, |s, cx| s.migrate_profile_folders(data_dir, folder, email, cx));
                                }
                            })),
                    )
                    .when(!migrated_folders.is_empty(), |r| {
                        r.child(
                            Button::new("restore-profile-folders")
                                .small()
                                .ghost()
                                .label(text(t!("onedrive.profile_restore")))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.app.update(cx, |s, cx| s.restore_profile_folders(cx));
                                })),
                        )
                    })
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
                        Button::new("restore-profile-folders")
                            .small()
                            .label(text(t!("onedrive.profile_restore")))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |s, cx| s.restore_profile_folders(cx));
                            })),
                    )
                };
                onedrive_card = onedrive_card.child(profile_row);
            }

            sections.push(section(heading(text(t!("onedrive.heading")), palette), onedrive_card).into_any_element());
        }

        if !state.data_path.is_empty() {
            sections.push(
                h_flex()
                    .px_1()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(palette.muted)
                            .truncate()
                            .child(text(t!("about.data", path = state.data_path))),
                    )
                    .child(
                        Button::new("about-open-data")
                            .small()
                            .ghost()
                            .px_2p5()
                            .label(text(t!("folder.open")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |s, cx| s.open_data_folder(cx));
                            })),
                    )
                    .child(
                        Button::new("about-copy-data")
                            .small()
                            .ghost()
                            .px_2p5()
                            .icon(Icon::new(IconName::Copy))
                            .label(text(t!("item.copy_path")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.app.update(cx, |s, cx| s.copy_data_path(cx));
                            })),
                    )
                    .child(
                        Button::new("copy-diagnostics")
                            .small()
                            .ghost()
                            .px_2p5()
                            .icon(Icon::new(IconName::Copy))
                            .label(text(t!("about.copy_diagnostics")))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.copy_diagnostics(cx));
                                if this.app != this.state {
                                    this.app
                                        .update(cx, |a, cx| a.show_notice(t!("about.diagnostics_copied"), cx));
                                }
                            })),
                    )
                    .into_any_element(),
            );
        }
        sections
    }
}

impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = Palette::new(cx.theme());
        let foreground = cx.theme().foreground;
        let needs_setup = self.state.read(cx).needs_setup();

        let content = if needs_setup {
            // The other accounts stay within reach while one is being set up.
            match self.account_switcher(palette, cx) {
                Some(switcher) => h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(
                        v_flex()
                            .w(px(264.))
                            .flex_none()
                            .h_full()
                            .p_3()
                            .bg(palette.side)
                            .border_r_1()
                            .border_color(palette.line)
                            .child(switcher.border_b_0()),
                    )
                    .child(self.render_setup(palette, window, cx))
                    .into_any_element(),
                None => self.render_setup(palette, window, cx),
            }
        } else {
            let (title, sections) = match self.page {
                Page::Sync => (t!("page.sync"), self.page_sync(palette, window, cx)),
                Page::Activity => {
                    let body = match self.activity_tab {
                        ActivityTab::Feed => self.page_activity(palette, window, cx),
                        ActivityTab::Logs => self.page_logs(palette, window, cx),
                    };
                    (t!("page.activity"), body)
                }
                Page::Account => (t!("page.account"), self.page_account(palette, window, cx)),
                Page::Notifications => (t!("page.notifications"), self.page_notifications(palette, cx)),
                Page::General => (t!("page.general"), self.page_general(palette, cx)),
                Page::About => (t!("page.about"), self.page_about(palette, window, cx)),
            };
            let activity_tabs = (self.page == Page::Activity).then(|| {
                let tab = self.activity_tab;
                ButtonGroup::new("activity-tab-switch")
                    .small()
                    .child(
                        Button::new("activity-tab-feed")
                            .label(text(t!("activity.tab_feed")))
                            .when(tab == ActivityTab::Feed, |b| b.primary()),
                    )
                    .child(
                        Button::new("activity-tab-logs")
                            .label(text(t!("activity.tab_logs")))
                            .when(tab == ActivityTab::Logs, |b| b.primary()),
                    )
                    .on_click(cx.listener(|this, clicks: &Vec<usize>, _, cx| {
                        this.activity_tab = match clicks.first() {
                            Some(1) => ActivityTab::Logs,
                            _ => ActivityTab::Feed,
                        };
                        cx.notify();
                    }))
            });
            // The status is on the first page; elsewhere it shows only while something happens.
            // App-wide pages display status from the primary app state.
            let status_source = match self.page {
                Page::Notifications | Page::General | Page::About => self.app.clone(),
                _ => self.state.clone(),
            };
            let source_state = status_source.read(cx);
            let show_status = self.page != Page::Sync && (source_state.busy || source_state.status.failed);
            let header_row = h_flex()
                .flex_none()
                .items_center()
                .justify_between()
                .gap_3()
                .child(div().text_xl().font_weight(FontWeight::SEMIBOLD).child(text(title)))
                .children(activity_tabs);
            let page_body = if self.page == Page::Activity {
                // Activity & Logs host full-height virtualized lists: keep the header pinned
                // and let the list own 100% of vertical scrolling instead of nesting scrollbars.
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
                            .px_6()
                            .pt_4()
                            .pb_5()
                            .gap_4()
                            .child(header_row)
                            .when(show_status, |page| {
                                page.child(self.status_line_for(&status_source, palette, cx).flex_none().px_1())
                            })
                            .children(sections),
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
                            .px_6()
                            .pt_4()
                            .pb_8()
                            .gap_6()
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
                .child(self.render_sidebar(palette, cx))
                .child(page_body)
                .into_any_element()
        };

        v_flex()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &crate::NavSync, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.show(Page::Sync, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NavActivity, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.activity_tab = ActivityTab::Feed;
                    this.show(Page::Activity, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NavLogs, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.activity_tab = ActivityTab::Logs;
                    this.show(Page::Activity, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NavAccount, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.show(Page::Account, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NavNotifications, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.show(Page::Notifications, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NavGeneral, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.show(Page::General, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::NavAbout, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.show(Page::About, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &crate::TogglePause, _, cx| {
                if !this.state.read(cx).needs_setup() {
                    this.state.update(cx, |s, cx| {
                        let paused = s.prefs.paused;
                        s.set_paused(!paused, cx);
                    });
                }
            }))
            .bg(palette.page)
            .text_color(foreground)
            .child(
                TitleBar::new()
                    .bg(palette.page)
                    .border_color(palette.line.opacity(0.6))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.muted)
                            .child("BetterDrive"),
                    ),
            )
            .child(content)
    }
}
