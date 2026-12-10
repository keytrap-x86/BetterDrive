use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde_json::json;

use super::auth::format_sign_in_error_in_locale;
use super::engine::call;
use super::migration_match::{
    apply_selective_sync_exclusions, apply_setup_folder, match_takeover_drive, normalize_web_url,
    select_matching_takeover_drive,
};
use super::polling::update_check_delay;
use super::Account;
use crate::host::{DetectedDrive, DetectedDriveKind, FolderConfigSnapshot, Host, OneDriveFound, TakeoverSummary};

fn found_with(drives: Vec<DetectedDrive>) -> OneDriveFound {
    OneDriveFound {
        drives,
        ..OneDriveFound::default()
    }
}

#[test]
fn account_from_json_parses_identity_fields() {
    let acc = Account::from_json(&json!({
        "name": "Alice",
        "email": "alice@contoso.com",
        "driveType": "business",
        "driveId": "b!drive-123",
        "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents",
        "tenantId": "72f988bf-86f1-41af-91ab-2d7cd011db47",
        "quotaTotal": 1000,
        "quotaUsed": 250,
    }))
    .unwrap();
    assert!(!acc.personal);
    assert_eq!(acc.drive_id.as_deref(), Some("b!drive-123"));
    assert_eq!(
        acc.web_url.as_deref(),
        Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents")
    );
    assert_eq!(acc.tenant_id.as_deref(), Some("72f988bf-86f1-41af-91ab-2d7cd011db47"));
}

#[test]
fn matching_takeover_drive_fails_closed_when_account_is_none() {
    let drive = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        email: Some("alice@outlook.com".into()),
        cid: Some("0123456789abcdef".into()),
        folder: PathBuf::from("/tmp/OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    let found = found_with(vec![drive]);
    assert!(select_matching_takeover_drive(None, Some(&found), false, false, true).is_none());
}

#[test]
fn matching_takeover_drive_rejects_mismatched_email_without_tenant_and_web_url_match() {
    let account = Account {
        email: "alice@contoso.com".into(),
        personal: false,
        tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
        web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
        ..Account::default()
    };
    // Same tenant, different email, no web_url on local drive -> reject.
    let no_url_drive = DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: "OneDrive - Contoso".into(),
        email: Some("bob@contoso.com".into()),
        tenant_id: Some("72F988BF-86F1-41AF-91AB-2D7CD011DB47".into()),
        folder: PathBuf::from("/tmp/OneDrive - Contoso"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert!(select_matching_takeover_drive(
        Some(&account),
        Some(&found_with(vec![no_url_drive])),
        false,
        false,
        true,
    )
    .is_none());

    // Same tenant, no email, no web_url -> tenant_id alone must fail closed.
    let tenant_only = DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: "OneDrive - Contoso".into(),
        tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
        folder: PathBuf::from("/tmp/OneDrive - Contoso"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert!(
        select_matching_takeover_drive(Some(&account), Some(&found_with(vec![tenant_only])), false, false, true,)
            .is_none()
    );
}

#[test]
fn matching_takeover_drive_rejects_conflicting_cid_or_tenant_id() {
    // Conflicting CID even when email matches.
    let personal_acc = Account {
        email: "alice@outlook.com".into(),
        personal: true,
        drive_id: Some("aaaaaaaaaaaaaaaa".into()),
        ..Account::default()
    };
    let conflicting_cid = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        email: Some("alice@outlook.com".into()),
        cid: Some("bbbbbbbbbbbbbbbb".into()),
        folder: PathBuf::from("/tmp/OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert!(select_matching_takeover_drive(
        Some(&personal_acc),
        Some(&found_with(vec![conflicting_cid])),
        false,
        false,
        true,
    )
    .is_none());

    // Conflicting tenant_id even when email matches.
    let biz_acc = Account {
        email: "alice@contoso.com".into(),
        personal: false,
        tenant_id: Some("11111111-1111-1111-1111-111111111111".into()),
        web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
        ..Account::default()
    };
    let conflicting_tenant = DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: "OneDrive - Contoso".into(),
        email: Some("alice@contoso.com".into()),
        tenant_id: Some("22222222-2222-2222-2222-222222222222".into()),
        web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/".into()),
        folder: PathBuf::from("/tmp/OneDrive - Contoso"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert!(select_matching_takeover_drive(
        Some(&biz_acc),
        Some(&found_with(vec![conflicting_tenant])),
        false,
        false,
        true,
    )
    .is_none());
}

#[test]
fn matching_takeover_drive_matches_windows_business_with_email_alias_via_tenant_and_web_url() {
    let account = Account {
        email: "alice.smith@contoso.com".into(),
        personal: false,
        drive_id: Some("b!business-drive-id".into()),
        tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
        web_url: Some("https://Contoso-My.SharePoint.com/personal/alice_contoso_com/Documents".into()),
        ..Account::default()
    };
    let local_drive = DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: "OneDrive - Contoso".into(),
        email: Some("alice@contoso.onmicrosoft.com".into()),
        tenant_id: Some("{72F988BF-86F1-41AF-91AB-2D7CD011DB47}".into()),
        // Business registry Cid is Entra OID, not Graph driveId; must not conflict.
        cid: Some("88203ce3-4a08-4099-8d14-79d9ff58d50c".into()),
        web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/".into()),
        folder: PathBuf::from(r"C:\Users\alice\OneDrive - Contoso"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert_eq!(
        select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![local_drive.clone()])),
            false,
            false,
            true,
        ),
        Some(local_drive)
    );
}

#[test]
fn matching_takeover_drive_windows_personal_matches_cid_or_web_url_and_rejects_other_account() {
    // Match via zero-padded normalized CID (15-char lowercase vs 16-char uppercase).
    let account = Account {
        email: "alice@outlook.com".into(),
        personal: true,
        drive_id: Some("1234567890abcde".into()),
        web_url: Some("https://my.microsoftpersonalcontent.com/personal/01234567890ABCDE/Documents".into()),
        ..Account::default()
    };
    let cid_drive = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        cid: Some("01234567890ABCDE".into()),
        folder: PathBuf::from(r"C:\Users\alice\OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert_eq!(
        select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![cid_drive.clone()])),
            false,
            false,
            true,
        ),
        Some(cid_drive)
    );

    // Match via legacy d.docs.live.net vs modern my.microsoftpersonalcontent.com web_url.
    let legacy_url_drive = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        web_url: Some("https://D.DOCS.LIVE.NET/1234567890abcde/".into()),
        folder: PathBuf::from(r"C:\Users\alice\OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert_eq!(
        normalize_web_url("https://my.microsoftpersonalcontent.com/personal/01234567890ABCDE/Documents"),
        normalize_web_url("https://D.DOCS.LIVE.NET/1234567890abcde/")
    );
    assert_eq!(
        select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![legacy_url_drive.clone()])),
            false,
            false,
            true,
        ),
        Some(legacy_url_drive)
    );

    // Reject a different personal account even when only one local drive exists.
    let other_personal = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        email: Some("bob@outlook.com".into()),
        cid: Some("fedcba9876543210".into()),
        folder: PathBuf::from(r"C:\Users\bob\OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert!(select_matching_takeover_drive(
        Some(&account),
        Some(&found_with(vec![other_personal])),
        false,
        false,
        true,
    )
    .is_none());

    // Reject single local personal drive with no identity metadata at all (fail closed).
    let anonymous_personal = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        folder: PathBuf::from(r"C:\Users\unknown\OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    assert!(select_matching_takeover_drive(
        Some(&account),
        Some(&found_with(vec![anonymous_personal])),
        false,
        false,
        true,
    )
    .is_none());
}

struct RecordingHost {
    takeover_called: AtomicBool,
    set_folder_called: AtomicBool,
}

impl RecordingHost {
    fn new() -> Self {
        Self {
            takeover_called: AtomicBool::new(false),
            set_folder_called: AtomicBool::new(false),
        }
    }
}

