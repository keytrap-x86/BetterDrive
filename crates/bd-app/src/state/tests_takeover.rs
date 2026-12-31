use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bd_ffi::prefs::Prefs;

use super::migration_match::{
    onedrive_warning_count, show_macos_login_items_button, show_overview_onedrive_card, show_settings_onedrive_section,
    HostTakeoverSnapshot, SetupOutcome,
};
use super::polling::startup_discovery_scope;
use super::{
    AppState, AuthState, DiskUsage, DownloadCheck, FolderList, MigrationState, OneDriveRefreshGate, SetupChoices,
    Status, StorageState, SyncState, TransferState, UpdateState,
};
use crate::host::{
    DetectedDriveKind, Host, OneDriveDiscovery, OneDriveFound, SelectiveSyncExclusion, StubHost, TaskProgressSnapshot,
};
use crate::settings::Settings;

struct MockTakeoverHost {
    folder_enabled: Option<bool>,
    folder_name: Option<String>,
    folder_path: Option<PathBuf>,
    onedrive: Option<OneDriveFound>,
    onedrive_stopped: bool,
    takeover_active: bool,
}

static PROFILE_IO_CALLS: AtomicUsize = AtomicUsize::new(0);

impl crate::profile_import::System for MockTakeoverHost {
    fn inspect(&self) -> Result<crate::profile_import::Environment, String> {
        PROFILE_IO_CALLS.fetch_add(1, Ordering::SeqCst);
        Err("unexpected folder operation during setup".into())
    }
    fn redirect(
        &self,
        _: bd_ffi::known_folders::Folder,
        _: &std::path::Path,
        _: &std::path::Path,
    ) -> Result<(), String> {
        PROFILE_IO_CALLS.fetch_add(1, Ordering::SeqCst);
        Err("unexpected folder operation during setup".into())
    }
    fn hydrate(
        &self,
        _: &std::path::Path,
        _: &std::sync::atomic::AtomicBool,
        _: &crate::host::TaskProgress,
    ) -> Result<(), String> {
        PROFILE_IO_CALLS.fetch_add(1, Ordering::SeqCst);
        Err("unexpected folder operation during setup".into())
    }
}

impl super::EngineClient for MockTakeoverHost {
    fn call_raw(&self, _: &str) -> String {
        PROFILE_IO_CALLS.fetch_add(1, Ordering::SeqCst);
        serde_json::json!({"error":"unexpected engine call during setup"}).to_string()
    }
}

impl Host for MockTakeoverHost {
    fn profile_import(&self) -> Option<&dyn crate::profile_import::System> {
        Some(self)
    }
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(std::env::temp_dir())
    }
    fn client_id(&self) -> String {
        "test-client".into()
    }
    fn version(&self) -> String {
        "0.0.0-test".into()
    }
    fn file_manager(&self) -> &'static str {
        "File Explorer"
    }
    fn folder_enabled(&self) -> Option<bool> {
        self.folder_enabled
    }
    fn set_folder(&self, _enabled: bool) -> Result<(), String> {
        Ok(())
    }
    fn signal(&self) {}
    fn folder_name(&self) -> Option<String> {
        self.folder_name.clone()
    }
    fn folder_path(&self) -> Option<PathBuf> {
        self.folder_path.clone()
    }
    fn find_onedrive(&self) -> Option<OneDriveFound> {
        self.onedrive.clone()
    }
    fn onedrive_stopped(&self) -> bool {
        self.onedrive_stopped
    }
    fn takeover_active(&self) -> bool {
        self.takeover_active
    }
    fn updates_available(&self) -> bool {
        false
    }
    fn check_updates(&self) {}
    fn launch_at_login(&self) -> bool {
        false
    }
    fn set_launch_at_login(&self, _wanted: bool) -> Result<bool, String> {
        Ok(false)
    }
    fn set_menu(&self, _summary: &str, _alert: bool, _paused: bool) {}
}

