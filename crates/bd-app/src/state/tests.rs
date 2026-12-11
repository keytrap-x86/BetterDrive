use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use bd_activity::{Kind, Running, Snapshot};
use bd_ffi::prefs::Prefs;
use gpui_kit::SharedString;
use serde_json::{json, Value};

use crate::host::{StubHost, TaskProgress, TaskProgressSnapshot};

use super::engine::{call, call_detailed, EngineClient};
use super::sync::read_remote;
use super::transfers::save_prefs_via_engine;
use super::types::{clean_reason_detail, parse_refusals};
use super::{
    Account, AppState, DiskUsage, DownloadCheck, DownloadEstimate, FolderList, Status, TopFolder, TransferState,
};

struct FakeEngine {
    responses: Mutex<VecDeque<String>>,
    requests: Mutex<Vec<Value>>,
}

impl FakeEngine {
    fn with_responses(responses: Vec<Value>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().map(|v| v.to_string()).collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn recorded(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }
}

impl EngineClient for FakeEngine {
    fn call_raw(&self, request: &str) -> String {
        if let Ok(val) = serde_json::from_str::<Value>(request) {
            self.requests.lock().unwrap().push(val);
        }
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| json!({ "ok": null }).to_string())
    }
}

fn demo_state_with_engine(engine: Option<Arc<dyn EngineClient>>) -> AppState {
    let mut state = AppState::demo(
        Arc::new(StubHost {
            data_dir: std::env::temp_dir(),
        }),
        false,
    );
    state.bridge = engine;
    state.sync.activity = Arc::new(Snapshot::default());
    state.busy = false;
    state.storage.downloading_all = false;
    state.storage.cancelling_download_all = false;
    state.storage.freeing_space = false;
    state.sync.reading_items = 0;
    state.sync.reading_total = 0;
    state
}

#[test]
fn cleans_graph_html_and_json_error_details() {
    let html = "Graph response 411: <!DOCTYPE HTML><HTML><HEAD><TITLE>Length Required</TITLE></HEAD></HTML>";
    assert_eq!(clean_reason_detail(html).as_deref(), Some("HTTP 411: Length Required"));

    let json = r#"Graph response 400: {"error":{"code":"invalidRequest","message":"The name is invalid"}}"#;
    assert_eq!(
        clean_reason_detail(json).as_deref(),
        Some("HTTP 400: The name is invalid")
    );

    assert_eq!(clean_reason_detail("   "), None);
}

#[test]
fn download_estimate_reports_fit_margin_and_shortage() {
    const GB: u64 = 1024 * 1024 * 1024;

    let comfortable = DownloadEstimate {
        total_bytes: 20 * GB,
        file_count: 100,
        disk_free: Some(100 * GB),
    };
    assert_eq!(comfortable.fits(), Some(true));
    assert_eq!(comfortable.remaining_after(), Some(80 * GB));
    assert_eq!(comfortable.shortage(), None);
    assert!(!comfortable.low_margin());

    let tight = DownloadEstimate {
        total_bytes: 20 * GB,
        file_count: 100,
        disk_free: Some(22 * GB),
    };
    assert_eq!(tight.fits(), Some(true));
    assert_eq!(tight.remaining_after(), Some(2 * GB));
    assert!(tight.low_margin());

    let too_big = DownloadEstimate {
        total_bytes: 120 * GB,
        file_count: 500,
        disk_free: Some(80 * GB),
    };
    assert_eq!(too_big.fits(), Some(false));
    assert_eq!(too_big.remaining_after(), None);
    assert_eq!(too_big.shortage(), Some(40 * GB));
    assert!(!too_big.low_margin());

    let unknown_disk = DownloadEstimate {
        total_bytes: 20 * GB,
        file_count: 50,
        disk_free: None,
    };
    assert_eq!(unknown_disk.fits(), None);
    assert_eq!(unknown_disk.remaining_after(), None);
    assert_eq!(unknown_disk.shortage(), None);

    // Current temp dir should yield a positive available disk size on supported OSes.
    assert!(crate::host::available_disk_space_at(&std::env::temp_dir()).is_some());
}

