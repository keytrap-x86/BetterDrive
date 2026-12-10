//! Abstraction over the FFI engine bridge so state transitions can be tested
//! without a live OneDrive session or C FFI bridge.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bd_ffi::{Bridge, WaitOutcome};
use rust_i18n::t;
use serde_json::{json, Value};

/// Minimal interface over [`bd_ffi::Bridge`] used by [`super::AppState`].
pub(crate) trait EngineClient: Send + Sync {
    /// Sends a JSON request string to the engine and returns the raw JSON reply.
    fn call_raw(&self, request: &str) -> String;

    /// Returns the account's data directory when backed by a real [`Bridge`].
    fn data_dir(&self) -> Option<&Path> {
        None
    }

    /// Releases cached SQLite/allocator memory when the window hides in the tray.
    fn shrink_memory(&self) {}

    /// Waits for a push notification or poll timeout on a real [`Bridge`].
    fn wait_push(&self, _safety: Duration, _fallback: Duration) -> WaitOutcome {
        WaitOutcome::Stopped
    }

    /// Returns the underlying [`Bridge`] when backed by a real engine instance.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn as_bridge(&self) -> Option<&Bridge> {
        None
    }
}

impl EngineClient for Bridge {
    fn call_raw(&self, request: &str) -> String {
        Bridge::call(self, request)
    }

    fn data_dir(&self) -> Option<&Path> {
        Some(Bridge::data_dir(self))
    }

    fn shrink_memory(&self) {
        Bridge::shrink_memory(self);
    }

    fn wait_push(&self, safety: Duration, fallback: Duration) -> WaitOutcome {
        Bridge::wait_push(self, safety, fallback)
    }

    fn as_bridge(&self) -> Option<&Bridge> {
        Some(self)
    }
}

impl EngineClient for Arc<Bridge> {
    fn call_raw(&self, request: &str) -> String {
        Bridge::call(self.as_ref(), request)
    }

    fn data_dir(&self) -> Option<&Path> {
        Some(Bridge::data_dir(self.as_ref()))
    }

    fn shrink_memory(&self) {
        Bridge::shrink_memory(self.as_ref());
    }

    fn wait_push(&self, safety: Duration, fallback: Duration) -> WaitOutcome {
        Bridge::wait_push(self.as_ref(), safety, fallback)
    }

    fn as_bridge(&self) -> Option<&Bridge> {
        Some(self.as_ref())
    }
}

/// Calls the engine and returns the value of `ok`, or `(code, message)` on failure.
pub(crate) fn call_detailed(bridge: &dyn EngineClient, op: &str, mut params: Value) -> Result<Value, (String, String)> {
    let started = std::time::Instant::now();
    let op_id = params
        .get("op_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| bd_log::next_op_id("rpc"));
    params["op"] = json!(op);
    params["op_id"] = json!(op_id);
    let reply: Value = match serde_json::from_str(&bridge.call_raw(&params.to_string())) {
        Ok(v) => v,
        Err(e) => {
            let err_msg = e.to_string();
            tracing::warn!(
                target: "bd_app::rpc",
                op,
                op_id = %op_id,
                duration_ms = started.elapsed().as_millis() as u64,
                err_kind = "internal",
                err_code = "internal",
                err_msg = %err_msg,
                "invalid JSON reply from engine"
            );
            return Err(("internal".to_owned(), err_msg));
        }
    };
    let duration_ms = started.elapsed().as_millis() as u64;
    match reply.get("error").and_then(Value::as_str) {
        Some(message) => {
            let code = reply
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("internal")
                .to_owned();
            if matches!(code.as_str(), "not_signed_in" | "cancelled") {
                tracing::debug!(
                    target: "bd_app::rpc",
                    op,
                    op_id = %op_id,
                    duration_ms,
                    err_kind = "ffi",
                    err_code = %code,
                    err_msg = %message,
                    "engine RPC returned non-fatal status"
                );
            } else {
                tracing::warn!(
                    target: "bd_app::rpc",
                    op,
                    op_id = %op_id,
                    duration_ms,
                    err_kind = "ffi",
                    err_code = %code,
                    err_msg = %message,
                    "engine RPC failed"
                );
            }
            Err((code, message.to_string()))
        }
        None => {
            let is_long_op = matches!(
                op,
                "login_finish" | "consent_scope_finish" | "fetch" | "create_file" | "replace" | "refresh"
            );
            if duration_ms >= 250 && !is_long_op {
                tracing::warn!(
                    target: "bd_app::rpc",
                    op,
                    op_id = %op_id,
                    duration_ms,
                    outcome = "ok",
                    "slow engine RPC"
                );
            } else if matches!(op, "status" | "progress" | "refusals" | "anchor") {
                tracing::trace!(
                    target: "bd_app::rpc",
                    op,
                    op_id = %op_id,
                    duration_ms,
                    outcome = "ok",
                    "engine RPC ok"
                );
            } else {
                tracing::debug!(
                    target: "bd_app::rpc",
                    op,
                    op_id = %op_id,
                    duration_ms,
                    outcome = "ok",
                    "engine RPC ok"
                );
            }
            Ok(reply.get("ok").cloned().unwrap_or(Value::Null))
        }
    }
}

/// Calls the engine and returns the value of `ok`.
pub(crate) fn call(bridge: &dyn EngineClient, op: &str, params: Value) -> Result<Value, String> {
    call_detailed(bridge, op, params).map_err(|(_, message)| message)
}

pub(super) fn engine(bridge: Option<Arc<dyn EngineClient>>) -> Result<Arc<dyn EngineClient>, String> {
    bridge.ok_or_else(|| t!("error.engine_unavailable").into_owned())
}
