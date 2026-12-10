//! Panic payload formatting and synchronous crash-file persistence.

use std::any::Any;
use std::backtrace::Backtrace;
use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bd_model::private_fs;
use chrono::{SecondsFormat, Utc};

thread_local! {
    static IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Extracts a human- and AI-readable string from a `catch_unwind` or panic-hook payload.
pub fn format_panic_payload(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_owned()
    }
}

pub(crate) fn install_panic_hook(logs_dir: PathBuf, process: String, version: String) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let already = IN_PANIC_HOOK.with(|flag| {
            let prev = flag.get();
            flag.set(true);
            prev
        });
        if !already {
            let pid = std::process::id();
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("<unnamed>");
            let payload = format_panic_payload(info.payload());
            let location = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "<unknown>".to_owned());
            let bt = Backtrace::force_capture();
            let now = Utc::now();

            tracing::error!(
                target: "bd_log::panic",
                err_kind = "panic",
                panic_location = %location,
                panic_thread = thread_name,
                panic_msg = %payload,
                "unhandled panic captured"
            );
            crate::flush_timeout(Duration::from_millis(500));

            let mut report = String::with_capacity(2048);
            let _ = writeln!(
                report,
                "timestamp: {}",
                now.to_rfc3339_opts(SecondsFormat::Millis, true)
            );
            let _ = writeln!(report, "version: {version}");
            let _ = writeln!(report, "os: {} ({})", std::env::consts::OS, std::env::consts::ARCH);
            let _ = writeln!(report, "process: {process}");
            let _ = writeln!(report, "pid: {pid}");
            let _ = writeln!(report, "thread: {thread_name}");
            let _ = writeln!(report, "location: {location}");
            let _ = writeln!(report, "message: {payload}");
            let _ = writeln!(report, "\nbacktrace:\n{bt}");

            let _ = private_fs::create_private_dir_all(&logs_dir);
            let file_name = format!("crash-{}-{pid}.log", now.format("%Y%m%d-%H%M%S"));
            let _ = private_fs::write_private_atomic(&logs_dir.join(file_name), report.as_bytes());
        }
        IN_PANIC_HOOK.with(|flag| flag.set(false));
        previous(info);
    }));
}

/// Returns existing `crash-*.log` files in `logs_dir`, ordered newest-first.
pub fn list_crash_reports(logs_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return Vec::new();
    };
    let mut reports: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".log"))
        })
        .collect();
    reports.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    reports
}

/// Returns the newest `crash-*.log` report in `logs_dir`, if any.
pub fn latest_crash_report(logs_dir: &Path) -> Option<PathBuf> {
    list_crash_reports(logs_dir).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_panic_payload_handles_str_string_and_other() {
        let p_str: Box<dyn Any + Send> = Box::new("boom str");
        assert_eq!(format_panic_payload(&*p_str), "boom str");

        let p_string: Box<dyn Any + Send> = Box::new(String::from("boom string"));
        assert_eq!(format_panic_payload(&*p_string), "boom string");

        let p_num: Box<dyn Any + Send> = Box::new(42u32);
        assert_eq!(format_panic_payload(&*p_num), "<non-string panic payload>");
    }

    #[test]
    fn list_crash_reports_orders_newest_first_and_filters_non_crash_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("betterdrive.log"), b"ok").unwrap();
        std::fs::write(dir.path().join("crash-20261209-100000-12.log"), b"old").unwrap();
        std::fs::write(dir.path().join("crash-20261210-120000-99.log"), b"new").unwrap();
        std::fs::write(dir.path().join("crash-note.txt"), b"ignore").unwrap();

        let listed = list_crash_reports(dir.path());
        assert_eq!(listed.len(), 2);
        assert_eq!(
            listed[0].file_name().and_then(|s| s.to_str()),
            Some("crash-20261210-120000-99.log")
        );
        assert_eq!(
            listed[1].file_name().and_then(|s| s.to_str()),
            Some("crash-20261209-100000-12.log")
        );
        assert_eq!(latest_crash_report(dir.path()), Some(listed[0].clone()));
    }
}
