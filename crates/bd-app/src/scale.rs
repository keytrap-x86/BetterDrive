//! OS text-scaling detection, zoom clamping, and rem-scaled layout geometry.
//!
//! Mirrors [`gpui_kit::base::apply_system_reduce_motion`] by reading the OS text
//! scaling preference on window creation, appearance change, and window activation,
//! combining it with the user's persisted [`UiZoom`] choice, and applying the
//! effective rem size (`16.0 * clamped_scale`) to the GPUI window.

use gpui_kit::component::Theme;
use gpui_kit::{px, App, Global, Window};

use crate::settings::UiZoom;
use crate::ui::MIN_POINTER_TARGET_PX;

/// Default root em size in logical pixels at 100% scale.
pub const BASE_REM_PX: f32 = 16.0;
/// Default monospace font size in logical pixels at 100% scale (matches `gpui-component` default).
pub const BASE_MONO_PX: f32 = 13.0;
/// Minimum allowed effective UI scale factor (85%).
pub const MIN_SCALE: f32 = 0.85;
/// Maximum allowed effective UI scale factor (200%).
pub const MAX_SCALE: f32 = 2.0;
/// Minimum allowed explicit zoom percentage.
pub const MIN_ZOOM_PERCENT: u16 = 85;
/// Maximum allowed explicit zoom percentage.
pub const MAX_ZOOM_PERCENT: u16 = 200;
/// Discrete zoom steps offered by keyboard shortcuts and the Settings stepper.
pub const ZOOM_STEPS: &[u16] = &[85, 90, 100, 110, 125, 150, 175, 200];

/// Clamps an arbitrary scale factor into `0.85..=2.0`, falling back to `1.0` for
/// non-finite or non-positive values.
pub fn clamp_scale(scale: f32) -> f32 {
    if !scale.is_finite() || scale <= 0.0 {
        return 1.0;
    }
    scale.clamp(MIN_SCALE, MAX_SCALE)
}

/// Clamps an explicit zoom percentage into `85..=200`.
pub const fn clamp_zoom_percent(percent: u16) -> u16 {
    if percent < MIN_ZOOM_PERCENT {
        MIN_ZOOM_PERCENT
    } else if percent > MAX_ZOOM_PERCENT {
        MAX_ZOOM_PERCENT
    } else {
        percent
    }
}

/// Converts a scale factor into the GPUI window root `rem_size` in logical pixels.
pub fn rem_size_px(scale: f32) -> f32 {
    BASE_REM_PX * clamp_scale(scale)
}

/// Converts a scale factor into `Theme::mono_font_size` in logical pixels.
pub fn mono_size_px(scale: f32) -> f32 {
    BASE_MONO_PX * clamp_scale(scale)
}

/// Recovers the clamped scale factor from the current window `rem_size`.
pub fn scale_from_rem(rem_px: f32) -> f32 {
    clamp_scale(rem_px / BASE_REM_PX)
}

/// Parses Windows' `HKCU\Software\Microsoft\Accessibility\TextScaleFactor` REG_DWORD
/// (stored as an integer percentage such as `100`, `125`, `150`, `225`).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_windows_text_scale_factor(dword: u32) -> Option<f32> {
    if dword == 0 {
        return None;
    }
    Some(clamp_scale(dword as f32 / 100.0))
}

/// Parses Linux `gsettings get org.gnome.desktop.interface text-scaling-factor`
/// or `GDK_DPI_SCALE` text output into a clamped scale factor.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn parse_linux_text_scale_output(output: &str) -> Option<f32> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed: f32 = trimmed.parse().ok()?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return None;
    }
    Some(clamp_scale(parsed))
}

/// Reads the operating system's current text scale factor, falling back safely to `1.0`.
pub fn system_text_scale() -> f32 {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok(key) = hkcu.open_subkey("Software\\Microsoft\\Accessibility") {
            if let Ok(dword) = key.get_value::<u32, _>("TextScaleFactor") {
                if let Some(scale) = parse_windows_text_scale_factor(dword) {
                    return scale;
                }
            }
        }
        1.0
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(output) = std::process::Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "text-scaling-factor"])
            .output()
        {
            if output.status.success() {
                if let Ok(text) = std::str::from_utf8(&output.stdout) {
                    if let Some(scale) = parse_linux_text_scale_output(text) {
                        return scale;
                    }
                }
            }
        }
        if let Ok(env_val) = std::env::var("GDK_DPI_SCALE") {
            if let Some(scale) = parse_linux_text_scale_output(&env_val) {
                return scale;
            }
        }
        1.0
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        1.0
    }
}

/// Cached OS & effective text scaling state stored on GPUI [`App`].
#[derive(Clone, Copy, Debug)]
struct TextScaleState {
    system: f32,
    effective: f32,
    initialized: bool,
}

