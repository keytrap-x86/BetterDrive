# Automatic OneDrive → BetterDrive Migration & In-Place Folder Takeover

This document specifies the design, invariants, edge cases, and verification strategy for BetterDrive's **Automatic OneDrive Migration Wizard** — including **non-destructive in-place takeover** of existing OneDrive / SharePoint folders and reversible OneDrive disablement across Windows, macOS, and Linux.

---

## Core Guarantees (Non-Negotiable Safety Invariants)

1. **Zero data loss, zero permanent deletion:** OneDrive is never uninstalled and its user files are never deleted. Local-only or modified files are always verified by content hash (`QuickXorHash`), never dropped.
2. **Zero hydration of cloud-only files during audit or takeover:** Every inspection uses metadata-only OS APIs (`CfGetPlaceholderInfo` / `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` on Windows, `NSURLUbiquitousItemDownloadingStatusKey` on macOS). A file is hashed *only* when 100% of its bytes are confirmed on disk (`on_disk_data_size == file_size`).
3. **Never interpret absent local items as remote deletions during adoption:** During takeover, absent folders are never treated as remote deletions — they appear safely as cloud-only placeholders (automatic Selective Sync import into `Prefs.hidden_folders` is planned).
4. **Full reversibility ("Bring OneDrive back"):** Every registry change, scheduled task, Explorer Navigation Pane pin, `SyncEngines\Providers\OneDrive` entry, and Linux service / autostart change is snapshotted to JSON before mutation so the user can revert cleanly at any time.
5. **Journaled takeover state:** Multi-step migration persists a phase checkpoint (`takeover-state.json`) and queued pin snapshot (`pending-pins.json`) so a crash, reboot, or cancellation mid-way can roll back cleanly via Settings.

---

## Five-Phase State Machine

```text
Phase 1: Discovery & Pre-Flight Audit (100% read-only; OneDrive untouched)
   │  Detect accounts, SharePoint libraries, KFM folders, SyncRootIds, NavPane CLSIDs,
   │  GPO/Intune policies, Personal Vault, remoteItem shortcuts, open Office locks,
   │  hydrated vs. dehydrated vs. pinned counts.
   ▼
Phase 2: Authenticate & Enumerate into state.db (OneDrive still running)
   │  Sign in each selected account, run Graph delta enumeration into SQLite,
   │  verify Drive ID / Tenant / CID match against OneDrive's local config.
   │  (Zero downtime if sign-in fails or the user cancels.)
   ▼
Phase 3: Snapshot & Clean Shutdown of Official OneDrive
   │  Save reversible undo snapshot:
   │    - HKCU\...\Run\OneDrive + Explorer\StartupApproved\Run
   │    - User scheduled tasks (`OneDrive *`)
   │    - Explorer NavPane OneDrive CLSIDs (`System.IsPinnedToNameSpaceTree`)
   │    - `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive` subkeys for taken-over roots
   │    - Per-root `PinState::Pinned` relative paths (Windows)
   │  Graceful `/shutdown` → terminate lingering helpers (`FileCoAuth.exe`, etc.)
   │  → verify zero OneDrive sync processes remain.
   ▼
Phase 4: Platform-Native Takeover
   │  • Windows (In-Place): Unregister OneDrive SyncRootId → scrub/revert any leftover
   │    foreign placeholders (hydrated → plain NTFS via `CfRevertPlaceholder`,
   │    dehydrated 0-byte stubs → removed) → verify zero foreign blobs remain →
   │    register & mount BetterDrive at the EXACT same path → `reconcile()` adopts
   │    all hash-matching files in-sync (zero upload/download) → restore `PinState::Pinned`.
   │  • Windows (Side-by-Side fallback): Mount BetterDrive in its own folder + optional
   │    Known Folder Move (`SHSetKnownFolderPath`) + hash-verified unsynced file copy.
   │  • Linux (In-Place): Stop `onedrive` service / XDG autostart → hash-diff against
   │    `state.db` → move old dir to `<dir>.onedrive-backup` → mount BetterDrive FUSE
   │    at exact original `<dir>` → copy unsynced local-only files into mount.
   │  • macOS (Parallel File Provider): Apple `fileproviderd` isolates domains under
   │    `~/Library/CloudStorage/<Provider>-<Name>`, so in-place takeover is forbidden
   │    by the OS. Mount BetterDrive domains cleanly alongside OneDrive and deep-link
   │    to System Settings → Login Items & Extensions → File Providers to disable
   │    OneDrive cleanly (automated unsynced materialized-file scan is planned).
   ▼
Phase 5: Post-Flight Verification & Reversible Safety Net
      Report migrated drives, local GB preserved with zero re-download, unsynced files
      queued, skipped/locked items (if any), and keep 1-click Revert in Settings.
```

---

## Edge-Case Matrix & Mitigations