impl Host for RecordingHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(PathBuf::from("/tmp/bd-test-data"))
    }
    fn client_id(&self) -> String {
        "test-client".into()
    }
    fn version(&self) -> String {
        "0.0.0-test".into()
    }
    fn file_manager(&self) -> &'static str {
        "Files"
    }
    fn folder_enabled(&self) -> Option<bool> {
        Some(false)
    }
    fn set_folder(&self, _enabled: bool) -> Result<(), String> {
        self.set_folder_called.store(true, Ordering::SeqCst);
        Ok(())
    }
    fn signal(&self) {}
    fn updates_available(&self) -> bool {
        false
    }
    fn check_updates(&self) {}
    fn launch_at_login(&self) -> bool {
        false
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
        Ok(wanted)
    }
    fn set_menu(&self, _summary: &str, _alert: bool, _paused: bool) {}
    fn take_over_onedrive_folder(
        &self,
        onedrive_folder: &Path,
        _account_data_dir: &Path,
    ) -> Result<TakeoverSummary, String> {
        self.takeover_called.store(true, Ordering::SeqCst);
        Ok(TakeoverSummary {
            folder: onedrive_folder.to_path_buf(),
            ..TakeoverSummary::default()
        })
    }
}

#[test]
fn finish_setup_never_calls_take_over_without_verified_identity_match() {
    let candidate = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive".into(),
        email: Some("alice@outlook.com".into()),
        cid: Some("0123456789abcdef".into()),
        folder: PathBuf::from("/tmp/OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };

    // 1. Account metadata failed to load (None) -> never calls take_over_onedrive_folder.
    let host_none = RecordingHost::new();
    let notice = apply_setup_folder(&host_none, true, Some(&candidate), None, false, None).unwrap();
    assert!(notice.is_none());
    assert!(!host_none.takeover_called.load(Ordering::SeqCst));
    assert!(host_none.set_folder_called.load(Ordering::SeqCst));

    // 2. Loaded account belongs to a different CID -> never calls take_over_onedrive_folder.
    let wrong_account = Account {
        email: "bob@outlook.com".into(),
        personal: true,
        drive_id: Some("fedcba9876543210".into()),
        ..Account::default()
    };
    let host_wrong = RecordingHost::new();
    let notice = apply_setup_folder(&host_wrong, true, Some(&candidate), Some(&wrong_account), false, None).unwrap();
    assert!(notice.is_none());
    assert!(!host_wrong.takeover_called.load(Ordering::SeqCst));
    assert!(host_wrong.set_folder_called.load(Ordering::SeqCst));

    // 3. Loaded account matches CID -> calls take_over_onedrive_folder and skips set_folder.
    let matching_account = Account {
        email: "alice@outlook.com".into(),
        personal: true,
        drive_id: Some("123456789abcdef".into()),
        ..Account::default()
    };
    let host_ok = RecordingHost::new();
    let notice = apply_setup_folder(&host_ok, true, Some(&candidate), Some(&matching_account), false, None).unwrap();
    assert!(notice.is_some());
    assert!(host_ok.takeover_called.load(Ordering::SeqCst));
    assert!(!host_ok.set_folder_called.load(Ordering::SeqCst));
}

#[test]
fn apply_setup_folder_verifies_sharepoint_library_takeover_and_fails_closed() {
    let candidate = DetectedDrive {
        kind: Some(DetectedDriveKind::SharePointLibrary),
        label: "Engineering - Documents".into(),
        drive_id: Some("b!sp-drive-42".into()),
        folder: PathBuf::from("/tmp/Engineering - Documents"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    let business_account = Account {
        email: "alice@contoso.com".into(),
        personal: false,
        ..Account::default()
    };

    // 1. is_library = true, library_meta = None -> fails closed, falls back to set_folder.
    let host_no_meta = RecordingHost::new();
    let notice = apply_setup_folder(
        &host_no_meta,
        true,
        Some(&candidate),
        Some(&business_account),
        true,
        None,
    )
    .unwrap();
    assert!(notice.is_none());
    assert!(!host_no_meta.takeover_called.load(Ordering::SeqCst));
    assert!(host_no_meta.set_folder_called.load(Ordering::SeqCst));

    // 2. is_library = true, conflicting drive_id -> fails closed, falls back to set_folder.
    let wrong_lib = bd_ffi::library::Library {
        drive_id: "b!sp-drive-other".into(),
        list_id: "22222222-3333-4444-5555-666666666666".into(),
        title: "Engineering - Documents".into(),
        web_url: String::new(),
        email: "alice@contoso.com".into(),
        account_profile: Some(2),
    };
    let host_wrong = RecordingHost::new();
    let notice = apply_setup_folder(
        &host_wrong,
        true,
        Some(&candidate),
        Some(&business_account),
        true,
        Some(&wrong_lib),
    )
    .unwrap();
    assert!(notice.is_none());
    assert!(!host_wrong.takeover_called.load(Ordering::SeqCst));
    assert!(host_wrong.set_folder_called.load(Ordering::SeqCst));

    // 3. is_library = true, matching drive_id -> runs in-place takeover and skips set_folder.
    let matching_lib = bd_ffi::library::Library {
        drive_id: "b!sp-drive-42".into(),
        list_id: "11111111-2222-3333-4444-555555555555".into(),
        title: "Different Local Label".into(),
        web_url: String::new(),
        email: "alice@contoso.com".into(),
        account_profile: Some(2),
    };
    let host_ok = RecordingHost::new();
    let notice = apply_setup_folder(
        &host_ok,
        true,
        Some(&candidate),
        Some(&business_account),
        true,
        Some(&matching_lib),
    )
    .unwrap();
    assert!(notice.is_some());
    assert!(host_ok.takeover_called.load(Ordering::SeqCst));
    assert!(!host_ok.set_folder_called.load(Ordering::SeqCst));
}

#[test]
fn update_check_delay_stays_within_jitter_bounds() {
    let base = std::time::Duration::from_secs(60);
    let max_jitter = std::time::Duration::from_secs(120);
    for _ in 0..32 {
        let d = update_check_delay(base, max_jitter);
        assert!(d >= base && d <= base + max_jitter, "{d:?}");
    }
    assert_eq!(update_check_delay(base, std::time::Duration::ZERO), base);
}

#[test]
fn match_takeover_drive_supports_personal_business_and_sharepoint() {
    let drives = vec![
        DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("me@outlook.com".into()),
            folder: PathBuf::from("/tmp/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        },
        DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/tmp/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        },
        DetectedDrive {
            kind: Some(DetectedDriveKind::SharePointLibrary),
            label: "Engineering - Documents".into(),
            email: Some("alice@contoso.com".into()),
            list_id: Some("11111111-2222-3333-4444-555555555555".into()),
            web_url: Some("https://contoso.sharepoint.com/sites/Engineering/Shared Documents".into()),
            folder: PathBuf::from("/tmp/Contoso/Engineering - Documents"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        },
    ];

    let personal = Account {
        name: "Me".into(),
        email: "me@outlook.com".into(),
        personal: true,
        ..Account::default()
    };
    let matched_personal = match_takeover_drive(&drives, Some(&personal), false, None).unwrap();
    assert_eq!(matched_personal.label, "OneDrive");

    let business = Account {
        name: "Alice".into(),
        email: "alice@contoso.com".into(),
        personal: false,
        ..Account::default()
    };
    let matched_business = match_takeover_drive(&drives, Some(&business), false, None).unwrap();
    assert_eq!(matched_business.label, "OneDrive - Contoso");

    let sp_lib = bd_ffi::library::Library {
        drive_id: "b!drive-1".into(),
        list_id: "11111111-2222-3333-4444-555555555555".into(),
        title: "Engineering - Documents".into(),
        web_url: "https://contoso.sharepoint.com/sites/Engineering/Shared Documents".into(),
        email: "alice@contoso.com".into(),
        account_profile: Some(2),
    };
    let matched_sp = match_takeover_drive(&drives, Some(&business), true, Some(&sp_lib)).unwrap();
    assert_eq!(matched_sp.label, "Engineering - Documents");

    // SharePoint library with only drive_id (Linux onedrive config) matches by drive_id.
    let linux_sp_drives = vec![DetectedDrive {
        kind: Some(DetectedDriveKind::SharePointLibrary),
        label: "OneDrive_Team".into(),
        drive_id: Some("b!linux-sp-drive".into()),
        folder: PathBuf::from("/home/alice/OneDrive_Team"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    }];
    let linux_sp_lib = bd_ffi::library::Library {
        drive_id: "b!linux-sp-drive".into(),
        list_id: "33333333-4444-5555-6666-777777777777".into(),
        title: "Team - Documents".into(),
        web_url: "https://contoso.sharepoint.com/sites/Team/Shared Documents".into(),
        email: "alice@contoso.com".into(),
        account_profile: Some(2),
    };
    let matched_linux_sp = match_takeover_drive(&linux_sp_drives, Some(&business), true, Some(&linux_sp_lib)).unwrap();
    assert_eq!(matched_linux_sp.label, "OneDrive_Team");

    // Conflicting drive_id rejects candidate even if title would otherwise match.
    let conflicting_lib = bd_ffi::library::Library {
        drive_id: "b!different-drive".into(),
        list_id: String::new(),
        title: "OneDrive_Team".into(),
        web_url: String::new(),
        email: "alice@contoso.com".into(),
        account_profile: Some(2),
    };
    assert!(match_takeover_drive(&linux_sp_drives, Some(&business), true, Some(&conflicting_lib)).is_none());
}

#[test]
fn entra_id_sign_in_errors_map_to_localized_guidance() {
    let admin_en = format_sign_in_error_in_locale(
        "auth_admin_consent",
        "sign-in refused by Microsoft: consent_required: AADSTS65001",
        "en",
    );
    assert!(admin_en.contains("IT administrator"), "got: {admin_en}");
    let ca_en = format_sign_in_error_in_locale(
        "auth_conditional_access",
        "sign-in refused by Microsoft: invalid_grant: AADSTS53003",
        "en",
    );
    assert!(ca_en.contains("Conditional Access"), "got: {ca_en}");
    let unauth_en = format_sign_in_error_in_locale(
        "auth_unauthorized_client",
        "sign-in refused by Microsoft: unauthorized_client: AADSTS700016",
        "en",
    );
    assert!(unauth_en.contains("Entra ID"), "got: {unauth_en}");
    let fallback_ca = format_sign_in_error_in_locale(
        "sign_in_failed",
        "sign-in refused by Microsoft: invalid_grant: AADSTS53003 blocked",
        "en",
    );
    assert_eq!(fallback_ca, ca_en);

    let admin_fr = format_sign_in_error_in_locale("auth_admin_consent", "AADSTS90094", "fr");
    assert!(admin_fr.contains("administrateur"), "got: {admin_fr}");
    let ca_fr = format_sign_in_error_in_locale("auth_conditional_access", "AADSTS53000", "fr");
    assert!(ca_fr.contains("accès conditionnel"), "got: {ca_fr}");
}

#[test]
fn folder_config_snapshot_restores_previous_and_absent_files_on_failure() {
    let dir = std::env::temp_dir().join(format!("bd-takeover-rollback-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Case 1: previously absent config files are removed on rollback.
    let orig_default = PathBuf::from("/home/alice/BetterDrive");
    let slot = Mutex::new(orig_default.clone());
    let snap_absent = FolderConfigSnapshot::capture(&dir, orig_default.clone());

    std::fs::write(dir.join("folder-place"), b"/home/alice").unwrap();
    std::fs::write(dir.join("folder-name"), b"OneDrive - Acme").unwrap();
    *slot.lock().unwrap() = PathBuf::from("/home/alice/OneDrive - Acme");

    snap_absent.restore(&dir, &slot);
    assert!(!dir.join("folder-place").exists());
    assert!(!dir.join("folder-name").exists());
    assert_eq!(*slot.lock().unwrap(), orig_default);

    // Case 2: previously existing config files are restored verbatim on rollback.
    let custom_folder = PathBuf::from("/data/CustomDrive");
    std::fs::write(dir.join("folder-place"), b"/data").unwrap();
    std::fs::write(dir.join("folder-name"), b"CustomDrive").unwrap();
    *slot.lock().unwrap() = custom_folder.clone();
    let snap_present = FolderConfigSnapshot::capture(&dir, custom_folder.clone());

    std::fs::write(dir.join("folder-place"), b"/other").unwrap();
    std::fs::write(dir.join("folder-name"), b"OneDrive").unwrap();
    *slot.lock().unwrap() = PathBuf::from("/other/OneDrive");

    snap_present.restore(&dir, &slot);
    assert_eq!(std::fs::read(dir.join("folder-place")).unwrap(), b"/data");
    assert_eq!(std::fs::read(dir.join("folder-name")).unwrap(), b"CustomDrive");
    assert_eq!(*slot.lock().unwrap(), custom_folder);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn selective_sync_exclusions_resolve_and_persist_into_hidden_folders() {
    use crate::host::SelectiveSyncExclusion;
    use bd_ffi::prefs::Prefs;
    use bd_ffi::Bridge;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};
    use bd_store::Store;

    let item = |id: &str, parent: Option<&str>, name: &str, folder: bool| {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: 10,
            etag: Some(format!("e-{id}")),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        })
    };

    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let account = store
            .upsert_account(AccountKind::Personal, None, "alice@outlook.com")
            .unwrap();
        let drive = store.upsert_drive(account, "d1").unwrap();
        store
            .apply_delta_page(
                drive,
                &[
                    item("R", None, "root", true),
                    item("F_DOCS", Some("R"), "Documents", true),
                    item("F_OLD", Some("F_DOCS"), "Old", true),
                    item("F_PHOTOS", Some("R"), "Photos", true),
                    item("F_VIDEOS", Some("R"), "Videos", true),
                    item("FILE_NOTE", Some("R"), "notes.txt", false),
                ],
                None,
                Some("tok"),
            )
            .unwrap();
    }
    let bridge = Bridge::open(dir.path()).unwrap();
    let found = OneDriveFound {
        selective_sync_exclusions: vec![
            SelectiveSyncExclusion {
                account_email: Some("alice@outlook.com".into()),
                account_kind: Some(DetectedDriveKind::Personal),
                item_id: None,
                relative_path: Some("photos".into()),
            },
            SelectiveSyncExclusion {
                account_email: Some("alice@outlook.com".into()),
                account_kind: Some(DetectedDriveKind::Personal),
                item_id: None,
                relative_path: Some(r"Documents\Old".into()),
            },
            SelectiveSyncExclusion {
                account_email: Some("alice@outlook.com".into()),
                account_kind: Some(DetectedDriveKind::Personal),
                item_id: Some("F_VIDEOS".into()),
                relative_path: None,
            },
            SelectiveSyncExclusion {
                account_email: Some("alice@outlook.com".into()),
                account_kind: Some(DetectedDriveKind::Personal),
                item_id: Some("STALE!999".into()),
                relative_path: Some("DoesNotExist".into()),
            },
            SelectiveSyncExclusion {
                account_email: Some("alice@outlook.com".into()),
                account_kind: Some(DetectedDriveKind::Personal),
                item_id: Some("FILE_NOTE".into()),
                relative_path: Some("notes.txt".into()),
            },
            SelectiveSyncExclusion {
                account_email: Some("work@acme.com".into()),
                account_kind: Some(DetectedDriveKind::Business),
                item_id: None,
                relative_path: Some("Documents".into()),
            },
        ],
        ..OneDriveFound::default()
    };

    let mut prefs = Prefs::default();
    let applied = apply_selective_sync_exclusions(&bridge, &mut prefs, &found, Some("alice@outlook.com"), Some(true));
    assert_eq!(applied, 3);
    assert_eq!(prefs.hidden_folders, vec!["F_PHOTOS", "F_OLD", "F_VIDEOS"]);

    let saved: Prefs = serde_json::from_value(call(&bridge, "prefs", json!({})).unwrap()).unwrap();
    assert_eq!(saved.hidden_folders, vec!["F_PHOTOS", "F_OLD", "F_VIDEOS"]);
}

type AuditResponse = Result<Vec<(PathBuf, Vec<String>)>, String>;

struct UnsyncedMockHost {
    audited_targets: Mutex<Vec<Vec<PathBuf>>>,
    copied_calls: Mutex<Vec<(PathBuf, Vec<String>)>>,
    audit_response: Mutex<AuditResponse>,
    copy_response: Mutex<Result<crate::host::UnsyncedCopyReport, String>>,
}

impl UnsyncedMockHost {
    fn new(audit_response: AuditResponse, copy_response: Result<crate::host::UnsyncedCopyReport, String>) -> Self {
        Self {
            audited_targets: Mutex::new(Vec::new()),
            copied_calls: Mutex::new(Vec::new()),
            audit_response: Mutex::new(audit_response),
            copy_response: Mutex::new(copy_response),
        }
    }
}

impl Host for UnsyncedMockHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(PathBuf::from("/tmp/bd-test-unsynced"))
    }
    fn client_id(&self) -> String {
        "test-client".into()
    }
    fn version(&self) -> String {
        "0.0.0-test".into()
    }
    fn file_manager(&self) -> &'static str {
        "Finder"
    }
    fn folder_enabled(&self) -> Option<bool> {
        Some(true)
    }
    fn set_folder(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn signal(&self) {}
    fn updates_available(&self) -> bool {
        false
    }
    fn check_updates(&self) {}
    fn launch_at_login(&self) -> bool {
        false
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
        Ok(wanted)
    }
    fn set_menu(&self, _summary: &str, _alert: bool, _paused: bool) {}
    fn audit_onedrive_unsynced(
        &self,
        _account_data_dir: &Path,
        target_folders: &[PathBuf],
    ) -> Result<Vec<(PathBuf, Vec<String>)>, String> {
        self.audited_targets.lock().unwrap().push(target_folders.to_vec());
        self.audit_response.lock().unwrap().clone()
    }
    fn copy_onedrive_unsynced(
        &self,
        source_root: &Path,
        rel_paths: &[String],
    ) -> Result<crate::host::UnsyncedCopyReport, String> {
        self.copied_calls
            .lock()
            .unwrap()
            .push((source_root.to_path_buf(), rel_paths.to_vec()));
        self.copy_response.lock().unwrap().clone()
    }
}

fn mac_business_drive(org: &str) -> DetectedDrive {
    DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: format!("OneDrive-{org}"),
        organization: Some(org.into()),
        folder: PathBuf::from(format!("/Users/alice/Library/CloudStorage/OneDrive-{org}")),
        ..DetectedDrive::default()
    }
}

#[test]
fn unsynced_migration_fails_closed_for_ambiguous_business_tenants_and_unknown_account() {
    use super::migration::{format_migration_outcome, run_unsynced_migration, should_stop_onedrive};
    use super::migration_match::UnsyncedMigrationResult;
    use crate::host::UnsyncedCopyReport;

    let contoso = mac_business_drive("Contoso");
    let fabrikam = mac_business_drive("Fabrikam");
    let found = found_with(vec![contoso.clone(), fabrikam.clone()]);

    // 1. Two business folders, account email/webUrl matches neither, no explicit selection -> fail closed.
    let unmatched_business = Account {
        email: "alice@otherdomain.org".into(),
        personal: false,
        ..Account::default()
    };
    let host = UnsyncedMockHost::new(
        Ok(vec![(contoso.folder.clone(), vec!["secret.docx".into()])]),
        Ok(UnsyncedCopyReport {
            copied: 1,
            ..UnsyncedCopyReport::default()
        }),
    );
    let (counts, result) = run_unsynced_migration(&host, Some(&found), None, Some(&unmatched_business), true, false);
    assert!(counts.is_empty());
    assert!(host.audited_targets.lock().unwrap().is_empty());
    assert!(host.copied_calls.lock().unwrap().is_empty());
    assert!(matches!(result, Some(UnsyncedMigrationResult::SkippedAmbiguous(_))));
    assert!(!should_stop_onedrive(true, None, result.as_ref()));
    let outcome = format_migration_outcome(None, result.as_ref(), None, true);
    let err = outcome.error.unwrap();
    assert!(err.contains("multiple OneDrive business folders"), "got: {err}");
    assert!(err.contains("OneDrive was left running"), "got: {err}");

    // 2. Unknown account (None) -> fail closed even with a single folder.
    let single_found = found_with(vec![contoso.clone()]);
    let host_unknown = UnsyncedMockHost::new(Ok(Vec::new()), Ok(UnsyncedCopyReport::default()));
    let (_, unknown_result) = run_unsynced_migration(&host_unknown, Some(&single_found), None, None, true, false);
    assert!(host_unknown.audited_targets.lock().unwrap().is_empty());
    assert!(host_unknown.copied_calls.lock().unwrap().is_empty());
    assert!(matches!(
        unknown_result,
        Some(UnsyncedMigrationResult::SkippedAmbiguous(_))
    ));
    assert!(!should_stop_onedrive(true, None, unknown_result.as_ref()));
}

#[test]
fn unsynced_migration_scopes_audit_and_copy_to_matched_or_selected_business_tenant() {
    use super::migration::{run_unsynced_migration, should_stop_onedrive};
    use super::migration_match::UnsyncedMigrationResult;
    use crate::host::UnsyncedCopyReport;

    let contoso = mac_business_drive("Contoso");
    let fabrikam = mac_business_drive("Fabrikam");
    let found = found_with(vec![contoso.clone(), fabrikam.clone()]);

    // 1. Unambiguous organization match via SharePoint web_url -> audits and copies ONLY Contoso.
    let contoso_account = Account {
        email: "alice@custom-alias.org".into(),
        personal: false,
        web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
        ..Account::default()
    };
    let host_matched = UnsyncedMockHost::new(
        Ok(vec![(contoso.folder.clone(), vec!["Docs/plan.docx".into()])]),
        Ok(UnsyncedCopyReport {
            copied: 1,
            conflict_copies: 1,
            ..UnsyncedCopyReport::default()
        }),
    );
    let (counts, result) =
        run_unsynced_migration(&host_matched, Some(&found), None, Some(&contoso_account), true, false);
    assert_eq!(counts, vec![(contoso.folder.clone(), 1)]);
    assert_eq!(
        *host_matched.audited_targets.lock().unwrap(),
        vec![vec![contoso.folder.clone()]]
    );
    assert_eq!(
        *host_matched.copied_calls.lock().unwrap(),
        vec![(contoso.folder.clone(), vec!["Docs/plan.docx".into()])]
    );
    assert_eq!(
        result,
        Some(UnsyncedMigrationResult::Completed {
            copied: 1,
            conflict_copies: 1,
        })
    );
    assert!(should_stop_onedrive(true, None, result.as_ref()));

    // 2. Explicit user selection overrides ambiguity and scopes strictly to Fabrikam.
    let generic_account = Account {
        email: "alice@otherdomain.org".into(),
        personal: false,
        ..Account::default()
    };
    let host_selected = UnsyncedMockHost::new(
        Ok(vec![(fabrikam.folder.clone(), vec!["budget.xlsx".into()])]),
        Ok(UnsyncedCopyReport {
            copied: 1,
            ..UnsyncedCopyReport::default()
        }),
    );
    let (_, selected_result) = run_unsynced_migration(
        &host_selected,
        Some(&found),
        Some(&fabrikam),
        Some(&generic_account),
        true,
        false,
    );
    assert_eq!(
        *host_selected.audited_targets.lock().unwrap(),
        vec![vec![fabrikam.folder.clone()]]
    );
    assert_eq!(
        *host_selected.copied_calls.lock().unwrap(),
        vec![(fabrikam.folder.clone(), vec!["budget.xlsx".into()])]
    );
    assert!(matches!(
        selected_result,
        Some(UnsyncedMigrationResult::Completed { copied: 1, .. })
    ));
}

#[test]
fn unsynced_migration_surfaces_audit_and_partial_copy_failures_and_blocks_onedrive_stop() {
    use super::migration::{format_migration_outcome, run_unsynced_migration, should_stop_onedrive};
    use super::migration_match::UnsyncedMigrationResult;
    use crate::host::{UnsyncedCopyFailure, UnsyncedCopyReport};

    let contoso = mac_business_drive("Contoso");
    let found = found_with(vec![contoso.clone()]);
    let account = Account {
        email: "alice@contoso.com".into(),
        personal: false,
        ..Account::default()
    };

    // 1. Audit failure blocks OneDrive stop and surfaces detail in outcome error.
    let host_audit_err = UnsyncedMockHost::new(
        Err("CloudStorage security-scoped access unavailable".into()),
        Ok(UnsyncedCopyReport::default()),
    );
    let (_, audit_res) = run_unsynced_migration(&host_audit_err, Some(&found), None, Some(&account), true, false);
    assert!(matches!(audit_res, Some(UnsyncedMigrationResult::AuditFailed(_))));
    assert!(!should_stop_onedrive(true, None, audit_res.as_ref()));
    let audit_outcome = format_migration_outcome(None, audit_res.as_ref(), None, true);
    let audit_err = audit_outcome.error.unwrap();
    assert!(
        audit_err.contains("CloudStorage security-scoped access unavailable"),
        "got: {audit_err}"
    );
    assert!(audit_err.contains("OneDrive was left running"), "got: {audit_err}");

    // 2. Partial copy failure (1 copied, 2 failed) blocks OneDrive stop and lists every failed file.
    let partial_report = UnsyncedCopyReport {
        copied: 1,
        conflict_copies: 0,
        failed_files: vec![
            UnsyncedCopyFailure {
                path: "Docs/locked.docx".into(),
                reason: "Operation not permitted".into(),
            },
            UnsyncedCopyFailure {
                path: "Media/video.mov".into(),
                reason: "No space left on device".into(),
            },
        ],
        fatal_error: None,
    };
    let host_partial = UnsyncedMockHost::new(
        Ok(vec![(
            contoso.folder.clone(),
            vec!["ok.txt".into(), "Docs/locked.docx".into(), "Media/video.mov".into()],
        )]),
        Ok(partial_report),
    );
    let (_, partial_res) = run_unsynced_migration(&host_partial, Some(&found), None, Some(&account), true, false);
    assert!(matches!(partial_res, Some(UnsyncedMigrationResult::CopyFailed(_))));
    assert!(!should_stop_onedrive(true, None, partial_res.as_ref()));
    let partial_outcome = format_migration_outcome(None, partial_res.as_ref(), None, true);
    let partial_err = partial_outcome.error.unwrap();
    assert!(
        partial_err.contains("Docs/locked.docx (Operation not permitted)"),
        "got: {partial_err}"
    );
    assert!(
        partial_err.contains("Media/video.mov (No space left on device)"),
        "got: {partial_err}"
    );
    assert!(partial_err.contains("OneDrive was left running"), "got: {partial_err}");
}

mod pipeline_tests {
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    use bd_ffi::prefs::Prefs;
    use bd_ffi::Bridge;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};
    use bd_store::Store;
    use serde_json::{json, Value};

    use crate::host::{
        DetectedDrive, DetectedDriveKind, Host, MigrationReport, OneDriveFound, ProfileFolder, SelectiveSyncExclusion,
        TakeoverSummary,
    };
    use crate::state::engine::EngineClient;
    use crate::state::migration::format_migration_outcome;
    use crate::state::migration_pipeline::{
        run_migration_pipeline, MigrationRunConfig, MigrationRunOutcome, MigrationTargetSpec,
    };

    /// Wraps a real `Bridge` (backed by a temp SQLite `state.db`) while intercepting
    /// network-bound `refresh` and `account` calls and recording operation order.
    struct PipelineTestBridge {
        label: String,
        bridge: Bridge,
        account_json: Value,
        events: Arc<Mutex<Vec<String>>>,
    }

    impl EngineClient for PipelineTestBridge {
        fn call_raw(&self, request: &str) -> String {
            let parsed: Value = serde_json::from_str(request).unwrap_or(Value::Null);
            let op = parsed.get("op").and_then(Value::as_str).unwrap_or_default();
            match op {
                "refresh" => {
                    self.events.lock().unwrap().push(format!("{}:refresh", self.label));
                    json!({ "ok": { "upserted": 4 } }).to_string()
                }
                "account" => {
                    self.events.lock().unwrap().push(format!("{}:account", self.label));
                    json!({ "ok": self.account_json }).to_string()
                }
                "set_prefs" => {
                    self.events.lock().unwrap().push(format!("{}:set_prefs", self.label));
                    self.bridge.call(request)
                }
                _ => self.bridge.call(request),
            }
        }

        fn data_dir(&self) -> Option<&Path> {
            Some(self.bridge.data_dir())
        }

        fn as_bridge(&self) -> Option<&Bridge> {
            Some(&self.bridge)
        }
    }

    struct PipelineTestHost {
        label: String,
        data_dir: PathBuf,
        folder_path: Option<PathBuf>,
        supports_kfm: bool,
        supports_takeover: bool,
        events: Arc<Mutex<Vec<String>>>,
        onedrive_status: Mutex<Option<OneDriveFound>>,
        onedrive_stopped: Mutex<bool>,
        takeover_active: Mutex<bool>,
        migrated_folders: Mutex<Vec<String>>,
        kfm_result: Mutex<Option<Result<MigrationReport, String>>>,
        audit_results: Mutex<Vec<(PathBuf, Vec<String>)>>,
        copied_files: Mutex<Vec<(PathBuf, Vec<String>)>>,
    }

    impl PipelineTestHost {
        fn new(label: &str, data_dir: PathBuf, events: Arc<Mutex<Vec<String>>>) -> Self {
            Self {
                label: label.to_owned(),
                data_dir,
                folder_path: Some(PathBuf::from(format!("/tmp/bd-folder-{label}"))),
                supports_kfm: false,
                supports_takeover: false,
                events,
                onedrive_status: Mutex::new(None),
                onedrive_stopped: Mutex::new(false),
                takeover_active: Mutex::new(false),
                migrated_folders: Mutex::new(Vec::new()),
                kfm_result: Mutex::new(None),
                audit_results: Mutex::new(Vec::new()),
                copied_files: Mutex::new(Vec::new()),
            }
        }
    }

    impl Host for PipelineTestHost {
        fn data_dir(&self) -> Result<PathBuf, String> {
            Ok(self.data_dir.clone())
        }
        fn client_id(&self) -> String {
            "test-client".into()
        }
        fn version(&self) -> String {
            "0.0.0-test".into()
        }
        fn file_manager(&self) -> &'static str {
            "Files"
        }
        fn folder_enabled(&self) -> Option<bool> {
            Some(true)
        }
        fn folder_path(&self) -> Option<PathBuf> {
            self.folder_path.clone()
        }
        fn set_folder(&self, enabled: bool) -> Result<(), String> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:set_folder({enabled})", self.label));
            Ok(())
        }
        fn signal(&self) {}
        fn updates_available(&self) -> bool {
            false
        }
        fn check_updates(&self) {}
        fn launch_at_login(&self) -> bool {
            false
        }
        fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
            Ok(wanted)
        }
        fn set_menu(&self, _summary: &str, _alert: bool, _paused: bool) {}
        fn find_onedrive(&self) -> Option<OneDriveFound> {
            self.onedrive_status.lock().unwrap().clone()
        }
        fn stop_onedrive(&self) -> Result<(), String> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:stop_onedrive", self.label));
            *self.onedrive_stopped.lock().unwrap() = true;
            Ok(())
        }
        fn onedrive_stopped(&self) -> bool {
            *self.onedrive_stopped.lock().unwrap()
        }
        fn supports_profile_migration(&self) -> bool {
            self.supports_kfm
        }
        fn migrated_folders(&self) -> Vec<String> {
            self.migrated_folders.lock().unwrap().clone()
        }
        fn migrate_profile_folders(
            &self,
            _account_data_dir: &Path,
            _target_folder: &Path,
            account_email: Option<&str>,
        ) -> Result<MigrationReport, String> {
            self.events.lock().unwrap().push(format!(
                "{}:migrate_profile_folders({})",
                self.label,
                account_email.unwrap_or("")
            ));
            let res = self
                .kfm_result
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| Ok(MigrationReport::default()));
            if let Ok(ref report) = res {
                *self.migrated_folders.lock().unwrap() = report.migrated.clone();
            }
            res
        }
        fn supports_in_place_takeover(&self) -> bool {
            self.supports_takeover
        }
        fn takeover_active(&self) -> bool {
            *self.takeover_active.lock().unwrap()
        }
        fn take_over_onedrive_folder_without_stopping(
            &self,
            onedrive_folder: &Path,
            _account_data_dir: &Path,
        ) -> Result<TakeoverSummary, String> {
            self.events.lock().unwrap().push(format!(
                "{}:takeover_without_stopping({})",
                self.label,
                onedrive_folder.display()
            ));
            *self.takeover_active.lock().unwrap() = true;
            Ok(TakeoverSummary {
                folder: onedrive_folder.to_path_buf(),
                hydrated_kept_files: 5,
                hydrated_kept_bytes: 2048,
                pins_queued: 1,
                ..TakeoverSummary::default()
            })
        }
        fn audit_onedrive_unsynced(
            &self,
            _account_data_dir: &Path,
            _target_folders: &[PathBuf],
        ) -> Result<Vec<(PathBuf, Vec<String>)>, String> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:audit_unsynced", self.label));
            Ok(self.audit_results.lock().unwrap().clone())
        }
        fn copy_onedrive_unsynced(
            &self,
            source_root: &Path,
            rel_paths: &[String],
        ) -> Result<crate::host::UnsyncedCopyReport, String> {
            self.events
                .lock()
                .unwrap()
                .push(format!("{}:copy_unsynced({})", self.label, source_root.display()));
            self.copied_files
                .lock()
                .unwrap()
                .push((source_root.to_path_buf(), rel_paths.to_vec()));
            Ok(crate::host::UnsyncedCopyReport {
                copied: rel_paths.len() as u64,
                ..crate::host::UnsyncedCopyReport::default()
            })
        }
    }

    fn seed_bridge(dir: &Path, kind: AccountKind, email: &str, folders: &[(&str, &str)]) -> Bridge {
        {
            let mut store = Store::open(&dir.join("state.db")).unwrap();
            let account = store.upsert_account(kind, None, email).unwrap();
            let drive = store.upsert_drive(account, "d1").unwrap();
            let mut changes = vec![RemoteChange::Upsert(RemoteItem {
                id: "R".into(),
                parent_id: None,
                name: "root".into(),
                is_folder: true,
                size: 0,
                etag: Some("e-root".into()),
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })];
            for (id, name) in folders {
                changes.push(RemoteChange::Upsert(RemoteItem {
                    id: (*id).into(),
                    parent_id: Some("R".into()),
                    name: (*name).into(),
                    is_folder: true,
                    size: 0,
                    etag: Some(format!("e-{id}")),
                    ctag: None,
                    quick_xor_hash: None,
                    modified: None,
                    package: false,
                    shared: false,
                    checked_out_by: None,
                    remote_drive_id: None,
                    remote_item_id: None,
                }));
            }
            store.apply_delta_page(drive, &changes, None, Some("tok")).unwrap();
        }
        Bridge::open(dir).unwrap()
    }

    #[test]
    fn batch_pipeline_applies_selective_sync_before_mount_and_skips_sharepoint() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let dir_od = tempfile::tempdir().unwrap();
        let dir_sp = tempfile::tempdir().unwrap();

        let bridge_od = Arc::new(PipelineTestBridge {
            label: "od".into(),
            bridge: seed_bridge(
                dir_od.path(),
                AccountKind::Personal,
                "alice@outlook.com",
                &[("F_PHOTOS", "Photos"), ("F_DOCS", "Documents")],
            ),
            account_json: json!({
                "name": "Alice",
                "email": "alice@outlook.com",
                "driveType": "personal",
            }),
            events: events.clone(),
        });
        let bridge_sp = Arc::new(PipelineTestBridge {
            label: "sp".into(),
            bridge: seed_bridge(
                dir_sp.path(),
                AccountKind::Business,
                "alice@contoso.com",
                &[("F_PHOTOS", "Photos")],
            ),
            account_json: json!({
                "name": "Engineering",
                "email": "alice@contoso.com",
                "driveType": "documentLibrary",
            }),
            events: events.clone(),
        });

        let host_od = Arc::new(PipelineTestHost::new("od", dir_od.path().to_path_buf(), events.clone()));
        let host_sp = Arc::new(PipelineTestHost::new("sp", dir_sp.path().to_path_buf(), events.clone()));

        let drive_od = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            folder: PathBuf::from("/tmp/OneDrive"),
            ..DetectedDrive::default()
        };
        let drive_sp = DetectedDrive {
            kind: Some(DetectedDriveKind::SharePointLibrary),
            label: "Engineering - Documents".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/tmp/Contoso/Engineering"),
            ..DetectedDrive::default()
        };
        let found = OneDriveFound {
            drives: vec![drive_od.clone(), drive_sp.clone()],
            selective_sync_exclusions: vec![
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: None,
                    relative_path: Some("Photos".into()),
                },
                SelectiveSyncExclusion {
                    account_email: Some("alice@contoso.com".into()),
                    account_kind: Some(DetectedDriveKind::Business),
                    item_id: None,
                    relative_path: Some("Photos".into()),
                },
            ],
            ..OneDriveFound::default()
        };

        let outcome = run_migration_pipeline(
            MigrationRunConfig {
                root: None,
                primary_host: host_od.clone(),
                found: Some(found),
                set_launch_at_login: false,
                do_in_place: false,
                allow_stop_onedrive: false,
                migrate_folders: false,
                coordinated_batch_takeover: true,
                take_sync_links: false,
                skip_perms_on_refresh: false,
                parallel_phase2: false,
                progress: None,
                cancel_flag: None,
            },
            vec![
                MigrationTargetSpec {
                    bridge: bridge_od,
                    host: host_od,
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_od),
                    takeover_drive: None,
                    is_library: false,
                    account_email: Some("alice@outlook.com".into()),
                    account_personal: Some(true),
                    import_settings: true,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
                MigrationTargetSpec {
                    bridge: bridge_sp,
                    host: host_sp,
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_sp),
                    takeover_drive: None,
                    is_library: true,
                    account_email: Some("alice@contoso.com".into()),
                    account_personal: Some(false),
                    import_settings: true,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
            ],
        )
        .unwrap();

        let MigrationRunOutcome::Completed { targets, .. } = outcome else {
            panic!("expected Completed");
        };
        assert_eq!(targets.len(), 2);
        // OneDrive target received selective sync exclusions; SharePoint target skipped them.
        assert_eq!(targets[0].prefs.hidden_folders, vec!["F_PHOTOS"]);
        assert!(targets[1].prefs.hidden_folders.is_empty());

        // Selective sync set_prefs happened after refresh and BEFORE set_folder(true).
        let log = events.lock().unwrap().clone();
        let refresh_idx = log.iter().position(|e| e == "od:refresh").unwrap();
        let last_od_prefs_idx = log.iter().rposition(|e| e == "od:set_prefs").unwrap();
        let mount_idx = log.iter().position(|e| e == "od:set_folder(true)").unwrap();
        assert!(
            refresh_idx < last_od_prefs_idx && last_od_prefs_idx < mount_idx,
            "events: {log:?}"
        );
    }

    #[test]
    fn batch_pipeline_imports_per_profile_linux_settings_and_sync_list() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();

        let sync_list_a = dir_a.path().join("sync_list");
        let sync_list_b = dir_b.path().join("sync_list");
        std::fs::write(&sync_list_a, "Documents\n").unwrap();
        std::fs::write(&sync_list_b, "Work\n").unwrap();

        let bridge_a = Arc::new(PipelineTestBridge {
            label: "a".into(),
            bridge: seed_bridge(
                dir_a.path(),
                AccountKind::Personal,
                "alice@outlook.com",
                &[("A_DOCS", "Documents"), ("A_ARCHIVE", "Archive")],
            ),
            account_json: json!({ "name": "Alice", "email": "alice@outlook.com", "driveType": "personal" }),
            events: events.clone(),
        });
        let bridge_b = Arc::new(PipelineTestBridge {
            label: "b".into(),
            bridge: seed_bridge(
                dir_b.path(),
                AccountKind::Business,
                "alice@contoso.com",
                &[("B_WORK", "Work"), ("B_TEMP", "Temp")],
            ),
            account_json: json!({ "name": "Contoso", "email": "alice@contoso.com", "driveType": "business" }),
            events: events.clone(),
        });

        let host_a = Arc::new(PipelineTestHost::new("a", dir_a.path().to_path_buf(), events.clone()));
        let host_b = Arc::new(PipelineTestHost::new("b", dir_b.path().to_path_buf(), events.clone()));

        let drive_a = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive Personal".into(),
            email: Some("alice@outlook.com".into()),
            folder: PathBuf::from("/tmp/OneDrive-Personal"),
            confdir: Some(dir_a.path().to_path_buf()),
            rate_limit: 512 * 1024,
            skip_file: vec!["*.tmp".into()],
            skip_dir: vec!["Cache".into()],
            sync_list: Some(sync_list_a),
            ..DetectedDrive::default()
        };
        let drive_b = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive Business".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/tmp/OneDrive-Business"),
            confdir: Some(dir_b.path().to_path_buf()),
            rate_limit: 2048 * 1024,
            skip_file: vec!["*.bak".into()],
            skip_dir: vec!["BuildOut".into()],
            sync_list: Some(sync_list_b),
            ..DetectedDrive::default()
        };

        // Mirrors onedrive_linux::find_in when matched_profiles > 1: top-level settings are zeroed.
        let found = OneDriveFound {
            drives: vec![drive_a.clone(), drive_b.clone()],
            download_limit_kbps: 0,
            upload_limit_kbps: 0,
            exclude: Vec::new(),
            ..OneDriveFound::default()
        };

        let outcome = run_migration_pipeline(
            MigrationRunConfig {
                root: None,
                primary_host: host_a.clone(),
                found: Some(found),
                set_launch_at_login: false,
                do_in_place: false,
                allow_stop_onedrive: false,
                migrate_folders: false,
                coordinated_batch_takeover: true,
                take_sync_links: false,
                skip_perms_on_refresh: false,
                parallel_phase2: false,
                progress: None,
                cancel_flag: None,
            },
            vec![
                MigrationTargetSpec {
                    bridge: bridge_a,
                    host: host_a,
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_a),
                    takeover_drive: None,
                    is_library: false,
                    account_email: Some("alice@outlook.com".into()),
                    account_personal: Some(true),
                    import_settings: true,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
                MigrationTargetSpec {
                    bridge: bridge_b,
                    host: host_b,
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_b),
                    takeover_drive: None,
                    is_library: false,
                    account_email: Some("alice@contoso.com".into()),
                    account_personal: Some(false),
                    import_settings: true,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
            ],
        )
        .unwrap();

        let MigrationRunOutcome::Completed { targets, .. } = outcome else {
            panic!("expected Completed");
        };
        assert_eq!(targets[0].prefs.download_limit_kbps, 512);
        assert_eq!(targets[0].prefs.upload_limit_kbps, 512);
        assert!(targets[0].prefs.exclude.contains(&"*.tmp".to_owned()));
        assert!(targets[0].prefs.exclude_paths.iter().any(|p| p == "Cache"));
        assert!(!targets[0].prefs.exclude.contains(&"*.bak".to_owned()));

        assert_eq!(targets[1].prefs.download_limit_kbps, 2048);
        assert_eq!(targets[1].prefs.upload_limit_kbps, 2048);
        assert!(targets[1].prefs.exclude.contains(&"*.bak".to_owned()));
        assert!(targets[1].prefs.exclude_paths.iter().any(|p| p == "BuildOut"));
        assert!(!targets[1].prefs.exclude.contains(&"*.tmp".to_owned()));

        #[cfg(target_os = "linux")]
        {
            // Profile A synced only Documents -> Archive is hidden.
            assert_eq!(targets[0].prefs.hidden_folders, vec!["A_ARCHIVE"]);
            // Profile B synced only Work -> Temp is hidden.
            assert_eq!(targets[1].prefs.hidden_folders, vec!["B_TEMP"]);
        }
    }

    #[test]
    fn batch_pipeline_kfm_runs_before_stop_and_keeps_onedrive_running_on_failure() {
        for fail_kfm in [false, true] {
            let events = Arc::new(Mutex::new(Vec::new()));
            let dir_p = tempfile::tempdir().unwrap();
            let dir_b = tempfile::tempdir().unwrap();

            let bridge_p = Arc::new(PipelineTestBridge {
                label: "personal".into(),
                bridge: seed_bridge(dir_p.path(), AccountKind::Personal, "alice@outlook.com", &[]),
                account_json: json!({ "name": "Alice", "email": "alice@outlook.com", "driveType": "personal" }),
                events: events.clone(),
            });
            let bridge_b = Arc::new(PipelineTestBridge {
                label: "business".into(),
                bridge: seed_bridge(dir_b.path(), AccountKind::Business, "alice@contoso.com", &[]),
                account_json: json!({ "name": "Contoso", "email": "alice@contoso.com", "driveType": "business" }),
                events: events.clone(),
            });

            let mut host_p = PipelineTestHost::new("personal", dir_p.path().to_path_buf(), events.clone());
            host_p.supports_kfm = true;
            let mut host_b = PipelineTestHost::new("business", dir_b.path().to_path_buf(), events.clone());
            host_b.supports_kfm = true;
            *host_b.kfm_result.lock().unwrap() = Some(if fail_kfm {
                Err("Desktop locked".into())
            } else {
                Ok(MigrationReport {
                    migrated: vec!["Desktop".into(), "Documents".into()],
                    copied_files: 3,
                    skipped: Vec::new(),
                    failed_files: Vec::new(),
                })
            });
            let host_p = Arc::new(host_p);
            let host_b = Arc::new(host_b);

            let found = OneDriveFound {
                running: true,
                redirected: vec!["Desktop".into(), "Documents".into()],
                redirected_folders: vec![ProfileFolder {
                    id: "Desktop".into(),
                    relative: PathBuf::from("Desktop"),
                    current: PathBuf::from(r"C:\Users\alice\OneDrive - Contoso\Desktop"),
                    account: Some("alice@contoso.com".into()),
                }],
                ..OneDriveFound::default()
            };

            let outcome = run_migration_pipeline(
                MigrationRunConfig {
                    root: None,
                    primary_host: host_p.clone(),
                    found: Some(found),
                    set_launch_at_login: false,
                    do_in_place: false,
                    allow_stop_onedrive: true,
                    migrate_folders: true,
                    coordinated_batch_takeover: true,
                    take_sync_links: false,
                    skip_perms_on_refresh: false,
                    parallel_phase2: false,
                    progress: None,
                    cancel_flag: None,
                },
                vec![
                    MigrationTargetSpec {
                        bridge: bridge_p,
                        host: host_p.clone(),
                        initial_prefs: Prefs::default(),
                        selected_drive: None,
                        takeover_drive: None,
                        is_library: false,
                        account_email: Some("alice@outlook.com".into()),
                        account_personal: Some(true),
                        import_settings: false,
                        enable_folder: true,
                        audit_unsynced: false,
                        copy_unsynced_files: false,
                    },
                    MigrationTargetSpec {
                        bridge: bridge_b,
                        host: host_b.clone(),
                        initial_prefs: Prefs::default(),
                        selected_drive: None,
                        takeover_drive: None,
                        is_library: false,
                        account_email: Some("alice@contoso.com".into()),
                        account_personal: Some(false),
                        import_settings: false,
                        enable_folder: true,
                        audit_unsynced: false,
                        copy_unsynced_files: false,
                    },
                ],
            )
            .unwrap();

            let MigrationRunOutcome::Completed {
                targets,
                migrate_result,
                onedrive_err,
                onedrive_kept_running,
                ..
            } = outcome
            else {
                panic!("expected Completed");
            };

            let log = events.lock().unwrap().clone();
            // Only the owning Business account ran KFM, after mounting.
            assert!(
                !log.iter().any(|e| e.starts_with("personal:migrate_profile_folders")),
                "non-owning account must not run KFM: {log:?}"
            );
            let mount_b = log.iter().position(|e| e == "business:set_folder(true)").unwrap();
            let kfm_b = log
                .iter()
                .position(|e| e == "business:migrate_profile_folders(alice@contoso.com)")
                .unwrap();
            assert!(mount_b < kfm_b, "mount must precede KFM: {log:?}");

            if fail_kfm {
                assert!(onedrive_kept_running);
                assert!(!log.iter().any(|e| e.ends_with(":stop_onedrive")));
                let formatted = format_migration_outcome(
                    migrate_result.as_ref(),
                    None,
                    onedrive_err.as_deref(),
                    onedrive_kept_running,
                );
                assert!(formatted.error.is_some());
            } else {
                assert!(!onedrive_kept_running);
                let stop_idx = log.iter().position(|e| e == "personal:stop_onedrive").unwrap();
                assert!(kfm_b < stop_idx, "KFM must precede stop_onedrive: {log:?}");
                assert_eq!(targets[1].migrated_folders, vec!["Desktop", "Documents"]);
            }
        }
    }

    #[test]
    fn batch_pipeline_macos_copies_unsynced_for_non_library_and_skips_sharepoint() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let dir_od = tempfile::tempdir().unwrap();
        let dir_sp = tempfile::tempdir().unwrap();

        let bridge_od = Arc::new(PipelineTestBridge {
            label: "od".into(),
            bridge: seed_bridge(dir_od.path(), AccountKind::Personal, "alice@outlook.com", &[]),
            account_json: json!({ "name": "Alice", "email": "alice@outlook.com", "driveType": "personal" }),
            events: events.clone(),
        });
        let bridge_sp = Arc::new(PipelineTestBridge {
            label: "sp".into(),
            bridge: seed_bridge(dir_sp.path(), AccountKind::Business, "alice@contoso.com", &[]),
            account_json: json!({ "name": "Docs", "email": "alice@contoso.com", "driveType": "documentLibrary" }),
            events: events.clone(),
        });

        let drive_od = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            folder: PathBuf::from("/Users/alice/Library/CloudStorage/OneDrive-Personal"),
            ..DetectedDrive::default()
        };
        let drive_sp = DetectedDrive {
            kind: Some(DetectedDriveKind::SharePointLibrary),
            label: "Engineering - Documents".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/Users/alice/Library/CloudStorage/OneDrive-SharedLibraries-Contoso"),
            ..DetectedDrive::default()
        };
        let found = OneDriveFound {
            drives: vec![drive_od.clone(), drive_sp.clone()],
            ..OneDriveFound::default()
        };

        let host_od = Arc::new(PipelineTestHost::new("od", dir_od.path().to_path_buf(), events.clone()));
        *host_od.onedrive_status.lock().unwrap() = Some(found.clone());
        *host_od.audit_results.lock().unwrap() = vec![
            (drive_od.folder.clone(), vec!["draft.docx".into(), "notes.md".into()]),
            (drive_sp.folder.clone(), vec!["sp-only.docx".into()]),
        ];
        let host_sp = Arc::new(PipelineTestHost::new("sp", dir_sp.path().to_path_buf(), events.clone()));
        *host_sp.audit_results.lock().unwrap() = vec![(drive_sp.folder.clone(), vec!["sp-only.docx".into()])];

        let outcome = run_migration_pipeline(
            MigrationRunConfig {
                root: None,
                primary_host: host_od.clone(),
                found: Some(found),
                set_launch_at_login: false,
                do_in_place: false,
                allow_stop_onedrive: false,
                migrate_folders: false,
                coordinated_batch_takeover: true,
                take_sync_links: false,
                skip_perms_on_refresh: false,
                parallel_phase2: false,
                progress: None,
                cancel_flag: None,
            },
            vec![
                MigrationTargetSpec {
                    bridge: bridge_od,
                    host: host_od.clone(),
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_od.clone()),
                    takeover_drive: None,
                    is_library: false,
                    account_email: Some("alice@outlook.com".into()),
                    account_personal: Some(true),
                    import_settings: false,
                    enable_folder: true,
                    audit_unsynced: true,
                    copy_unsynced_files: true,
                },
                MigrationTargetSpec {
                    bridge: bridge_sp,
                    host: host_sp.clone(),
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_sp),
                    takeover_drive: None,
                    is_library: true,
                    account_email: Some("alice@contoso.com".into()),
                    account_personal: Some(false),
                    import_settings: false,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
            ],
        )
        .unwrap();

        let MigrationRunOutcome::Completed {
            targets,
            total_unsynced_copied,
            ..
        } = outcome
        else {
            panic!("expected Completed");
        };

        assert_eq!(total_unsynced_copied, 2);
        assert_eq!(
            *host_od.copied_files.lock().unwrap(),
            vec![(drive_od.folder.clone(), vec!["draft.docx".into(), "notes.md".into()])]
        );
        assert!(host_sp.copied_files.lock().unwrap().is_empty());
        let patched_count = targets[0]
            .host_state
            .onedrive
            .as_ref()
            .unwrap()
            .drives
            .iter()
            .find(|d| d.folder == drive_od.folder)
            .unwrap()
            .modified_local_count;
        assert_eq!(patched_count, 2);
    }

    #[test]
    fn batch_pipeline_in_place_stops_onedrive_once_before_takeover() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let dir_1 = tempfile::tempdir().unwrap();
        let dir_2 = tempfile::tempdir().unwrap();

        let bridge_1 = Arc::new(PipelineTestBridge {
            label: "d1".into(),
            bridge: seed_bridge(dir_1.path(), AccountKind::Personal, "alice@outlook.com", &[]),
            account_json: json!({ "name": "Alice", "email": "alice@outlook.com", "driveType": "personal" }),
            events: events.clone(),
        });
        let bridge_2 = Arc::new(PipelineTestBridge {
            label: "d2".into(),
            bridge: seed_bridge(dir_2.path(), AccountKind::Business, "alice@contoso.com", &[]),
            account_json: json!({ "name": "Contoso", "email": "alice@contoso.com", "driveType": "business" }),
            events: events.clone(),
        });

        let mut host_1 = PipelineTestHost::new("d1", dir_1.path().to_path_buf(), events.clone());
        host_1.supports_takeover = true;
        let mut host_2 = PipelineTestHost::new("d2", dir_2.path().to_path_buf(), events.clone());
        host_2.supports_takeover = true;
        let host_1 = Arc::new(host_1);
        let host_2 = Arc::new(host_2);

        let drive_1 = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            folder: PathBuf::from("/tmp/OneDrive-1"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        let drive_2 = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            folder: PathBuf::from("/tmp/OneDrive-2"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };

        let outcome = run_migration_pipeline(
            MigrationRunConfig {
                root: None,
                primary_host: host_1.clone(),
                found: Some(OneDriveFound {
                    running: true,
                    drives: vec![drive_1.clone(), drive_2.clone()],
                    ..OneDriveFound::default()
                }),
                set_launch_at_login: false,
                do_in_place: true,
                allow_stop_onedrive: true,
                migrate_folders: false,
                coordinated_batch_takeover: true,
                take_sync_links: false,
                skip_perms_on_refresh: false,
                parallel_phase2: false,
                progress: None,
                cancel_flag: None,
            },
            vec![
                MigrationTargetSpec {
                    bridge: bridge_1,
                    host: host_1,
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_1.clone()),
                    takeover_drive: Some(drive_1),
                    is_library: false,
                    account_email: Some("alice@outlook.com".into()),
                    account_personal: Some(true),
                    import_settings: false,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
                MigrationTargetSpec {
                    bridge: bridge_2,
                    host: host_2,
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive_2.clone()),
                    takeover_drive: Some(drive_2),
                    is_library: false,
                    account_email: Some("alice@contoso.com".into()),
                    account_personal: Some(false),
                    import_settings: false,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                },
            ],
        )
        .unwrap();

        let MigrationRunOutcome::Completed { targets, .. } = outcome else {
            panic!("expected Completed");
        };
        assert!(targets[0].takeover_summary.is_some());
        assert!(targets[1].takeover_summary.is_some());

        let log = events.lock().unwrap().clone();
        let stop_positions: Vec<usize> = log
            .iter()
            .enumerate()
            .filter_map(|(i, e)| e.ends_with(":stop_onedrive").then_some(i))
            .collect();
        assert_eq!(
            stop_positions.len(),
            1,
            "OneDrive must be stopped exactly once: {log:?}"
        );
        let t1 = log
            .iter()
            .position(|e| e == "d1:takeover_without_stopping(/tmp/OneDrive-1)")
            .unwrap();
        let t2 = log
            .iter()
            .position(|e| e == "d2:takeover_without_stopping(/tmp/OneDrive-2)")
            .unwrap();
        assert!(stop_positions[0] < t1 && stop_positions[0] < t2, "events: {log:?}");
    }
}

#[test]
fn collect_hydrated_parent_dirs_deduplicates_nested_chains_and_skips_root_and_empty_dirs() {
    let dir = tempfile::tempdir().unwrap();
    // Root-level file: root children are always fetched so root does not need a chain.
    std::fs::write(dir.path().join("root.txt"), b"hi").unwrap();
    // Empty folder: no hydrated files inside.
    std::fs::create_dir_all(dir.path().join("Empty")).unwrap();
    // Two hydrated files in the same nested folder: deduplicated to one chain.
    std::fs::create_dir_all(dir.path().join("Projects/2026")).unwrap();
    std::fs::write(dir.path().join("Projects/2026/a.docx"), b"a").unwrap();
    std::fs::write(dir.path().join("Projects/2026/b.docx"), b"b").unwrap();
    // Another branch.
    std::fs::create_dir_all(dir.path().join("Finance")).unwrap();
    std::fs::write(dir.path().join("Finance/q1.xlsx"), b"x").unwrap();

    let mut chains = crate::state::collect_hydrated_parent_dirs(dir.path());
    chains.sort();
    assert_eq!(
        chains,
        vec![
            vec!["Finance".to_owned()],
            vec!["Projects".to_owned(), "2026".to_owned()],
        ]
    );
}
