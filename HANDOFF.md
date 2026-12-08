# BetterDrive — Session Handoff (Windows Office AutoSave & Local Safe-Save)

> **Temporary handoff file** — remove `HANDOFF.md` before cutting the final `v0.3.23` release.

## 1. Goal & Current Status

We are stabilizing **native Microsoft Office desktop AutoSave & Co-Authoring** AND **local Office saves** (including brand-new 0-byte `.docx` / `.xlsx` / `.pptx` files created via Explorer *Right-click → New*) on Windows **without requiring the official Microsoft OneDrive client installed**.

The current `HEAD` contains all `0.3.23-rc3` fixes, verified with `cargo test` and Windows `x86_64-pc-windows-gnu` `clippy -D warnings` + `cargo check -p bd-app`, and built as a local test installer (`BetterDrive-0.3.23-rc3-windows-x64-setup.exe`, not yet tagged/released).

### Pending user test on `0.3.23-rc3`
The user has not yet reported test results for `0.3.23-rc3`. Next test checklist:
1. **Brand-new files**: Right-click → **New** Word / PowerPoint / Excel inside BetterDrive → double-click → edit → **Ctrl+S** (must save cleanly with zero errors and zero leftover `.tmp`/`$tmp` files) → close → wait ~3 s for upload → double-click again (must open with **AutoSave ON**).
2. **Existing 0-byte placeholders** (e.g. in `fsc\` from `rc2` testing): double-click → edit → **Ctrl+S** → close → wait ~3 s → double-click again (must open with **AutoSave ON**).
3. **Existing synced Office files**: double-click → verify **AutoSave ON** and edits save cleanly.

---

## 2. Architecture Decisions (Do NOT Repeat Dead Ends)

### Why `FileCoAuth.exe` COM emulation was abandoned (`v0.3.18`–`v0.3.22`)
- Even with all 27 `IStorageProviderPropertyHandler` properties populated byte-for-byte from real `FileCoAuth.exe` (26.213.1101) and all 7 CLSIDs overridden, modern Office (`app_protocol_version: 10`, `reserved-ocsramp: 1`, `Caps = 7`) delegates saves to `FileCoAuthAux1` (`{94269C4E-071A-4116-90E6-52E557067E4E}`) / `OneDrive.exe`, hanging indefinitely on **"Saving..."** and turning AutoSave OFF.
- Leaving that COM server registered also broke `ms-word:ofe|u|https://...` because Word called `FromUri` on our COM server.
- **Do NOT re-introduce `FileCoAuth` COM takeover.** `cleanup_legacy_office_registries()` now automatically wipes all leftover `v0.3.14`–`v0.3.22` COM/SyncEngines keys on startup, refresh, and uninstall.

### What works reliably (current design)
- **Per-user `BetterDriveOpen` default verb** on the 7 modern Office OOXML ProgIds under `HKCU\Software\Classes\<ProgId>\shell` (`crates/bd-app/src/explorer_win.rs`):
  - Only registered when Microsoft Office (`HKLM\Software\Classes\<ProgId>\shell\Open\command`) is installed and owns the extension (checks both Windows 11 24H2 `UserChoiceLatest\ProgId` and classic `UserChoice`).
  - Leaves `HKLM\...\shell\Open` (and its DDE/flags) completely untouched.
  - Invokes `BetterDrive.exe --open-office-smart "%1"`.
  - For synced, unmodified (or dehydrated) non-empty Office files inside BetterDrive: launches Microsoft's official `ms-word:ofe|u|https://...` / `ms-excel:ofe|u|...` / `ms-powerpoint:ofe|u|...` URI scheme → desktop Office opens directly against SharePoint/OneDrive with **AutoSave ON**, instant saves, co-authoring, and zero OneDrive dependency.
  - For everything else (files outside BetterDrive, 0-byte brand-new files, unsynced local edits): delegates directly to `ShellExecuteW("open", local_path)`, which explicitly targets `HKLM\...\shell\Open` with zero recursion and zero DDE issues.
- **Note**: Do NOT re-introduce deprecated `InternetGetConnectedState` — it falsely reports offline on modern Windows 11.

---

## 3. Summary of Changes Included in This Commit (`0.3.23-rc3`)

1. **`crates/bd-cloudfiles/src/windows.rs`** — Fixed Windows Cloud Files atomic safe-save & Office cohabitation:
   - **Root cause fix for Word/PowerPoint/Excel save failure**: Added `swap_backups: Mutex<HashMap<String, String>>` and `is_atomic_swap_backup()`. When Office (`ReplaceFileW` / `MoveFileExW`) renames an existing placeholder to a temp backup (`~WRL####.tmp`, `ppt####.tmp`, `*.$tmp`, `*.~tmp`, or Excel's 8-hex-char extensionless `8F3A12B0`), `Filter::rename` allows it locally without calling `check_move` / returning `CloudErrorKind::NotSupported`, and `Filter::delete` allows deleting the temp backup locally without deleting the remote item on SharePoint. `reconcile()` skips tracked swap backups and never overwrites an existing unmarked local file.
   - **Brand-new 0-byte Office files**: `send_one()` leaves newly created 0-byte OOXML files (`known == None && meta.len() == 0 && is_office_ooxml(&name)`) local until Office writes real content (> 0 bytes), preventing corrupt 0-byte SharePoint files and metadata eTag bumps.
   - **Office `~$` lock guard**: `has_office_lock_file()` defers uploads in `send_one()` and dehydrations in `reconcile()` while Word/Excel/PowerPoint holds a companion `~$` lock file.
   - **0-byte dehydration guard**: `reconcile()` avoids dehydrating 0-byte local files.
2. **`crates/bd-graph/src/http.rs` & `crates/bd-mount/src/engine.rs`** — SharePoint `412 Precondition Failed` resilience:
   - Added `GraphClient::get_item(&self, id)`.
   - In `Drive::send`: if `Op::Replace` hits `WriteError::Changed` (412), checks the live item on SharePoint and retries `upload_replace` once with the fresh `eTag` **only** if server content is genuinely unchanged (`latest.quick_xor_hash == base` or both sizes are `0`), never overwriting real concurrent edits.
   - In `Drive::read`: if `download_range_matching` hits `412` at `offset == 0`, retries once without `If-Match`.
3. **`crates/bd-ffi/src/office_integration/windows.rs`**:
   - Replaced COM server emulation with `resolve_office_open_uri()` (zero network I/O; checks `office_uri_scheme`, rejects 0-byte files including all-zero `QuickXorHash`, verifies hydrated `QuickXorHash == remote_hash` to protect unsynced local edits) and `cleanup_legacy_office_registries()`.
4. **`crates/bd-app/src/explorer_win.rs`, `links_win.rs`, `lib.rs`**:
   - Added per-user `BetterDriveOpen` ProgId registration, `--open-office-smart`, and uninstall cleanup in `release_office_double_click()` + `SHChangeNotify(SHCNE_ASSOCCHANGED)`.
   - Temporary diagnostic log written to `%LOCALAPPDATA%\BetterDrive\office-open.log` (gate behind env var or remove before final release).
5. **`crates/bd-model/src/names.rs`**:
   - Added `*.$tmp`, `*.~tmp`, and `.~*` to `is_ignored()` with unit tests.

---

## 4. Build & Test Commands

### Fast verification (Linux/macOS or Windows)
```bash
cargo test -p bd-model -p bd-cloudfiles -p bd-ffi -p bd-mount
```
*(Note: `bd-auth` loopback tests need localhost socket binding; on macOS cross-check Windows with `CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc cargo clippy -p bd-model -p bd-cloudfiles -p bd-ffi -p bd-graph -p bd-mount --target x86_64-pc-windows-gnu --offline -- -D warnings && ... cargo check -p bd-app --target x86_64-pc-windows-gnu --offline`.)*

### Building Windows x64 installer
- **On a Windows PC directly**:
  ```powershell
  cargo build --release --target x86_64-pc-windows-msvc -p bd-app -p bd-cli
  # Then compile the Inno Setup installer (.iss in installer/ or scripts)
  ```
- **From the original Mac via local UTM VM `winbuild-arm` (`192.168.64.3`)**:
  ```bash
  ssh -i ~/.ssh/id_ed25519_keytrap -o IdentitiesOnly=yes -o UserKnownHostsFile=~/.ssh/known_hosts_winbuild Administrator@192.168.64.3 \
    "powershell -NoProfile -ExecutionPolicy Bypass -File C:\winbuild\quick-x64.ps1 -Version 0.3.23-rc4"
  ```
- **GitHub Actions CI** (`.github/workflows/ci.yml`): builds `windows-x64` first on `v*` tags and uploads `BetterDrive-<ver>-windows-x64-setup.exe` immediately to the draft release.

---

## 5. Remaining Steps Before Final `v0.3.23` Release

Do these **only after** the user confirms `0.3.23-rc3` passes all tests cleanly:
1. Gate `%LOCALAPPDATA%\BetterDrive\office-open.log` behind `BD_OFFICE_OPEN_LOG=1` (or remove it) in `crates/bd-app/src/explorer_win.rs`.
2. Delete this temporary `HANDOFF.md`.
3. Add unit tests for `resolve_office_open_uri` if desired (note: `is_office_ooxml` & `is_atomic_swap_backup` tests are already in `crates/bd-cloudfiles/src/windows.rs`).
4. Bump version to `0.3.23` across `Cargo.toml`, `mac/project.yml`, `CHANGELOG.md`, and `Cargo.lock`.
5. Commit, tag `v0.3.23`, push `main` + `v0.3.23` tag (do **not** push the obsolete local `v0.3.22` tag — delete it locally if still present).
6. Clean up old experimental GitHub draft releases (`v0.3.16`–`v0.3.21`) once `v0.3.23` is verified and published.