#[test]
fn task_progress_prefers_bytes_then_files_then_indeterminate() {
    let p = TaskProgress::with_totals(10, 1_000);
    p.update(2, 250, "report.pdf");
    let snap = p.snapshot();
    assert_eq!(snap.percent(), Some(25.0));
    assert_eq!(snap.current_name, "report.pdf");

    let by_files = TaskProgress::with_totals(4, 0);
    by_files.update(3, 0, "");
    assert_eq!(by_files.snapshot().percent(), Some(75.0));

    let unknown = TaskProgress::default();
    assert_eq!(unknown.snapshot().percent(), None);
}

#[test]
fn parse_refusals_extracts_fields_and_reverse_indexed_keys() {
    let raw = vec![
        json!({
            "when": 1_700_000_000.0,
            "action": "create_file",
            "what": "Docs/report?.txt",
            "code": "bad_name",
            "reason": "illegal char",
        }),
        json!({
            "when": 1_700_000_060.0,
            "action": "replace",
            "what": "Shared/plan.docx",
            "code": "access_denied",
            "reason": "",
        }),
    ];
    let parsed = parse_refusals(&raw);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].what(), "Docs/report?.txt");
    assert_eq!(parsed[0].code(), "bad_name");
    assert!(parsed[0].key.starts_with("2-"));
    assert_eq!(parsed[1].what(), "Shared/plan.docx");
    assert_eq!(parsed[1].code(), "access_denied");
    assert!(parsed[1].key.starts_with("1-"));
}

#[test]
fn preference_generation_guards_against_stale_saves_and_rolls_back_on_error() {
    let mut transfers = TransferState {
        prefs: Arc::new(Prefs::default()),
        prefs_generation: 0,
        prefs_in_flight: 0,
        top_folders: FolderList::Loaded(vec![
            TopFolder {
                id: "f1".into(),
                name: "Docs".into(),
                shown: true,
            },
            TopFolder {
                id: "f2".into(),
                name: "Archive".into(),
                shown: true,
            },
        ]),
        paused_notice: None,
    };

    // Generation 1 pauses syncing; generation 2 unpauses and hides folder f2.
    let gen1 = transfers.begin_pref_change(|p| p.paused = true);
    transfers.prefs_in_flight += 1;
    let gen2 = transfers.begin_pref_change(|p| {
        p.paused = false;
        p.hidden_folders.push("f2".into());
    });
    transfers.prefs_in_flight += 1;
    assert_ne!(gen1, gen2);

    // A stale Ok response from gen1 must NOT overwrite gen2's state.
    let stale_reply = Prefs {
        paused: true,
        ..Prefs::default()
    };
    assert!(transfers
        .finish_pref_save(gen1, Ok(stale_reply), || Arc::new(Prefs::default()))
        .is_ok());
    assert!(!transfers.prefs.paused);
    assert_eq!(transfers.prefs.hidden_folders, vec!["f2".to_string()]);
    assert_eq!(transfers.prefs_in_flight, 1);

    // An error on gen2 rolls back prefs and syncs top_folders `shown` flags.
    let actual_disk_prefs = Prefs {
        paused: false,
        hidden_folders: vec!["f1".into()],
        ..Prefs::default()
    };
    let err = transfers.finish_pref_save(gen2, Err("disk full".into()), || Arc::new(actual_disk_prefs.clone()));
    assert_eq!(err.unwrap_err(), "disk full");
    assert_eq!(transfers.prefs_in_flight, 0);
    assert_eq!(*transfers.prefs, actual_disk_prefs);
    if let FolderList::Loaded(folders) = &transfers.top_folders {
        assert!(!folders[0].shown);
        assert!(folders[1].shown);
    } else {
        panic!("expected loaded folders");
    }
}

