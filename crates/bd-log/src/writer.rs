//! Non-blocking background writer managing size-rotated `.jsonl` and `.log` files.

use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use bd_model::private_fs;

const CHANNEL_CAP: usize = 8192;
pub(crate) const DEFAULT_JSONL_MAX_BYTES: u64 = 10 * 1024 * 1024;
pub(crate) const DEFAULT_JSONL_KEEP: usize = 5;
pub(crate) const DEFAULT_TEXT_MAX_BYTES: u64 = 5 * 1024 * 1024;
pub(crate) const DEFAULT_TEXT_KEEP: usize = 3;

#[derive(Clone, Copy, Debug)]
pub(crate) struct RotationLimits {
    pub jsonl_max_bytes: u64,
    pub jsonl_keep: usize,
    pub text_max_bytes: u64,
    pub text_keep: usize,
}

impl Default for RotationLimits {
    fn default() -> Self {
        Self {
            jsonl_max_bytes: DEFAULT_JSONL_MAX_BYTES,
            jsonl_keep: DEFAULT_JSONL_KEEP,
            text_max_bytes: DEFAULT_TEXT_MAX_BYTES,
            text_keep: DEFAULT_TEXT_KEEP,
        }
    }
}

enum WriterCmd {
    Entry { json: String, text: String },
    Flush(mpsc::SyncSender<()>),
}

#[derive(Clone)]
pub(crate) struct WriterHandle {
    tx: mpsc::SyncSender<WriterCmd>,
    dropped_total: Arc<AtomicU64>,
    dropped_unreported: Arc<AtomicU64>,
}

impl WriterHandle {
    pub(crate) fn spawn(logs_dir: PathBuf, process: String, limits: RotationLimits) -> Self {
        let (tx, rx) = mpsc::sync_channel::<WriterCmd>(CHANNEL_CAP);
        let dropped_total = Arc::new(AtomicU64::new(0));
        let dropped_unreported = Arc::new(AtomicU64::new(0));
        let dropped_for_thread = Arc::clone(&dropped_unreported);

        let _ = std::thread::Builder::new()
            .name("bd-log-writer".into())
            .spawn(move || writer_loop(rx, &logs_dir, &process, limits, &dropped_for_thread));

        Self {
            tx,
            dropped_total,
            dropped_unreported,
        }
    }

    pub(crate) fn emit(&self, json: String, text: String) {
        if self.tx.try_send(WriterCmd::Entry { json, text }).is_err() {
            self.dropped_total.fetch_add(1, Ordering::Relaxed);
            self.dropped_unreported.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub(crate) fn flush(&self, timeout: Duration) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(WriterCmd::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(timeout);
        }
    }

    pub(crate) fn dropped_count(&self) -> u64 {
        self.dropped_total.load(Ordering::Relaxed)
    }
}

struct RotatingFile {
    base_path: PathBuf,
    max_bytes: u64,
    keep: usize,
    written: u64,
    writer: Option<BufWriter<File>>,
}

impl RotatingFile {
    fn new(base_path: PathBuf, max_bytes: u64, keep: usize) -> Self {
        Self {
            base_path,
            max_bytes,
            keep: keep.max(1),
            written: 0,
            writer: None,
        }
    }

    fn ensure_open(&mut self) -> Option<&mut BufWriter<File>> {
        if self.writer.is_none() {
            if let Some(parent) = self.base_path.parent() {
                let _ = private_fs::create_private_dir_all(parent);
            }
            if let Ok(file) = open_append_private(&self.base_path) {
                self.written = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.writer = Some(BufWriter::new(file));
            }
        }
        self.writer.as_mut()
    }

    fn write_line(&mut self, line: &str) {
        let needed = line.len() as u64 + 1;
        if self.written > 0 && self.written.saturating_add(needed) > self.max_bytes {
            self.rotate();
        }
        if let Some(w) = self.ensure_open() {
            if w.write_all(line.as_bytes()).is_ok() && w.write_all(b"\n").is_ok() {
                self.written = self.written.saturating_add(needed);
            } else {
                self.writer = None;
            }
        }
    }