fn test_app_state(host: Arc<dyn Host>) -> AppState {
    AppState {
        host,
        bridge: None,
        closed: false,
        settings: Settings::default(),
        status: Status::info("idle"),
        busy: false,
        auth: AuthState {
            signed_in: true,
            sign_in_seq: 0,
            login_code: None,
            login_uri: None,
            login_gen: 0,
            login_hint: None,
            secondary: false,
            library: false,
            unlinked: false,
            account: None,
            data_path: "".into(),
            shared_dir: None,
        },
        sync: SyncState {
            last_sync: None,
            refusals: Vec::new(),
            last_refusal_sig: None,
            notice: None,
            activity: Arc::new(bd_activity::Snapshot::default()),
            logs: Arc::new(Vec::new()),
            log_seq: 0,
            folder_enabled: Some(true),
            folder_name: Some("OldFolder".into()),
            folder_place: Some("/old/place".into()),
            place_changed: false,
            reading_items: 0,
            reading_total: 0,
            total_items: None,
            total_items_in_flight: false,
        },
        transfers: TransferState {
            prefs: Arc::new(Prefs::default()),
            prefs_generation: 0,
            prefs_in_flight: 0,
            top_folders: FolderList::Idle,
            paused_notice: None,
        },
        storage: StorageState {
            frees_files: false,
            on_demand_actions: false,
            download_check: DownloadCheck::Idle,
            download_check_gen: 0,
            downloading_all: false,
            cancelling_download_all: false,
            download_all_cancel: None,
            freeing_space: false,
            op_progress: TaskProgressSnapshot::default(),
            disk_usage: DiskUsage::Idle,
            disk_usage_gen: 0,
            disk_usage_in_flight: false,
            last_disk_usage_at: None,
        },
        updates: UpdateState {
            launch_at_login: false,
            updates_available: false,
            version: "0.0.0-test".into(),
            new_version: None,
            checking_updates: false,
            updating: false,
            update_asked: false,
            update_note: None,
            manual_updates: false,
            unseen_crash: None,
        },
        migration: MigrationState {
            profiles: Default::default(),
            onedrive: None,
            onedrive_refresh: OneDriveRefreshGate::default(),
            onedrive_stopped: false,
            supports_profile_migration: false,
            supports_in_place_takeover: true,
            takeover_active: false,
            migrated_folders: Vec::new(),
            setup: SetupChoices::default(),
        },
    }
}

#[test]
fn setup_offers_windows_folders_only_for_a_mounted_personal_or_work_drive() {
    use super::profiles::Step;
    for (enabled, library, signed_in, real_bridge, offered) in [
        (true, false, true, true, true),
        (true, true, true, true, false),
        (false, false, true, true, false),
        (true, false, false, true, false),
        (true, false, true, false, false),
    ] {
        let host = Arc::new(MockTakeoverHost {
            folder_enabled: Some(enabled),
            folder_name: Some("BetterDrive".into()),
            folder_path: None,
            onedrive: None,
            onedrive_stopped: false,
            takeover_active: false,
        });
        let mut state = test_app_state(host.clone());
        state.auth.signed_in = signed_in;
        state.auth.library = library;
        if real_bridge {
            state.bridge = Some(host.clone());
        }
        state.apply_setup_outcome(SetupOutcome::Completed {
            launch: true,
            loaded_account: None,
            prefs: Prefs::default(),
            host_state: HostTakeoverSnapshot::capture(host.as_ref()),
            migrated_folders: Vec::new(),
            takeover_notice: None,
            migrate_result: None,
            unsynced_result: None,
            onedrive_err: None,
            onedrive_kept_running: false,
            synced_items: 0,
        });
        assert!(state.settings.onboarded);
        assert_eq!(matches!(state.migration.profiles.step, Step::Open), offered);
        assert_eq!(state.migration.profiles.onboarding, offered);
        assert!(state.migration.profiles.selected.is_empty());
        assert_eq!(PROFILE_IO_CALLS.load(Ordering::SeqCst), 0);
        assert_eq!(state.supports_profile_import(), !library && signed_in && real_bridge);
    }
}

#[test]
fn sharepoint_can_compare_folder_sizes_but_never_confirm_an_import() {
    use super::profiles::Step;
    use crate::profile_import::{Availability, Request, Row, SpaceCheck};
    use bd_ffi::known_folders::Folder;

    let host = Arc::new(MockTakeoverHost {
        folder_enabled: Some(true),
        folder_name: Some("Shared Documents".into()),
        folder_path: None,
        onedrive: None,
        onedrive_stopped: false,
        takeover_active: false,
    });
    let mut state = test_app_state(host.clone());
    state.auth.signed_in = true;
    state.auth.library = true;
    state.bridge = Some(host);
    state.migration.profiles.step = Step::Open;
    assert!(matches!(state.profile_request(), Some(Request::List)));
    let profile = &mut state.migration.profiles;
    profile.step = Step::Choose;
    profile.rows.push(Row {
        folder: Folder::Documents,
        path: Some("Documents".into()),
        availability: Availability::Local,
    });
    profile.selected.push(Folder::Documents);
    profile.space = Some(Ok(SpaceCheck::default()));
    assert!(matches!(profile.next_request(), Some(Request::Preview { .. })));
    assert!(state.profile_request().is_none());
    assert!(!state.supports_profile_import());
}