| # | Edge Case | Risk | Mitigation |
| --- | --- | --- | --- |
| 1 | **Foreign OneDrive placeholder blobs left after `Unregister`** | `bd-cloudfiles::reconcile()` could treat a foreign UTF-8 blob ID as "deleted remotely" and remove it, or `fetch_data` could fail with `MetadataCorrupt`. | `bd_cloudfiles::takeover::prepare_in_place` unregisters OneDrive's `SyncRootId`, walks every listed folder, explicitly calls `CfRevertPlaceholder` on any surviving hydrated placeholder, removes surviving dehydrated 0-byte stubs (`on_disk == 0 && modified == 0`), and **refuses takeover** if any foreign placeholder remains locked. |
| 2 | **Partially hydrated files** | Hashing a partially hydrated file after OneDrive stops triggers a hydration callback to a dead provider and fails/hangs. | Check `PlaceholderInfo::on_disk_data_size() == file_size` before reading any bytes. Partial files with `modified_data_size == 0` are treated as cloud-only stubs; partial files with `modified_data_size > 0` are flagged as blockers and never touched. |
| 3 | **Personal Vault (`Personal Vault` / `Coffre-fort personnel`)** | BitLocker-mounted VHDX / special reparse point inside OneDrive Personal. | Detect by well-known localized names + reparse-point check; never traverse, revert, or upload; surface explicit pre-flight warning. |
| 4 | **SharePoint "Add shortcut to OneDrive" (`remoteItem`)** | Cross-drive shortcut folders inside OneDrive root are not followed as sub-mounts yet. | Detect during pre-flight audit and warn before takeover; never delete or re-upload shortcut targets. |
| 5 | **Open Office documents / Explorer handles** | `CfRevertPlaceholder` fails with `ERROR_SHARING_VIOLATION` on locked files. | Detect running `WINWORD.EXE`, `EXCEL.EXE`, `POWERPNT.EXE`, `OUTLOOK.EXE` and `~$*` lock files in pre-flight; prompt user to save & close before takeover. |
| 6 | **OneDrive resurrection via Office COM or NavPane click** | Clicking the stale OneDrive sidebar icon or opening an Office file via `Providers\OneDrive` relaunches `OneDrive.exe` / `FileCoAuth.exe`. | Set `System.IsPinnedToNameSpaceTree = 0` on OneDrive's HKCU CLSIDs, export & remove taken-over root subkeys under `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive`, disable `Explorer\StartupApproved\Run`, and take `odopen://` links. All saved in undo JSON. |
| 7 | **Enterprise Intune / GPO policies** | `HKLM\SOFTWARE\Policies\Microsoft\OneDrive` (`SilentAccountConfig`, `KFMSilentOptIn`) can force OneDrive to re-sign-in or reclaim Known Folders. | Detect HKLM GPO keys in Phase 1 pre-flight and surface a clear warning for users / IT admins. |
| 8 | **SharePoint document libraries alongside OneDrive** | Stopping OneDrive while only migrating `UserFolder` strands synced SharePoint folders. | Parse `Accounts\Business*\ScopeIdToMountPointPathCache`, `Tenants\*`, and `%LOCALAPPDATA%\Microsoft\OneDrive\settings\Business*\*.ini` (`libraryScope`) to discover every synced SharePoint library. |
| 9 | **Wrong-account folder takeover** | User signs into Personal account while taking over Business folder (or UPN vs. email alias mismatch). | Match Graph `drive_info()` (`webUrl`, `id`, `owner`) against OneDrive's `UserEmail` / `TenantId` / `Cid` / `UrlNamespace` before enabling in-place takeover. |
| 10 | **Selective Sync ("Choose folders")** | Excluded remote folders absent on disk must never be treated as local deletions. | Absent remote folders are never deleted on OneDrive during adoption (they appear safely as cloud-only placeholders; automatic import into `Prefs.hidden_folders` is planned). |
| 11 | **Same-size unsynced local edits** | `mtime + size` heuristic misses same-size edits. | Verify hydrated files with `bd_hash::hash_file` (`QuickXorHash`) against `items.remote_hash`. Matching hash → adopt in-sync; mismatch → keep local file for upload/conflict handling. |
| 12 | **Rollback after in-place Windows takeover** | Launching `OneDrive.exe` on BetterDrive's placeholders fails or duplicates files. | `revert_takeover`: unregister BetterDrive's `SyncRootId` (reverting hydrated files to ordinary NTFS files and clearing BetterDrive's cloud-only stubs) → restore OneDrive's `Providers\OneDrive`, NavPane CLSIDs, `StartupApproved`, `Run`, scheduled tasks → launch `OneDrive.exe` so it cleanly re-adopts plain NTFS files by hash. |

---

## Verification Spike (`tools/probe-onedrive-takeover-win`)

Before deploying in-place takeover to end users, run the standalone Windows probe tool:

```powershell
# 1. Read-only audit of the current machine's OneDrive & SharePoint setup
cargo run -p probe-onedrive-takeover-win -- --audit

# 2. Safe local sandbox test (creates a temp dummy Cloud Files root simulating OneDrive,
#    populates hydrated, dehydrated, pinned, and locally-modified files, runs in-place
#    takeover into a simulated BetterDrive root, and asserts every invariant + rollback)
cargo run -p probe-onedrive-takeover-win -- --test-sandbox
```
