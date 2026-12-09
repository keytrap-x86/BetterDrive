//! macOS adapter: FFI bridge for the Swift File Provider extension serving
//! `com.microsoft.office.CoauthoringService.v1`.
//!
//! All data lookup happens synchronously against the shared App Group SQLite
//! database and sidecar hash file via [`OfficeCore`], with zero network I/O.

use std::ffi::{c_char, CStr};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::json;

use crate::office_integration::core::{
    build_office_open_uri, build_office_view_uri, resolve_office_open_uri_for_item, OfficeCore, OfficeError,
    OfficeFileProps, OfficeOpenDecision, RootConfig,
};
use crate::office_integration::OfficeIntegration;
use crate::{to_c, BdHandle};

pub struct MacosOfficeIntegration {
    core: OfficeCore,
}

impl Default for MacosOfficeIntegration {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosOfficeIntegration {
    pub fn new() -> Self {
        Self { core: OfficeCore::new() }
    }

    pub fn core(&self) -> &OfficeCore {
        &self.core
    }
}

impl OfficeIntegration for MacosOfficeIntegration {
    fn register_root(&self, root: &RootConfig) -> Result<(), OfficeError> {
        self.core.register_root(root.clone());
        Ok(())
    }

    fn unregister_root(&self, root_key: &str) -> Result<(), OfficeError> {
        self.core.unregister_root(root_key);
        Ok(())
    }

    fn on_file_synced(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: &Path,
        etag: Option<&str>,
    ) -> Result<(), OfficeError> {
        self.core.on_file_synced(root_key, remote_id, local_path, etag)
    }

    fn on_file_deleted(&self, root_key: &str, remote_id: &str) -> Result<(), OfficeError> {
        self.core.on_file_deleted(root_key, remote_id)
    }

    fn props_for_path(&self, local_path: &Path) -> Result<Option<OfficeFileProps>, OfficeError> {
        self.core.props_for_path(local_path)
    }

    fn props_for_item(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        self.core.props_for_item(root_key, remote_id, local_path)
    }
}

/// Serializes [`OfficeFileProps`] into JSON suitable for the Swift XPC service.
/// `hashBase64` carries the exact raw digest bytes for `NSData`.
pub fn props_to_json(props: &OfficeFileProps) -> serde_json::Value {
    json!({
        "wopiSrc": props.remote_uri,
        "fileIdentifier": props.file_identifier,
        "wopiUserId": props.wopi_user_id,
        "wopiServiceId": props.wopi_service_id,
        "hashBase64": base64::engine::general_purpose::STANDARD.encode(&props.hash),
        "hashAlgorithm": props.hash_algorithm,
        "supportsCoauth": props.supports_coauth,
        "syncClientId": props.sync_client_id,
        "sessionId": props.session_id,
    })
}

/// Zero-network C entrypoint for the macOS File Provider extension to query Office
/// co-authoring properties for a local path or item identifier.
///
/// Returns a heap-allocated UTF-8 JSON string (`{"ok": {...}}` or `{"ok": null}` or
/// `{"error": "...", "code": "..."}`) that the caller must release with `bd_string_free`.
///
/// # Safety
/// - `handle` must be a valid pointer returned by `bd_open`.
/// - `mount_point`, `local_path`, and `item_id` must be valid NUL-terminated UTF-8 strings (or NULL).
#[no_mangle]
pub unsafe extern "C" fn bd_office_props_for_path(
    handle: *mut BdHandle,
    mount_point: *const c_char,
    local_path: *const c_char,
    item_id: *const c_char,
) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if handle.is_null() {
            return to_c(json!({ "error": "null handle", "code": "bad_request" }).to_string());
        }
        let bridge = &(*handle).0;
        let mount = (!mount_point.is_null())
            .then(|| CStr::from_ptr(mount_point).to_string_lossy().into_owned())
            .map(PathBuf::from)
            .unwrap_or_default();
        let path = (!local_path.is_null())
            .then(|| CStr::from_ptr(local_path).to_string_lossy().into_owned())
            .map(PathBuf::from);
        let id = (!item_id.is_null()).then(|| CStr::from_ptr(item_id).to_string_lossy().into_owned());

        let Some(root) = RootConfig::from_data_dir(bridge.data_dir(), mount) else {
            return to_c(json!({ "ok": serde_json::Value::Null }).to_string());
        };
        let core = OfficeCore::new();
        core.register_root(root.clone());

