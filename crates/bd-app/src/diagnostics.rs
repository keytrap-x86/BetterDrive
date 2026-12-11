//! Export self-contained diagnostic Debug Bundle archives (`.zip`) for human
//! support triage and automated AI log inspection.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use chrono::Timelike as _;
use chrono::{Datelike as _, Local, SecondsFormat, Utc};
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use serde::Serialize;

const MAX_LOG_ENTRY_BYTES: u64 = 25 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct DebugAccountSnapshot {
    pub data_dir: String,
    pub account_kind: String,
    pub email: String,
    pub display_name: String,
    pub signed_in: bool,
    pub folder_enabled: Option<bool>,
    pub paused: bool,
    pub exclusions: usize,
    pub download_limit_kbps: u64,
    pub upload_limit_kbps: u64,
    pub refusals: usize,
    pub last_sync: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DebugBundleRequest {
    pub shared_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub version: String,
    pub redact_pii: bool,
    pub accounts: Vec<DebugAccountSnapshot>,
    pub output_dir: Option<PathBuf>,
}

#[derive(Serialize)]
struct DiagnosticsManifest {
    exported_at: String,
    version: String,
    os: &'static str,
    arch: &'static str,
    pid: u32,
    active_log_filter: String,
    dropped_log_events: u64,
    redacted_pii: bool,
    crash_reports: Vec<String>,
    accounts: Vec<DebugAccountSnapshot>,
}

/// Builds a compressed `.zip` Debug Bundle containing `diagnostics.json`, rotated logs,
/// crash reports, `activity.jsonl`, and `refusals.jsonl`.
pub fn export_debug_bundle(req: DebugBundleRequest) -> Result<PathBuf, String> {
    bd_log::flush();

    let redaction_terms = if req.redact_pii {
        collect_redaction_terms(&req)
    } else {
        Vec::new()
    };

    let crash_reports: Vec<String> = bd_log::list_crash_reports(&req.logs_dir)
        .into_iter()
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .collect();

    let mut accounts = req.accounts.clone();
    if req.redact_pii {
        for acc in &mut accounts {
            if !acc.email.is_empty() {
                acc.email = "<redacted-email>".to_owned();
            }
            if !acc.display_name.is_empty() {
                acc.display_name = "<redacted-name>".to_owned();
            }
            acc.data_dir = redact_text(&acc.data_dir, &redaction_terms);
            if let Some(err) = acc.last_error.as_mut() {
                *err = redact_text(err, &redaction_terms);
            }
        }
    }

    let manifest = DiagnosticsManifest {
        exported_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        version: req.version.clone(),
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        pid: std::process::id(),
        active_log_filter: bd_log::current_filter(),
        dropped_log_events: bd_log::dropped_count(),
        redacted_pii: req.redact_pii,
        crash_reports,
        accounts,
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| format!("serialize manifest: {e}"))?;

    let mut zip = ZipBuilder::new();
    zip.add_entry("diagnostics.json", &manifest_bytes)?;

    // Include rotated logs and crash reports from `logs_dir`.
    if let Ok(entries) = std::fs::read_dir(&req.logs_dir) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && is_diagnostic_log_file(p))
            .collect();
        paths.sort();
        for path in paths {
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some(bytes) = read_capped_bytes(&path, MAX_LOG_ENTRY_BYTES) {
                let final_bytes = maybe_redact_bytes(bytes, req.redact_pii, &redaction_terms);
                zip.add_entry(&format!("logs/{file_name}"), &final_bytes)?;
            }
        }
    }

    // Include `activity.jsonl` and `refusals.jsonl` from shared dir and any distinct account dirs.
    let mut seen_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut candidate_dirs = Vec::with_capacity(1 + req.accounts.len());
    candidate_dirs.push(req.shared_dir.clone());
    for acc in &req.accounts {
        if !acc.data_dir.is_empty() {
            candidate_dirs.push(PathBuf::from(&acc.data_dir));
        }
    }
    for (idx, dir) in candidate_dirs.into_iter().enumerate() {
        if !seen_dirs.insert(dir.clone()) {
            continue;
        }
        for name in ["activity.jsonl", "refusals.jsonl"] {
            let src = dir.join(name);
            if src.is_file() {
                if let Some(bytes) = read_capped_bytes(&src, MAX_LOG_ENTRY_BYTES) {
                    let final_bytes = maybe_redact_bytes(bytes, req.redact_pii, &redaction_terms);
                    let entry_name = if idx == 0 {
                        name.to_owned()
                    } else {
                        format!("accounts/{idx}/{name}")
                    };
                    zip.add_entry(&entry_name, &final_bytes)?;
                }
            }
        }
    }

    let out_dir = req.output_dir.unwrap_or_else(|| default_output_dir(&req.logs_dir));
    bd_model::private_fs::create_private_dir_all(&out_dir).map_err(|e| format!("create export dir: {e}"))?;
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let out_path = out_dir.join(format!("betterdrive-debug-{stamp}.zip"));

    let entry_count = zip.entry_count();
    let mut file = File::create(&out_path).map_err(|e| format!("create zip: {e}"))?;
    zip.finish(&mut file).map_err(|e| format!("write zip: {e}"))?;
    tracing::info!(
        target: "bd::diagnostics",
        path = %out_path.display(),
        entries = entry_count,
        redact_pii = req.redact_pii,
        "exported Debug Bundle"
    );
    Ok(out_path)
}