#[test]
fn sync_overview_covers_bulk_transfer_read_busy_and_idle_branches() {
    let mut state = demo_state_with_engine(None);

    // 1. Idle -> None
    assert!(state.sync_overview().is_none());

    // 2. Busy fallback
    state.busy = true;
    state.status = Status::info("Working...");
    let busy_ov = state.sync_overview().expect("busy overview");
    assert_eq!(busy_ov.title.as_ref(), "Working...");
    assert!(busy_ov.percent.is_none());
    assert!(!busy_ov.cancellable);
    state.busy = false;

    // 3. File-list read progress (OneDrive & SharePoint)
    state.sync.reading_items = 50;
    state.sync.reading_total = 100;
    let read_ov = state.sync_overview().expect("reading overview");
    assert_eq!(read_ov.percent, Some(50.0));
    assert!(read_ov.detail.as_deref().unwrap_or("").contains("50%"));
    assert!(!read_ov.show_activity_link);
    state.auth.library = true;
    let sp_ov = state.sync_overview().expect("sharepoint reading overview");
    assert_eq!(sp_ov.percent, Some(50.0));
    state.auth.library = false;
    state.sync.reading_items = 0;
    state.sync.reading_total = 0;

    // 4. Active file transfers
    Arc::make_mut(&mut state.sync.activity).running.push(Running {
        id: 1,
        account: String::new(),
        kind: Kind::Upload,
        what: "Docs/Quarterly.xlsx".into(),
        done: 500,
        total: 1_000,
        seconds: 1,
    });
    let xfer_ov = state.sync_overview().expect("transfer overview");
    assert!(xfer_ov.title.contains("Quarterly.xlsx"));
    assert_eq!(xfer_ov.percent, Some(50.0));
    assert!(xfer_ov.show_activity_link);
    assert!(!xfer_ov.cancellable);

    // 5. Freeing space takes priority over file transfers
    state.storage.freeing_space = true;
    state.storage.op_progress = TaskProgressSnapshot {
        files_done: 3,
        total_files: 6,
        bytes_done: 1024,
        total_bytes: 0,
        current_name: String::new(),
    };
    let free_ov = state.sync_overview().expect("freeing overview");
    assert_eq!(free_ov.percent, Some(50.0));
    assert!(!free_ov.cancellable);

    // 6. Download all takes highest priority and is cancellable
    state.storage.downloading_all = true;
    state.storage.op_progress = TaskProgressSnapshot {
        files_done: 1,
        total_files: 4,
        bytes_done: 250,
        total_bytes: 1_000,
        current_name: "Deck.pptx".into(),
    };
    let dl_ov = state.sync_overview().expect("download all overview");
    assert!(dl_ov.title.contains("Deck.pptx"));
    assert_eq!(dl_ov.percent, Some(25.0));
    assert!(dl_ov.cancellable);
}