        let result = match id.as_deref() {
            Some(rid) if !rid.is_empty() => core.props_for_remote_id(&root, rid, path.as_deref()),
            _ => match path.as_deref() {
                Some(p) => core.props_for_path(p),
                None => Ok(None),
            },
        };
        match result {
            Ok(Some(props)) => to_c(json!({ "ok": props_to_json(&props) }).to_string()),
            Ok(None) => to_c(json!({ "ok": serde_json::Value::Null }).to_string()),
            Err(e) => to_c(json!({ "error": e.to_string(), "code": "internal" }).to_string()),
        }
    }))
    .unwrap_or_else(|_| to_c(r#"{"error":"panic in bd_office_props_for_path","code":"internal"}"#.to_owned()))
}

/// Zero-network C entrypoint for the macOS File Provider extension's "Open with AutoSave"
/// Finder action. Resolves the `ms-word:` / `ms-excel:` / `ms-powerpoint:` URI locally
/// from `state.db` + `account.json` while enforcing dirty-file and 0-byte safety guards.
///
/// Returns a heap-allocated UTF-8 JSON string:
/// - `{"ok": {"action": "open_cloud_uri", "uri": "ms-word:ofe|u|https://..."}}`
/// - `{"ok": {"action": "open_local", "reason": "..."}}`
/// - `{"error": "...", "code": "..."}`
///
/// The caller must release the returned string with `bd_string_free`.
///
/// # Safety
/// - `handle` must be a valid pointer returned by `bd_open`.
/// - `mount_point`, `local_path`, and `item_id` must be valid NUL-terminated UTF-8 strings (or NULL).
#[no_mangle]
pub unsafe extern "C" fn bd_office_open_uri(
    handle: *mut BdHandle,
    mount_point: *const c_char,
    local_path: *const c_char,
    item_id: *const c_char,
    is_dehydrated: bool,
) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if handle.is_null() {
            return to_c(json!({ "error": "null handle", "code": "bad_request" }).to_string());
        }
        let bridge = &(*handle).0;
        let mount = (!mount_point.is_null())
            .then(|| CStr::from_ptr(mount_point).to_string_lossy().into_owned())
            .map(PathBuf::from)
            .unwrap_or_default();
        let path = (!local_path.is_null())
            .then(|| CStr::from_ptr(local_path).to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let id = (!item_id.is_null())
            .then(|| CStr::from_ptr(item_id).to_string_lossy().into_owned())
            .filter(|s| !s.is_empty());

        match resolve_office_open_uri_for_item(
            bridge.data_dir(),
            &mount,
            id.as_deref(),
            path.as_deref(),
            is_dehydrated,
            false,
        ) {
            OfficeOpenDecision::OpenCloudUri(uri) => {
                to_c(json!({ "ok": { "action": "open_cloud_uri", "uri": uri } }).to_string())
            }
            OfficeOpenDecision::OpenLocal(reason) => {
                to_c(json!({ "ok": { "action": "open_local", "reason": reason } }).to_string())
            }
        }
    }))
    .unwrap_or_else(|_| to_c(r#"{"error":"panic in bd_office_open_uri","code":"internal"}"#.to_owned()))
}

/// Pure zero-network C helper that wraps `build_office_open_uri` / `build_office_view_uri`
/// so Swift's `web_url` fallback reuses the exact Rust percent-encoding and scheme rules.
///
/// Returns `{"ok": "<uri>"}` or `{"ok": null}` (must be released with `bd_string_free`).
///
/// # Safety
/// - `remote_url` and `filename` must be valid NUL-terminated UTF-8 strings (or NULL).
#[no_mangle]
pub unsafe extern "C" fn bd_office_build_uri(
    remote_url: *const c_char,
    filename: *const c_char,
    read_only: bool,
) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if remote_url.is_null() || filename.is_null() {
            return to_c(json!({ "ok": serde_json::Value::Null }).to_string());
        }
        let url = CStr::from_ptr(remote_url).to_string_lossy();
        let name = CStr::from_ptr(filename).to_string_lossy();
        let uri = if read_only {
            build_office_view_uri(&url, &name)
        } else {
            build_office_open_uri(&url, &name)
        };
        to_c(json!({ "ok": uri }).to_string())
    }))
    .unwrap_or_else(|_| to_c(r#"{"error":"panic in bd_office_build_uri","code":"internal"}"#.to_owned()))
}
