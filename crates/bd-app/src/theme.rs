//! BetterDrive visual foundation: bundled IBM Plex typography, Horizon Dusk
//! light/dark color tokens (Indigo, Orchid Rose, Warm Apricot on calm twilight
//! neutrals), and synchronized `gpui-component` theme overrides.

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
/// Mirrors the exact Horizon Dusk Light/Dark palette written into `gpui-component`'s
/// global [`Theme`] by [`apply_theme`], guaranteeing consistent contrast, hover fills,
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
    /// Off-state toggle switch track color (shared with `theme.switch`).
    pub switch_off: Hsla,
    /// Primary text ink.
    pub fg: Hsla,
    /// Secondary text ink (WCAG AA >= 5:1 on both canvas and surface).
    pub muted: Hsla,
    /// Neutral icon ink.
    pub icon: Hsla,
    /// Horizon Dusk primary Indigo accent.
    pub primary: Hsla,
    /// Soft brand tint for active nav items and active filter toggles.
    pub primary_soft: Hsla,
    /// Brand hairline for active filter toggles.
    pub primary_border: Hsla,
    /// High-contrast brand text on tinted surfaces.
    pub active_text: Hsla,
    /// Keyboard focus ring color.
    pub ring: Hsla,
    /// Horizon Dusk secondary Orchid Rose accent (local storage bar, CPU sparkline).
    pub orchid: Hsla,
    /// Horizon Dusk tertiary Warm Apricot accent (network sparkline).
    pub apricot: Hsla,
    /// Semantic status accent colors (icons, dots, and 14% tint bases).
    pub success: Hsla,
    pub warning: Hsla,
    pub danger: Hsla,
    /// High-contrast semantic text inks for pills, tags, and tinted surfaces (WCAG AA >= 4.5:1).
    pub success_text: Hsla,
    pub warning_text: Hsla,
    pub danger_text: Hsla,
    /// Solid badge fill and foreground ink pairs (WCAG AA >= 4.5:1).
    pub badge_warning: Hsla,
    pub on_warning: Hsla,
    pub badge_danger: Hsla,
    pub on_danger: Hsla,
}