#[test]
fn finish_setup_takeover_failure_syncs_host_state_and_keeps_unboarded() {
    let expected_od = OneDriveFound {
        running: false,
        autostart: false,
        accounts: vec!["alice@acme.com".into()],
        ..OneDriveFound::default()
    };
    let host: Arc<dyn Host> = Arc::new(MockTakeoverHost {
        folder_enabled: Some(false),
        folder_name: Some("BetterDrive".into()),
        folder_path: Some(PathBuf::from("/home/alice/BetterDrive")),
        onedrive: Some(expected_od.clone()),
        onedrive_stopped: true,
        takeover_active: true,
    });
    let mut state = test_app_state(host.clone());
    assert!(!state.settings.onboarded);

    let status = state.apply_setup_outcome(SetupOutcome::TakeoverFailed {
        error: "locked file (failed to restore OneDrive: access denied)".into(),
        host_state: HostTakeoverSnapshot::capture(host.as_ref()),
    });

    assert!(status.failed);
    assert!(status.text.contains("locked file"));
    assert!(
        !state.settings.onboarded,
        "failed takeover must keep settings.onboarded false"
    );
    assert_eq!(state.sync.folder_enabled, Some(false));
    assert_eq!(state.sync.folder_name.as_deref(), Some("BetterDrive"));
    assert_eq!(state.sync.folder_place.as_deref(), Some("/home/alice"));
    assert_eq!(state.migration.onedrive, Some(expected_od));
    assert!(state.migration.onedrive_stopped);
    assert!(state.migration.takeover_active);
}