impl Default for TextScaleState {
    fn default() -> Self {
        Self {
            system: 1.0,
            effective: 1.0,
            initialized: false,
        }
    }
}

impl Global for TextScaleState {}

fn is_test_scheduler(cx: &App) -> bool {
    cx.background_executor()
        .scheduler_executor()
        .scheduler()
        .as_test()
        .is_some()
}

/// Returns the last read OS text scale factor (defaulting to `1.0`).
pub fn cached_system_scale(cx: &App) -> f32 {
    cx.try_global::<TextScaleState>().map_or(1.0, |s| s.system)
}

/// Returns the active clamped effective UI text scale (defaulting to `1.0`).
pub fn current_effective_scale(cx: &App) -> f32 {
    cx.try_global::<TextScaleState>().map_or(1.0, |s| s.effective)
}

/// Re-reads the OS text scale factor and applies the resulting effective rem size to `window`.
pub fn refresh_system_text_scale(zoom: UiZoom, window: Option<&mut Window>, cx: &mut App) {
    let sys = if is_test_scheduler(cx) {
        cached_system_scale(cx)
    } else {
        system_text_scale()
    };
    let effective = zoom.resolve(sys);
    let state = cx.default_global::<TextScaleState>();
    state.system = sys;
    state.effective = effective;
    state.initialized = true;
    apply_effective_rem_size(effective, window, cx);
}

/// Applies `zoom` using the cached OS text scale (probing the OS once if not yet read).
pub fn apply_text_scale(zoom: UiZoom, window: Option<&mut Window>, cx: &mut App) {
    let initialized = cx.try_global::<TextScaleState>().is_some_and(|s| s.initialized);
    if !initialized {
        refresh_system_text_scale(zoom, window, cx);
        return;
    }
    let sys = cached_system_scale(cx);
    apply_effective_rem_size(zoom.resolve(sys), window, cx);
}

fn apply_effective_rem_size(effective_scale: f32, window: Option<&mut Window>, cx: &mut App) {
    let effective = clamp_scale(effective_scale);
    cx.default_global::<TextScaleState>().effective = effective;

    let target = rem_size_px(effective);
    let mono = mono_size_px(effective);
    // `gpui-component`'s `Root::render` resets `window.set_rem_size(cx.theme().font_size)`
    // on every frame, so `Theme::font_size` must stay synchronized with the target zoom.
    if cx.has_global::<Theme>() {
        Theme::update(cx, |theme| {
            let cur: f32 = theme.font_size.into();
            let cur_mono: f32 = theme.mono_font_size.into();
            if (cur - target).abs() > 0.01 || (cur_mono - mono).abs() > 0.01 {
                theme.font_size = px(target);
                theme.mono_font_size = px(mono);
            }
        });
    }
    if let Some(window) = window {
        let current: f32 = window.rem_size().into();
        if (current - target).abs() > 0.01 {
            window.set_rem_size(px(target));
            window.refresh();
        }
    } else {
        cx.refresh_windows();
    }
}

// ---- Rem-scaled geometry helpers -------------------------------------------

/// Activity feed virtualized row heights `(one_line_h, two_line_h)` scaled from `rem_px`.
pub fn activity_row_heights(rem_px: f32) -> (f32, f32) {
    let s = scale_from_rem(rem_px);
    let one_line = (38.0 * s).ceil().max(MIN_POINTER_TARGET_PX);
    let two_line = (56.0 * s).ceil().max(MIN_POINTER_TARGET_PX);
    (one_line, two_line)
}

/// Activity feed timestamp column width scaled from `rem_px`.
pub fn activity_time_col_width(has_older_dates: bool, rem_px: f32) -> f32 {
    let s = scale_from_rem(rem_px);
    let base = if has_older_dates { 84.0 } else { 42.0 };
    (base * s).ceil()
}

/// Live logs virtualized two-line row height scaled from `rem_px`.
pub fn log_row_height(rem_px: f32) -> f32 {
    let s = scale_from_rem(rem_px);
    (56.0 * s).ceil().max(MIN_POINTER_TARGET_PX)
}

/// Top-folder picker virtualized `(row_h, max_viewport_h)` scaled from `rem_px`.
pub fn folder_picker_heights(rem_px: f32) -> (f32, f32) {
    let s = scale_from_rem(rem_px);
    let row_h = (34.0 * s).ceil().max(MIN_POINTER_TARGET_PX);
    let max_viewport_h = (252.0 * s).ceil().min(420.0);
    (row_h, max_viewport_h)
}