fn default_output_dir(logs_dir: &Path) -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::desktop_dir)
        .unwrap_or_else(|| logs_dir.to_path_buf())
}

fn is_diagnostic_log_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.contains(".log") || name.contains(".jsonl")
}

fn read_capped_bytes(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let data = std::fs::read(path).ok()?;
    let limit = max_bytes as usize;
    if data.len() <= limit {
        Some(data)
    } else {
        // Keep the newest tail when a file exceeds the cap, aligned to a line boundary if possible.
        let slice = &data[data.len() - limit..];
        let start = slice.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
        Some(slice[start..].to_vec())
    }
}

fn collect_redaction_terms(req: &DebugBundleRequest) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy().into_owned();
        if home_str.len() >= 3 {
            pairs.push((home_str, "<home>".to_owned()));
        }
        if let Some(user) = home.file_name().and_then(|n| n.to_str()) {
            if user.len() >= 3 {
                pairs.push((user.to_owned(), "<user>".to_owned()));
            }
        }
    }
    for acc in &req.accounts {
        let email = acc.email.trim();
        if email.len() >= 3 {
            pairs.push((email.to_owned(), "<redacted-email>".to_owned()));
            if let Some((local, _)) = email.split_once('@') {
                if local.len() >= 3 {
                    pairs.push((local.to_owned(), "<user>".to_owned()));
                }
            }
        }
        let name = acc.display_name.trim();
        if name.len() >= 3 {
            pairs.push((name.to_owned(), "<redacted-name>".to_owned()));
        }
    }
    // Longest needles first so full paths/emails replace before shorter user substrings.
    pairs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    pairs
}

fn maybe_redact_bytes(bytes: Vec<u8>, redact: bool, terms: &[(String, String)]) -> Vec<u8> {
    if !redact {
        return bytes;
    }
    let text = String::from_utf8_lossy(&bytes);
    redact_text(&text, terms).into_bytes()
}

fn redact_text(input: &str, terms: &[(String, String)]) -> String {
    let mut out = bd_log::redact::sanitize_text(input);
    for (needle, replacement) in terms {
        if needle.is_empty() {
            continue;
        }
        out = replace_ascii_case_insensitive(&out, needle, replacement);
    }
    out
}

fn replace_ascii_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || haystack.len() < needle.len() {
        return haystack.to_owned();
    }
    let h_lower = haystack.to_ascii_lowercase();
    let n_lower = needle.to_ascii_lowercase();
    if h_lower.len() != haystack.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut pos = 0usize;
    while let Some(rel) = h_lower[pos..].find(&n_lower) {
        let match_start = pos + rel;
        let match_end = match_start + n_lower.len();
        if !haystack.is_char_boundary(match_start) || !haystack.is_char_boundary(match_end) {
            break;
        }
        out.push_str(&haystack[pos..match_start]);
        out.push_str(replacement);
        pos = match_end;
    }
    if pos == 0 {
        return haystack.to_owned();
    }
    out.push_str(&haystack[pos..]);
    out
}

struct ZipRecord {
    name: Vec<u8>,
    crc32: u32,
    compressed_size: u32,
    uncompressed_size: u32,
    method: u16,
    local_header_offset: u32,
    dos_time: u16,
    dos_date: u16,
}

/// Minimal pure-Rust PKZIP writer using raw Deflate (`flate2`) + IEEE CRC-32.
struct ZipBuilder {
    body: Vec<u8>,
    records: Vec<ZipRecord>,
    dos_time: u16,
    dos_date: u16,
}

