//! Cross-platform Microsoft Office desktop co-authoring & AutoSave integration.
//!
//! Architecture:
//! - [`core`] owns all platform-independent logic: property model, URL construction,
//!   streaming file hashing, local SQLite lookup (strictly zero network), dirty/sync
//!   tracking, and cohabitation with Office direct uploads.
//! - `windows` (Windows only): registry registration under
//!   `HKCU\SOFTWARE\SyncEngines\Providers\...` + COM `IStorageProviderHandler`.
//! - `macos` (macOS only): FFI bridge consumed by the Swift File Provider extension
//!   serving XPC `com.microsoft.office.CoauthoringService.v1`.
//! - `noop` (Linux and other targets): compiles as an empty no-op; Microsoft Office
//!   desktop does not exist on Linux, so no fake support is exposed.

pub mod core;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub mod noop;

use std::path::Path;

pub use core::{
    build_office_open_uri, build_office_view_uri, build_remote_uri, cohabit_matches_remote, compute_file_hash,
    is_coauth_supported_filename, is_office_temp_file, office_uri_scheme, resolve_office_open_uri_for_item,
    HashAlgorithm, OfficeCore, OfficeError, OfficeFileProps, OfficeOpenDecision, RootConfig, SyncedFileHash,
    DEFAULT_SYNC_CLIENT_ID,
};

/// Platform adapter contract for Microsoft Office desktop integration.
///
/// Every method that answers Office on file open (`props_for_path`, `props_for_item`)
/// MUST be synchronous, fast, and strictly offline (zero network I/O).
pub trait OfficeIntegration: Send + Sync {
    /// Registers a synced root folder so Office can associate local paths under it
    /// with this sync client.
    fn register_root(&self, root: &RootConfig) -> Result<(), OfficeError>;

    /// Unregisters a previously registered root folder.
    fn unregister_root(&self, root_key: &str) -> Result<(), OfficeError>;

    /// Records the synced file hash after downloading from OneDrive or after a
    /// successful upload to OneDrive.
    fn on_file_synced(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: &Path,
        etag: Option<&str>,
    ) -> Result<(), OfficeError>;

    /// Drops tracked synced-hash metadata for a deleted item.
    fn on_file_deleted(&self, root_key: &str, remote_id: &str) -> Result<(), OfficeError>;

    /// Resolves Office co-authoring metadata for a local file path (zero network).
    fn props_for_path(&self, local_path: &Path) -> Result<Option<OfficeFileProps>, OfficeError>;

    /// Resolves Office co-authoring metadata for a known remote item identifier
    /// (zero network; fast path used by macOS File Provider).
    fn props_for_item(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError>;
}

/// Returns the active platform implementation of [`OfficeIntegration`].
pub fn platform_integration() -> Box<dyn OfficeIntegration> {
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsOfficeIntegration::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacosOfficeIntegration::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Box::new(noop::NoopOfficeIntegration)
    }
}
