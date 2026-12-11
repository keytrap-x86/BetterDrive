//! Unified dual-format (AI JSONL + human text) diagnostic logging for BetterDrive.

pub mod crash;
mod filter;
mod layer;
pub mod redact;
mod writer;

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::reload;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::layer::BdLogLayer;
use crate::writer::{RotationLimits, WriterHandle};

pub use crate::crash::{latest_crash_report, list_crash_reports};

/// Configuration passed once at process startup to [`init`].
#[derive(Clone, Debug)]
pub struct LogConfig {
    pub logs_dir: PathBuf,
    pub process: &'static str,
    pub version: &'static str,
    pub default_spec: String,
    pub stderr: bool,
}

struct LogRuntime {
    logs_dir: PathBuf,
    process: String,
    writer: WriterHandle,
    reload_handle: reload::Handle<Targets, tracing_subscriber::Registry>,
    current_spec: Mutex<String>,
}

static RUNTIME: OnceLock<LogRuntime> = OnceLock::new();
static OP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Initializes the global `tracing` subscriber, dual rotating file sinks, and panic hook.
///
/// Idempotent: subsequent calls in the same process return `false` without altering
/// the active subscriber.
pub fn init(config: LogConfig) -> bool {
    if RUNTIME.get().is_some() {
        return false;
    }

    let initial_spec = if config.default_spec.trim().is_empty() {
        "info".to_owned()
    } else {
        config.default_spec.trim().to_owned()
    };
    let parsed_filter = filter::parse_filter(&initial_spec);
    let (filter_layer, reload_handle) = reload::Layer::new(parsed_filter);

    let writer = WriterHandle::spawn(
        config.logs_dir.clone(),
        config.process.to_owned(),
        RotationLimits::default(),
    );
    let bd_layer = BdLogLayer::new(writer.clone(), config.process.to_owned());

    let stderr_layer = config
        .stderr
        .then(|| tracing_subscriber::fmt::layer().with_writer(std::io::stderr).compact());

    let registry = tracing_subscriber::registry()
        .with(filter_layer)
        .with(bd_layer)
        .with(stderr_layer);

    if registry.try_init().is_err() {
        return false;
    }

    let _ = RUNTIME.set(LogRuntime {
        logs_dir: config.logs_dir.clone(),
        process: config.process.to_owned(),
        writer,
        reload_handle,
        current_spec: Mutex::new(initial_spec.clone()),
    });

    crash::install_panic_hook(
        config.logs_dir.clone(),
        config.process.to_owned(),
        config.version.to_owned(),
    );

    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    tracing::info!(
        target: "bd_log::init",
        version = config.version,
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        cpus,
        pid = std::process::id(),
        proc = config.process,
        filter = %initial_spec,
        logs_dir = %config.logs_dir.display(),
        "diagnostic logging initialized"
    );

    true
}

/// Live-reloads the active target/level filter without restarting the process.
pub fn reload_filter(spec: &str) -> Result<(), String> {
    let rt = RUNTIME
        .get()
        .ok_or_else(|| "diagnostic logging not initialized".to_owned())?;
    let next_spec = if spec.trim().is_empty() {
        "info".to_owned()
    } else {
        spec.trim().to_owned()
    };
    let parsed = filter::parse_filter(&next_spec);
    rt.reload_handle.reload(parsed).map_err(|e| e.to_string())?;
    *rt.current_spec.lock().unwrap_or_else(|p| p.into_inner()) = next_spec.clone();
    tracing::info!(target: "bd_log::filter", filter = %next_spec, "reloaded diagnostic log filter");
    Ok(())
}

/// Generates a compact monotonic correlation ID (`<prefix>-<pid>-<seq>`).
pub fn next_op_id(prefix: &str) -> String {
    let seq = OP_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    format!("{prefix}-{}-{seq}", std::process::id())
}

/// Flushes buffered log lines to disk (up to 1 second).
pub fn flush() {
    flush_timeout(Duration::from_secs(1));
}