/// Sidebar account-switcher `(base_row_h, progress_extra_h, row_gap)` scaled from `rem_px`.
pub fn sidebar_account_heights(rem_px: f32) -> (f32, f32, f32) {
    let s = scale_from_rem(rem_px);
    let base_row_h = (46.0 * s).ceil().max(MIN_POINTER_TARGET_PX);
    let progress_extra_h = (36.0 * s).ceil();
    let row_gap = (4.0 * s).round();
    (base_row_h, progress_extra_h, row_gap)
}

/// Sidebar navigation pill `(nav_row_h, nav_gap)` scaled from `rem_px`.
pub fn sidebar_nav_heights(rem_px: f32) -> (f32, f32) {
    let s = scale_from_rem(rem_px);
    let nav_row_h = (36.0 * s).ceil().max(MIN_POINTER_TARGET_PX);
    let nav_gap = (2.0 * s).round();
    (nav_row_h, nav_gap)
}

/// Segmented control `(seg_w, seg_h)` scaled from `rem_px`.
pub fn segmented_geometry(max_chars: usize, rem_px: f32) -> (f32, f32) {
    let s = scale_from_rem(rem_px);
    let base_w = ((max_chars as f32) * 7.6 + 24.0).clamp(64.0, 118.0);
    let seg_w = (base_w * s).ceil();
    let seg_h = (28.0 * s).ceil().max(MIN_POINTER_TARGET_PX);
    (seg_w, seg_h)
}

