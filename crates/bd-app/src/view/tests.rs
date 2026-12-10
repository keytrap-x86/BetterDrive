use std::path::PathBuf;
use std::sync::Arc;

use rust_i18n::t;

use crate::host::{DetectedDrive, DetectedDriveKind, StubHost};
use crate::i18n::SUPPORTED as SUPPORTED_LOCALES;
use crate::state::AppState;
use crate::ui;
use crate::{
    clamped_default_window_size, DEFAULT_WINDOW_HEIGHT, DEFAULT_WINDOW_WIDTH, MIN_WINDOW_HEIGHT, MIN_WINDOW_WIDTH,
};

use super::components::{localize_log_message, login_prompt, refusal_hint, typed_limit};
use super::setup::compute_takeover_eligible_drives;
use super::{Layout, LoginPrompt, SHORT_VIEWPORT_HEIGHT};

#[test]
fn refusal_hint_maps_known_codes_and_ignores_unknown() {
    for code in [
        "bad_name",
        "name_taken",
        "locked",
        "quota_exceeded",
        "access_denied",
        "changed",
        "read_only",
        "out_of_scope",
    ] {
        let hint = refusal_hint(code).expect("known code should have a hint");
        assert!(!hint.is_empty());
    }
    assert!(refusal_hint("unknown_error_code").is_none());
    assert!(refusal_hint("").is_none());
}

#[test]
fn localize_log_message_translates_structured_lines_for_french_and_cleans_english() {
    assert_eq!(
        localize_log_message("Refreshed folder: -3 added, 1 removed", false).as_ref(),
        "Refreshed folder: 3 added, 1 removed"
    );
    assert_eq!(localize_log_message("Plain log line", false).as_ref(), "Plain log line");
    assert_eq!(
        localize_log_message("Refreshed file list (42 items)", true).as_ref(),
        "Liste des fichiers actualisée (42 éléments)"
    );
    assert_eq!(
        localize_log_message("Refreshed folder: -2 added, 1 removed, 3 updated", true).as_ref(),
        "Dossier actualisé : 2 ajouté(s), 1 supprimé(s), 3 mis à jour"
    );
    assert_eq!(
        localize_log_message("Move/rename failed: locked", true).as_ref(),
        "Déplacement/renommage impossible : locked"
    );
    assert_eq!(
        localize_log_message("Unrecognized entry", true).as_ref(),
        "Unrecognized entry"
    );
}

#[test]
fn typed_limit_parses_blank_as_zero_and_rejects_invalid_text() {
    assert_eq!(typed_limit(""), None);
    assert_eq!(typed_limit("   "), None);
    assert_eq!(typed_limit("0"), None);
    assert_eq!(typed_limit("2048"), Some(2048));
    assert_eq!(typed_limit(" 5 12 "), Some(512));
    assert_eq!(typed_limit("10000001"), None);
    assert_eq!(typed_limit("-10"), None);
    assert_eq!(typed_limit("12.5"), None);
    assert_eq!(typed_limit("abc"), None);
}

#[test]
fn login_prompt_prefers_device_code_then_browser_then_none() {
    let mut state = AppState::demo(
        Arc::new(StubHost {
            data_dir: std::env::temp_dir(),
        }),
        false,
    );
    state.auth.login_code = None;
    state.auth.login_uri = None;
    assert_eq!(login_prompt(&state), None);

    state.auth.login_uri = Some("https://microsoft.com/devicelogin".into());
    assert_eq!(login_prompt(&state), Some(LoginPrompt::Browser));

    state.auth.login_code = Some("ABCD-1234".into());
    assert_eq!(login_prompt(&state), Some(LoginPrompt::DeviceCode("ABCD-1234".into())));
}