#[test]
fn finish_setup_guardrail_never_stops_onedrive_or_takes_over_on_unconfirmed_partial_selection() {
    use crate::host::DetectedDrive;
    use crate::migration_tx::plan_single_drive_delegation;
    use crate::state::Account;

    let d1 = DetectedDrive {
        kind: Some(DetectedDriveKind::Personal),
        label: "OneDrive - Personal".into(),
        email: Some("alice@outlook.com".into()),
        cid: Some("0123456789abcdef".into()),
        folder: PathBuf::from("/home/alice/OneDrive"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };
    let d2 = DetectedDrive {
        kind: Some(DetectedDriveKind::Business),
        label: "OneDrive - Contoso".into(),
        email: Some("alice@contoso.com".into()),
        tenant_id: Some("11111111-1111-1111-1111-111111111111".into()),
        folder: PathBuf::from("/home/alice/OneDrive - Contoso"),
        can_take_over_in_place: true,
        ..DetectedDrive::default()
    };

    let host: Arc<dyn Host> = Arc::new(MockTakeoverHost {
        folder_enabled: Some(false),
        folder_name: Some("BetterDrive".into()),
        folder_path: Some(PathBuf::from("/home/alice/BetterDrive")),
        onedrive: Some(OneDriveFound {
            running: true,
            autostart: true,
            drives: vec![d1.clone(), d2],
            ..OneDriveFound::default()
        }),
        onedrive_stopped: false,
        takeover_active: false,
    });
    let mut state = test_app_state(host);
    state.auth.account = Some(Account {
        email: "alice@outlook.com".into(),
        personal: true,
        drive_id: Some("0123456789abcdef".into()),
        ..Account::default()
    });
    state.migration.onedrive = state.host.find_onedrive();
    let choices = SetupChoices {
        folder: true,
        take_over_in_place: true,
        stop_onedrive: true,
        ..SetupChoices::default()
    };

    // 1 of 2 selected without confirm_stop_with_unselected: neither takeover nor stop_onedrive.
    let g_one_partial = plan_single_drive_delegation(std::slice::from_ref(&d1), false, false).unwrap();
    let (takeover_1, stop_1) = state.resolve_single_drive_setup_decisions(choices, Some(&g_one_partial));
    assert!(
        takeover_1.is_none(),
        "partial 1-of-2 must not trigger in-place takeover"
    );
    assert!(!stop_1, "partial 1-of-2 must not stop OneDrive");

    // 0 of 2 selected without confirm_stop_with_unselected: neither takeover nor stop_onedrive.
    let g_zero_partial = plan_single_drive_delegation(&[], false, false).unwrap();
    let (takeover_0, stop_0) = state.resolve_single_drive_setup_decisions(choices, Some(&g_zero_partial));
    assert!(
        takeover_0.is_none(),
        "partial 0-of-2 must not trigger in-place takeover"
    );
    assert!(!stop_0, "partial 0-of-2 must not stop OneDrive");

    // 1 of 2 selected WITH confirm_stop_with_unselected: in-place takeover is allowed.
    let g_confirmed = plan_single_drive_delegation(std::slice::from_ref(&d1), false, true).unwrap();
    let (takeover_ok, _stop_ok) = state.resolve_single_drive_setup_decisions(choices, Some(&g_confirmed));
    assert_eq!(takeover_ok, Some(d1));
}

#[test]
fn onedrive_refresh_gate_deduplicates_and_discards_stale_results() {
    let mut gate = OneDriveRefreshGate::default();
    let t1 = gate.try_begin().expect("first refresh should start");
    assert!(gate.try_begin().is_none(), "overlapping refresh must be skipped");
    assert!(gate.finish(t1), "matching token should complete");

    let t2 = gate.try_begin().expect("new refresh should start after completion");
    // An explicit mutation (e.g. stop_onedrive) supersedes the in-flight probe.
    gate.supersede();
    assert!(!gate.finish(t2), "superseded refresh must be ignored");

    let t3 = gate.try_begin().expect("refresh should start after supersede");
    assert!(gate.try_begin().is_none());
    assert!(!gate.finish(t2), "stale token must not clear active refresh");
    assert!(gate.try_begin().is_none(), "active refresh must remain in flight");
    assert!(gate.finish(t3));
}

#[test]
fn startup_discovery_scope_routes_only_first_run_onboarding_to_full_audit() {
    assert_eq!(
        startup_discovery_scope(false, false, false),
        Some(OneDriveDiscovery::WithDriveAudit)
    );
    assert_eq!(
        startup_discovery_scope(false, false, true),
        Some(OneDriveDiscovery::StatusOnly)
    );
    assert_eq!(
        startup_discovery_scope(false, true, false),
        Some(OneDriveDiscovery::StatusOnly)
    );
    assert_eq!(startup_discovery_scope(true, false, false), None);
    assert_eq!(startup_discovery_scope(true, false, true), None);
}

#[test]
fn host_status_probe_defaults_to_find_onedrive_and_supports_lightweight_override() {
    let stub = StubHost {
        data_dir: std::env::temp_dir(),
    };
    assert_eq!(stub.find_onedrive(), None);
    assert_eq!(stub.find_onedrive_status(), None);

    struct CountingHost {
        full_calls: AtomicUsize,
        status_calls: AtomicUsize,
    }
    impl Host for CountingHost {
        fn data_dir(&self) -> Result<PathBuf, String> {
            Ok(std::env::temp_dir())
        }
        fn client_id(&self) -> String {
            String::new()
        }
        fn version(&self) -> String {
            String::new()
        }
        fn file_manager(&self) -> &'static str {
            "Files"
        }
        fn folder_enabled(&self) -> Option<bool> {
            None
        }
        fn set_folder(&self, _: bool) -> Result<(), String> {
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
        fn set_launch_at_login(&self, v: bool) -> Result<bool, String> {
            Ok(v)
        }
        fn set_menu(&self, _: &str, _: bool, _: bool) {}
        fn find_onedrive(&self) -> Option<OneDriveFound> {
            self.full_calls.fetch_add(1, Ordering::SeqCst);
            Some(OneDriveFound {
                running: true,
                ..OneDriveFound::default()
            })
        }
        fn find_onedrive_status(&self) -> Option<OneDriveFound> {
            self.status_calls.fetch_add(1, Ordering::SeqCst);
            Some(OneDriveFound {
                running: true,
                ..OneDriveFound::default()
            })
        }
    }

    let host = CountingHost {
        full_calls: AtomicUsize::new(0),
        status_calls: AtomicUsize::new(0),
    };
    assert!(host.find_onedrive_status().is_some());
    assert_eq!(host.status_calls.load(Ordering::SeqCst), 1);
    assert_eq!(host.full_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn onedrive_warning_count_tracks_active_app_and_redirected_folders() {
    assert_eq!(onedrive_warning_count(None, true), 0);

    let idle = OneDriveFound::default();
    assert_eq!(onedrive_warning_count(Some(&idle), true), 0);

    let running_only = OneDriveFound {
        running: true,
        ..Default::default()
    };
    assert_eq!(onedrive_warning_count(Some(&running_only), true), 1);

    let autostart_only = OneDriveFound {
        autostart: true,
        ..Default::default()
    };
    assert_eq!(onedrive_warning_count(Some(&autostart_only), false), 1);

    let redirected_only = OneDriveFound {
        redirected: vec!["Desktop".into(), "Documents".into()],
        ..Default::default()
    };
    assert_eq!(onedrive_warning_count(Some(&redirected_only), true), 1);
    assert_eq!(onedrive_warning_count(Some(&redirected_only), false), 0);

    let both = OneDriveFound {
        running: true,
        autostart: true,
        redirected: vec!["Desktop".into()],
        ..Default::default()
    };
    assert_eq!(onedrive_warning_count(Some(&both), true), 2);
    assert_eq!(onedrive_warning_count(Some(&both), false), 1);
}

#[test]
fn overview_onedrive_card_respects_warnings_and_session_dismissal() {
    let settled = OneDriveFound::default();
    assert!(!show_overview_onedrive_card(None, true, false));
    assert!(!show_overview_onedrive_card(Some(&settled), true, false));

    let active = OneDriveFound {
        running: true,
        redirected: vec!["Documents".into()],
        ..Default::default()
    };
    assert!(show_overview_onedrive_card(Some(&active), true, false));
    // Dismissing hides the Overview card without affecting the warning count or Settings section.
    assert!(!show_overview_onedrive_card(Some(&active), true, true));
    assert_eq!(onedrive_warning_count(Some(&active), true), 2);
    assert!(show_settings_onedrive_section(Some(&active), false, true, &[]));
}

#[test]
fn settings_onedrive_section_visibility_covers_install_takeover_and_migrated() {
    assert!(!show_settings_onedrive_section(None, false, true, &[]));
    assert!(show_settings_onedrive_section(
        Some(&OneDriveFound::default()),
        false,
        false,
        &[]
    ));
    assert!(show_settings_onedrive_section(None, true, false, &[]));
    let migrated = vec!["Desktop".to_string()];
    assert!(show_settings_onedrive_section(None, false, true, &migrated));
    assert!(!show_settings_onedrive_section(None, false, false, &migrated));
}

#[test]
fn macos_login_items_button_visibility_requires_macos_and_onedrive() {
    let installed = OneDriveFound::default();
    assert!(show_macos_login_items_button(Some(&installed), true));
    assert!(!show_macos_login_items_button(None, true));
    assert!(!show_macos_login_items_button(Some(&installed), false));
    assert!(!show_macos_login_items_button(None, false));
}

#[test]
fn selective_sync_matching_is_account_scoped() {
    let found = OneDriveFound {
        selective_sync_exclusions: vec![
            SelectiveSyncExclusion {
                account_email: Some("alice@outlook.com".into()),
                account_kind: Some(DetectedDriveKind::Personal),
                item_id: Some("CID!101".into()),
                relative_path: Some("Photos".into()),
            },
            SelectiveSyncExclusion {
                account_email: Some("alice@acme.com".into()),
                account_kind: Some(DetectedDriveKind::Business),
                item_id: None,
                relative_path: Some("Archive".into()),
            },
            SelectiveSyncExclusion {
                account_email: Some("alice@acme.com".into()),
                account_kind: Some(DetectedDriveKind::Business),
                item_id: None,
                relative_path: Some("Old/2023".into()),
            },
        ],
        ..OneDriveFound::default()
    };

    let personal = found.selective_sync_exclusions_for(Some("ALICE@OUTLOOK.COM"), Some(true));
    assert_eq!(personal.len(), 1);
    assert_eq!(personal[0].relative_path.as_deref(), Some("Photos"));

    let business = found.selective_sync_exclusions_for(Some("alice@acme.com"), Some(false));
    assert_eq!(business.len(), 2);

    // Unrelated account must never inherit another account's exclusions.
    let other = found.selective_sync_exclusions_for(Some("bob@other.com"), Some(false));
    assert!(other.is_empty());
}

#[test]
fn onedrive_refresh_gate_supports_two_phase_progressive_updates() {
    let mut gate = OneDriveRefreshGate::default();
    let token = gate.try_begin().expect("first probe starts");
    assert!(gate.is_current(token), "Phase 1 sees active token");
    assert!(gate.try_begin().is_none(), "still in flight until Phase 2 calls finish");
    assert!(gate.finish(token), "Phase 2 completes the same token");
    assert!(!gate.is_current(token), "completed token is no longer current");

    let token2 = gate.try_begin().expect("second probe starts");
    gate.supersede();
    assert!(!gate.is_current(token2), "superseded Phase 1 must be ignored");
    assert!(!gate.finish(token2), "superseded Phase 2 must be ignored");
}
