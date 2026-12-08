# Native Microsoft Office Integration (AutoSave & Co-Authoring)

This document tracks the multiplatform design, prerequisite checks, and Phase 0 discovery results from real Microsoft OneDrive (Personal & Business) on Windows and macOS.

## Architecture

Shared logic lives once in [`crates/bd-ffi/src/office_integration/`](../crates/bd-ffi/src/office_integration/):

- [`mod.rs`](../crates/bd-ffi/src/office_integration/mod.rs): `OfficeIntegration` trait (`register_root`, `unregister_root`, `on_file_synced`, `on_file_deleted`, `props_for_path`, `props_for_item`) and target-OS dispatch.
- [`core.rs`](../crates/bd-ffi/src/office_integration/core.rs): `OfficeFileProps`, `RootConfig`, `HashAlgorithm`, streaming file hashing, offline SQLite + sidecar hash lookup (strictly zero network), URL construction, local-vs-synced dirty protection, and cohabitation with Office direct uploads.
- [`windows.rs`](../crates/bd-ffi/src/office_integration/windows.rs): Windows adapter (Registry `HKCU\SOFTWARE\SyncEngines\Providers\...` + COM `IStorageProviderHandler` / `IStorageProviderPropertyHandler`).
- [`macos.rs`](../crates/bd-ffi/src/office_integration/macos.rs): macOS FFI bridge (`bd_office_props_for_path`) consumed by the Swift File Provider extension serving XPC `com.microsoft.office.CoauthoringService.v1`.
- [`noop.rs`](../crates/bd-ffi/src/office_integration/noop.rs): Linux no-op (Microsoft Office desktop does not exist on Linux).

## macOS Step 0 — File Provider Prerequisite Check

**Status: PASSED (no migration required).**

BetterDrive on macOS already satisfies every prerequisite required by Microsoft Office:

- **Extension type**: `NSFileProviderReplicatedExtension` implemented in [`mac/FileProvider/FileProviderExtension.swift`](../mac/FileProvider/FileProviderExtension.swift) with `NSExtensionPointIdentifier = com.apple.fileprovider-nonui` in [`mac/FileProvider/Info.plist`](../mac/FileProvider/Info.plist).
- **CloudStorage location & `NSURLIsUbiquitousItemKey`**: Domains are registered through `NSFileProviderManager.add(_:)` in [`mac/App/Host.swift`](../mac/App/Host.swift), placing files under `~/Library/CloudStorage/`.
- **Cross-process state sharing**: App and File Provider extension share the App Group `$(BD_APP_GROUP)` ([`mac/FileProvider/FileProvider.entitlements`](../mac/FileProvider/FileProvider.entitlements), [`mac/Shared/Engine.swift`](../mac/Shared/Engine.swift)) with SQLite WAL mode (`state.db`).
- **Rust FFI static library**: [`mac/build-rust.sh`](../mac/build-rust.sh) builds `libbd_ffi.a` and links it into `BetterDriveFileProvider` via [`mac/project.yml`](../mac/project.yml) and [`mac/Shared/Bridging.h`](../mac/Shared/Bridging.h).

---

## Phase 0 Discovery — Real OneDrive Outputs

Before finalizing URL formatting, `wopiServiceId` / `wopiUserId`, hash algorithm, and exact `supportsCoauth` / `hash` binary encodings, run both discovery tools against the official OneDrive client on **Personal** and **Business** accounts and paste the outputs below.

### How to run on macOS

```sh
./tools/probe-office-service-macos/build.sh
./tools/probe-office-service-macos/probe-office-service-macos \
  "$HOME/Library/CloudStorage/OneDrive-Personal/Test.docx" \
  "$HOME/Library/CloudStorage/OneDrive-<Org>/Test.docx"
```

### How to run on Windows

```powershell
cargo run -p probe-office-service-win -- `
  "$env:USERPROFILE\OneDrive\Test.docx" `
  "$env:USERPROFILE\OneDrive - <Org>\Test.docx"
```

---

### Observed Outputs — Windows