#[test]
fn layout_detects_short_viewports_alongside_width_breakpoints() {
    let compact_short = Layout::from_size(680.0, 480.0);
    assert!(compact_short.compact);
    assert!(!compact_short.wide_hero);
    assert!(compact_short.short);
    assert_eq!(compact_short.sidebar_w, 212.0);

    let wide_short = Layout::from_size(1280.0, SHORT_VIEWPORT_HEIGHT - 1.0);
    assert!(!wide_short.compact);
    assert!(wide_short.wide_hero);
    assert!(wide_short.short);
    assert_eq!(wide_short.sidebar_w, 248.0);

    let threshold = Layout::from_size(940.0, SHORT_VIEWPORT_HEIGHT);
    assert!(!threshold.compact);
    assert!(!threshold.wide_hero);
    assert!(!threshold.short);
    assert_eq!(threshold.sidebar_w, 248.0);

    let ultrawide_tall = Layout::from_size(2560.0, 1440.0);
    assert!(!ultrawide_tall.compact);
    assert!(ultrawide_tall.wide_hero);
    assert!(!ultrawide_tall.short);
    assert_eq!(ultrawide_tall.sidebar_w, 248.0);
}

#[test]
fn layout_from_width_respects_breakpoints_and_metrics() {
    let cases = [
        (
            680.0,
            true,
            false,
            Layout::SIDEBAR_COMPACT_W,
            Layout::CONTENT_PAD_COMPACT_PX,
        ),
        (
            859.0,
            true,
            false,
            Layout::SIDEBAR_COMPACT_W,
            Layout::CONTENT_PAD_COMPACT_PX,
        ),
        (
            860.0,
            false,
            false,
            Layout::SIDEBAR_DEFAULT_W,
            Layout::CONTENT_PAD_DEFAULT_PX,
        ),
        (
            940.0,
            false,
            false,
            Layout::SIDEBAR_DEFAULT_W,
            Layout::CONTENT_PAD_DEFAULT_PX,
        ),
        (
            979.0,
            false,
            false,
            Layout::SIDEBAR_DEFAULT_W,
            Layout::CONTENT_PAD_DEFAULT_PX,
        ),
        (
            980.0,
            false,
            true,
            Layout::SIDEBAR_DEFAULT_W,
            Layout::CONTENT_PAD_DEFAULT_PX,
        ),
        (
            1280.0,
            false,
            true,
            Layout::SIDEBAR_DEFAULT_W,
            Layout::CONTENT_PAD_DEFAULT_PX,
        ),
        (
            2560.0,
            false,
            true,
            Layout::SIDEBAR_DEFAULT_W,
            Layout::CONTENT_PAD_DEFAULT_PX,
        ),
    ];

    for (width, compact, wide_hero, sidebar_w, content_px) in cases {
        let layout = Layout::from_width(width);
        assert_eq!(layout.compact, compact, "compact mismatch at width={width}");
        assert_eq!(layout.wide_hero, wide_hero, "wide_hero mismatch at width={width}");
        assert_eq!(layout.sidebar_w, sidebar_w, "sidebar_w mismatch at width={width}");
        assert_eq!(layout.content_px, content_px, "content_px mismatch at width={width}");
    }
}

#[test]
fn minimum_window_fits_sidebar_padding_and_settings_rows() {
    assert_eq!(DEFAULT_WINDOW_WIDTH, 940.0);
    assert_eq!(DEFAULT_WINDOW_HEIGHT, 660.0);
    assert_eq!(MIN_WINDOW_WIDTH, 680.0);
    assert_eq!(MIN_WINDOW_HEIGHT, 480.0);

    let min_layout = Layout::from_width(MIN_WINDOW_WIDTH);
    assert!(min_layout.compact);
    assert!(!min_layout.wide_hero);

    let settings_row_min_w = 210.0;
    let total_required = min_layout.sidebar_w + 2.0 * min_layout.content_px + settings_row_min_w;
    assert!(
        total_required <= MIN_WINDOW_WIDTH,
        "sidebar ({}) + 2*padding ({}) + row min_w ({}) = {} exceeds min window width {}",
        min_layout.sidebar_w,
        2.0 * min_layout.content_px,
        settings_row_min_w,
        total_required,
        MIN_WINDOW_WIDTH,
    );
    assert!(min_layout.content_inner_width(MIN_WINDOW_WIDTH) >= settings_row_min_w);
}

