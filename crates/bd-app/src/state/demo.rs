//! Demo state constructor for previewing the UI without a live engine.

use std::sync::Arc;

use bd_ffi::prefs::Prefs;
use rust_i18n::t;

use crate::host::{Host, OneDriveFound, TaskProgressSnapshot};
#[cfg(not(test))]
use crate::i18n;
use crate::settings::Settings;

use super::types::{read_summary, OneDriveRefreshGate};
use super::{
    Account, AppState, AuthState, DiskUsage, DownloadCheck, FolderList, MigrationState, Refusal, SetupChoices, Status,
    StorageState, SyncState, TopFolder, TransferState, UpdateState,
};

/// What the activity page shows in the demo window.
fn demo_activity() -> bd_activity::Snapshot {
    use bd_activity::{Kind, Outcome, Past, Running, Snapshot, Wait};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let past = |ago: u64, kind, what: &str, outcome, amount, reason: &str| Past {
        time: now - ago,
        account: String::new(),
        kind,
        what: what.into(),
        outcome,
        amount,
        reason: reason.into(),
    };
    Snapshot {
        running: vec![
            Running {
                id: 1,
                account: String::new(),
                kind: Kind::Upload,
                what: "Projects/Budget 2027.xlsx".into(),
                done: 3_400_000,
                total: 12_600_000,
                seconds: 4,
            },
            Running {
                id: 2,
                account: String::new(),
                kind: Kind::Download,
                what: "Photos/Lisbon/IMG_2041.jpg".into(),
                done: 1_100_000,
                total: 4_800_000,
                seconds: 1,
            },
        ],
        waiting: Some((Wait::Throttled, 28)),
        recent: vec![
            past(40, Kind::Upload, "Projects/Notes.md", Outcome::Done, 18_400, ""),
            past(95, Kind::Remote, "Shared/Planning.docx", Outcome::Done, 0, ""),
            past(130, Kind::Throttled, "", Outcome::Done, 30, ""),
            past(
                300,
                Kind::Upload,
                "Projects/report?.txt",
                Outcome::Refused,
                0,
                &t!("reason.bad_name"),
            ),
            past(
                900,
                Kind::Move,
                "Projects/Archive/Budget 2026.xlsx",
                Outcome::Done,
                0,
                "",
            ),
            past(
                4000,
                Kind::Download,
                "Photos/Lisbon/IMG_2040.jpg",
                Outcome::Done,
                5_200_000,
                "",
            ),
            past(4100, Kind::RemoteDeleted, "Shared/Old draft.docx", Outcome::Done, 0, ""),
            past(90_000, Kind::Read, "", Outcome::Done, 66_923, ""),
        ],
    }
}