pub(crate) fn flush_timeout(timeout: Duration) {
    if let Some(rt) = RUNTIME.get() {
        rt.writer.flush(timeout);
    }
}

/// Returns the active logs directory if initialized.
pub fn logs_dir() -> Option<PathBuf> {
    RUNTIME.get().map(|rt| rt.logs_dir.clone())
}

/// Returns the active filter specification string.
pub fn current_filter() -> String {
    RUNTIME
        .get()
        .map(|rt| rt.current_spec.lock().unwrap_or_else(|p| p.into_inner()).clone())
        .unwrap_or_else(|| "info".to_owned())
}

/// Number of log records dropped due to background writer backpressure.
pub fn dropped_count() -> u64 {
    RUNTIME.get().map_or(0, |rt| rt.writer.dropped_count())
}

/// Emits a structured log record from an external runtime (such as Swift on macOS)
/// directly into the same dual JSONL + `.log` sinks as Rust `tracing` events.
pub fn emit_external(
    level: u8,
    target: &str,
    domain: Option<&str>,
    op_id: Option<&str>,
    message: &str,
    fields_json: Option<&str>,
) {
    if let Some(rt) = RUNTIME.get() {
        layer::emit_external_record(
            &rt.writer,
            &rt.process,
            level,
            target,
            domain,
            op_id,
            message,
            fields_json,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipeline_writes_dual_formats_with_span_inheritance_external_events_and_reload() {
        let dir = tempfile::tempdir().unwrap();
        let logs_dir = dir.path().join("logs");
        let writer = WriterHandle::spawn(logs_dir.clone(), "testproc".into(), RotationLimits::default());
        let (filter_layer, reload_handle) = reload::Layer::new(filter::parse_filter("info"));
        let subscriber = tracing_subscriber::registry()
            .with(filter_layer)
            .with(BdLogLayer::new(writer.clone(), "testproc".into()));

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(
                "op",
                op = "reconcile_dir",
                op_id = "r-1",
                drive_id = 7i64,
                profile = 2u64
            );
            let _enter = span.enter();
            tracing::info!(duration_ms = 42u64, outcome = "ok", skipped = 0u64, "finished dir");
            tracing::debug!("hidden before reload");
            reload_handle.reload(filter::parse_filter("debug")).unwrap();
            tracing::debug!("visible after reload");
        });

        layer::emit_external_record(
            &writer,
            "testproc",
            3,
            "mac.fp.fetch",
            Some("onedrive"),
            Some("fp-99"),
            "external warning Bearer secret_tok",
            Some(r#"{"bytes":1024,"duration_ms":15}"#),
        );
        writer.flush(Duration::from_secs(2));

        let jsonl = std::fs::read_to_string(logs_dir.join("testproc.jsonl")).unwrap();
        let text = std::fs::read_to_string(logs_dir.join("testproc.log")).unwrap();
        let lines: Vec<serde_json::Value> = jsonl.lines().map(|l| serde_json::from_str(l).unwrap()).collect();

        assert_eq!(lines.len(), 3, "expected 3 records, got:\n{jsonl}");
        assert_eq!(lines[0]["op"], "reconcile_dir");
        assert_eq!(lines[0]["op_id"], "r-1");
        assert_eq!(lines[0]["drive_id"], 7);
        assert_eq!(lines[0]["profile"], 2);
        assert_eq!(lines[0]["duration_ms"], 42);
        assert_eq!(lines[0]["outcome"], "ok");
        assert_eq!(lines[0]["fields"]["skipped"], 0);
        assert_eq!(lines[1]["msg"], "visible after reload");
        assert_eq!(lines[2]["lvl"], "WARN");
        assert_eq!(lines[2]["domain"], "onedrive");
        assert_eq!(lines[2]["op_id"], "fp-99");
        assert_eq!(lines[2]["duration_ms"], 15);
        assert!(!jsonl.contains("secret_tok"));
        assert!(text.contains("op=reconcile_dir"));
        assert!(text.contains("op_id=fp-99"));
    }
}