#[test]
fn clamped_default_window_size_handles_large_medium_and_small_displays() {
    assert_eq!(
        clamped_default_window_size(1920.0, 1080.0),
        (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
    );
    assert_eq!(
        clamped_default_window_size(DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT),
        (DEFAULT_WINDOW_WIDTH, DEFAULT_WINDOW_HEIGHT)
    );
    assert_eq!(clamped_default_window_size(800.0, 600.0), (800.0, 600.0));
    assert_eq!(
        clamped_default_window_size(1024.0, 600.0),
        (DEFAULT_WINDOW_WIDTH, 600.0)
    );
    assert_eq!(
        clamped_default_window_size(640.0, 400.0),
        (MIN_WINDOW_WIDTH, MIN_WINDOW_HEIGHT)
    );
}

#[test]
fn segmented_width_clamps_short_and_long_labels() {
    assert_eq!(ui::segmented_width(&[]), ui::SEGMENTED_MIN_WIDTH_PX);
    assert_eq!(ui::segmented_width(&["All", "Ok"]), ui::SEGMENTED_MIN_WIDTH_PX);
    assert_eq!(
        ui::segmented_width(&["This label is far too long for a segmented pill"]),
        ui::SEGMENTED_MAX_WIDTH_PX
    );
}

#[test]
fn segmented_locale_width_budgets_fit_for_english_and_french() {
    let min_layout = Layout::from_width(MIN_WINDOW_WIDTH);
    let compact_inner_w = min_layout.content_inner_width(MIN_WINDOW_WIDTH);

    for locale in SUPPORTED_LOCALES {
        let groups: [(&str, Vec<String>); 5] = [
            (
                "activity-tab-switch",
                vec![
                    t!("activity.tab_feed", locale = locale).into_owned(),
                    t!("activity.tab_logs", locale = locale).into_owned(),
                ],
            ),
            (
                "activity-filter",
                vec![
                    t!("activity.filter_all", locale = locale).into_owned(),
                    t!("activity.filter_errors", locale = locale).into_owned(),
                ],
            ),
            (
                "logs-filter",
                vec![
                    t!("logs.filter_all", locale = locale).into_owned(),
                    t!("logs.filter_warnings", locale = locale).into_owned(),
                    t!("logs.filter_errors", locale = locale).into_owned(),
                ],
            ),
            (
                "appearance",
                vec![
                    t!("theme.system", locale = locale).into_owned(),
                    t!("theme.light", locale = locale).into_owned(),
                    t!("theme.dark", locale = locale).into_owned(),
                ],
            ),
            (
                "language",
                vec![
                    t!("language.auto", locale = locale).into_owned(),
                    "English".to_owned(),
                    "Français".to_owned(),
                ],
            ),
        ];

        for (control_id, labels) in groups {
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let max_chars = refs.iter().map(|s| s.chars().count()).max().unwrap_or(0);
            let unclamped_w = (max_chars as f32) * 7.6 + 24.0;
            assert!(
                unclamped_w <= ui::SEGMENTED_MAX_WIDTH_PX,
                "locale={locale} control={control_id} labels={refs:?} exceeds {}px segment budget ({unclamped_w}px)",
                ui::SEGMENTED_MAX_WIDTH_PX,
            );

            let seg_w = ui::segmented_width(&refs);
            assert!(
                (ui::SEGMENTED_MIN_WIDTH_PX..=ui::SEGMENTED_MAX_WIDTH_PX).contains(&seg_w),
                "locale={locale} control={control_id} seg_w={seg_w} outside {}..={}",
                ui::SEGMENTED_MIN_WIDTH_PX,
                ui::SEGMENTED_MAX_WIDTH_PX,
            );

            let total_w = ui::segmented_total_width(&refs);
            assert!(
                total_w <= compact_inner_w,
                "locale={locale} control={control_id} total_w={total_w}px overflows compact inner width {compact_inner_w}px",
            );
        }
    }
}

#[test]
fn design_md_layout_tokens_match_rust_constants() {
    let design_md = include_str!("../../../../DESIGN.md");

    let expected_snippets = [
        (
            "sidebar width",
            format!(
                "`{}px` default / `{}px` compact (`< {}px`)",
                Layout::SIDEBAR_DEFAULT_W as u32,
                Layout::SIDEBAR_COMPACT_W as u32,
                Layout::COMPACT_THRESHOLD_PX as u32,
            ),
        ),
        (
            "content column",
            format!(
                "`max_w({}px)`, `{}px` (`px_6`) default / `{}px` (`px_4`) compact",
                Layout::CONTENT_MAX_W as u32,
                Layout::CONTENT_PAD_DEFAULT_PX as u32,
                Layout::CONTENT_PAD_COMPACT_PX as u32,
            ),
        ),
        (
            "divider inset",
            format!("hairline inset `{}px`", ui::DIVIDER_INSET_PX as u32),
        ),
        (
            "status pill height",
            format!("`{}px`-tall", ui::STATUS_PILL_HEIGHT_PX as u32),
        ),
        (
            "segmented track radius & padding",
            format!(
                "`{}px` radius, `{}px` padding",
                ui::SEGMENTED_TRACK_RADIUS_PX as u32,
                ui::SEGMENTED_TRACK_PAD_PX as u32,
            ),
        ),
        (
            "segmented border radius summary",
            format!("`{}px` segmented tracks", ui::SEGMENTED_TRACK_RADIUS_PX as u32),
        ),
    ];

    for (token_name, expected) in expected_snippets {
        assert!(
            design_md.contains(&expected),
            "DESIGN.md drifted from Rust constant for {token_name}: expected to find {expected:?}"
        );
    }
}

#[test]
fn compute_takeover_eligible_drives_detects_non_primary_and_deduplicates() {
    let primary = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive - Personal".into(),
        email: Some("me@outlook.com".into()),
        folder: PathBuf::from("/tmp/OneDrive"),
        hydrated_bytes: 1_000,
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    let secondary_eligible = DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: "OneDrive - Contoso".into(),
        email: Some("alice@contoso.com".into()),
        folder: PathBuf::from("/tmp/OneDrive - Contoso"),
        hydrated_bytes: 2_500,
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    let secondary_ineligible = DetectedDrive {
        kind: Some(DetectedDriveKind::SharePointLibrary),
        label: "Contoso - Docs".into(),
        email: Some("alice@contoso.com".into()),
        folder: PathBuf::from("/tmp/Contoso/Docs"),
        hydrated_bytes: 500,
        can_take_over_in_place: false,
        ..DetectedDrive::default()
    };

    // Only a non-primary selected drive qualifies when primary takeover_drive is None.
    let only_non_primary =
        compute_takeover_eligible_drives(true, None, &[secondary_ineligible.clone(), secondary_eligible.clone()]);
    assert_eq!(only_non_primary.len(), 1);
    assert_eq!(only_non_primary[0].folder, PathBuf::from("/tmp/OneDrive - Contoso"));
    assert_eq!(only_non_primary[0].hydrated_bytes, 2_500);

    // Primary + selected drives are deduplicated by folder path, preserving total hydrated bytes.
    let combined = compute_takeover_eligible_drives(
        true,
        Some(&primary),
        &[
            primary.clone(),
            secondary_eligible.clone(),
            secondary_ineligible.clone(),
        ],
    );
    assert_eq!(combined.len(), 2);
    assert_eq!(combined[0].folder, PathBuf::from("/tmp/OneDrive"));
    assert_eq!(combined[1].folder, PathBuf::from("/tmp/OneDrive - Contoso"));
    let total_bytes: u64 = combined.iter().map(|d| d.hydrated_bytes).sum();
    assert_eq!(total_bytes, 3_500);

    // Unsupported takeover hosts (e.g. macOS) always return an empty list.
    let unsupported = compute_takeover_eligible_drives(false, Some(&primary), &[primary.clone(), secondary_eligible]);
    assert!(unsupported.is_empty());
}

#[test]
fn format_sidebar_item_count_handles_singular_and_plural_in_en_and_fr() {
    assert_eq!(
        super::sidebar::format_sidebar_item_count_in_locale(1, "en").as_ref(),
        "1 item"
    );
    assert_eq!(
        super::sidebar::format_sidebar_item_count_in_locale(677_365, "en").as_ref(),
        "677,365 items"
    );

    assert_eq!(
        super::sidebar::format_sidebar_item_count_in_locale(1, "fr").as_ref(),
        "1 élément"
    );
    assert_eq!(
        super::sidebar::format_sidebar_item_count_in_locale(677_365, "fr").as_ref(),
        "677\u{202F}365 éléments"
    );
}