impl AppState {
    /// Sample state with no engine behind it: shows the window filled in.
    pub fn demo(host: Arc<dyn Host>, second: bool) -> Self {
        let mut settings = Settings::default().with_overrides();
        // BD_SETUP=1 shows the first-run setup instead of the window.
        settings.onboarded = std::env::var_os("BD_SETUP").is_none();
        #[cfg(not(test))]
        i18n::apply(settings.language);
        let refusal = |key: &str, time: &str, action: &str, what: &str, code: &str| Refusal {
            key: key.to_string().into(),
            time: time.to_string().into(),
            action: action.into(),
            what: what.into(),
            code: code.into(),
            reason: String::new(),
        };
        Self {
            bridge: None,
            closed: false,
            settings,
            status: Status::info(read_summary((66_923, 0))),
            busy: false,
            auth: AuthState {
                signed_in: !matches!(std::env::var("BD_SETUP").as_deref(), Ok("1" | "signin")),
                sign_in_seq: 0,
                login_code: None,
                login_uri: None,
                login_gen: 0,
                account: Some(Account {
                    name: "Sam Rivera".into(),
                    email: if second {
                        "sam.rivera@contoso.example"
                    } else {
                        "sam@example.com"
                    }
                    .into(),
                    personal: !second,
                    quota_total: 1_099_511_627_776,
                    quota_used: 372_530_000_000,
                    ..Account::default()
                }),
                secondary: second,
                library: false,
                unlinked: false,
                shared_dir: None,
                login_hint: Some("sam@example.com".into()),
                data_path: {
                    #[cfg(target_os = "macos")]
                    {
                        "~/Library/Group Containers/…/BetterDrive"
                    }
                    #[cfg(windows)]
                    {
                        r"%LOCALAPPDATA%\BetterDrive"
                    }
                    #[cfg(not(any(target_os = "macos", windows)))]
                    {
                        "~/.local/share/BetterDrive"
                    }
                }
                .into(),
            },
            sync: SyncState {
                last_sync: Some("01:23:45".into()),
                refusals: vec![
                    refusal("2", "01:20:11", "create_file", "report?.txt", "bad_name"),
                    refusal("1", "01:19:02", "replace", "Shared/Contract.docx", "access_denied"),
                ],
                last_refusal_sig: None,
                notice: None,
                activity: Arc::new(demo_activity()),
                logs: Arc::new(Vec::new()),
                log_seq: 0,
                reading_items: 0,
                reading_total: 0,
                total_items: Some(if second { 12_480 } else { 66_923 }),
                total_items_in_flight: false,
                folder_enabled: Some(true),
                folder_place: None,
                place_changed: false,
                folder_name: host
                    .folder_name()
                    .map(|name| if second { "Contoso".into() } else { name.into() }),
            },
            transfers: TransferState {
                prefs: Arc::new(Prefs {
                    exclude: vec!["*.tmp".into(), "*.lnk".into(), "Thumbs.db".into()],
                    upload_limit_kbps: 2048,
                    ..Prefs::default()
                }),
                prefs_generation: 0,
                prefs_in_flight: 0,
                top_folders: FolderList::Loaded(
                    [
                        ("1", "Documents", true),
                        ("2", "Pictures", true),
                        ("3", "Archive", false),
                    ]
                    .map(|(id, name, shown)| TopFolder {
                        id: id.into(),
                        name: name.into(),
                        shown,
                    })
                    .to_vec(),
                ),
                paused_notice: None,
            },
            storage: StorageState {
                frees_files: host.frees_files(),
                on_demand_actions: true,
                download_check: DownloadCheck::Idle,
                download_check_gen: 0,
                downloading_all: false,
                cancelling_download_all: false,
                download_all_cancel: None,
                freeing_space: false,
                op_progress: TaskProgressSnapshot::default(),
                disk_usage: DiskUsage::Ready {
                    files: 1_420,
                    bytes: 18_400_000_000,
                },
                disk_usage_gen: 0,
                disk_usage_in_flight: false,
                last_disk_usage_at: None,
            },
            updates: UpdateState {
                launch_at_login: false,
                updates_available: true,
                version: host.version().into(),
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
                onedrive_refresh: OneDriveRefreshGate::default(),
                onedrive: Some(OneDriveFound {
                    running: true,
                    autostart: true,
                    accounts: vec!["sam@example.com".into()],
                    folders: vec![std::path::PathBuf::from(r"C:\Users\sam\OneDrive - Contoso")],
                    drives: vec![
                        crate::host::DetectedDrive {
                            kind: Some(crate::host::DetectedDriveKind::Personal),
                            label: "OneDrive - Personal".into(),
                            email: Some("sam@example.com".into()),
                            folder: std::path::PathBuf::from(r"C:\Users\sam\OneDrive"),
                            hydrated_files: 1_840,
                            hydrated_bytes: 18_400_000_000,
                            dehydrated_files: 65_083,
                            pinned_count: 12,
                            modified_local_count: 2,
                            can_take_over_in_place: true,
                            ..crate::host::DetectedDrive::default()
                        },
                        crate::host::DetectedDrive {
                            kind: Some(crate::host::DetectedDriveKind::SharePointLibrary),
                            label: "Finance - Documents".into(),
                            email: Some("sam@example.com".into()),
                            folder: std::path::PathBuf::from(r"C:\Users\sam\Contoso\Finance - Documents"),
                            hydrated_files: 94,
                            hydrated_bytes: 420_000_000,
                            dehydrated_files: 1_120,
                            can_take_over_in_place: true,
                            ..crate::host::DetectedDrive::default()
                        },
                    ],
                    upload_limit_kbps: 2048,
                    exclude: vec!["*.tmp".into()],
                    ..OneDriveFound::default()
                }),
                onedrive_stopped: false,
                supports_profile_migration: cfg!(windows),
                supports_in_place_takeover: std::env::var_os("BD_SETUP").is_some() || host.supports_in_place_takeover(),
                takeover_active: false,
                migrated_folders: Vec::new(),
                setup: SetupChoices::default(),
            },
            host,
        }
    }
}
