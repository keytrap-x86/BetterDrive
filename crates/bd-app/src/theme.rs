//! BetterDrive visual foundation: bundled IBM Plex typography, glacial-slate
//! light/dark color tokens, and synchronized `gpui-component` theme overrides.

use std::borrow::Cow;

use gpui_kit::component::Theme;
use gpui_kit::{px, rgb, App, Hsla, SharedString};

/// Primary interface typeface (bundled OFL TrueType).
pub const FONT_SANS: &str = "IBM Plex Sans";
/// Monospace companion typeface for timestamps, paths, codes, and live logs.
pub const FONT_MONO: &str = "IBM Plex Mono";

/// Registers the bundled IBM Plex Sans & Mono font faces with GPUI's text system.
/// Must be called once at startup before opening windows.
pub fn register_fonts(cx: &App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexSans-Bold.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/IBMPlexMono-Medium.ttf")),
    ];
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        eprintln!("BetterDrive: failed to register bundled fonts: {err}");
    }
}

/// Semantic visual tokens shared across every view and custom primitive.
///
/// Mirrors the exact Light/Dark palette written into `gpui-component`'s global
/// [`Theme`] by [`apply_theme`], guaranteeing consistent contrast, hover fills,
/// and elevation across native `gpui-component` widgets and custom layouts.
#[derive(Clone, Copy)]
pub struct Tokens {
    pub dark: bool,
    /// Window / page canvas.
    pub canvas: Hsla,
    /// Left navigation rail surface.
    pub sidebar: Hsla,
    /// Elevated card, popover, and active-segment surface.
    pub surface: Hsla,
    /// Recessed tile / input / code-box surface.
    pub surface_subtle: Hsla,
    /// Recessed track behind segmented controls.
    pub segment_track: Hsla,
    /// Hover background for list rows, sidebar items, and log entries.
    pub row_hover: Hsla,
    /// Hover background for ghost buttons, segmented options, and subtle chips.
    pub hover_subtle: Hsla,
    /// Pressed background for subtle interactive surfaces.
    pub active_subtle: Hsla,
    /// Standard 1 px hairline border for cards and sidebar separator.
    pub border: Hsla,
    /// Slightly stronger border for interactive controls (secondary buttons, toggles, inputs).
    pub border_strong: Hsla,
    /// Quiet inner divider and segmented-track border.
    pub border_subtle: Hsla,
    /// Primary text ink.
    pub fg: Hsla,
    /// Secondary text ink (WCAG AA >= 5:1 on both canvas and surface).
    pub muted: Hsla,
    /// Neutral icon ink.
    pub icon: Hsla,
    /// Brand cobalt-sky accent.
    pub primary: Hsla,
    /// Soft brand tint for active nav items and active filter toggles.
    pub primary_soft: Hsla,
    /// Brand hairline for active filter toggles.
    pub primary_border: Hsla,
    /// High-contrast brand text on tinted surfaces.
    pub active_text: Hsla,
    /// Keyboard focus ring color.
    pub ring: Hsla,
    /// Semantic status colors.
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
}