#[test]
fn engine_client_backs_status_refusals_refresh_and_pref_save_transitions() {
    let fake = Arc::new(FakeEngine::with_responses(vec![
        json!({ "ok": { "signedIn": true, "ready": true, "itemCount": 42 } }),
        json!({
            "ok": [
                {
                    "when": 1_700_000_000.0,
                    "action": "upload",
                    "what": "bad?.txt",
                    "code": "bad_name",
                    "reason": "invalid"
                }
            ]
        }),
        json!({ "ok": { "upserted": 5, "deleted": 1 } }),
        json!({ "ok": { "paused": true, "exclude": ["*.tmp"], "download_limit_kbps": 512, "upload_limit_kbps": 256, "hidden_folders": [] } }),
        json!({ "error": "needs consent", "code": "needs_sharepoint_consent" }),
    ]));

    let mut state = demo_state_with_engine(Some(fake.clone()));
    state.auth.signed_in = false;
    state.sync.refusals.clear();
    state.sync.reading_total = 0;

    // 1. load_status updates signed_in and idle status via EngineClient
    state.load_status();
    assert!(state.auth.signed_in);
    assert!(!state.status.failed);

    // 2. load_refusals parses refusals from EngineClient
    state.load_refusals();
    assert_eq!(state.sync.refusals.len(), 1);
    assert_eq!(state.sync.refusals[0].what(), "bad?.txt");

    // 3. read_remote returns (upserted, deleted) through EngineClient
    let counts = read_remote(
        fake.as_ref(),
        &StubHost {
            data_dir: std::env::temp_dir(),
        },
    )
    .expect("refresh succeeds");
    assert_eq!(counts, (5, 1));

    // 4. save_prefs_via_engine round-trips Prefs through EngineClient
    let wanted = Prefs {
        paused: true,
        exclude: vec!["*.tmp".into()],
        download_limit_kbps: 512,
        upload_limit_kbps: 256,
        ..Prefs::default()
    };
    let saved = save_prefs_via_engine(fake.as_ref(), &wanted).expect("prefs saved");
    assert_eq!(saved, wanted);

    // 5. call_detailed surfaces structured (code, message) errors
    let err = call_detailed(fake.as_ref(), "library_drive", json!({ "link": "https://example" }))
        .expect_err("expected structured error");
    assert_eq!(err.0, "needs_sharepoint_consent");
    assert_eq!(err.1, "needs consent");

    // Verify all 5 ops were dispatched cleanly
    let ops: Vec<String> = fake
        .recorded()
        .into_iter()
        .filter_map(|v| v["op"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(ops, vec!["status", "refusals", "refresh", "set_prefs", "library_drive"]);

    // Verify call() on an empty/default response returns Ok(Null)
    assert_eq!(call(fake.as_ref(), "noop", json!({})), Ok(Value::Null));
    let _ = (
        Account::default(),
        DiskUsage::Idle,
        DownloadCheck::Idle,
        SharedString::from("ok"),
    );
}

#[test]
fn resolve_local_path_rejects_traversal_and_unsafe_segments() {
    use super::sync::resolve_local_path;

    let root = std::path::PathBuf::from("/sync/root");
    for bad in [
        "..",
        ".",
        "../../canary.txt",
        "..\\canary.txt",
        "Documents/../secret.txt",
        "Documents\\..\\secret.txt",
        "C:canary.txt",
        "Documents/C:canary.txt",
        "Documents/file\0.txt",
    ] {
        assert_eq!(
            resolve_local_path(Some(root.clone()), bad),
            None,
            "expected None for {bad:?}"
        );
    }
    assert_eq!(resolve_local_path(None, "Documents/report.docx"), None);
    assert_eq!(
        resolve_local_path(Some(root.clone()), "Documents/report.docx"),
        Some(root.join("Documents").join("report.docx"))
    );
    assert_eq!(resolve_local_path(Some(root.clone()), ""), Some(root));
}

#[test]
fn migration_outcome_formats_full_migration_with_and_without_copied_files() {
    use super::migration::{format_migration_outcome, MigrationOutcome};
    use super::types::format_profile_folders;
    use crate::host::MigrationReport;
    use rust_i18n::t;

    let no_copies = Ok(MigrationReport {
        migrated: vec!["Desktop".into(), "Documents".into()],
        copied_files: 0,
        skipped: Vec::new(),
        failed_files: Vec::new(),
    });
    let expected_names = format_profile_folders(&["Desktop".into(), "Documents".into()]);
    assert_eq!(
        format_migration_outcome(Some(&no_copies), None, None, false),
        MigrationOutcome {
            status: Some(t!("status.folders_migrated", folders = expected_names.clone()).into_owned()),
            error: None,
        }
    );

    let with_copies = Ok(MigrationReport {
        migrated: vec!["Desktop".into(), "Documents".into()],
        copied_files: 7,
        skipped: Vec::new(),
        failed_files: Vec::new(),
    });
    assert_eq!(
        format_migration_outcome(Some(&with_copies), None, None, false),
        MigrationOutcome {
            status: Some(
                t!(
                    "status.folders_migrated_copied",
                    folders = expected_names,
                    copied = 7u64
                )
                .into_owned()
            ),
            error: None,
        }
    );
}

#[test]
fn migration_outcome_surfaces_all_skipped_reasons_and_kept_running_warning() {
    use super::migration::format_migration_outcome;
    use super::types::{format_profile_folders, profile_folder_label};
    use crate::host::MigrationReport;
    use rust_i18n::t;

    let partial = Ok(MigrationReport {
        migrated: vec!["Desktop".into()],
        copied_files: 3,
        skipped: vec![
            ("Documents".into(), "permission denied".into()),
            ("Pictures".into(), "path locked".into()),
        ],
        failed_files: Vec::new(),
    });
    let outcome = format_migration_outcome(Some(&partial), None, None, true);
    let expected_names = format_profile_folders(&["Desktop".into()]);
    assert_eq!(
        outcome.status,
        Some(
            t!(
                "status.folders_migrated_copied",
                folders = expected_names,
                copied = 3u64
            )
            .into_owned()
        )
    );
    let expected_error = [
        format!("{}: permission denied", profile_folder_label("Documents")),
        format!("{}: path locked", profile_folder_label("Pictures")),
        t!("error.onedrive_kept_running").into_owned(),
    ]
    .join(" · ");
    assert_eq!(outcome.error, Some(expected_error));
}

#[test]
fn migration_outcome_warns_on_zero_folder_unmatched_report() {
    use super::migration::format_migration_outcome;
    use crate::host::MigrationReport;
    use rust_i18n::t;

    let empty = Ok(MigrationReport::default());

    let settings_outcome = format_migration_outcome(Some(&empty), None, None, false);
    assert_eq!(settings_outcome.status, None);
    assert_eq!(
        settings_outcome.error,
        Some(t!("error.migration_no_folders").into_owned())
    );

    let setup_outcome = format_migration_outcome(Some(&empty), None, None, true);
    assert_eq!(setup_outcome.status, None);
    assert_eq!(
        setup_outcome.error,
        Some(
            [
                t!("error.migration_no_folders").into_owned(),
                t!("error.onedrive_kept_running").into_owned(),
            ]
            .join(" · ")
        )
    );
}

#[test]
fn should_stop_onedrive_gates_on_complete_migration() {
    use super::migration::should_stop_onedrive;
    use crate::host::MigrationReport;

    let full = Ok(MigrationReport {
        migrated: vec!["Desktop".into()],
        copied_files: 0,
        skipped: Vec::new(),
        failed_files: Vec::new(),
    });
    let partial = Ok(MigrationReport {
        migrated: vec!["Desktop".into()],
        copied_files: 0,
        skipped: vec![("Documents".into(), "locked".into())],
        failed_files: Vec::new(),
    });
    let empty = Ok(MigrationReport::default());
    let failed: Result<MigrationReport, String> = Err("folder unavailable".into());

    assert!(!should_stop_onedrive(false, None, None));
    assert!(!should_stop_onedrive(false, Some(&full), None));
    assert!(should_stop_onedrive(true, None, None));
    assert!(should_stop_onedrive(true, Some(&full), None));
    assert!(!should_stop_onedrive(true, Some(&partial), None));
    assert!(!should_stop_onedrive(true, Some(&empty), None));
    assert!(!should_stop_onedrive(true, Some(&failed), None));
}

#[test]
fn migration_outcome_combines_migration_and_onedrive_errors() {
    use super::migration::format_migration_outcome;
    use super::types::format_profile_folders;
    use crate::host::MigrationReport;
    use rust_i18n::t;

    let failed: Result<MigrationReport, String> = Err("migration failed".into());
    let combined = format_migration_outcome(Some(&failed), None, Some("OneDrive is still running"), false);
    assert_eq!(combined.status, None);
    assert_eq!(
        combined.error,
        Some("migration failed · OneDrive is still running".to_owned())
    );

    let full = Ok(MigrationReport {
        migrated: vec!["Desktop".into()],
        copied_files: 0,
        skipped: Vec::new(),
        failed_files: Vec::new(),
    });
    let full_with_od_err = format_migration_outcome(Some(&full), None, Some("OneDrive is still running"), false);
    assert_eq!(
        full_with_od_err.status,
        Some(
            t!(
                "status.folders_migrated",
                folders = format_profile_folders(&["Desktop".into()])
            )
            .into_owned()
        )
    );
    assert_eq!(full_with_od_err.error, Some("OneDrive is still running".to_owned()));

    let no_migration_od_err = format_migration_outcome(None, None, Some("OneDrive is still running"), false);
    assert_eq!(no_migration_od_err.status, None);
    assert_eq!(no_migration_od_err.error, Some("OneDrive is still running".to_owned()));
}

#[test]
fn migration_report_error_summarizes_failed_files_and_skipped_folders() {
    use super::migration::migration_report_error;
    use std::path::PathBuf;

    let empty = crate::host::MigrationReport::default();
    assert_eq!(migration_report_error(&empty), None);

    let skipped_only = crate::host::MigrationReport {
        skipped: vec![("Desktop".into(), "access denied".into())],
        ..Default::default()
    };
    let skipped_msg = migration_report_error(&skipped_only).expect("skipped notice");
    assert!(skipped_msg.contains("access denied"));

    let one_failed = crate::host::MigrationReport {
        failed_files: vec![(
            PathBuf::from("C:/Users/me/OneDrive/Documents/report.docx"),
            "locked".into(),
        )],
        ..Default::default()
    };
    let one_msg = migration_report_error(&one_failed).expect("single failure notice");
    assert!(one_msg.contains("report.docx"));

    let many_failed = crate::host::MigrationReport {
        failed_files: vec![
            (PathBuf::from("a.docx"), "locked".into()),
            (PathBuf::from("b.xlsx"), "locked".into()),
            (PathBuf::from("c.pptx"), "locked".into()),
            (PathBuf::from("d.pdf"), "locked".into()),
            (PathBuf::from("e.txt"), "locked".into()),
        ],
        ..Default::default()
    };
    let many_msg = migration_report_error(&many_failed).expect("capped failure notice");
    assert!(many_msg.contains("a.docx"));
    assert!(many_msg.contains("b.xlsx"));
    assert!(many_msg.contains("c.pptx"));
    assert!(!many_msg.contains("d.pdf"));
    assert!(many_msg.contains("+2"));
}

#[test]
fn open_url_guard_allows_only_https_with_host() {
    use super::is_safe_https_url;

    assert!(is_safe_https_url("https://onedrive.live.com/"));
    assert!(is_safe_https_url("https://github.com/keytrap-x86/BetterDrive/releases"));
    for bad in [
        "",
        "file:///tmp/canary.txt",
        "FILE:///tmp/canary.txt",
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "http://onedrive.live.com/",
        "HTTP://onedrive.live.com/",
        "https://",
        "https:///path",
    ] {
        assert!(!is_safe_https_url(bad), "expected {bad:?} to be rejected");
    }
}

#[test]
fn select_update_asset_requires_matching_signature_asset() {
    use super::updates::{select_update_asset, UpdateAsset};

    let signed_release = serde_json::json!({
        "version": "0.3.33",
        "assets": [
            {
                "name": "BetterDrive-0.3.33-linux-x86_64.tar.gz",
                "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz",
                "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            },
            {
                "name": "BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
                "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
                "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }
        ]
    });
    assert_eq!(
        select_update_asset(&signed_release, "-linux-x86_64.tar.gz"),
        Some(UpdateAsset {
            name: "BetterDrive-0.3.33-linux-x86_64.tar.gz".into(),
            url: "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz".into(),
            digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            sig_url: "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz.sig".into(),
        })
    );

    let unsigned_release = serde_json::json!({
        "version": "0.3.33",
        "assets": [
            {
                "name": "BetterDrive-0.3.33-windows-x64-setup.exe",
                "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-windows-x64-setup.exe",
                "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }
        ]
    });
    assert_eq!(select_update_asset(&unsigned_release, "-windows-x64-setup.exe"), None);
}

#[test]
fn disk_usage_auto_refresh_respects_window_in_flight_and_cooldown() {
    use super::storage::should_auto_refresh_disk_usage;
    use std::time::{Duration, Instant};

    let t0 = Instant::now();
    // Window closed -> never auto-scan.
    assert!(!should_auto_refresh_disk_usage(false, false, None, t0));
    // Already running -> single-flight guard blocks.
    assert!(!should_auto_refresh_disk_usage(true, true, None, t0));
    // First open scan allowed.
    assert!(should_auto_refresh_disk_usage(true, false, None, t0));
    // Within 30s cooldown -> blocked.
    assert!(!should_auto_refresh_disk_usage(
        true,
        false,
        Some(t0),
        t0 + Duration::from_secs(29)
    ));
    // After 30s cooldown -> allowed.
    assert!(should_auto_refresh_disk_usage(
        true,
        false,
        Some(t0),
        t0 + Duration::from_secs(30)
    ));
}

#[test]
fn dropping_engine_bridge_releases_profile_db_so_cancel_reuses_same_slot() {
    let root = tempfile::tempdir().unwrap();
    let root_dir = root.path();

    let first_add = bd_ffi::profiles::add(root_dir).expect("add account slot 2");
    assert_eq!(bd_ffi::profiles::number(&first_add), 2);

    let bridge = bd_ffi::Bridge::open_with_policy(&first_add, bd_auth::policy::EnterprisePolicy::default())
        .expect("open bridge for secondary profile");
    let mut slot: Option<Arc<dyn EngineClient>> = Some(Arc::new(Arc::new(bridge)));

    // Simulate `AppState::close_for_forget` cancelling any login wait and dropping the bridge synchronously.
    if let Some(released) = slot.take() {
        let _ = call(released.as_ref(), "login_cancel", json!({}));
        drop(released);
    }
    assert!(slot.is_none());

    bd_ffi::profiles::remove(&first_add).expect("profile dir removes cleanly once bridge drops");
    assert!(!first_add.exists());

    // Repeating `+` -> Cancel -> `+` must reuse the same slot instead of incrementing 2 -> 3 -> 4.
    let second_add = bd_ffi::profiles::add(root_dir).expect("re-add secondary account");
    assert_eq!(second_add, first_add);
    assert_eq!(bd_ffi::profiles::number(&second_add), 2);
}

#[test]
fn visible_total_items_excludes_synthetic_root_row_cleanly() {
    use super::sync::visible_total_items;

    assert_eq!(visible_total_items(0, 0), 0);
    assert_eq!(visible_total_items(0, 1), 0);
    assert_eq!(visible_total_items(10, 4), 13);
    assert_eq!(visible_total_items(677_365, 1), 677_365);
}

#[test]
fn auto_refresh_job_skips_disabled_folders_but_runs_when_enabled_or_unmanaged() {
    let engine = Arc::new(FakeEngine::with_responses(Vec::new()));
    let mut state = demo_state_with_engine(Some(engine));
    state.auth.signed_in = true;
    state.settings.onboarded = true;
    state.transfers.prefs = Arc::new(Prefs::default());

    state.sync.folder_enabled = Some(false);
    assert!(state.auto_refresh_job().is_none());

    state.sync.folder_enabled = Some(true);
    assert!(state.auto_refresh_job().is_some());

    // macOS leaves `folder_enabled` as `None` (no CloudFiles folder toggle).
    state.sync.folder_enabled = None;
    assert!(state.auto_refresh_job().is_some());
}

#[test]
fn should_refresh_total_items_skips_noop_when_cached() {
    use super::polling::should_refresh_total_items;

    assert!(should_refresh_total_items(false, None));
    assert!(!should_refresh_total_items(false, Some(100)));
    assert!(should_refresh_total_items(true, Some(100)));
}