#### OneDrive Business / SharePoint (`OneDrive 26.213.1101.0009_1`)
```text
[HKCU\SOFTWARE\SyncEngines\Providers\OneDrive]
  Handler = "{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}"   (LocalServer32: FileCoAuth.exe)
  Version = "1"
  Flags   = REG_DWORD 0

  [<hex-id>] (OneDrive for Business — mysite)
    MountPoint                     = "C:\Users\<user>\OneDrive - <Org>"
    UrlNamespace                   = "https://<tenant>-my.sharepoint.com/personal/<user>/Documents/"
    WebUrl                         = "https://<tenant>-my.sharepoint.com/personal/<user>"
    GraphDriveId                   = "b!..."
    IsOfficeSyncIntegrationEnabled = "1"
    LibraryType                    = "mysite"
    OpcEnabled                     = "0"
    AIPIntegrationEnabled          = "0"
    ZipItEnabled                   = "1"
    SequentialID                   = "0"

  [<hex-id>+1] (SharePoint Document Library — teamsite)
    MountPoint                     = "C:\Users\<user>\<Org>\<Site> - Documents"
    UrlNamespace                   = "https://<tenant>.sharepoint.com/sites/<Site>/Documents partages/"
    WebUrl                         = "https://<tenant>.sharepoint.com/sites/<Site>"
    GraphDriveId                   = "b!..."
    IsOfficeSyncIntegrationEnabled = "1"
    LibraryType                    = "teamsite"

  [Business1]
    MountPoint                     = "C:\Users\<user>\OneDrive - <Org>"
    UrlNamespace                   = "https://<tenant>-my.sharepoint.com/personal/<user>/Documents/"
    GraphDriveId                   = "b!..."
    CID                            = "<guid>"
    LibraryType                    = "personal"
    IsOfficeSyncIntegrationEnabled = "1"

COM IStorageProviderHandler::GetPropertyHandlerFromPath + RetrieveProperties:
  PKEY_StorageProviderFileRemoteUri  (VT_LPWSTR)       = "https://<tenant>-my.sharepoint.com/personal/<user>/Documents/Bureau/CONGES/Congés.xlsx"
  PKEY_StorageProviderFileChecksum   (VT_VECTOR|VT_UI1, 20 B) = raw 20-byte QuickXorHash (exact match with local QuickXorHash & Graph items.remote_hash)
  PKEY_StorageProviderFileIdentifier (VT_LPWSTR)       = 32-char lowercase hex GUID (eTag GUID stripped of braces/hyphens)
  PKEY_StorageProviderFileFlags      = VT_EMPTY
```

Key takeaways from the Windows probe:
1. **`HashAlgorithm` is omitted (`None`), and `PKEY_StorageProviderFileChecksum` is raw 20-byte `QuickXorHash`** — matching `items.remote_hash` already stored in BetterDrive's `state.db`.
2. **`PKEY_StorageProviderFileRemoteUri` is `UrlNamespace` + unencoded relative path** (spaces and Unicode characters like `é` stay unencoded).
3. **`PKEY_StorageProviderFileIdentifier` is the 32-char lowercase hex GUID** (matching the GUID inside SharePoint/OneDrive Business `eTag`).
4. **No third-party `WOPIServiceId` is needed** under `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive` — Office natively enables AutoSave & Co-Authoring for SharePoint/OneDrive URLs.

#### OneDrive Personal
```text
(not configured on this Windows PC; Personal uses UrlNamespace = https://d.docs.live.net/<cid>/, CID = <cid>, LibraryType = personal)
```

---

### Observed Outputs — macOS

#### OneDrive Personal (`com.microsoft.OneDrive.FileProvider` 26.213.1101)
```text
Target path : /Users/keytrap/Library/CloudStorage/OneDrive-Personnel/Bureau/Anne-Sarah/CV Anne-Sarah Mollet.docx
Exists      : true
CloudStorage: true
NSURLIsUbiquitousItemKey            : true
ubiquitousItemDownloadingStatusKey  : NSURLUbiquitousItemDownloadingStatusNotDownloaded
ubiquitousItemIsUploadedKey         : true
ubiquitousItemIsUploadingKey        : false
fileSizeKey                         : 1016609
File Provider services (2):
  - MacboxConfigService
  - MacboxSearchService
Service 'com.microsoft.office.CoauthoringService.v1' NOT exposed for this item.
```

> **Critical finding:** Official Microsoft OneDrive on macOS does **not** implement `com.microsoft.office.CoauthoringService.v1` (confirmed both live via `getFileProviderServicesForItem` and via binary inspection of `OneDrive File Provider.appex` and `OneDrive.app`). Microsoft Office for Mac and Microsoft OneDrive communicate through Microsoft's private Team-ID App Group (`UBF8T346G9.OneDriveStandaloneSuite` / `UBF8T346G9.Office`), which third-party apps cannot join.
>
> `com.microsoft.office.CoauthoringService.v1` is Microsoft's **CSPP Plus** protocol for third-party WOPI hosts (Box, Dropbox, Egnyte, etc.) that have a Microsoft-assigned `WOPIServiceId`. Whether Office for Mac will accept OneDrive/SharePoint URLs via `com.microsoft.office.CoauthoringService.v1` without a CSPP Plus `WOPIServiceId` requires testing directly against Microsoft Word/Excel for Mac.

#### OneDrive Business / SharePoint
```text
(not configured on this Mac)
```