impl Tokens {
    pub fn from_theme(theme: &Theme) -> Self {
        Self::for_mode(theme.is_dark())
    }

    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                canvas: rgb(0x0E1117).into(),
                sidebar: rgb(0x12161F).into(),
                surface: rgb(0x171C26).into(),
                surface_subtle: rgb(0x1F2633).into(),
                segment_track: rgb(0x141923).into(),
                row_hover: rgb(0x212938).into(),
                hover_subtle: rgb(0x263042).into(),
                active_subtle: rgb(0x2F3B52).into(),
                border: rgb(0x262F40).into(),
                border_strong: rgb(0x344157).into(),
                border_subtle: rgb(0x202836).into(),
                fg: rgb(0xF1F5F9).into(),
                muted: rgb(0x94A3B8).into(),
                icon: rgb(0xA6B5C9).into(),
                primary: rgb(0x38BDF8).into(),
                primary_soft: Hsla::from(rgb(0x38BDF8)).opacity(0.16),
                primary_border: Hsla::from(rgb(0x38BDF8)).opacity(0.40),
                active_text: rgb(0x7DD3FC).into(),
                ring: rgb(0x38BDF8).into(),
                success: rgb(0x4ADE80).into(),
                warning: rgb(0xFBBF24).into(),
                danger: rgb(0xF87171).into(),
            }
        } else {
            Self {
                dark: false,
                canvas: rgb(0xF4F6F9).into(),
                sidebar: rgb(0xECEFF4).into(),
                surface: rgb(0xFFFFFF).into(),
                surface_subtle: rgb(0xEEF2F7).into(),
                segment_track: rgb(0xE4E9F1).into(),
                row_hover: rgb(0xEAF0F7).into(),
                hover_subtle: rgb(0xE2E8F0).into(),
                active_subtle: rgb(0xD5DFEC).into(),
                border: rgb(0xDCE3EC).into(),
                border_strong: rgb(0xCBD5E1).into(),
                border_subtle: rgb(0xE6ECF3).into(),
                fg: rgb(0x0F172A).into(),
                muted: rgb(0x526075).into(),
                icon: rgb(0x475569).into(),
                primary: rgb(0x0277B5).into(),
                primary_soft: Hsla::from(rgb(0x0277B5)).opacity(0.11),
                primary_border: Hsla::from(rgb(0x0277B5)).opacity(0.35),
                active_text: rgb(0x035E91).into(),
                ring: rgb(0x0284C7).into(),
                success: rgb(0x15803D).into(),
                warning: rgb(0xB45309).into(),
                danger: rgb(0xDC2626).into(),
            }
        }
    }

    pub fn sans_font() -> SharedString {
        SharedString::from(FONT_SANS)
    }

    pub fn mono_font() -> SharedString {
        SharedString::from(FONT_MONO)
    }
}