/// Responsive layout breakpoints and bounded sidebar width so content never
/// collapses at the 680px minimum window width even at 200% zoom.
pub fn layout_metrics(viewport_w: f32, rem_px: f32) -> (bool, bool, f32) {
    let s = scale_from_rem(rem_px);
    let compact = viewport_w < (crate::view::Layout::COMPACT_THRESHOLD_PX * s.min(1.25));
    let wide_hero = viewport_w >= (crate::view::Layout::WIDE_HERO_THRESHOLD_PX * s.min(1.5));
    let base_sidebar = if compact {
        crate::view::Layout::SIDEBAR_COMPACT_W
    } else {
        crate::view::Layout::SIDEBAR_DEFAULT_W
    };
    let desired_sidebar = (base_sidebar * s.min(1.25)).round();
    let max_sidebar = (viewport_w - 420.0).clamp(180.0, 280.0);
    let sidebar_w = desired_sidebar.min(max_sidebar);
    (compact, wide_hero, sidebar_w)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_scale_enforces_bounds_and_handles_invalid_values() {
        assert_eq!(clamp_scale(0.5), MIN_SCALE);
        assert_eq!(clamp_scale(0.85), 0.85);
        assert_eq!(clamp_scale(1.0), 1.0);
        assert_eq!(clamp_scale(1.5), 1.5);
        assert_eq!(clamp_scale(2.0), MAX_SCALE);
        assert_eq!(clamp_scale(3.25), MAX_SCALE);
        assert_eq!(clamp_scale(0.0), 1.0);
        assert_eq!(clamp_scale(-1.5), 1.0);
        assert_eq!(clamp_scale(f32::NAN), 1.0);
        assert_eq!(clamp_scale(f32::INFINITY), 1.0);
        assert_eq!(clamp_scale(f32::NEG_INFINITY), 1.0);
    }

    #[test]
    fn rem_size_px_matches_expected_zoom_levels() {
        assert_eq!(rem_size_px(0.85), 13.6);
        assert_eq!(rem_size_px(1.0), 16.0);
        assert_eq!(rem_size_px(1.25), 20.0);
        assert_eq!(rem_size_px(1.5), 24.0);
        assert_eq!(rem_size_px(2.0), 32.0);
        assert_eq!(rem_size_px(4.0), 32.0);

        assert_eq!(mono_size_px(0.5), 13.0 * MIN_SCALE);
        assert_eq!(mono_size_px(1.0), 13.0);
        assert_eq!(mono_size_px(1.5), 19.5);
        assert_eq!(mono_size_px(4.0), 26.0);
    }

    #[test]
    fn windows_and_linux_os_parsers_handle_valid_and_invalid_inputs() {
        assert_eq!(parse_windows_text_scale_factor(0), None);
        assert_eq!(parse_windows_text_scale_factor(100), Some(1.0));
        assert_eq!(parse_windows_text_scale_factor(150), Some(1.5));
        assert_eq!(parse_windows_text_scale_factor(225), Some(2.0));
        assert_eq!(parse_windows_text_scale_factor(50), Some(0.85));

        assert_eq!(parse_linux_text_scale_output(""), None);
        assert_eq!(parse_linux_text_scale_output("not-a-number"), None);
        assert_eq!(parse_linux_text_scale_output("0.0\n"), None);
        assert_eq!(parse_linux_text_scale_output("-1.25"), None);
        assert_eq!(parse_linux_text_scale_output("1.25\n"), Some(1.25));
        assert_eq!(parse_linux_text_scale_output("  1.5  "), Some(1.5));
        assert_eq!(parse_linux_text_scale_output("2.75"), Some(2.0));
        assert_eq!(parse_linux_text_scale_output("0.5"), Some(0.85));
    }

    #[test]
    fn scaled_row_heights_expand_proportionally_across_zoom_levels() {
        let scales = [1.0_f32, 1.25, 1.5, 2.0];
        let mut prev_act = (0.0_f32, 0.0_f32);
        let mut prev_log = 0.0_f32;
        let mut prev_folder = 0.0_f32;
        let mut prev_sidebar = (0.0_f32, 0.0_f32);
        let mut prev_nav = 0.0_f32;
        let mut prev_seg = (0.0_f32, 0.0_f32);

        for scale in scales {
            let rem = rem_size_px(scale);
            let act = activity_row_heights(rem);
            let log_h = log_row_height(rem);
            let (folder_h, folder_max_vp) = folder_picker_heights(rem);
            let (sb_base, sb_extra, _) = sidebar_account_heights(rem);
            let (nav_h, _) = sidebar_nav_heights(rem);
            let seg = segmented_geometry(8, rem);

            // Strictly increasing with zoom.
            assert!(act.0 > prev_act.0 && act.1 > prev_act.1, "scale={scale}");
            assert!(log_h > prev_log, "scale={scale}");
            assert!(folder_h > prev_folder, "scale={scale}");
            assert!(sb_base > prev_sidebar.0 && sb_extra > prev_sidebar.1, "scale={scale}");
            assert!(nav_h > prev_nav, "scale={scale}");
            assert!(seg.0 > prev_seg.0 && seg.1 > prev_seg.1, "scale={scale}");

            // Enough vertical budget for scaled text (two-line rows >= 2.25*rem + padding).
            let two_line_min = rem * 3.0;
            assert!(
                act.1 >= two_line_min,
                "activity two-line {act:?} < {two_line_min} at {scale}x"
            );
            assert!(log_h >= two_line_min, "log row {log_h} < {two_line_min} at {scale}x");
            assert!(
                folder_h >= rem * 2.0,
                "folder row {folder_h} < {} at {scale}x",
                rem * 2.0
            );
            assert!(folder_max_vp >= folder_h * 4.0, "folder viewport too small at {scale}x");
            assert!(
                sb_base >= rem * 2.5,
                "sidebar account row {sb_base} too small at {scale}x"
            );
            assert!(nav_h >= rem * 2.0, "sidebar nav row {nav_h} too small at {scale}x");

            // All interactive rows respect WCAG 2.2 SC 2.5.8 >= 24px.
            assert!(act.0 >= MIN_POINTER_TARGET_PX);
            assert!(log_h >= MIN_POINTER_TARGET_PX);
            assert!(folder_h >= MIN_POINTER_TARGET_PX);
            assert!(sb_base >= MIN_POINTER_TARGET_PX);
            assert!(nav_h >= MIN_POINTER_TARGET_PX);
            assert!(seg.1 >= MIN_POINTER_TARGET_PX);

            prev_act = act;
            prev_log = log_h;
            prev_folder = folder_h;
            prev_sidebar = (sb_base, sb_extra);
            prev_nav = nav_h;
            prev_seg = seg;
        }

        // Even at 85% zoom, interactive targets never dip below MIN_POINTER_TARGET_PX.
        let rem_85 = rem_size_px(0.85);
        assert!(activity_row_heights(rem_85).0 >= MIN_POINTER_TARGET_PX);
        assert!(folder_picker_heights(rem_85).0 >= MIN_POINTER_TARGET_PX);
        assert!(sidebar_nav_heights(rem_85).0 >= MIN_POINTER_TARGET_PX);
        assert!(segmented_geometry(6, rem_85).1 >= MIN_POINTER_TARGET_PX);
    }

    #[test]
    fn sidebar_width_stays_bounded_at_minimum_window_width() {
        for scale in [0.85_f32, 1.0, 1.25, 1.5, 2.0] {
            let rem = rem_size_px(scale);
            let (compact, _, sidebar_w) = layout_metrics(680.0, rem);
            assert!(compact, "680px window must be compact at {scale}x");
            assert!(
                680.0 - sidebar_w >= 420.0,
                "content area collapsed at 680px width ({scale}x): sidebar_w={sidebar_w}"
            );
            assert!((180.0..=280.0).contains(&sidebar_w));
        }

        // At default 940px width and 100% scale, layout matches baseline expectations.
        let (compact, wide_hero, sidebar_w) = layout_metrics(940.0, rem_size_px(1.0));
        assert!(!compact);
        assert!(!wide_hero);
        assert_eq!(sidebar_w, 248.0);
    }
}
