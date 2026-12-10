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