/// Applies BetterDrive's complete glacial-slate theme and IBM Plex typography
/// to `gpui-component`'s global [`Theme`].
pub fn apply_theme(cx: &mut App) {
    Theme::update(cx, |theme| {
        let dark = theme.is_dark();
        let t = Tokens::for_mode(dark);

        theme.font_family = Tokens::sans_font();
        theme.mono_font_family = Tokens::mono_font();
        // Compact 4 px base radius keeps context-menu item hover pills crisp
        // (PopupMenu derives item hover rounding directly from `theme.radius`).
        theme.radius = px(4.);
        theme.radius_lg = px(12.);

        // Core surfaces & borders.
        theme.background = t.surface;
        theme.foreground = t.fg;
        theme.muted = t.canvas;
        theme.muted_foreground = t.muted;
        theme.border = t.border;
        theme.input = t.border_strong;
        theme.ring = t.ring;

        // Popovers, dropdown menus, tooltips, lists, and sidebar.
        theme.popover = if dark { rgb(0x1C222E).into() } else { t.surface };
        theme.popover_foreground = t.fg;
        theme.colors.list = t.surface;
        theme.list_hover = t.row_hover;
        theme.list_active = t.primary_soft;
        theme.list_active_border = t.primary;
        theme.sidebar = t.sidebar;
        theme.sidebar_foreground = t.fg;
        theme.sidebar_border = t.border;
        theme.sidebar_accent = t.hover_subtle;
        theme.sidebar_accent_foreground = t.fg;
        theme.title_bar = t.canvas;
        theme.title_bar_border = t.border;

        // `ButtonVariant::Ghost` paints `theme.accent` on hover (and multiplies by
        // 0.5 opacity in dark mode inside `gpui-component`). Setting a higher-lift
        // cool slate in dark mode and `#E2E8F0` in light mode guarantees a crisp,
        // clearly visible hover plate on both canvas and elevated cards.
        theme.accent = if dark { rgb(0x465672).into() } else { t.hover_subtle };
        theme.accent_foreground = t.fg;

        // Default (secondary bordered) buttons.
        theme.button = if dark { rgb(0x1E2533).into() } else { t.surface };
        theme.button_hover = if dark { rgb(0x283245).into() } else { rgb(0xEDF2F7).into() };
        theme.button_active = if dark { rgb(0x323F56).into() } else { rgb(0xE2E8F0).into() };
        theme.button_foreground = t.fg;

        // Secondary filled buttons.
        theme.secondary = t.surface_subtle;
        theme.secondary_hover = t.hover_subtle;
        theme.secondary_active = t.active_subtle;
        theme.secondary_foreground = t.fg;
        theme.button_secondary = t.surface_subtle;
        theme.button_secondary_hover = t.hover_subtle;
        theme.button_secondary_active = t.active_subtle;
        theme.button_secondary_foreground = t.fg;

        // Primary CTA buttons & brand accent.
        theme.primary = t.primary;
        theme.primary_hover = if dark { rgb(0x7DD3FC).into() } else { rgb(0x0369A1).into() };
        theme.primary_active = if dark { rgb(0x0EA5E9).into() } else { rgb(0x075985).into() };
        theme.primary_foreground = gpui_kit::white();
        theme.button_primary = if dark { rgb(0x0284C7).into() } else { rgb(0x0277B5).into() };
        theme.button_primary_hover = if dark { rgb(0x0EA5E9).into() } else { rgb(0x0369A1).into() };
        theme.button_primary_active = if dark { rgb(0x0369A1).into() } else { rgb(0x075985).into() };
        theme.button_primary_foreground = gpui_kit::white();

        // Semantic statuses & danger buttons.
        theme.success = t.success;
        theme.warning = t.warning;
        theme.danger = t.danger;
        theme.button_danger = rgb(0xDC2626).into();
        theme.button_danger_hover = if dark { rgb(0xEF4444).into() } else { rgb(0xB91C1C).into() };
        theme.button_danger_active = if dark { rgb(0xB91C1C).into() } else { rgb(0x991B1B).into() };
        theme.button_danger_foreground = gpui_kit::white();

        // Controls: switches, progress bars, scrollbars, and links.
        theme.switch = if dark { rgb(0x344157).into() } else { rgb(0xCBD5E1).into() };
        theme.progress_bar = t.primary;
        theme.scrollbar_thumb = if dark {
            Hsla::from(rgb(0x64748B)).opacity(0.55)
        } else {
            Hsla::from(rgb(0x94A3B8)).opacity(0.60)
        };
        theme.scrollbar_thumb_hover = if dark {
            Hsla::from(rgb(0x94A3B8)).opacity(0.85)
        } else {
            Hsla::from(rgb(0x64748B)).opacity(0.85)
        };
        theme.link = t.primary;
        theme.link_hover = theme.primary_hover;
        theme.link_active = theme.primary_active;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_and_surface_tokens_stay_distinct_in_both_modes() {
        for dark in [false, true] {
            let t = Tokens::for_mode(dark);
            assert_ne!(t.canvas, t.surface, "dark={dark}: cards must separate from canvas");
            assert_ne!(t.canvas, t.sidebar, "dark={dark}: sidebar must separate from canvas");
            assert_ne!(
                t.canvas, t.hover_subtle,
                "dark={dark}: ghost hover must stay visible on canvas"
            );
            assert_ne!(
                t.surface, t.hover_subtle,
                "dark={dark}: ghost hover must stay visible on cards"
            );
            assert_ne!(
                t.surface, t.row_hover,
                "dark={dark}: row hover must stay visible on cards"
            );
            assert_ne!(
                t.hover_subtle, t.active_subtle,
                "dark={dark}: active press state must differ from hover"
            );
        }
    }

    #[test]
    fn bundled_font_names_are_non_generic() {
        assert_eq!(FONT_SANS, "IBM Plex Sans");
        assert_eq!(FONT_MONO, "IBM Plex Mono");
    }
}
