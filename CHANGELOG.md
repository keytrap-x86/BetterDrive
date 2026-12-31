# Changelog

What changed in each version of BetterDrive. The release notes on GitHub are
taken from this file.

## [Unreleased]

## [0.8.2]

### Added
- **Windows folder size and quota preview.** As you select folders, BetterDrive shows their sizes, the amount to upload, and the space that would remain or the extra space needed. A known shortfall stops the import before detailed file checks. For a SharePoint library, use **Overview → Check folder sizes** for a read-only comparison.

### Fixed
- After taking over an existing OneDrive folder, BetterDrive recognizes a Desktop already inside that folder and skips a redundant migration.
- BetterDrive saves manual Desktop icon positions and asks Explorer to restore them after a move, including a progressive move resumed after an interruption.

### Security
- Updated the Linux D-Bus dependencies to zbus 5.19.2 and 6.11.1 and zvariant 5.15.2 to address [RUSTSEC-2026-0740](https://rustsec.org/advisories/RUSTSEC-2026-0740.html) and [RUSTSEC-2026-0741](https://rustsec.org/advisories/RUSTSEC-2026-0741.html).

## [0.8.1]

### Security
- **Windows and Linux updates now require two signatures.** Starting with 0.8.1, BetterDrive verifies both ML-DSA-65 and ECDSA P-256 signatures on the update manifest. It also checks the downloaded file against its signed SHA-256 digest just before installation. If either signature is missing or invalid, the update stops.
- **First upgrade from 0.8.0 or earlier.** Older clients cannot verify these signatures themselves. For a managed rollout, [verify the package offline](https://github.com/keytrap-x86/BetterDrive/blob/v0.8.1/mac/README.md#verify-a-windows-or-linux-download) using a trusted copy of the verifier before deployment. This also covers the Debian package, which remains a manual install.
- The release workflow checks the tagged build and its files before signing on the release Mac. Published files are locked against replacement. macOS continues to use Apple notarization and Sparkle.

## [0.8.0]

### Added
- **Windows folder import** lets you move Desktop, Documents, Pictures, Music, Videos and Downloads to BetterDrive. Choose folders during setup or use **Overview → Import folders** later. You can restore their Windows locations from the same screen.
- **Progressive move** is selected automatically when there is too little space for a second local copy. BetterDrive uploads each file, reads it back from OneDrive and verifies its availability in BetterDrive before removing the unchanged original. The files are available on demand. Opening them requires a connection. Windows switches locations at the end.
- **Recovery after interruption** resumes from saved progress. While a progressive move is running, both locations are accessible from the app. With enough space for a local copy, BetterDrive waits for the entire folder to sync before removing originals. New, changed and local-only items stay at the original location.

Verification in progressive mode uses about one download in addition to the upload. Keep a separate backup of important files. [Read the Windows folder guide](https://github.com/keytrap-x86/BetterDrive/blob/v0.8.0/docs/windows-profile-folders.md).

### Security
- Updated the Linux D-Bus client to keep the connection working when a message contains an unknown header field or flag ([RUSTSEC-2026-0724](https://github.com/z-galaxy/zbus/issues/2264)).

## [0.7.2]

### Fixed
- On Windows, BetterDrive now keeps both versions when a local file has lost its sync history and differs from the OneDrive file of the same name. The OneDrive version keeps its original name, and the local changes appear in a conflict copy. Identical files sync without a duplicate.

## [0.7.1]

### Fixed
- **Automatic SQLite index self-healing & corruption recovery**: Detects `SQLITE_CORRUPT` / `SQLITE_NOTADB` errors (`StoreError::is_corrupt()`), automatically rebuilds secondary indexes (`REINDEX;` + `PRAGMA quick_check(1)`) and retries `apply_delta_page` with zero data loss, and falls back to quarantining an unrecoverable `state.db` (`.corrupt.<timestamp>`) and recreating a clean database on open or refresh.
- **macOS background daemon backoff & lower idle resource usage**: Reduces `bd-mac-daemon` idle polling from 10 s to 60 s (`min_interval: 55`), adds per-account exponential error backoff (`30s → 60s → 120s → 300s`), closes idle SQLite `ReaderPool` and `refresh_provider` connections in `Bridge::shrink_memory()`, and runs a post-startup memory trim 3 s after window launch.

## [0.7.0]

### Added
- **Comprehensive diagnostic logging & Debug Bundle export**: Introduces `bd-log` dual-format rotating logs (AI-readable JSONL and human-readable `.log`), automatic secret redaction, crash persistence, macOS Swift logging bridge (`bd_log_init` / `bd_log_event`), deep instrumentation across engine/RPC/Graph/auth/store/OS adapters/migration, and an in-app **Debug Bundle** export action.
- **Existing OneDrive / SharePoint folder import via local `.db`**: Reads local `SyncEngineDatabase.db` (including BLOB `syncTokenData`) to reconnect existing OneDrive/SharePoint folders in seconds with plain, non-technical UI copy.
- **Windows 11 File Explorer address-bar status icon**: Registers `IStorageProviderStatusUISourceFactory` (`--status-ui-server`, offline strikethrough state) with the 3-lobe glossy BetterDrive cloud SVG icon.
- **Background post-open Office placeholder hydration**: Hydrates cloud-opened Office documents in the background via a detached helper without blocking app startup.
- **Workspace & folder UX improvements**: Adds a post-onboarding **Nom du dossier** / **Renommer** control in Overview → Folders & offline storage when a folder is disabled, shows total item count on space card hover, and replaces the gradient sidebar active highlight with a flat fill.

### Fixed
- **Windows resource usage & telemetry accuracy**: Eliminates CPU/RAM usage spikes, hardens long-path reconciliation, skips idle 3-second `drive_stats` full scans on no-op refreshes, and fixes sidebar telemetry metrics.
- **Fail-closed OneDrive takeover reset & faster revert**: Neutralizes local OneDrive sync state fail-closed after in-place takeover so reverting to OneDrive never triggers mass cloud deletion prompts, and speeds up OneDrive revert.
- **Folder name preservation & SyncRoot hygiene**: Preserves meaningful SharePoint/OneDrive folder names on takeover revert, prunes orphaned `BetterDrive!*` `SyncRootManager` registry keys, and stops background auto-refresh when a folder is disabled.
- **Cloud Files & SharePoint compatibility**: Redirects open Explorer tabs before unregistering sync roots, adopts existing directories as on-demand placeholders, normalizes unhyphenated SharePoint list GUIDs, and serializes SharePoint `FetchLimit` as an `Edm.Int64` string.
- **Profile creation cancellation**: Releases the engine bridge before removing a cancelled new-space profile directory so `+ → Cancel` cleanly reuses the slot.
- **Live UI text zoom**: Syncs `Theme::font_size` and `Theme::mono_font_size` in `scale.rs` and `theme.rs` so Settings text zoom updates the window immediately without being reset by `Root::render`.

## [0.6.1]

### Added
- **Unified transactional migration coordinator & shared single/batch pipeline** (#90, #92, #93): Unifies single-drive and multi-drive/SharePoint onboarding into one shared migration pipeline backed by a durable `MultiRootTakeoverJournal` (`InProgress` → `Committed`) with reverse-order rollback + OneDrive restoration on Phase 4 failure, crash-safe startup recovery, live sign-in progress, batch resume, and per-profile Linux `sync_list` & selective-sync import.
- **OS text scaling, app zoom controls & adaptive layout** (#80, #81, #83, #85, #86): Adds OS text scale detection (Windows Accessibility `TextScaleFactor`, Linux `gsettings`/`GDK_DPI_SCALE`), persistent `UiZoom` (`85%`–`200%`) with keyboard shortcuts & Settings stepper, rem-scaled virtualized geometry, viewport-clamped window bounds persistence, adaptive segment widths & compact toolbar/telemetry layout, bounded Welcome corona settle animation, and pure-Rust layout & `DESIGN.md` token-drift tests.
- **Unified native tray alerts, updates & pause controls** (#88): Brings alert tray icons, consistent pause/resume controls, and in-tray update indicators across macOS, Windows, and Linux.

### Fixed
- **macOS migration hardening, entitlements & Login Items** (#82, #87, #89): Adds AppleEvents entitlements and ungates the macOS Login Items button, resolves SharePoint drives by ID or title with verified library takeover, and enforces fail-closed macOS unsynced-file scoping with non-overwriting streaming conflict copies and structured failure reporting.
- **Windows rollback, uninstall cleanup & pin retries** (#91): Preserves rollback files cleanly, clears the takeover journal on uninstall, and retries pending Cloud Files pin states.
- **Linux uninstall takeover restoration** (#84): Restores Linux OneDrive takeovers on uninstall and stops custom OneDrive systemd units cleanly.

## [0.6.0]

### Added
- **Direct Offline OneDrive Database Migration (`SyncEngineDatabase.db` → `state.db`)**:
  - When migrating an existing OneDrive for Business or SharePoint Document Library on Windows, BetterDrive now opens Microsoft OneDrive's local `%LOCALAPPDATA%\Microsoft\OneDrive\settings\<Account>\SyncEngineDatabase.db` **strictly read-only** and bulk-imports the entire folder & file tree (Graph `driveItem.id`, `QuickXorHash`, `eTag`, `size`, `lastModifiedDateTime`, `shared`, and OneNote packages) directly into BetterDrive's SQLite `state.db` in seconds.
  - Reduces initial indexing on 800,000-item SharePoint libraries from hundreds of paginated Graph HTTP requests down to **2 HTTP calls total** (`GET /root` + `GET /root/delta?token=latest`), leaving the full tree immediately available offline with zero background crawl needed.
  - Verifies drive identity via scope matching (`listID` / `lastKnownFolderPath` / `webURL`) and an O(1) cross-check against `od_GraphMetadata_Records.spoCompositeID`, seamlessly falling back to lazy bootstrap for Personal OneDrive or whenever OneDrive's database is absent or unreadable.

## [0.5.3]

### Improved
- **Truly instant large-drive readiness (< 10 s instead of a 20-minute background crawl)**:
  - Limits post-mount background warm-up (`bd-mount` on Windows/Linux and periodic macOS refreshes) strictly to top-level unloaded folders (depth 1, capped at 200 folders) so every top-level folder opens immediately and BetterDrive turns **"Up to date"** in a few seconds instead of crawling 800,000+ items in the background.
  - Deeper subfolders load transparently on demand in ~200 ms the first time you open them in Explorer, Finder, or Linux FUSE, and stay cached locally in SQLite afterwards.

### Fixed
- **Full metadata on incremental deltas after lazy bootstrap (`DELTA_SELECT`)**:
  - Fixes `delta_latest_link()` sending `$select=id` instead of `$select={DELTA_SELECT}`, ensuring incremental deltas after lazy bootstrap return full item metadata (`name`, `size`, `eTag`, `file`, `folder`, `parentReference`, hashes, etc.).
  - Automatically self-heals any legacy `v0.5.0`–`v0.5.2` saved `deltaLink` containing bare `$select=id` on the next poll with zero re-enumeration.

## [0.5.2]

### Fixed
- **Windows OneDrive startup scheduled task disabling (UAC fallback)**: When clicking *Disable at startup* / *Stop OneDrive* in Settings or Overview and an administrator-owned OneDrive scheduled task (`\OneDrive Startup Task-*` / `\OneDrive Per-Machine Startup Task`) rejects non-elevated `schtasks /Change /DISABLE`, BetterDrive now requests a single UAC prompt (`ShellExecuteExW("runas", "schtasks.exe", ...)`) to disable it and records it in the undo snapshot; if declined or unavailable, surfaces a clear admin-permission error instead of silently resetting the button.
- **Sidebar progress bar spacing**: Increases expanded sidebar row height (`PROGRESS_EXTRA_H` 24 → 34 px) and adds breathing room below the progress bar so it no longer touches the card's bottom edge.

## [0.5.1]

### Improved
- **10×–30× faster Windows Phase 4 takeover on huge SharePoint / OneDrive folders**:
  - Reuses Windows `WIN32_FIND_DATAW` metadata directly from `read_dir` (eliminating redundant per-entry `symlink_metadata` syscalls) and short-circuits non-reparse files/folders, `RECALL_ON_OPEN` unpopulated directories, and pure `RECALL_ON_DATA_ACCESS | OFFLINE` dehydrated stubs with zero kernel handle opens / `CfGetPlaceholderInfo` ioctls.
  - Limits preflight lock probing (`probe_locked_in_plan`) strictly to hydrated files (`RevertPlaceholder`) and populated directories instead of probing hundreds of thousands of dehydrated stubs.
  - Parallelizes dehydrated stub cleanup across up to 8 worker threads, skips `WritableFileGuard` unless `PermissionDenied`, and skips `placeholder_info` checks on already-plain NTFS entries.
- **Live Phase 4 takeover progress in the Migration UI**: Replaces the silent indeterminate `"Taking over..."` bar with live sub-stages and counters (`Scanning (N)…`, `Checking locks…`, `Unregistering OneDrive…`, `Cleaning X / Y · Z%` with a determinate progress bar, `Mounting BetterDrive…`).

## [0.5.0]

### Added
- **Instant Mount + On-Demand Folder Loading + Parallel Background Indexing for large SharePoint & OneDrive drives**:
  - Replaces blocking sequential `/delta` enumeration (which could take 20–30 minutes on 800,000+ item SharePoint libraries) with an instant ~2–5 second lazy bootstrap (`delta?token=latest` + root children + targeted parallel pre-loading of ONLY folder chains containing locally hydrated files on disk, preserving 100% `QuickXorHash` takeover accuracy).
  - Opens any unloaded subfolder on demand in ~200 ms in Windows Explorer, macOS Finder, and Linux FUSE (deduplicated per folder, never holding SQLite locks across network I/O) and uses Graph `folder.childCount == 0` to skip empty folders with zero extra HTTP calls.
  - Fills remaining unloaded folders in parallel in the background (`bd-mount` on Windows/Linux across 6 concurrent HTTP/2 streams, plus parallel periodic batches on macOS) with live `ItemCount` progress while real-time delta & Socket.IO push stay active.
  - Adds idempotent `SCHEMA_V17` (`items.children_loaded` + partial index `items_unloaded_folders`) with zero impact on existing drives.

### Fixed
- **Prevent OneDrive from relaunching or showing a false "restarted" warning after Windows takeover**:
  - Extends `unpin_onedrive_nav_clsids` to also unpin SharePoint organization Navigation Pane CLSIDs (via `DefaultIcon` / `InProcServer32` and `SyncEngines` mount parents) and defers shell refresh until after `OneDrive.exe` has exited.
  - Stops `OneDriveStandaloneUpdater.exe` before `/shutdown`, re-clears `HKCU\...\Run\OneDrive` and `StartupApproved\Run` after shutdown in case OneDrive rewrites its Run key on exit, and runs a post-Phase-4 sweep if Windows COM-activated OneDrive during sync-root handoff.
  - Distinguishes `running` vs `autostart`-only in Overview & Settings (`onedrive.autostart_only`) and respects `StartupApproved\Run` disabled state.

## [0.4.3]

### Fixed
- **Determinate SharePoint item count & progress during migration**: Fixes `fetch_remote_item_count` and `sync_permissions` / `sync_permissions_or_schedule` failing with HTTP 404 on migrated Windows SharePoint libraries whose `web_url` includes the trailing library path segment (`/Shared Documents`) by automatically falling back to the parent site URL (`split_drive_web_url`) and `GetByTitle`.
- **Automatic `AllSites.Read` consent during batch migration**: Triggers the non-blocking one-time SharePoint REST consent when `resolve_library` reports `needsSharepointRestConsent` (matching the "Add SharePoint" flow) and calls `refresh_reading_total` on completion so the live progress bar switches to exact `X / Y · Z%` mid-indexing.
- **Total item count in single-account & manual refresh status**: Updates `watch_read` status text (`status.first_read_progress_total`, `status.reading_progress_total`) to show `items / total (pct%)` whenever the remote item count is known.

## [0.4.2]

### Fixed
- **Windows in-place takeover placeholder scrub & safe rollback**: Fixes `WinApplier` falsely reporting thousands of `"still hold foreign cloud placeholders"` errors after `SyncRootId::unregister()` already removed dehydrated stubs (`NotFound`) or reverted hydrated files (`!is_placeholder`), passes the Microsoft-documented `FILE_WRITE_DATA` / `WRITE_DAC` access masks to `CfRevertPlaceholder` (fixing `0x8007017A` access-denied failures), and hardens rollback so OneDrive is **never** automatically relaunched after `unregister()` has removed dehydrated stubs (preventing OneDrive from interpreting removed stubs as mass cloud deletions).
- **End-to-end OneDrive + SharePoint batch migration UX & speed**:
  - Runs Phase 2 Graph delta indexing **in parallel** across all selected OneDrive & SharePoint drives (skipping inline SharePoint REST permission checks during migration; `bd-mount` syncs permissions asynchronously after mount) and replaces post-takeover/post-revert `find_onedrive()` disk walks with instant `find_onedrive_status()`.
  - Replaces the frozen setup form with a dedicated **live Migration Progress screen** showing per-drive phase, live item counts / progress bars, and a safe **Cancel** button during Phases 1–2 (preserving committed SQLite delta cursors for instant resume).
  - Defers adding newly created SharePoint libraries to the workspace sidebar until Phase 4 mounts them (no more half-configured `"Add a library"` sidebar entries mid-migration), prevents `refresh_onedrive()` from wiping detected drives during onboarding, and displays live item counts in the sidebar while indexing.

## [0.4.1]

### Fixed
- **Windows OneDrive & SharePoint Office lock false positives**: Stops flagging dehydrated cloud-only `~$*` stubs or orphaned/stale `~$*` lock files from SharePoint as active Office locks during migration preflight; verifies actual open OS handles with a non-hydrating Win32 share-mode probe on the lock file and matching Office companion documents (including Word's 1–2 character filename truncation).
- **Instant two-phase Windows onboarding discovery**: Publishes OneDrive and SharePoint libraries immediately from the Windows Registry and Cloud Files sync roots (with an `Accounts\Business*\Tenants\*` fallback) instead of blocking the onboarding wizard for up to a minute while auditing large folder trees; runs the full per-drive disk audit in the background and enriches local/cloud badges as it completes.
- **Onboarding wizard multi-drive flow**: Automatically brings users to Step 2 (`OneDrive`) once if detection completes right after sign-in instead of silently skipping it, and displays all selected OneDrive and SharePoint folders with their combined local size on Step 3 (`Folder`).

## [0.4.0]

Milestone release consolidating the real-time sync engine, enterprise & multi-platform parity, architecture overhaul, and stability fixes introduced across `0.3.34`–`0.3.36`:

### Highlights
- **Real-time sync & offline resilience**: Microsoft Graph Socket.IO push notifications with adaptive fallback polling, durable SQLite offline outbox with causal replay, unified conflict-copy handling, and concurrent SQLite WAL readers with cancellable transfers.
- **Cross-drive & enterprise readiness**: Unified cross-drive shared folders & shortcuts, incremental SharePoint change-log permission sync, native OS enterprise MDM policies (macOS, Windows, Linux), and sovereign cloud presets (GCC High, DoD, 21Vianet China).
- **Platform parity & migration**: Full Windows OneDrive takeover/migration suite, macOS `odopen://` + Office AutoSave integration, and Linux desktop file-manager extensions, selective eviction, and relative-path exclusions.
- **Reliability fixes**: macOS Unicode NFC normalization and safe `filenameCollision` handling for accented folders (`Vidéos`, `Pièces jointes`), plus Windows transient HTTP 423 lock handling, `SCHEMA_V16` self-healing migration, and accurate Cloud Files error codes.
- **Architecture & CI**: Shared `bd-adapter-core`, `cbindgen` C headers with `BdHostVTable` + FFI panic guards, shared `bd-sync` reconciliation planner, domain-split `bd-app`, and workspace `rustfmt`/`cargo-deny` CI gates.

## [0.3.36]

### Architecture & Refactoring
- **Generated C headers, `BdHostVTable`, FFI panic guards & typed Swift models** (#51): Auto-generates `betterdrive.h` and `bd_app.h` with `cbindgen` 0.28, replaces loose macOS host callbacks with a typed `BdHostVTable` struct, guards every `extern "C"` entrypoint with `catch_unwind`, and adds typed Swift File Provider request/response models and unit tests.
- **Shared adapter core & FUSE test stability** (#53): Extracts `bd-adapter-core` to unify shared adapter contracts, worker pools, and profile/domain FFI helpers across Windows Cloud Files, Linux FUSE, and macOS File Provider, and fixes async FUSE release races in folder integration tests.
- **Shared sync reconciliation planner** (#44): Splits `bd-sync` into focused modules sharing one deterministic three-tree reconciliation planner between live sync and dry-run preview.
- **Domain-split app state/views & `EngineClient` trait** (#54): Splits `bd-app` into domain-organized `state/` and `view/` modules backed by a mockable `EngineClient` trait with expanded state and view unit tests.

### CI & Dependencies
- **Cross-platform CI, formatting & `cargo-deny` gates** (#46, #77, #78, #79): Adds `rust-toolchain.toml` (`1.100.1`), workspace `rustfmt` enforcement, `cargo-deny` advisory/license/ban/source checks, a dedicated `macos-check` CI job, and updates GitHub Actions (`checkout`, `download-artifact`, `upload-artifact`) to latest pinned versions.

## [0.3.35]

### Fixed
- **macOS File Provider accented folder collisions & retry loops**: Normalizes incoming macOS NFD filenames to Unicode NFC across `FileProviderExtension`, `bd-ffi`, and `bd-store` (`remote_child` / `effective_child`) so folders like `Vidéos` and `Pièces jointes` match OneDrive's NFC names during `.mayAlreadyExist` adoption and collision lookups; refreshes once on remote `name_taken` collisions and never returns a bare `NSFileProviderError.filenameCollision` without `NSFileProviderErrorItemKey`.
- **Windows stuck "locked on OneDrive" files & Cloud Files error mapping**: Stops caching transient HTTP 423 / `resourceLocked` responses as permanent `CHECKED_OUT_OTHER` bits in SQLite, adds a `SCHEMA_V16` migration (and `remote_clear_read_only` cleanup) to heal existing stranded locks where `checked_out_by` is `NULL`, and maps Windows Cloud Files refusals to `CloudErrorKind::InUse`, `AccessDenied`, and `NetworkUnavailable` instead of `0x8007017B` (`NotSupported`).

## [0.3.34]

### Added
- **Real-time Microsoft Graph Socket.IO push notifications** (#35): Listens to OneDrive/SharePoint Socket.IO change notifications for near-instant remote sync updates with automatic 10 s fallback polling when disconnected and 60 s safety polling while connected.
- **Durable SQLite offline outbox & causal replay** (#63): Persists structural mutations (`CreateFolder`, `Move`, `Delete`) when paused, offline, or hitting transient Graph errors, projecting pending state immediately in the local view and replaying in causal order on reconnect.
- **Unified cross-drive shared folders & shortcuts** (#65): Syncs shared folders and shortcuts across drives seamlessly with per-mount delta tracking, cross-drive download/upload routing, and read-only enforcement.
- **Enterprise policy, fleet packaging & sovereign clouds** (#62): Reads native OS MDM policies (macOS `CFPreferences`, Windows Registry, Linux `/etc/betterdrive/policy.toml`), adds sovereign cloud presets (GCC High, DoD, 21Vianet China), maps Entra ID conditional-access errors cleanly, and ships fleet packaging templates.
- **Unified engine-level conflict copy workflow** (#76): Handles concurrent edit conflicts consistently across macOS File Provider, Windows Cloud Files, and Linux FUSE by keeping the server file under its original name and uploading the local edit as a conflict copy without creating spurious conflict files on permission or lock errors.
- **Windows OneDrive migration & takeover suite** (#1, #3, #6, #8, #11, #13, #39): Adds single-pass takeover preflight with Office lock checks, pin-state capture & restore, one-click batch migration for OneDrive + SharePoint libraries, in-place takeover wizard with cancellation/resume, and automatic Office AutoSave registry cleanup.
- **macOS Finder & Office integration** (#36, #66): Adds macOS `odopen://` deep-link handling, native Microsoft Office AutoSave/co-authoring support, and CloudStorage folder auditing & migration.
- **Linux desktop parity** (#19, #61): Adds per-file eviction & status inspection, Nautilus/Dolphin/Nemo file-manager extensions, OneDrive-for-Linux multi-profile detection, `sync_list` import, and relative-path exclusion rules across all platforms.

### Performance & Architecture
- **Event-driven wakeups, bounded worker pools & partial hydration** (#52, #67): Splits local upload dispatch from remote delta polling with exact settle deadlines, caps concurrent uploads/hydrations with deduplicating worker pools, adds pipelined multi-chunk downloads, and moves Windows/Linux structural mutations off OS callback threads into causal queues.
- **Concurrent SQLite WAL readers & cancellable FFI transfers** (#69): Opens pooled read-only WAL connections for non-blocking enumerations, wires `CancelToken` + byte progress callbacks into File Provider transfers, and scopes folder change enumeration by parent.
- **Incremental SharePoint permission sync** (#2): Uses SharePoint `GetChanges` change tokens to fetch only modified item permissions while preserving idle-crawl protection on large libraries.
- **Centralized app polling** (#17): Consolidates activity, logs, and preference polling into shared `Arc` snapshots in `Accounts`.

### Testing & CI
- **Expanded unit, integration & Windows/Linux CI coverage** (#45, #48, #50, #60, #68): Adds workspace dependency inheritance checks, Windows Cloud Files & Linux FUSE test coverage, CLI & Swift unit tests, and automated cross-platform CI matrices.

## [0.3.33]

### Security
- **Remote filename & path traversal hardening** (#73): Validates every remote item name in `bd-provider` and all local path adapters (`bd-cloudfiles`, `bd-fuse`, `bd-app`) to reject `..`, path separators, drive prefixes, and NUL bytes.
- **Private Unix file permissions** (#74): Enforces `0700` on app/cache/data directories and `0600` on SQLite state, activity journals, tokens, and cached files on macOS and Linux without modifying existing parent directories.
- **HTTPS & SharePoint host validation** (#70, #72): Enforces strict `https://` URLs with encoded SharePoint query parameters, validates SharePoint hostnames, and prompts for user confirmation before attaching `odopen://` links.

### Performance
- **Faster downloads & streaming I/O** (#12, #14, #33): Buffers download writes (dropping per-file `sync_all`), caches pre-authenticated Graph download URLs per eTag with automatic 412/stale eviction, and invalidates mount eTag caches cleanly.
- **Faster SQLite & delta processing** (#4, #9, #21, #49, #75): Resolves parent folder permissions in Rust with a per-page cache, forces indexed `CROSS JOIN` in `visible_counts`, adds a partial `remote_epoch` index for stale sweeps, skips no-op `change_seq` bumps, and moves activity journal disk I/O onto a background worker thread with fallible file locking.
- **Incremental Windows folder refresh & indexed lookups** (#7, #18, #75): Reconciles only changed folders on Windows without walking unchanged subtrees, automatically restarts the Windows folder watcher on failure, precomputes `Entry` writability, and uses O(1) indexed child lookups during upload sync.

### Fixed
- **Upload & download data integrity** (#23, #24, #32, #34, #40, #41, #42, #43): Streams `QuickXorHash` and `Content-Length`/`Content-Range` integrity checks on downloads, adds upload file-stability guards + `If-Match` on every chunked upload PUT, wraps sync reconciliation writes in atomic SQLite transactions, populates local hash baselines on download, unifies 412 metadata-eTag retries with macOS Finder refresh, enforces versioned moves & zero-byte truncations in File Provider, and protects Windows atomic safe-save base versions in memory.
- **Linux FUSE & cache accounting** (#22, #55): Stages created uploads with active write-handle tracking and fixes Linux cache disk-usage accounting and Overview free-file menu state.
- **Windows OneDrive migration & error handling** (#5, #16, #47): Preserves full `MigrationReport` details, tracks per-file copy failures, guards stopping OneDrive until migration completes cleanly, and logs/guards stateful write and registry errors across `bd-app` and `bd-auth`.
- **Accessibility & UI polish** (#26, #27, #28, #29, #30, #31): Recalibrates WCAG 2.2 AA contrast tokens and semantic badge/pill ink colors, adds focus-visible rings on checkboxes, keyboard-accessible disclosure headers & telemetry chips, required icon-button labels, OAuth callback HTML semantics, and 24×24px minimum pointer hit targets.
- **Documentation** (#38): Reconciled `DESIGN.md`, `PRODUCT.md`, and `mac/README.md` with the current codebase.

## [0.3.32]

### Fixed
- **Windows File Explorer stuck spinning sync icon (`🔄`) on untouched cloud-only files**:
  - Sets `FILE_ATTRIBUTE_READONLY` atomically in placeholder metadata on create/update and re-asserts `CF_IN_SYNC_STATE_IN_SYNC` after attribute changes or WinRT Explorer Status badge writes (`StorageProviderItemProperties::SetAsync`), using a `WRITE_DAC` attribute handle fallback so read-only placeholders can be marked in-sync without clearing `READONLY` or hydrating.
  - Uses `FindFirstFileW` + zero-handle `CfGetPlaceholderStateFromAttributeTag` during startup dirty scans and stops skipping watcher-touched or reconciled `NOT_IN_SYNC` cloud-only placeholders, automatically healing both existing and future stuck `🔄` files back to `☁️`.
- **Constant ~1.5 Mbps idle network usage on large SharePoint libraries**:
  - Stopped triggering a full-library SharePoint REST permission re-crawl on every delta change (`scan.upserted > 0`), since Graph delta already inherits parent folder permissions on insert, preserves item permissions on update, and tracks checkouts via the `publication` facet.
  - Scaled SharePoint REST permission syncs by library size (30 min for ≤10,000 items, 6 h for 10,001–50,000 items, and O(1) library-level `list_meta()` checks every 30 min with reactive 403/423 per-item enforcement above 50,000 items instead of paginating hundreds of thousands of items in the background).
  - Added exponential failure backoff (5 min → 60 min) on transient SharePoint REST errors so throttled or failed pages never restart from page 1 every 10 seconds.

## [0.3.31]

### Added
- **Real determinate progress bar during initial & full SharePoint/OneDrive syncs**:
  - Fetches the library’s exact `ItemCount` (matching SharePoint Online’s Site Contents count) in a single O(1) metadata request at the start of initial and full enumerations (for SharePoint document libraries and OneDrive for Business).
  - Displays live `done / total · %` and a real filled progress bar across the Overview Hero card, Sidebar space card, and Activity tab (preserving cumulative progress when resuming an interrupted initial scan, and using the previous item count during `410 Gone` full re-syncs).
  - Shows SharePoint-specific reading labels (`Reading SharePoint` / `Lecture de SharePoint`) for SharePoint libraries.

## [0.3.30]

### Added
- **Desktop notifications for first sync & account reconnect**:
  - Shows a localized desktop notification when the first sync of a OneDrive or SharePoint library completes, including the synced item count and file manager.
  - Shows a localized desktop notification when clicking **Reconnect** / **Se reconnecter**, naming the exact Microsoft account email to select in the browser.

### Fixed
- **Recurring "Sign-in expired" / "Connexion expirée" on SharePoint libraries**:
  - Always passes explicit Microsoft Graph scopes when refreshing tokens (filtering out secondary SharePoint REST resource scopes such as `https://<tenant>.sharepoint.com/AllSites.Read` and always keeping `offline_access`), preventing Entra ID from returning a SharePoint-audience token after SharePoint REST token rotation.
  - Automatically rejects and self-heals cached `token.json` entries previously polluted by a SharePoint REST scope, and adds brief retry handling for transient Windows file-sharing locks during token reads/renames.
- **SharePoint library reconnect loop ("already added on this computer")**:
  - Skips the duplicate-account check when re-authenticating a SharePoint library (which intentionally shares its Microsoft account with its owning OneDrive profile), stopping the false *"already added on this computer"* error and preventing `state.db` from being wiped.
  - Preserves `Files.ReadWrite.All` and `Sites.ReadWrite.All` scopes when re-signing in on a SharePoint library or any work account owning SharePoint libraries, auto-heals libraries whose `state.db` was previously cleared, and propagates successful re-sign-in across sibling spaces sharing `token.json`.

## [0.3.29]

### Fixed
- **macOS Finder stale read-only folder locks (`uchg`) after upgrading**:
  - Triggers a one-time local `NSFileProviderManager.reimportItems(below: .rootContainer)` on upgrade (zero network traffic) so macOS `fileproviderd` refreshes cached folder capabilities and right-click action metadata (`userInfo`) for folders that haven't had a remote delta since earlier versions.
  - Fixes deleting subfolders inside previously locked folders (such as `Bureau` / `Images`) where macOS deleted the subfolder's contents but refused to remove the subfolder itself with *"you don't have permission to access some of the items"*.
- **Windows Explorer context menu cleanup (retroactive)**:
  - Removed the duplicate *"Open with AutoSave"* / *"Ouvrir avec enregistrement auto"* entry from the `BetterDrive` Explorer submenu (retroactively scrubbing `BetterDrive.0.OpenOffice` from HKCU on startup/refresh/uninstall) and renamed the per-user Office double-click hook to standard *"Open"* / *"Ouvrir"* without an extra icon while keeping automatic double-click AutoSave & co-authoring intact.
- **Instant AutoSave & Co-Authoring on brand-new 0-byte Office files (Windows)**:
  - Automatically seeds brand-new 0-byte `.docx`, `.xlsx`, and `.pptx` files created via Explorer *"Right-click → New"* with a minimal spec-compliant blank OOXML archive and uploads them immediately (both on background Cloud Files sync and synchronously on first double-click), so Word, Excel, and PowerPoint open directly with AutoSave and Co-Authoring ON without requiring a manual save/close/reopen cycle.
- **Crisp Windows titlebar BetterDrive logo & wordmark**:
  - Replaced the raster monochrome titlebar wordmark PNG (which aliased on 100%/125% Windows DPI) with native GPU-shaped DirectWrite/CoreText text (`Better` Semibold + `Drive` Regular) and added a dedicated optically downsampled `40×40` `app-icon-sm.png` for the `20px` titlebar icon.

## [0.3.27]

### Added
- **macOS on-demand window process (`--ui-window`)**:
  - The resident macOS menu-bar host now runs purely with AppKit (`NSStatusItem`, Sparkle, notifications) and a lightweight zero-GPUI Rust background refresher (`bd_app_daemon_start`), never loading GPUI, Metal, `MTLCompiler`, or UI fonts while idle in the menu bar.
  - Opening the window spawns the same sandboxed executable with `--ui-window` and syncs menu status, labels, updates, and quit cleanly over stdin/stdout IPC. Closing the window exits the UI child process immediately, releasing 100% of GPU and UI memory back to macOS (`Cmd+Q` quits both processes).
- **Automatic OneDrive → BetterDrive Migration Wizard & in-place takeover**:
  - Multi-step onboarding wizard with pre-flight discovery of existing OneDrive & SharePoint drives, non-destructive in-place takeover on Windows & Linux (preserving hydrated files with zero re-download and full reversibility via Settings), and guided parallel File Provider setup on macOS.
  - Added the Featherweight Aero outlined wordmark (`wordmark-light`/`dark`/`mono`) and animated solar-corona welcome hero with instant theme switching.
- **Granular SharePoint & OneDrive permissions enforcement**:
  - Reads SharePoint effective permissions and item checkout/lock states so read-only / contribute-without-delete items are enforced locally across macOS File Provider, Windows Cloud Files (with ACLs and read-only overlays), and Linux FUSE.

### Changed
- **Drastic RAM reduction (idle tray & active window)**:
  - Starts GPUI in headless mode when launched in the background, defers font registration and theme initialization until a window opens, detaches the GPU / display connection 300 ms after the window closes, wraps the root view in a window-scoped `RetainAllImageCache`, trims UI caches & SQLite page caches on close, and calls OS memory reclamation (`malloc_zone_pressure_relief`, `K32EmptyWorkingSet`, `malloc_trim`).
  - Extracted the 1 Hz sidebar telemetry sparkline into an isolated `TelemetryFooter` entity that pauses when unfocused and borrows recent activity without cloning; made all 6 text inputs and the Transfer Rules accordion lazy; eliminated per-frame `LogEntry` cloning in Live Logs; trimmed bundled Lucide icons to the 59 actually used; resized wordmark PNGs to Retina display dimensions; and switched Windows RAM telemetry to `PrivateWorkingSetSize`.
  - Consolidated the entire engine onto a single process-wide 2-worker Tokio runtime (`bd_ffi::shared_runtime()`), shared `reqwest::Client` / `rustls` TLS pools across auth, Graph, SharePoint, and updater calls, and reduced per-connection SQLite `cache_size` from 2 MiB to 1 MiB.

## [0.3.26]

### Changed
- **Updated macOS Finder sidebar & menu bar cloud symbol**:
  - Replaced the legacy `>>` chevron cloud in `bdsymbol.svg`, `MenuIcon.svg`, `MenuIconAlert.svg`, and `cloud.svg` with the new Horizon Dusk three-lobe overlapping cloud silhouette so the Finder sidebar and macOS menu bar match the new brand icon.
- **Dedicated transparent cloud-only icon for Windows Explorer & system tray**:
  - Added an 8-resolution transparent cloud-only `BetterDriveCloud.ico` (`16`–`256` px, resource ID `-8`) and updated `tray-32.rgba`, optically tuned for crisp small-size legibility on both light and dark Windows Explorer navigation panes, context submenus, and Windows/Linux system trays without a background tile.
- **Faster GitHub Actions release builds**:
  - Runs Windows x64 and Windows ARM64 builds in parallel on release tags and increases release `codegen-units` from `1` to `4` (keeping `lto = "thin"`).

### Fixed
- **French & narrow-window storage strip overlap**:
  - Replaced the verbose online-only sentence in the local storage value slot with compact `0 o` / `0 B` + a truncated `· En ligne` / `· Online-only` hint, added proper truncation/overflow clamping across both halves, and stacked the Cloud/Local strip vertically on narrow windows.

## [0.3.25]

### Added
- **Horizon Dusk brand redesign & pixel-perfect platform icons**:
  - New translucent three-lobe Liquid Glass cloud icon (*Horizon Dusk*: Indigo, Orchid Rose, Warm Apricot) on a bright pearl squircle, replacing the dark background icon across macOS (`AppIcon.appiconset` 16–1024 px with optical scaling and pixel-snapped margins for crisp Finder small icons), Windows (7-resolution `BetterDrive.ico`), Linux (`docs/icon.png`), and in-app chrome.
  - Refreshed Light and Dark themes harmonized with the Horizon Dusk palette across every surface, control, progress bar, and navigation highlight.
- **Live RAM, CPU & Network sidebar sparkline**:
  - GPU-painted 36-sample (1 Hz) cubic Bézier sparkline that fades smoothly into the sidebar rail, tracking real process memory footprint, CPU usage, and transfer throughput (`bd-activity` byte counters + cross-process journal tracking) with clickable series focus chips.
- **Fluid, OS-Reduce-Motion-aware interface animations**:
  - Smooth horizontal sliding pills on all segmented controls, vertical sliding highlight plates on sidebar drive and navigation rows, animated switches, stroke-drawn animated checkboxes, smooth storage bar glides, and directional page & Activity tab transitions — all automatically honoring OS reduced-motion preferences.

### Changed
- **Simplified 3-page layout & zero-CLS notifications**:
  - Streamlined navigation from 5 pages into **Overview**, **Activity** (*Transfers* / *Logs*), and **Settings** (*Preferences*, *Notifications*, *About* + collapsible *Migration & diagnostics*).
  - Redesigned **Overview** with a compact above-the-fold Hero card (*Open folder* primary CTA), a 2-column Cloud/Local storage strip, a glanceable **Recent files** card, and 3 collapsed progressive-disclosure accordions (*Folders & offline storage*, *Transfer rules*, *Account & connection*).
  - Replaced inline top notice banners with floating bottom-right snackbars (eliminating layout shift), increased button heights for comfortable targeting (`32px`), aligned sidebar drive rows on a strict 9 px left grid with a flush-right `+` trigger, and matched inner hover radii on rounded cards and accordions to prevent corner bleed.

## [0.3.24]

### Changed
- **Dedicated `BetterDrive` Explorer submenu on Windows**:
  - Groups all BetterDrive right-click actions (*Open with AutoSave*, *Share*, *Copy link*, *Manage access*, *View online*, *Version history*) into a single cascading `BetterDrive` submenu with the app icon instead of cluttering the top-level context menu.
  - Retroactively sweeps and removes all legacy top-level `BetterDrive.*` registry entries on startup, refresh, and uninstall, notifying Explorer immediately via `SHChangeNotify`.

### Fixed
- **macOS local disk usage calculation stuck forever**:
  - Triggers `refresh_disk_usage()` automatically as soon as macOS's asynchronous File Provider domain check resolves `folder_enabled`, fixing the Storage card staying stuck on *"Calculating disk usage…"* at startup.
  - Switches `HostServices.diskUsage()` from recursively walking `~/Library/CloudStorage` to Apple's instant `NSFileProviderManager.enumeratorForMaterializedItems()` index (with a 15 s timeout and page-loop guard) so cloud-only folders are never traversed or enumerated.

## [0.3.23]

### Added
- **Reliable native Microsoft Office AutoSave & Co-Authoring on Windows (zero OneDrive dependency)**:
  - Registers a per-user `BetterDriveOpen` default verb under `HKCU\Software\Classes\<ProgId>\shell` for the 7 modern Office OOXML ProgIds (only when Microsoft Office is installed and owns the extension, leaving `HKLM` and non-BetterDrive files untouched, and restoring everything cleanly on uninstall).
  - Double-clicking synced Word, Excel, or PowerPoint files inside BetterDrive opens them directly via Microsoft's native Office URI scheme (`ms-word:`, `ms-excel:`, `ms-powerpoint:`) with **AutoSave ON**, instant saves, and real-time co-authoring — while 0-byte brand-new files, unsynced local edits, and files outside BetterDrive open locally with zero data loss.
  - Automatically cleans up legacy `v0.3.14`–`v0.3.22` Office COM / `SyncEngines` takeover registry keys on startup, refresh, and uninstall.

### Fixed
- **Windows Office atomic safe-save (`ReplaceFileW`) on Cloud Files placeholders**:
  - Tracks temporary swap backups (`~WRL####.tmp`, `ppt####.tmp`, `*.$tmp`, `*.~tmp`, and Excel's 8-hex-char extensionless backups) in `bd-cloudfiles` so `Filter::rename` and `Filter::delete` allow local atomic saves without failing or deleting remote files on SharePoint/OneDrive.
  - Keeps brand-new 0-byte Explorer Office files local until Office saves real content, defers sync/dehydration while a `~$` Office lock file is present, and ignores `*.$tmp`, `*.~tmp`, and `.~*` temp files.
- **SharePoint OOXML property promotion & `412 Precondition Failed` resilience**:
  - Detects when SharePoint Document Libraries inject metadata XML into uploaded `.docx` / `.xlsx` / `.pptx` files on commit (changing server size and `QuickXorHash`), immediately aligning the local placeholder (dehydrating unpinned files with updated metadata, updating pinned files via `update_pinned`, and self-healing mismatched sizes in `reconcile()`) to prevent false unsynced-edit fallbacks and truncated re-hydrations.
  - Uses Windows Cloud Files placeholder in-sync state (`InSync && ModifiedDataSize == 0`) in `resolve_office_open_uri_with_sync_state()` so synced hydrated Office documents open directly in cloud AutoSave mode.
  - Retries `Op::Replace` once with a fresh `eTag` when SharePoint bumps metadata `eTag` with unchanged content, and retries `Drive::read` at `offset == 0` on `412`.

## [0.3.22]

### Fixed
- **Fix OneDrive CoAuth handshake echo bug**:
  - `{5B72E028-5CD4-4425-BD1D-8CA8B6E720D3}, 1` is a bidirectional handshake key (Office sends `excel.exe`/`winword.exe` in `SaveProperties` and expects `onedrive.exe` capability JSON back from `RetrieveProperties`). Stops caching Office's incoming client JSON over our server handshake while still persisting Office's `ClockPrefix`/`ChecksumHash` (`pid=3`) and version blobs.

## [0.3.21]

### Fixed
- **Prevent Microsoft `FileCoAuth.exe` from hijacking Office AutoSave & fix Business `CID` path**:
  - Overrides all 7 Office/SyncEngine COM CLSIDs hosted by `FileCoAuth.exe` under `HKCU` during `--office-takeover-on` (all cleanly reverted by `--office-takeover-off`) and stops any stale `FileCoAuth.exe` so Office can no longer launch `FileCoAuth.exe` via a secondary CLSID and hijack `{71DCE5D6-...}` back in COM SCM.
  - Stops writing `CID` to `Providers\OneDrive` / `Providers\BetterDrive` registry subkeys for Business (`mysite`/`teamsite`) roots (only keeping `CID` in memory for `PKEY_OD_ACCOUNT_CID`), preventing Word/Excel from misinterpreting the CID GUID as a Personal folder name.

## [0.3.20]

### Fixed
- **Prevent Office "Upload Blocked" on AutoSave**:
  - Stops fabricating a synthetic 75-byte Cobalt version waterline (`{B2F9B9D6-...}, 6`), leaving it empty until Office persists a real waterline via `SaveProperties`.
  - Persists and serves back properties written by Office through `IStorageProviderPropertyHandler::SaveProperties` (and logs them to `office-com.log` for diagnostics).
  - Extracts the signed-in user's real Entra ID `oid` from BetterDrive's cached OAuth JWT (`token.json`) for `PKEY_OD_ACCOUNT_CID` (zero OneDrive dependency).

## [0.3.19]

### Fixed
- **Full 27-property `FileCoAuth` COM parity for Windows Office AutoSave**:
  - Implements all 27 first-party OneDrive `IStorageProviderPropertyHandler::RetrieveProperties` keys queried by Microsoft Office (`PKEY_ParsingPath`, OneDrive CoAuth protocol handshake JSON with `app_protocol_version: 10` & `reserved-isOfflineHandler: 1`, 75-byte file version waterline blob, 24-byte SharePoint file GUID + version, `VT_FILETIME` last-write timestamp, `VT_UI8` file size, sync state & capability flags, auxiliary hash slots, and account CID).

## [0.3.18]

### Added
- **Open with AutoSave (*Ouvrir avec enregistrement auto*) in Windows Explorer**:
  - Adds a dedicated right-click action for Office documents (`.docx`, `.docm`, `.xlsx`, `.xlsm`, `.xlsb`, `.pptx`, `.pptm`) inside BetterDrive folders that launches desktop Word, Excel, or PowerPoint directly via the native Microsoft Office URI scheme (`ms-word:`, `ms-excel:`, `ms-powerpoint:`) with AutoSave and real-time co-authoring enabled.
  - Resolves SharePoint/OneDrive URLs offline from `state.db` with an automatic Graph API fallback.
- **Experimental reversible Windows double-click AutoSave hook (`--office-takeover-on` / `--office-takeover-off`)**:
  - Opt-in CLI command that registers BetterDrive's roots under `Providers\OneDrive` and overrides OneDrive's `FileCoAuth` COM CLSID (`{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}`) strictly per-user under `HKCU` (leaving `HKLM` untouched), serving both `BetterDrive` and `OneDrive` class factories from `--office-com-server`.
  - Instant, clean rollback via `--office-takeover-off`, restoring official OneDrive's `FileCoAuth.exe` and BetterDrive's isolated `Providers\BetterDrive` hive.

## [0.3.17]

### Fixed
- **Windows Office AutoSave & Co-Authoring checksum & flags**:
  - Registers `HashAlgorithm = "SHA512"` under `HKCU\SOFTWARE\SyncEngines\Providers\BetterDrive` and returns raw 64-byte SHA-512 checksums in `PKEY_StorageProviderFileChecksum` (cached in `office-hashes.json` only when the local file matches the synced server hash, matching Office's third-party sync engine contract instead of OneDrive's internal 20-byte QuickXorHash).
  - Returns `PKEY_StorageProviderFileFlags` (`VT_UI4 = 1`) for coauthorable Office documents so Word, Excel, and PowerPoint open them with co-authoring and AutoSave enabled instead of falling back to local mode.

## [0.3.16]

### Fixed
- **Windows Microsoft Office integration isolation & COM marshaling**:
  - Registers BetterDrive under its own `HKCU\SOFTWARE\SyncEngines\Providers\BetterDrive` hive (matching BetterDrive's `BetterDrive!...` Cloud Files SyncRoot ID) instead of overwriting `Providers\OneDrive\Handler`, preventing any interference with official OneDrive's `FileCoAuth.exe` and automatically restoring OneDrive's original `Handler` on upgrade.
  - Strips Windows extended-length `\\?\` path prefixes when matching Office document paths against registered mount points, switches COM property store creation to `CLSID_InMemoryPropertyStoreMarshalByValue`, honors registry-configured `HashAlgorithm`, and writes diagnostic COM traces to `%LOCALAPPDATA%\BetterDrive\office-com.log`.

## [0.3.15]

### Added
- **OneDrive-parity file & folder context menu on Windows Explorer and macOS Finder**:
  - **Share** (*Partager*), **Copy link** (*Copier le lien*), **Manage access** (*Gérer l’accès*), **View online** (*Afficher en ligne*), and **Version history** (*Historique des versions*, files only), alongside the built-in *Always keep on this device* and *Free up space* actions.
  - Opens native SharePoint / OneDrive for Business dialogs (`sharedialog.aspx` for Share & Manage access, `Versions.aspx` for Version history) and falls back cleanly to `webUrl` on Personal OneDrive.
  - Embeds dedicated multi-resolution Fluent icons for every menu entry on Windows (`Shared`, `Share`, `Copy link`, `Manage access`, `View online`, `Version history`) and cleans up legacy verb keys automatically.
- **Shared status icons (`👤`) in Windows Explorer & macOS Finder**:
  - Syncs Microsoft Graph's `shared` facet into SQLite (schema v9, automatically re-evaluating shared state on next sync and refreshing icons whenever shared status changes).
  - Displays the native Shared person badge next to the cloud status icon in Windows Explorer via Cloud Files item properties (`set_item_properties`), and exposes `NSFileProviderItem.isShared` to macOS Finder.

## [0.3.14]

### Added
- **Native Microsoft Office AutoSave & Co-Authoring on Windows**:
  - Registers BetterDrive sync roots under `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive` (`MountPoint`, `UrlNamespace`, `WebUrl`, `GraphDriveId`, `LibraryType`, `IsOfficeSyncIntegrationEnabled`) for OneDrive Personal, OneDrive for Business (`mysite`), and SharePoint document libraries (`teamsite`).
  - Ships a per-user out-of-proc COM `IStorageProviderHandler` / `IStorageProviderPropertyHandler` server (`--office-com-server`, no administrator privileges required) returning `PKEY_StorageProviderFileRemoteUri`, raw 20-byte `QuickXorHash` (`PKEY_StorageProviderFileChecksum`), and `PKEY_StorageProviderFileIdentifier` offline from SQLite WAL, while transparently delegating non-BetterDrive paths to official OneDrive's `FileCoAuth.exe` so both clients coexist safely.
  - Added Office upload cohabitation in `bd-cloudfiles` so direct saves from Word, Excel, and PowerPoint matching the remote `QuickXorHash` are adopted cleanly without redundant uploads or false conflicts.
  - Added cross-platform `office_integration` module (`core`, `windows`, `macos` FFI bridge, Linux `noop`) and diagnostic probe tools (`tools/probe-office-service-win`, `tools/probe-office-service-macos`).

## [0.3.13]

### Added
- **Multi-account support on macOS**: Added per-account macOS File Provider domains (`onedrive` for the primary account, `onedrive-<N>` with distinct Finder display names for additional accounts) and enabled the sidebar *Accounts* section and **`+ Add an account`** (*Ajouter un compte*) button on macOS to match Windows and Linux.
- **On-demand file actions on macOS (*Free up disk space*, *Download all*, and per-file *Free up space*)**:
  - **Free up disk space** (*Libérer de l'espace disque*): Evicts materialized files back to cloud-only via `NSFileProviderManager.evictItem(identifier:)` with live progress bars, safely skipping open or unsynced files.
  - **Download all** (*Tout télécharger*): Checks Finder-accurate available APFS space (`volumeAvailableCapacityForImportantUsageKey`) for the pre-download fit warning, hydrates all cloud-only folders and files via `NSFileCoordinator` with live progress, and supports immediate cancellation via `NSFileCoordinator.cancel()`.
  - **Per-file Free up space**: Enabled in the *Activity* item menu on macOS to evict individual downloaded files back to cloud-only.

## [0.3.12]

### Added
- **Local disk space used (*Espace utilisé sur le disque*)**: The Storage section now shows how much physical disk space your synced/downloaded files actually occupy on this computer (skipping cloud-only placeholders without hydrating them on Windows, macOS APFS File Provider, and Linux FUSE), alongside file count, space saved online-only, and a manual refresh button.
- **Pre-flight disk space warning & cancellation for *Download all* (*Tout télécharger*)**: Clicking *Download all* now opens a warning confirmation showing the total visible drive size (respecting hidden folders), available space on the target disk, and whether it will fit (with exact remaining space or shortage). Once started, *Download all* can be cancelled at any time from both the Hero bar and the *Download all* row.
- **Live progress bars everywhere (including sidebar account cards)**: Every account card in the sidebar now displays a compact live sync status and progress bar whenever it is active, and all sync actions (*Download all*, *Free up disk space*, uploads/downloads, OneDrive file-list refreshes, and *Activity* tasks) visualize real determinate or smooth animated progress bars instead of spinners.
- **Live system tray / menu bar status**: The tray menu and hover tooltip now continuously reflect whatever is happening across all accounts (active file transfers with progress, *Download all*, *Free up disk space*, refreshes, Microsoft throttling/network waits, refusals, or errors) instead of staying stuck on *Connected* / *Up to date*.

### Improved
- **Unified *Sync* & *Account* page**: Merged *Account* into *Sync* in a clear top-to-bottom order (Status hero → Write refusals → Storage & local disk usage → Files & folders with *Choose folders* → Transfer rules → Account), moved *Add an account* to a full-width button directly beneath the sidebar accounts list, and removed the redundant *Add an account* card and *Name in Explorer/Finder* row.
- **Restore & focus window after browser sign-in**: Automatically restores (including un-minimizing/unhiding) and brings the BetterDrive window back to the front on macOS, Windows, and Linux as soon as OneDrive browser sign-in completes.
- **Removed unused custom keyboard shortcuts**: Removed custom navigation/action shortcuts (`Cmd/Ctrl+1..6`, `P`, `R`, `L`, `0`, `Escape`) and their UI hints while keeping standard macOS `⌘Q` to quit.

## [0.3.11]

### Improved
- **OAuth 2.0 PKCE browser sign-in (`http://localhost`)**: Replaced Device Code Flow as the primary sign-in method with Authorization Code + PKCE over an ephemeral loopback listener (dual IPv4/IPv6), avoiding Conditional Access device-code blocks and eliminating manual code copy-paste while keeping Device Code Flow as an automatic fallback (and via `betterdrive login --device-code`).
- **Least-privilege default scopes (`Files.ReadWrite`)**: Narrowed initial sign-in scopes from `Files.ReadWrite.All` to `Files.ReadWrite` so standard OneDrive sign-in avoids Microsoft Entra ID's default admin-consent block on `.All` permissions.
- **Incremental SharePoint consent**: `Files.ReadWrite.All` and `Sites.ReadWrite.All` are now requested only when adding a SharePoint library, automatically prompting re-consent on the matching account if needed.

## [0.3.10]

### Added
- **Unified Design System & Bundled IBM Plex Typography**: Created a dedicated theme and UI kit (`theme.rs`, `ui.rs`, `DESIGN.md`) with bundled **IBM Plex Sans** (Regular–Bold) and **IBM Plex Mono** (Regular–Medium) fonts, glacial-slate Light/Dark tokens (WCAG AA ≥ 5:1 muted text contrast), a strict 5-role button taxonomy, recessed segmented controls, and soft-tinted filter pills.
- **Live search in Activity & Logs**: Added inline search fields to filter *Activity* transfers by filename/path/reason and *Logs* entries by message, area, or account.
- **Localized inline recovery hints on write refusals**: Each refusal row now shows concrete, localized guidance right under the error (e.g. forbidden OneDrive filename characters, locked file, full quota) instead of requiring an external GitHub doc lookup.

### Improved
- **Visible hover plates & pointer cursors everywhere**: Synchronized `gpui-component` theme tokens so ghost, secondary, icon, segmented, switch, checkbox, context-menu, and list-row hovers always have clear contrast in both Light and Dark modes, with pointer cursors on every enabled control (`default` when disabled) and crisper `4 px` context-menu item hover corners.
- **Responsive layout down to 680 px**: The *Sync* hero card switches cleanly into a two-tier layout with a bottom action bar below `980 px`, the sidebar adapts from `248 px` to `212 px` below `860 px`, and multi-action rows, headings, refusals, and footers wrap automatically without crushing text.
- **Visual hierarchy, feedback & keyboard accessibility**:
  - Anchored the *Sync* hero card with subtle elevation and descending type scale (`18 px → 14 px → 12 px`), tinted the *Refusals* alert card with per-row alert icons, muted resting ghost buttons, and unified the dismissible notice banner across all 6 pages (plus inline `Copied` feedback on clicked log rows).
  - Added `FocusHandle`, Tab stops, `Enter`/`Space` activation, and `:focus-visible` rings to segmented controls, filter toggles, sidebar items, account/storage cards, and log rows; bound `Escape` to dismiss inline confirmations, disclosures, and notices.
  - Added 2-step confirmation for *Free up space*, live inline validation for bandwidth limits, disabled unchanged folder renames, always-visible current-space sidebar card, *Activity* error badge, visible keyboard shortcut hints, humanized status copy (*Up to date · N items*), localized log lines, and platform-aware file manager labels in empty logs.

## [0.3.9]

### Improved
- **Color-coded file-type icons in Activity**: *In progress* and *Recent* activity rows now display distinct file-type icons (PDF, Word, Excel, PowerPoint, images, video, audio, archives, code, installers, folders) inside softly tinted tiles.
- **Full SharePoint error messages & readable copied logs**: Raised Graph error message truncation from 300 to 800 characters so long SharePoint path-limit errors retain the actual reason at the end, and resolved internal `AppData\...\accounts\N` paths to folder names when copying logs.

### Fixed
- **Windows RAM bloat (~420 MB) & constant single-core CPU usage**:
  - Guarded `SyncFilter::fetch_placeholders` against self-triggered directory scans (`Self::ours`) and replaced `cloud-filter`'s 16 KiB polling watcher with a dedicated event-driven (`WaitForMultipleObjects`, 64 KiB buffer) `RootWatcher` that never hydrates unopened folders on overflow and bounds/shrinks pending path sets.
  - Fast-pathed untouched cloud-only files and partial folders in `send_one` / `enqueue_dirty_under` before opening Win32 placeholder handles, and released per-directory tables in `reconcile` before recursing.
  - Cached the HTTP/TLS `GraphClient` and reused the dedicated refresh SQLite connection in `Bridge` instead of recreating TLS cert stores and DB connections every 10 seconds per account.
  - Lowered SQLite `cache_size` from 16 MiB to 2 MiB, added `PRAGMA shrink_memory` after delta scans and folder reconciles, and dropped the redundant second SQLite connection in `bd-mount` when polling is owned by the app.
- **Activity & Logs scrolling**: Removed the nested outer scroll container on the *Activity* page so mouse-wheel scrolling works inside *Recent* and *Logs* instead of scrolling the outer pane.
- **"Show in File Explorer" & "Open" on Windows**: Implemented `WindowsHost::reveal_item` (`explorer.exe /select,"<path>"` via `CommandExt::raw_arg`) and `WindowsHost::open_item` (`explorer.exe "<path>"`), fixing GPUI's silent uninitialized-COM failure and letting Explorer populate/hydrate Cloud Files items on demand.

## [0.3.8]

### Improved
- **Official OneDrive & SharePoint icons + aligned sidebar**: Replaced generic icons with optically balanced 128×128 Fluent OneDrive and SharePoint icons in both the sidebar account switcher and the Sync status card (showing *Connected to SharePoint* for SharePoint libraries), and flush-aligned account and library cards on the same left rail.
- **Open online shortcut**: Added an *Online* (*En ligne*) button on the Sync status card that opens the current OneDrive or SharePoint library directly in the browser.
- **Clearer remote deletion logs & live read tracking**: Explicit refreshes appear immediately in *Activity → Transfers*, startup logs are no longer missed by `seen_log_seq`, and bulk remote deletions are logged as `Removed remotely: N items` instead of `Refreshed file list`.

### Fixed
- **500× faster remote & local folder subtree operations in SQLite**: Fixed all four `WITH RECURSIVE` queries in `bd-store` (`apply_delta_page`, `remote_record_delete`, `remote_touch_subtree`, `local_mark_subtree_seen`) using `CROSS JOIN` so SQLite drives from the recursive worktable into the `(drive_id, remote_parent_id)` index instead of doing an `O(N²)` full-drive scan — cutting multi-minute single-core stalls when deleting large SharePoint folders down to a few milliseconds.

## [0.3.7]

### Improved
- **Cleaner sidebar navigation**: Grouped OneDrive accounts and their SharePoint libraries hierarchically (with distinct Cloud and SharePoint icons instead of repeating emails), split navigation into *This drive* (*Sync*, *Account*) and *App* (*Activity*, *Notifications*, *General*, *About*), merged *Activity* and *Logs* into a single page with *Transfers | Logs* segmented tabs (`Ctrl+L` / `Cmd+L` still opens *Logs* directly), and widened the sidebar to `264 px` so library names no longer truncate.
- **More readable live logs**: Sync log entries now display the folder name instead of the internal `AppData\...\accounts\N` path, and folder refresh summaries omit zero counters.

### Fixed
- **Prevented mass placeholder creation (`+xxxx created`) and CPU/RAM spikes on Windows**: Fixed `listed(path)` in `bd-cloudfiles` to check `CF_PLACEHOLDER_STATE_PARTIAL` via `CfGetPlaceholderStateFromFileInfo` (`PHCM_EXPOSE_PLACEHOLDERS`) instead of relying solely on `FILE_ATTRIBUTE_RECALL_ON_OPEN`, stopping `reconcile()` from descending into unopened placeholder directories and creating thousands of placeholders on every remote sync.
- **Lower refresh overhead on large drives**: Skip redundant folder walks when a refresh signal arrives without new remote changes (`change_anchor`), use a compact 512-byte placeholder metadata buffer during walks, and cleanly remove legacy non-empty partial directories when deleted remotely.

## [0.3.6]

### Fixed
- **Bulk folder deletion without throttling or error spam**: Coalesce Windows Explorer's bottom-up child deletes in a dedicated background queue and collapse descendant deletes into a single recursive parent folder `DELETE` whenever the parent folder is also deleted, preventing hundreds of simultaneous requests, `429` throttling, *OneDrive unreachable* toasts, and accidental resurrection during `refresh`.
- **Microsoft Graph concurrency cap & shared `Retry-After` gate**: Limit concurrent Graph HTTP requests to 6 across cloned clients and share `Retry-After` backoff deadlines so a single `429`/`503` pauses all queued requests together instead of exhausting retries.
- **Ignore already-deleted children**: Treat `not_found` on child deletes as already completed when the parent folder was just deleted recursively.

## [0.3.5]

### Added
- **Live human-readable Logs panel**: Added a dedicated *Logs* (*Journaux*) tab (`Ctrl+L` / `Cmd+L`) showing real-time folder, Explorer, sync, and network events with *All / Alerts / Errors* filters, *Pause / Resume* freeze toggle, one-click *Copy* (full log or individual line), and *Clear*.

### Fixed
- **Windows File Explorer "Free up space" stuck on *Sync pending* & high CPU**:
  - Removed the self-deadlocking file open inside `SyncFilter::dehydrate` (which caused Windows' own dehydration requests to fail with `NotInSync`), and added `SyncFilter::dehydrated` shell notifications.
  - Enabled `allow_pinning(true)` and `HydrationPolicy::AutoDehydrationAllowed` on sync root registration (upgrading existing BetterDrive folders automatically) and enabled `Session::block_implicit_hydration()`.
  - Added a `CfDehydratePlaceholder` (`FileExt::dehydrate`) fallback, non-hydrating attribute handles for `CfSetPinState` / `CfGetPlaceholderInfo`, bounded retry backoff for transient Explorer handles, and empty (0-byte) placeholder handling.
  - Eliminated CPU spin loops by deduplicating queued paths per sync pass, short-circuiting unchanged placeholders via file attributes, and setting `MissedTickBehavior::Delay` on the mount tick timer.

## [0.3.4]

### Fixed
- **Stay in system tray when closing the main window**: Set GPUI's `QuitMode::Explicit` so closing the main window on Windows and Linux (with a tray icon) hides BetterDrive to the system tray instead of quitting the app, while still allowing *Quit BetterDrive* from the tray or `Ctrl+Q` to exit cleanly.
- **Windows File Explorer "Free up space" & "Always keep on this device"**: Honor `PinState::Unpinned` (dehydrating files/folders, clearing the pending pin state, and notifying Explorer) and `PinState::Pinned` (hydrating cloud-only files via `CfHydratePlaceholder`), implement the `SyncFilter::dehydrate` callback, and recover already-pending items on startup so files no longer remain stuck on *Sync pending*.

## [0.3.3]

### Fixed
- **Empty (0-byte) file uploads on SharePoint & OneDrive for Business**: Always send an explicit `Content-Length` header on simple `PUT .../content` uploads and replacements so SharePoint/IIS no longer rejects empty files (such as *New → Text Document*) with `HTTP 411 Length Required`.
- **Readable refusal details**: Parse Microsoft Graph JSON and IIS HTML error responses into concise details and show them alongside generic refusal labels (e.g. *refused by OneDrive (HTTP 411: Length Required)*) instead of hiding the underlying server error.

## [0.3.2]

### Fixed
- **Windows profile folder migration**: Compare files against OneDrive's SQLite tree (`state.db`) directly instead of reading the mounted Cloud Files folder from inside the provider process (where Windows suppresses `fetch_placeholders`), preventing already-synced subfolders from being recreated locally during migration.
- **Windows Cloud Files folder & file adoption**: Adopt unmarked local directories that match an existing OneDrive folder in-place (instead of failing with `name_taken` notifications) and adopt byte-identical unmarked local files via QuickXorHash without re-uploading.
- **Pause synchronization on fetch**: Reload shared `prefs.json` before checking pause state in `fetch`.

## [0.3.1]

### Added
- **Windows profile folder migration**: Automatically detects Windows Known Folders (Desktop, Documents, Pictures, Music, Videos, Downloads) redirected into the official OneDrive folder and offers one-click reversible migration into BetterDrive (during first-run setup and on the *About* page), safely copying any local-only unsynced files without touching cloud-only placeholders or deleting the old folders.

### Fixed
- **Windows OneDrive stop & live status detection**: Stopping the official OneDrive app now also disables per-user OneDrive scheduled tasks (Startup, Standalone Update, Reporting) and terminates lingering helper processes (`OneDrive.Sync.Service.exe`, `FileCoAuth.exe`, `OneDriveFileSyncHelper.exe`, `OneDriveStandaloneUpdater.exe`), restoring them cleanly on *Bring OneDrive back*. The *About* page now re-checks live OneDrive status on open and shortly after stopping, and shows *Stop OneDrive* again if Windows or Office relaunches it.

## [0.3.0]

### Changed
- **Full read-write sync by default**: Removed the read-only-by-default mode and single-folder write guardrail so BetterDrive works like native OneDrive across the entire drive on macOS, Windows, and Linux (CLI `betterdrive mount` retains optional `--read-only` and `--write-folder` flags).
- **OneDrive & SharePoint permissions respected**: BetterDrive now honors each user's real file and folder permissions from Microsoft Graph, mapping `403 AccessDenied`, `423 Locked`, and `507 QuotaExceeded` to native Finder/Explorer/FUSE errors and localized refusal messages, tracking read-only items/folders in SQLite (`SCHEMA_V8`), and refreshing permissions automatically on delta updates or manual Refresh.

## [0.2.1]

### Fixed
- **Onboarding & first-run flow**: Setup no longer blocks on full OneDrive enumeration (safe for 1M+ item drives), no longer opens macOS System Settings unexpectedly, and transitions cleanly to live sync status.
- **macOS Finder & File Provider**: Fixed the sandbox permission error when clicking *Open* on the BetterDrive folder; switched to a persistent File Provider engine with root-scoped sync anchors, collision-aware error handling, activity feed logging for Finder transfers, `.preserveDirtyUserData` on domain removal, login-item launch detection, and an *Open folder* menu bar item.
- **Windows single-instance & Cloud Files**: Clicking the BetterDrive icon while already running now brings the existing window cleanly to the foreground instead of freezing; hardened Cloud Files against rename clobbering, equal-size hashless adoption, pinned-file dehydration, mid-upload edit loss, and refused-directory retry loops; preserved autostart preference across silent updates.
- **Linux FUSE 3 & desktop host**: Eliminated the FUSE upload mutex deadlock, mid-upload edit loss, idle FD leaks, and `opens` underflow; implemented `fsync` durability, decoupled tray startup from mount initialization, verified `systemctl` exit status, and unmounted active folders during `install.sh --remove`.
- **Core engine, auth & reliability**: Serialized cross-process token refreshes and activity compaction with OS file locks, shared owning account tokens for SharePoint libraries, added resumable chunked uploads and sleep/wake HTTP retries, cascaded folder tombstones in SQLite delta sync, protected APFS/NTFS case-only renames, ignored macOS safe-save temps and `.DS_Store` in read-only mode without false refusal alerts, and fixed spinner alignment, inline expired-session re-auth, Activity truncation, and French localization.

## [0.2.0]

### Added
- New app icon and glacial cyan-cobalt palette across macOS, Windows, and Linux.
- Subtle, interruptible animations for inline disclosures (*Excluded files*, *Bandwidth limits*, *Choose folders*), confirmation notices, device-code reveal, and first-run setup — respecting the OS Reduce Motion setting live on macOS, Windows, and Linux.
- Virtualized scrolling for the Recent Activity list and top-level folder picker so large histories and drives stay responsive.
- Keyboard shortcuts (`Cmd/Ctrl+1`–`6`, `Cmd/Ctrl+P`, `Cmd/Ctrl+R`, `Cmd/Ctrl+0`, `Cmd/Ctrl+Q`), Activity filters (*All* / *Errors* and per-account), inline confirmation before removing a folder or downloading all files, and one-click *Copy diagnostics* on the About page.

### Changed
- Redesigned desktop layout with calmer neutral chrome, collapsed *Transfer rules* summaries, clearer first-run setup guidance, and wider sidebar spacing for French and English labels.

### Fixed
- Hardened SQLite, HTTP/Graph, FUSE, Cloud Files, FFI, and macOS File Provider internals (atomicity, timeout/retry safety, symlink/path checks, and zero Clippy warnings across the workspace).
- Spinners rotate at constant linear speed and show a clear loading label under Reduce Motion.

## [0.1.6]

### Added
- The About page says what the update check is doing: checking, up to date,
  downloading, waiting for the transfers in progress, or why it failed.
- Releases have one file per platform, named
  `BetterDrive-<version>-<system>-<architecture>`, and the Mac app comes as a
  disk image.

### Fixed
- Windows: the Status column and the cloud icons show the first time a folder
  is opened, not only after leaving it and coming back.
- A click on "Check for updates" installs a downloaded update right away
  instead of waiting for a quiet moment.

## [0.1.4]

### Added
- Windows and Linux: updates install themselves. The download is checked
  against the SHA-256 published with the release.
- Adding a SharePoint library asks for the folder's name and where it goes.

### Fixed
- Windows: a SharePoint library read with an account that already has its
  OneDrive folder gets its own folder instead of sharing that one's
  registration.
- Nothing is read from OneDrive before the first sync is started.

## [0.1.2]

### Added
- The "Sync" button of a SharePoint library adds it with its own folder
  (Windows and Linux).

## [0.1.1]

### Added
- Several accounts on one computer, each with its own named folder.
- Activity page: what is in progress, file by file, and what happened.
- The first sync starts on a click, with its progress shown.
- Windows and Linux apps, with installers.
