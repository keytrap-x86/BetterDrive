use std::sync::Arc;

use crate::host::StubHost;
use crate::state::AppState;

use super::components::{localize_log_message, login_prompt, refusal_hint, typed_limit};
use super::LoginPrompt;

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
    assert_eq!(
        localize_log_message("Plain log line", false).as_ref(),
        "Plain log line"
    );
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
    let mut state = AppState::demo(Arc::new(StubHost { data_dir: std::env::temp_dir() }), false);
    state.auth.login_code = None;
    state.auth.login_uri = None;
    assert_eq!(login_prompt(&state), None);

    state.auth.login_uri = Some("https://microsoft.com/devicelogin".into());
    assert_eq!(login_prompt(&state), Some(LoginPrompt::Browser));

    state.auth.login_code = Some("ABCD-1234".into());
    assert_eq!(
        login_prompt(&state),
        Some(LoginPrompt::DeviceCode("ABCD-1234".into()))
    );
}
