//! macOS adapter: FFI bridge for the Swift File Provider extension serving
//! `com.microsoft.office.CoauthoringService.v1`.
//!
//! All data lookup happens synchronously against the shared App Group SQLite
//! database and sidecar hash file via [`OfficeCore`], with zero network I/O.

#[cfg(feature = "macos-office-xpc")]
use std::ffi::{c_char, CStr};
use std::path::Path;
#[cfg(feature = "macos-office-xpc")]
use std::path::PathBuf;

use base64::Engine as _;
use serde_json::json;

use crate::office_integration::core::{OfficeCore, OfficeError, OfficeFileProps, RootConfig};
use crate::office_integration::OfficeIntegration;
#[cfg(feature = "macos-office-xpc")]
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
        Self {
            core: OfficeCore::new(),
        }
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
#[cfg(feature = "macos-office-xpc")]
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
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_office_props_for_path", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        to_c(r#"{"error":"panic in bd_office_props_for_path","code":"internal"}"#.to_owned())
    })
}