impl ZipBuilder {
    fn new() -> Self {
        let now = Local::now();
        let year = (now.year().clamp(1980, 2107) - 1980) as u16;
        let dos_date = (year << 9) | ((now.month() as u16) << 5) | (now.day() as u16);
        let dos_time = ((now.hour() as u16) << 11) | ((now.minute() as u16) << 5) | ((now.second() as u16) / 2);
        Self {
            body: Vec::new(),
            records: Vec::new(),
            dos_time,
            dos_date,
        }
    }

    fn entry_count(&self) -> usize {
        self.records.len()
    }

    fn add_entry(&mut self, name: &str, data: &[u8]) -> Result<(), String> {
        let mut crc = Crc::new();
        crc.update(data);
        let crc32 = crc.sum();

        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).map_err(|e| format!("deflate write: {e}"))?;
        let deflated = encoder.finish().map_err(|e| format!("deflate finish: {e}"))?;

        let (method, payload): (u16, &[u8]) = if deflated.len() < data.len() {
            (8, &deflated)
        } else {
            (0, data)
        };

        let name_bytes = name.as_bytes();
        let local_header_offset =
            u32::try_from(self.body.len()).map_err(|_| "zip archive exceeds 4 GiB limit".to_owned())?;
        let compressed_size = u32::try_from(payload.len()).map_err(|_| "zip entry exceeds 4 GiB".to_owned())?;
        let uncompressed_size = u32::try_from(data.len()).map_err(|_| "zip entry exceeds 4 GiB".to_owned())?;
        let name_len = u16::try_from(name_bytes.len()).map_err(|_| "zip entry name too long".to_owned())?;

        // Local file header (30 bytes + name) with UTF-8 flag (bit 11).
        self.body.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        self.body.extend_from_slice(&20u16.to_le_bytes());
        self.body.extend_from_slice(&(1u16 << 11).to_le_bytes());
        self.body.extend_from_slice(&method.to_le_bytes());
        self.body.extend_from_slice(&self.dos_time.to_le_bytes());
        self.body.extend_from_slice(&self.dos_date.to_le_bytes());
        self.body.extend_from_slice(&crc32.to_le_bytes());
        self.body.extend_from_slice(&compressed_size.to_le_bytes());
        self.body.extend_from_slice(&uncompressed_size.to_le_bytes());
        self.body.extend_from_slice(&name_len.to_le_bytes());
        self.body.extend_from_slice(&0u16.to_le_bytes());
        self.body.extend_from_slice(name_bytes);
        self.body.extend_from_slice(payload);