impl Tokens {
    pub fn from_theme(theme: &Theme) -> Self {
        Self::for_mode(theme.is_dark())
    }

    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                canvas: rgb(0x0E0D16).into(),
                sidebar: rgb(0x13121E).into(),
                surface: rgb(0x191826).into(),
                surface_subtle: rgb(0x222033).into(),
                segment_track: rgb(0x141320).into(),
                row_hover: rgb(0x232136).into(),
                hover_subtle: rgb(0x2B2840).into(),
                active_subtle: rgb(0x35314E).into(),
                border: rgb(0x29263D).into(),
                border_strong: rgb(0x726D91).into(),
                border_subtle: rgb(0x211F33).into(),
                switch_off: rgb(0x726D91).into(),
                fg: rgb(0xF3F2FA).into(),
                muted: rgb(0x9E99B8).into(),
                icon: rgb(0x9892B3).into(),
                primary: rgb(0x817AFF).into(),
                primary_soft: Hsla::from(rgb(0x817AFF)).opacity(0.16),
                primary_border: Hsla::from(rgb(0x817AFF)).opacity(0.42),
                active_text: rgb(0xB8B4FF).into(),
                ring: rgb(0x817AFF).into(),
                orchid: rgb(0xF06BD2).into(),
                apricot: rgb(0xFB9A55).into(),
                success: rgb(0x4ADE80).into(),
                warning: rgb(0xFBBF24).into(),
                danger: rgb(0xF87171).into(),
                success_text: rgb(0x4ADE80).into(),
                warning_text: rgb(0xFBBF24).into(),
                danger_text: rgb(0xF87171).into(),
                badge_warning: rgb(0xFBBF24).into(),
                on_warning: rgb(0x0E0D16).into(),
                badge_danger: rgb(0xF87171).into(),
                on_danger: rgb(0x0E0D16).into(),
            }
        } else {
            Self {
                dark: false,
                canvas: rgb(0xF7F6FB).into(),
                sidebar: rgb(0xF0EFF7).into(),
                surface: rgb(0xFFFFFF).into(),
                surface_subtle: rgb(0xF4F2FA).into(),
                segment_track: rgb(0xEAE8F4).into(),
                row_hover: rgb(0xEFEDF8).into(),
                hover_subtle: rgb(0xE6E3F3).into(),
                active_subtle: rgb(0xDBD7EE).into(),
                border: rgb(0xE3E0EE).into(),
                border_strong: rgb(0x857F9E).into(),
                border_subtle: rgb(0xECE9F5).into(),
                switch_off: rgb(0x857F9E).into(),
                fg: rgb(0x141223).into(),
                muted: rgb(0x5E5A75).into(),
                icon: rgb(0x696482).into(),
                primary: rgb(0x564CE6).into(),
                primary_soft: Hsla::from(rgb(0x564CE6)).opacity(0.10),
                primary_border: Hsla::from(rgb(0x564CE6)).opacity(0.34),
                active_text: rgb(0x4338CA).into(),
                ring: rgb(0x6366F1).into(),
                orchid: rgb(0xD946B2).into(),
                apricot: rgb(0xC65910).into(),
                success: rgb(0x15803D).into(),
                warning: rgb(0xC2610C).into(),
                danger: rgb(0xDC2626).into(),
                success_text: rgb(0x116630).into(),
                warning_text: rgb(0x9A4A06).into(),
                danger_text: rgb(0xB91C1C).into(),
                badge_warning: rgb(0xB45309).into(),
                on_warning: gpui_kit::white(),
                badge_danger: rgb(0xDC2626).into(),
                on_danger: gpui_kit::white(),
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

/// Primary and danger button fill states applied to `gpui-component`'s [`Theme`].
#[derive(Clone, Copy)]
pub(crate) struct ButtonFills {
    pub primary: Hsla,
    pub primary_hover: Hsla,
    pub primary_active: Hsla,
    pub primary_foreground: Hsla,
    pub danger: Hsla,
    pub danger_hover: Hsla,
    pub danger_active: Hsla,
    pub danger_foreground: Hsla,
}

impl ButtonFills {
    pub(crate) fn for_mode(dark: bool) -> Self {
        Self {
            primary: if dark {
                rgb(0x635BFF).into()
            } else {
                rgb(0x564CE6).into()
            },
            primary_hover: if dark {
                rgb(0x5A51F5).into()
            } else {
                rgb(0x473DD4).into()
            },
            primary_active: if dark {
                rgb(0x5249EA).into()
            } else {
                rgb(0x3B31BD).into()
            },
            primary_foreground: gpui_kit::white(),
            danger: rgb(0xDC2626).into(),
            danger_hover: if dark {
                rgb(0xC81E1E).into()
            } else {
                rgb(0xB91C1C).into()
            },
            danger_active: if dark {
                rgb(0xB91C1C).into()
            } else {
                rgb(0x991B1B).into()
            },
            danger_foreground: gpui_kit::white(),
        }
    }
}

/// Applies BetterDrive's complete Horizon Dusk theme and IBM Plex typography
/// to `gpui-component`'s global [`Theme`].
pub fn apply_theme(cx: &mut App) {
    let effective_scale = crate::scale::current_effective_scale(cx);
    Theme::update(cx, |theme| {
        let dark = theme.is_dark();
        let t = Tokens::for_mode(dark);
        let btns = ButtonFills::for_mode(dark);

        theme.font_family = Tokens::sans_font();
        theme.mono_font_family = Tokens::mono_font();
        theme.font_size = px(crate::scale::rem_size_px(effective_scale));
        theme.mono_font_size = px(crate::scale::mono_size_px(effective_scale));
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
        theme.popover = if dark { rgb(0x1F1D30).into() } else { t.surface };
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

        // Ghost hover plate tuned for crisp visibility in both dark and light modes.
        theme.accent = if dark { rgb(0x454068).into() } else { t.hover_subtle };
        theme.accent_foreground = t.fg;

        // Default (secondary bordered) buttons.
        theme.button = if dark { rgb(0x211F33).into() } else { t.surface };
        theme.button_hover = if dark {
            rgb(0x2B2840).into()
        } else {
            rgb(0xF2F0FA).into()
        };
        theme.button_active = if dark {
            rgb(0x35314E).into()
        } else {
            rgb(0xE8E5F5).into()
        };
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

        // Primary CTA buttons & Horizon Indigo brand accent.
        theme.primary = t.primary;
        theme.primary_hover = if dark {
            rgb(0x9B95FF).into()
        } else {
            rgb(0x473DD4).into()
        };
        theme.primary_active = if dark {
            rgb(0x635BFF).into()
        } else {
            rgb(0x3B31BD).into()
        };
        theme.primary_foreground = gpui_kit::white();
        theme.button_primary = btns.primary;
        theme.button_primary_hover = btns.primary_hover;
        theme.button_primary_active = btns.primary_active;
        theme.button_primary_foreground = btns.primary_foreground;

        // Semantic statuses & danger buttons.
        theme.success = t.success;
        theme.warning = t.warning;
        theme.danger = t.danger;
        theme.button_danger = btns.danger;
        theme.button_danger_hover = btns.danger_hover;
        theme.button_danger_active = btns.danger_active;
        theme.button_danger_foreground = btns.danger_foreground;

        // Controls: switches, progress bars, scrollbars, and links.
        theme.switch = t.switch_off;
        theme.progress_bar = t.primary;
        theme.scrollbar_thumb = if dark {
            Hsla::from(rgb(0x6B668A)).opacity(0.55)
        } else {
            Hsla::from(rgb(0x9E99B8)).opacity(0.60)
        };
        theme.scrollbar_thumb_hover = if dark {
            Hsla::from(rgb(0x9E99B8)).opacity(0.85)
        } else {
            Hsla::from(rgb(0x6B668A)).opacity(0.85)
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
            assert_ne!(
                t.primary, t.orchid,
                "dark={dark}: primary and orchid accents must differ"
            );
            assert_ne!(
                t.orchid, t.apricot,
                "dark={dark}: orchid and apricot accents must differ"
            );
        }
    }

    #[test]
    fn focus_ring_stays_distinct_from_surfaces_in_both_modes() {
        for dark in [false, true] {
            let t = Tokens::for_mode(dark);
            assert_ne!(t.ring, t.surface, "dark={dark}: focus ring must stay visible on cards");
            assert_ne!(
                t.ring, t.row_hover,
                "dark={dark}: focus ring must stay visible on hovered rows"
            );
        }
    }

    #[test]
    fn bundled_font_names_are_non_generic() {
        assert_eq!(FONT_SANS, "IBM Plex Sans");
        assert_eq!(FONT_MONO, "IBM Plex Mono");
    }

    fn srgb_to_linear(channel: f32) -> f64 {
        let c = (channel as f64).clamp(0.0, 1.0);
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn composite_over(fg: gpui_kit::Rgba, bg: gpui_kit::Rgba) -> gpui_kit::Rgba {
        let a = fg.a.clamp(0.0, 1.0);
        gpui_kit::Rgba {
            r: fg.r * a + bg.r * (1.0 - a),
            g: fg.g * a + bg.g * (1.0 - a),
            b: fg.b * a + bg.b * (1.0 - a),
            a: 1.0,
        }
    }

    fn relative_luminance(c: gpui_kit::Rgba) -> f64 {
        0.2126 * srgb_to_linear(c.r) + 0.7152 * srgb_to_linear(c.g) + 0.0722 * srgb_to_linear(c.b)
    }

    fn contrast_ratio_rgb(fg: gpui_kit::Rgba, bg: gpui_kit::Rgba) -> f64 {
        let fg_flat = composite_over(fg, bg);
        let l1 = relative_luminance(fg_flat);
        let l2 = relative_luminance(bg);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn contrast_over(fg: Hsla, bg: Hsla) -> f64 {
        contrast_ratio_rgb(fg.to_rgb(), bg.to_rgb())
    }

    fn contrast_over_tint(fg: Hsla, tint: Hsla, base: Hsla) -> f64 {
        let effective_bg = composite_over(tint.to_rgb(), base.to_rgb());
        contrast_ratio_rgb(fg.to_rgb(), effective_bg)
    }

    fn assert_wcag_aa(ratio: f64, label: &str, dark: bool) {
        assert!(
            ratio >= 4.5,
            "dark={dark}: {label} contrast {ratio:.2}:1 is below WCAG 2.2 AA 4.5:1"
        );
    }

    #[test]
    fn non_text_control_and_sparkline_tokens_meet_wcag_aa_contrast() {
        const MIN_NON_TEXT_CONTRAST: f64 = 3.0;
        let thumb: Hsla = gpui_kit::white();

        for dark in [false, true] {
            let t = Tokens::for_mode(dark);
            let mode = if dark { "dark" } else { "light" };

            for (bg_name, bg) in [
                ("surface", t.surface),
                ("canvas", t.canvas),
                ("surface_subtle", t.surface_subtle),
            ] {
                let border_cr = contrast_over(t.border_strong, bg);
                assert!(
                    border_cr >= MIN_NON_TEXT_CONTRAST,
                    "{mode} border_strong on {bg_name} contrast {border_cr:.2}:1 < {MIN_NON_TEXT_CONTRAST:.1}:1"
                );

                let switch_cr = contrast_over(t.switch_off, bg);
                assert!(
                    switch_cr >= MIN_NON_TEXT_CONTRAST,
                    "{mode} switch_off on {bg_name} contrast {switch_cr:.2}:1 < {MIN_NON_TEXT_CONTRAST:.1}:1"
                );
            }

            let thumb_cr = contrast_over(thumb, t.switch_off);
            assert!(
                thumb_cr >= MIN_NON_TEXT_CONTRAST,
                "{mode} white switch thumb on switch_off contrast {thumb_cr:.2}:1 < {MIN_NON_TEXT_CONTRAST:.1}:1"
            );

            for (label, fg) in [("apricot 100%", t.apricot), ("apricot 90%", t.apricot.opacity(0.90))] {
                let sparkline_cr = contrast_over(fg, t.sidebar);
                assert!(
                    sparkline_cr >= MIN_NON_TEXT_CONTRAST,
                    "{mode} {label} on sidebar contrast {sparkline_cr:.2}:1 < {MIN_NON_TEXT_CONTRAST:.1}:1"
                );
            }
        }
    }

    #[test]
    fn semantic_pills_and_severity_tags_meet_wcag_aa() {
        for dark in [false, true] {
            let t = Tokens::for_mode(dark);
            let tones = [
                ("info", t.active_text, t.primary),
                ("success", t.success_text, t.success),
                ("warning", t.warning_text, t.warning),
                ("danger", t.danger_text, t.danger),
            ];
            for (name, ink, accent) in tones {
                let tint = accent.opacity(0.14);
                assert_wcag_aa(
                    contrast_over_tint(ink, tint, t.surface),
                    &format!("{name} on 14% tint over surface"),
                    dark,
                );
                assert_wcag_aa(
                    contrast_over_tint(ink, tint, t.row_hover),
                    &format!("{name} on 14% tint over row_hover"),
                    dark,
                );
            }
        }
    }

    #[test]
    fn count_badges_meet_wcag_aa() {
        for dark in [false, true] {
            let t = Tokens::for_mode(dark);
            let on_accent = if dark { t.canvas } else { gpui_kit::white() };
            assert_wcag_aa(contrast_over(on_accent, t.primary), "info count badge", dark);
            assert_wcag_aa(contrast_over(on_accent, t.success), "success count badge", dark);
            assert_wcag_aa(
                contrast_over(t.on_warning, t.badge_warning),
                "warning count badge",
                dark,
            );
            assert_wcag_aa(contrast_over(t.on_danger, t.badge_danger), "danger count badge", dark);
        }
    }

    #[test]
    fn primary_and_danger_button_states_meet_wcag_aa_and_stay_distinct() {
        for dark in [false, true] {
            let b = ButtonFills::for_mode(dark);
            assert_ne!(
                b.primary, b.primary_hover,
                "dark={dark}: primary hover must differ from resting fill"
            );
            assert_ne!(
                b.primary_hover, b.primary_active,
                "dark={dark}: primary hover must differ from active fill"
            );
            assert_ne!(
                b.primary, b.primary_active,
                "dark={dark}: primary active must differ from resting fill"
            );
            assert_ne!(
                b.danger, b.danger_hover,
                "dark={dark}: danger hover must differ from resting fill"
            );
            assert_ne!(
                b.danger_hover, b.danger_active,
                "dark={dark}: danger hover must differ from active fill"
            );
            assert_ne!(
                b.danger, b.danger_active,
                "dark={dark}: danger active must differ from resting fill"
            );

            assert_wcag_aa(contrast_over(b.primary_foreground, b.primary), "button_primary", dark);
            assert_wcag_aa(
                contrast_over(b.primary_foreground, b.primary_hover),
                "button_primary_hover",
                dark,
            );
            assert_wcag_aa(
                contrast_over(b.primary_foreground, b.primary_active),
                "button_primary_active",
                dark,
            );
            assert_wcag_aa(contrast_over(b.danger_foreground, b.danger), "button_danger", dark);
            assert_wcag_aa(
                contrast_over(b.danger_foreground, b.danger_hover),
                "button_danger_hover",
                dark,
            );
            assert_wcag_aa(
                contrast_over(b.danger_foreground, b.danger_active),
                "button_danger_active",
                dark,
            );
        }
    }

    #[test]
    fn sidebar_and_telemetry_chip_text_meet_wcag_aa() {
        for dark in [false, true] {
            let t = Tokens::for_mode(dark);
            assert_wcag_aa(contrast_over(t.fg, t.sidebar), "fg on sidebar", dark);
            assert_wcag_aa(contrast_over(t.muted, t.sidebar), "muted on sidebar", dark);
            assert_wcag_aa(contrast_over(t.muted, t.row_hover), "muted on row_hover", dark);
            assert_wcag_aa(contrast_over(t.fg, t.surface), "fg on surface", dark);
            assert_wcag_aa(contrast_over(t.muted, t.surface), "muted on surface", dark);
            assert_wcag_aa(contrast_over(t.muted, t.canvas), "muted on canvas", dark);

            for (name, accent) in [
                ("ram/primary", t.primary),
                ("cpu/orchid", t.orchid),
                ("cpu/warning", t.warning),
                ("net/apricot", t.apricot),
            ] {
                assert_wcag_aa(
                    contrast_over_tint(t.fg, accent.opacity(0.14), t.sidebar),
                    &format!("focused telemetry chip ({name}) on sidebar"),
                    dark,
                );
            }
        }
    }
}
