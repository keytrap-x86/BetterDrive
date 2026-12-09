//! Shared UI widgets, pure view-model formatters, and [`ItemMenu`].

use gpui_kit::assets::IconName;
use gpui_kit::component::{
    h_flex,
    menu::{DropdownMenu, PopupMenu, PopupMenuItem},
};
use gpui_kit::{
    div, img, linear_color_stop, linear_gradient, point, px,
    rgb, AnyElement, Bounds, Context, Entity, FontWeight, Hsla, IntoElement, ParentElement as _,
    PathBuilder, Pixels, SharedString, Styled as _, Window,
};
use rust_i18n::t;

use crate::state::AppState;
use crate::theme::Tokens;
use crate::ui::btn_icon;

use super::{LoginPrompt, MainView};

/// Concise, localized recovery guidance shown inline beneath a write refusal.
pub(super) fn refusal_hint(code: &str) -> Option<SharedString> {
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
pub(super) fn localize_log_message(raw: &str, fr: bool) -> SharedString {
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


pub(super) fn source_url() -> String {
    format!("https://github.com/{}", crate::REPOSITORY)
}

pub(super) fn issues_url() -> String {
    format!("https://github.com/{}/issues", crate::REPOSITORY)
}


pub(super) fn login_prompt(state: &AppState) -> Option<LoginPrompt> {
    if let Some(code) = &state.auth.login_code {
        Some(LoginPrompt::DeviceCode(code.clone()))
    } else if state.auth.login_uri.is_some() {
        Some(LoginPrompt::Browser)
    } else {
        None
    }
}


pub(super) fn text(value: std::borrow::Cow<'_, str>) -> SharedString {
    value.into_owned().into()
}

/// The BetterDrive app icon mark clipped analytically by GPUI's rounded-rect shader (zero alpha fringe).
/// Uses a dedicated 40×40 optically downsampled asset at titlebar sizes (`<= 24px`) so 1× Windows DPI
/// displays stay crisp instead of mipmap-less 13× downsampling.
pub(super) fn logo(side: f32) -> impl IntoElement {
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
pub(super) fn wordmark(height: f32, palette: Tokens) -> impl IntoElement {
    let asset = if palette.dark {
        "bd/wordmark-dark.png"
    } else {
        "bd/wordmark-light.png"
    };
    img(asset).w(px(height * WORDMARK_ASPECT)).h(px(height)).flex_none()
}

/// Crisp native-text titlebar wordmark ("Better" Semibold + "Drive" Regular),
/// shaped directly by DirectWrite / CoreText so hairlines never alias on 1× Windows DPI.
pub(super) fn titlebar_wordmark(palette: Tokens) -> impl IntoElement {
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
pub(super) fn service_icon(library: bool, side: f32) -> impl IntoElement {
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
pub(super) fn activity_item_icon(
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
pub(super) fn service_hero_badge(library: bool, side: f32, tokens: Tokens) -> impl IntoElement {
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
pub(super) fn animated_disclosure(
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
pub(super) fn typed_limit(value: &str) -> Option<u64> {
    let digits: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    digits.parse::<u64>().ok().filter(|&n| n > 0 && n <= 10_000_000)
}

/// What can be done with one item of OneDrive, from a row that names it.
#[derive(Clone)]
pub(super) struct ItemMenu {
    pub(super) state: Entity<AppState>,
    /// The item's path in OneDrive.
    pub(super) what: SharedString,
    /// False once the item is gone (deleted): only its path is left to copy.
    pub(super) exists: bool,
    /// True when the host exposes a local folder path for local file actions.
    pub(super) has_local: bool,
    pub(super) file_manager: &'static str,
    pub(super) frees_files: bool,
}

impl ItemMenu {
    pub(super) fn fill(&self, menu: PopupMenu) -> PopupMenu {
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
    pub(super) fn button(&self, id: SharedString) -> impl IntoElement {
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


pub(super) fn paint_series(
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

