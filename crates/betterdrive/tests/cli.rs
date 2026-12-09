//! Offline CLI integration tests for the `betterdrive` binary.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use bd_model::{AccountKind, RemoteChange, RemoteItem};
use bd_store::Store;

fn temp_dir(label: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("bd-cli-it-{label}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_cli(data_dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_betterdrive"))
        .arg("--data-dir")
        .arg(data_dir)
        .args(args)
        .output()
        .expect("failed to execute betterdrive binary")
}

#[test]
fn status_reports_no_account_on_empty_data_dir() {
    let dir = temp_dir("status-empty");
    let out = run_cli(&dir, &["status"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("No account."), "stdout: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_reports_populated_drive_counts_and_delta_state() {
    let dir = temp_dir("status-populated");
    let mut store = Store::open(&dir.join("state.db")).unwrap();
    let acc = store
        .upsert_account(AccountKind::Business, Some("tenant-1"), "alice@contoso.com")
        .unwrap();
    let drive = store.upsert_drive(acc, "drv-1").unwrap();
    store
        .apply_delta_page(
            drive,
            &[
                RemoteChange::Upsert(RemoteItem {
                    id: "root".into(),
                    parent_id: None,
                    name: "root".into(),
                    is_folder: true,
                    size: 0,
                    etag: None,
                    ctag: None,
                    quick_xor_hash: None,
                    modified: None,
                    package: false,
                    shared: false,
                    checked_out_by: None,
                    remote_drive_id: None,
                    remote_item_id: None,
                }),
                RemoteChange::Upsert(RemoteItem {
                    id: "f1".into(),
                    parent_id: Some("root".into()),
                    name: "notes.txt".into(),
                    is_folder: false,
                    size: 1024,
                    etag: Some("e1".into()),
                    ctag: Some("c1".into()),
                    quick_xor_hash: None,
                    modified: None,
                    package: false,
                    shared: false,
                    checked_out_by: None,
                    remote_drive_id: None,
                    remote_item_id: None,
                }),
            ],
            None,
            Some("delta-cursor"),
        )
        .unwrap();
    drop(store);

    let out = run_cli(&dir, &["status"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("alice@contoso.com (business)"), "stdout: {stdout}");
    assert!(stdout.contains("1 files"), "stdout: {stdout}");
    assert!(stdout.contains("delta up to date"), "stdout: {stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_runs_offline_and_respects_keep_flag() {
    let dir = temp_dir("bench");
    let out = run_cli(&dir, &["bench", "--items", "50"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Remote tree"), "stdout: {stdout}");
    assert!(stdout.contains("Peak memory"), "stdout: {stdout}");
    let remaining_dbs: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("bench-"))
        .collect();
    assert!(remaining_dbs.is_empty(), "bench db should be removed without --keep");

    let out_keep = run_cli(&dir, &["bench", "--items", "20", "--keep"]);
    assert!(
        out_keep.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_keep.stderr)
    );
    let stdout_keep = String::from_utf8_lossy(&out_keep.stdout);
    assert!(stdout_keep.contains("Database kept:"), "stdout: {stdout_keep}");
    let kept_dbs: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".db"))
        .collect();
    assert_eq!(kept_dbs.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preview_rejects_nonexistent_folder_before_network() {
    let dir = temp_dir("preview-bad-folder");
    let missing = dir.join("does-not-exist");
    let out = run_cli(&dir, &["preview", "--folder", missing.to_str().unwrap()]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("is not a folder"), "stderr: {stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mount_rejects_conflicting_read_only_and_write_folder_flags() {
    let dir = temp_dir("mount-conflict");
    let out = run_cli(&dir, &["mount", "--read-only", "--write-folder", "Docs"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cannot be used with"),
        "expected clap conflict error, got stderr: {stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn logout_removes_token_file_offline() {
    let dir = temp_dir("logout");
    let token = dir.join("token.json");
    std::fs::write(&token, b"{}").unwrap();
    let out = run_cli(&dir, &["logout"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(!token.exists());
    let _ = std::fs::remove_dir_all(&dir);
}