        self.records.push(ZipRecord {
            name: name_bytes.to_vec(),
            crc32,
            compressed_size,
            uncompressed_size,
            method,
            local_header_offset,
            dos_time: self.dos_time,
            dos_date: self.dos_date,
        });
        Ok(())
    }

    fn finish(self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        out.write_all(&self.body)?;
        let cd_offset = u32::try_from(self.body.len()).unwrap_or(u32::MAX);
        let mut cd_size = 0usize;
        for rec in &self.records {
            let name_len = rec.name.len() as u16;
            let mut hdr = Vec::with_capacity(46 + rec.name.len());
            hdr.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            hdr.extend_from_slice(&20u16.to_le_bytes());
            hdr.extend_from_slice(&20u16.to_le_bytes());
            hdr.extend_from_slice(&(1u16 << 11).to_le_bytes());
            hdr.extend_from_slice(&rec.method.to_le_bytes());
            hdr.extend_from_slice(&rec.dos_time.to_le_bytes());
            hdr.extend_from_slice(&rec.dos_date.to_le_bytes());
            hdr.extend_from_slice(&rec.crc32.to_le_bytes());
            hdr.extend_from_slice(&rec.compressed_size.to_le_bytes());
            hdr.extend_from_slice(&rec.uncompressed_size.to_le_bytes());
            hdr.extend_from_slice(&name_len.to_le_bytes());
            hdr.extend_from_slice(&0u16.to_le_bytes());
            hdr.extend_from_slice(&0u16.to_le_bytes());
            hdr.extend_from_slice(&0u16.to_le_bytes());
            hdr.extend_from_slice(&0u16.to_le_bytes());
            hdr.extend_from_slice(&0u32.to_le_bytes());
            hdr.extend_from_slice(&rec.local_header_offset.to_le_bytes());
            hdr.extend_from_slice(&rec.name);
            cd_size += hdr.len();
            out.write_all(&hdr)?;
        }

        let count = self.records.len() as u16;
        let mut eocd = Vec::with_capacity(22);
        eocd.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&count.to_le_bytes());
        eocd.extend_from_slice(&count.to_le_bytes());
        eocd.extend_from_slice(&(cd_size as u32).to_le_bytes());
        eocd.extend_from_slice(&cd_offset.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        out.write_all(&eocd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::DeflateDecoder;
    use std::io::Read as _;

    fn read_zip_entries(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut entries = Vec::new();
        let mut pos = 0usize;
        while pos + 4 <= bytes.len() && &bytes[pos..pos + 4] == b"PK\x03\x04" {
            let method = u16::from_le_bytes([bytes[pos + 8], bytes[pos + 9]]);
            let crc_expected = u32::from_le_bytes(bytes[pos + 14..pos + 18].try_into().unwrap());
            let comp_len = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().unwrap()) as usize;
            let uncomp_len = u32::from_le_bytes(bytes[pos + 22..pos + 26].try_into().unwrap()) as usize;
            let name_len = u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]) as usize;
            let extra_len = u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]) as usize;
            let name = String::from_utf8(bytes[pos + 30..pos + 30 + name_len].to_vec()).unwrap();
            let payload_start = pos + 30 + name_len + extra_len;
            let payload = &bytes[payload_start..payload_start + comp_len];
            let data = match method {
                0 => payload.to_vec(),
                8 => {
                    let mut out = Vec::with_capacity(uncomp_len);
                    DeflateDecoder::new(payload).read_to_end(&mut out).unwrap();
                    out
                }
                other => panic!("unexpected compression method {other}"),
            };
            assert_eq!(data.len(), uncomp_len);
            let mut crc = Crc::new();
            crc.update(&data);
            assert_eq!(crc.sum(), crc_expected);
            entries.push((name, data));
            pos = payload_start + comp_len;
        }
        assert!(bytes[pos..].starts_with(b"PK\x01\x02"));
        entries
    }

    #[test]
    fn exports_valid_zip_with_logs_crashes_and_optional_pii_redaction() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("shared");
        let logs = shared.join("logs");
        let out = dir.path().join("out");
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::write(
            logs.join("betterdrive.app.log"),
            b"2026-12-10 INFO sync Alice@Contoso.com failed for Alice Dupont\n",
        )
        .unwrap();
        std::fs::write(logs.join("crash-20261210-120000-1.log"), b"panic in test\n").unwrap();
        std::fs::write(shared.join("activity.jsonl"), b"{\"kind\":\"download\"}\n").unwrap();

        let zip_path = export_debug_bundle(DebugBundleRequest {
            shared_dir: shared.clone(),
            logs_dir: logs.clone(),
            version: "0.6.1".into(),
            redact_pii: true,
            accounts: vec![DebugAccountSnapshot {
                data_dir: shared.display().to_string(),
                account_kind: "work".into(),
                email: "Alice@Contoso.com".into(),
                display_name: "Alice Dupont".into(),
                signed_in: true,
                folder_enabled: Some(true),
                paused: false,
                exclusions: 0,
                download_limit_kbps: 0,
                upload_limit_kbps: 0,
                refusals: 0,
                last_sync: Some("12:00:00".into()),
                last_error: None,
            }],
            output_dir: Some(out),
        })
        .unwrap();

        let raw = std::fs::read(&zip_path).unwrap();
        let entries = read_zip_entries(&raw);
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"diagnostics.json"));
        assert!(names.contains(&"logs/betterdrive.app.log"));
        assert!(names.contains(&"logs/crash-20261210-120000-1.log"));
        assert!(names.contains(&"activity.jsonl"));

        let diag_text = std::str::from_utf8(&entries.iter().find(|(n, _)| n == "diagnostics.json").unwrap().1).unwrap();
        assert!(!diag_text.contains("Alice@Contoso.com"));
        assert!(!diag_text.contains("Alice Dupont"));
        assert!(diag_text.contains("<redacted-email>"));

        let log_text =
            std::str::from_utf8(&entries.iter().find(|(n, _)| n == "logs/betterdrive.app.log").unwrap().1).unwrap();
        assert!(!log_text.to_lowercase().contains("alice@contoso.com"));
        assert!(!log_text.contains("Alice Dupont"));
        assert!(log_text.contains("<redacted-email>"));
    }
}