    fn flush(&mut self) {
        if let Some(w) = self.writer.as_mut() {
            let _ = w.flush();
        }
    }

    fn rotate(&mut self) {
        self.flush();
        self.writer = None;
        self.written = 0;

        if self.keep > 1 {
            for idx in (1..self.keep).rev() {
                let dst = rotated_path(&self.base_path, idx);
                let src = if idx == 1 {
                    self.base_path.clone()
                } else {
                    rotated_path(&self.base_path, idx - 1)
                };
                if src.exists() {
                    let _ = std::fs::remove_file(&dst);
                    let _ = std::fs::rename(&src, &dst);
                }
            }
        } else {
            let _ = std::fs::remove_file(&self.base_path);
        }
    }
}

fn rotated_path(base: &Path, idx: usize) -> PathBuf {
    let parent = base.parent().unwrap_or_else(|| Path::new("."));
    let stem = base.file_stem().and_then(|s| s.to_str()).unwrap_or("log");
    match base.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => parent.join(format!("{stem}.{idx}.{ext}")),
        _ => parent.join(format!("{stem}.{idx}")),
    }
}

fn open_append_private(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        private_fs::open_private_append(path)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

fn writer_loop(
    rx: mpsc::Receiver<WriterCmd>,
    logs_dir: &Path,
    process: &str,
    limits: RotationLimits,
    dropped_unreported: &AtomicU64,
) {
    let mut jsonl = RotatingFile::new(
        logs_dir.join(format!("{process}.jsonl")),
        limits.jsonl_max_bytes,
        limits.jsonl_keep,
    );
    let mut text = RotatingFile::new(
        logs_dir.join(format!("{process}.log")),
        limits.text_max_bytes,
        limits.text_keep,
    );

    while let Ok(cmd) = rx.recv() {
        handle_cmd(cmd, &mut jsonl, &mut text, process, dropped_unreported);
        while let Ok(next) = rx.try_recv() {
            handle_cmd(next, &mut jsonl, &mut text, process, dropped_unreported);
        }
        jsonl.flush();
        text.flush();
    }
}

fn handle_cmd(
    cmd: WriterCmd,
    jsonl: &mut RotatingFile,
    text: &mut RotatingFile,
    process: &str,
    dropped_unreported: &AtomicU64,
) {
    let dropped = dropped_unreported.swap(0, Ordering::Relaxed);
    if dropped > 0 {
        let (j, t) = crate::layer::format_dropped_warning(process, dropped);
        jsonl.write_line(&j);
        text.write_line(&t);
    }
    match cmd {
        WriterCmd::Entry {
            json: j_line,
            text: t_line,
        } => {
            jsonl.write_line(&j_line);
            text.write_line(&t_line);
        }
        WriterCmd::Flush(ack) => {
            jsonl.flush();
            text.flush();
            let _ = ack.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_rotates_jsonl_and_text_within_keep_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let limits = RotationLimits {
            jsonl_max_bytes: 180,
            jsonl_keep: 3,
            text_max_bytes: 120,
            text_keep: 2,
        };
        let handle = WriterHandle::spawn(dir.path().to_path_buf(), "rot".into(), limits);
        for i in 0..20 {
            handle.emit(
                format!(r#"{{"seq":{i},"msg":"rotation payload line {i:04}"}}"#),
                format!("2026-12-10T00:00:00Z INFO line={i:04} payload_for_rotation_test"),
            );
        }
        handle.flush(Duration::from_secs(2));

        assert!(dir.path().join("rot.jsonl").exists());
        assert!(dir.path().join("rot.1.jsonl").exists());
        assert!(dir.path().join("rot.2.jsonl").exists());
        assert!(!dir.path().join("rot.3.jsonl").exists());

        assert!(dir.path().join("rot.log").exists());
        assert!(dir.path().join("rot.1.log").exists());
        assert!(!dir.path().join("rot.2.log").exists());
    }
}
