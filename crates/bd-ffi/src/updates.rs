//! The pinned key authenticates the exact bytes of latest.json. The cache is
//! untrusted, including on 304 responses and in the Windows installer helper.

use std::io::{Read as _, Seek as _};
use std::path::Path;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use bd_update_signature::{verify_with_key, MAX_MANIFEST_BYTES, PUBLIC_KEY, SIGNATURE_LEN};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{internal, is_newer, write_atomic_file, Failure, Reply, LATEST_RELEASE_CACHE_FILE};

const REPO: &str = "keytrap-x86/betterdrive";
const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(super) const MAX_UPDATE_BYTES: u64 = 512 * 1024 * 1024;
const WINDOWS_X64: &str = "windows-x64-setup.exe";
const WINDOWS_ARM64: &str = "windows-arm64-setup.exe";
const LINUX_X64: &str = "linux-x86_64.tar.gz";
const TARGETS: [&str; 4] = [WINDOWS_X64, WINDOWS_ARM64, LINUX_X64, "linux-amd64.deb"];

fn current_target() -> Result<&'static str, Failure> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Ok(WINDOWS_X64),
        ("windows", "aarch64") => Ok(WINDOWS_ARM64),
        ("linux", "x86_64") => Ok(LINUX_X64),
        _ => Err(Failure::new("bad_request", "unsupported self-update target")),
    }
}

fn invalid(reason: impl std::fmt::Display) -> Failure {
    Failure::new("invalid_update", reason)
}

fn check_repo(repo: &str) -> Result<(), Failure> {
    if !repo.eq_ignore_ascii_case(REPO) {
        return Err(Failure::new("bad_request", "unexpected update repository"));
    }
    Ok(())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Asset {
    name: String,
    url: String,
    digest: String,
}

impl Asset {
    fn check_request(&self, name: &str, url: &str, digest: &str) -> Result<(), Failure> {
        if self.name != name || self.url != url || self.digest != digest {
            return Err(invalid("file does not match the signed update for this target"));
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: String,
    page: String,
    assets: [Asset; TARGETS.len()],
}

impl Manifest {
    fn asset(&self, target: &str) -> Result<&Asset, Failure> {
        let expected = format!("BetterDrive-{}-{target}", self.version);
        self.assets
            .iter()
            .find(|a| a.name == expected)
            .ok_or_else(|| invalid("missing update target"))
    }

    fn validate(&self) -> Result<(), Failure> {
        let version = &self.version;
        if version.split('.').count() != 3
            || !version
                .split('.')
                .all(|part| part.parse::<u64>().is_ok_and(|n| n.to_string() == part))
            || is_newer(VERSION, version)
        {
            return Err(invalid("invalid or obsolete update version"));
        }
        let repo = self
            .page
            .strip_prefix("https://github.com/")
            .and_then(|path| path.strip_suffix(&format!("/releases/tag/v{version}")))
            .ok_or_else(|| invalid("invalid update page"))?;
        check_repo(repo)?;
        // Exactly one file per supported target. Its name, repository, tag and
        // URL must identify the same release; a matching suffix is insufficient.
        for target in TARGETS {
            let asset = self.asset(target)?;
            let expected = format!("https://github.com/{repo}/releases/download/v{version}/{}", asset.name);
            if asset.url != expected
                || !asset.digest.strip_prefix("sha256:").is_some_and(|hex| {
                    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                })
            {
                return Err(invalid("invalid update URL or digest"));
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct SignedCache {
    etag: Option<String>,
    // Store exact bytes instead of round-tripping signed JSON through serde_json::Value.
    manifest: String,
    signature: String,
}

impl SignedCache {
    fn verify(&self, public_key: &[u8]) -> Result<Manifest, Failure> {
        let signature = STANDARD.decode(&self.signature).map_err(invalid)?;
        let bytes = self.manifest.as_bytes();
        verify_with_key(bytes, &signature, public_key).map_err(invalid)?;
        let manifest: Manifest = serde_json::from_slice(bytes).map_err(invalid)?;
        manifest.validate()?;
        Ok(manifest)
    }

    fn read(dir: &Path, public_key: &[u8]) -> Option<(Self, Manifest)> {
        let file = std::fs::File::open(dir.join(LATEST_RELEASE_CACHE_FILE)).ok()?;
        // Account for escaping of the nested JSON string and base64 expansion.
        let limit = 2 * (MAX_MANIFEST_BYTES + SIGNATURE_LEN) + 4096;
        let mut bytes = Vec::new();
        file.take((limit + 1) as u64).read_to_end(&mut bytes).ok()?;
        if bytes.len() > limit {
            return None;
        }
        let cache: Self = serde_json::from_slice(&bytes).ok()?;
        let verified = cache.verify(public_key).ok()?;
        Some((cache, verified))
    }

    fn save(&self, dir: &Path) -> Result<(), Failure> {
        bd_model::private_fs::create_private_dir_all(dir).map_err(internal)?;
        let bytes = serde_json::to_vec(self).map_err(invalid)?;
        write_atomic_file(&dir.join(LATEST_RELEASE_CACHE_FILE), &bytes).map_err(internal)
    }
}

fn network(e: reqwest::Error) -> Failure {
    Failure::new("network", e)
}

async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, Failure> {
    if response.status() != reqwest::StatusCode::OK {
        return Err(Failure::new(
            "network",
            format!("update metadata unavailable ({})", response.status()),
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if chunk.len() > limit - bytes.len() {
            return Err(invalid("update metadata exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(super) async fn latest_release(client: &reqwest::Client, repo: &str, dir: &Path) -> Reply {
    check_repo(repo)?;
    // Accounts share the same last-seen version. A slower concurrent check
    // must not replace a newer manifest after comparing against a stale cache.
    let lock = bd_model::private_fs::open_private(&dir.with_extension("lock")).map_err(internal)?;
    lock.try_lock().map_err(internal)?;
    let url = format!("https://github.com/{REPO}/releases/latest/download/latest.json");
    fetch(client, &url, dir, PUBLIC_KEY).await
}

async fn fetch(client: &reqwest::Client, url: &str, dir: &Path, public_key: &[u8]) -> Reply {
    let cached = SignedCache::read(dir, public_key);
    let mut request = client.get(url).timeout(Duration::from_secs(20));
    if let Some(etag) = cached.as_ref().and_then(|(entry, _)| entry.etag.as_deref()) {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let response = request.send().await.map_err(network)?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        let (_, previous) = cached.ok_or_else(|| invalid("304 without a verified update manifest"))?;
        return serde_json::to_value(previous).map_err(invalid);
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 512)
        .map(str::to_owned);
    let manifest = read_body(response, MAX_MANIFEST_BYTES).await?;
    // A missing file, a mismatched pair during publication, or an unsigned
    // legacy release must never switch the client to the unauthenticated API.
    let response = client
        .get(format!("{url}.sig"))
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(network)?;
    let signature = read_body(response, SIGNATURE_LEN).await?;
    let entry = SignedCache {
        etag,
        manifest: String::from_utf8(manifest).map_err(invalid)?,
        signature: STANDARD.encode(signature),
    };
    let verified = entry.verify(public_key)?;
    if cached.is_some_and(|(_, previous)| is_newer(&previous.version, &verified.version)) {
        return Err(invalid("update manifest rollback"));
    }
    entry.save(dir)?;
    serde_json::to_value(verified).map_err(invalid)
}

fn authorized_asset(dir: &Path, target: &str, public_key: &[u8]) -> Result<Asset, Failure> {
    let (_, manifest) = SignedCache::read(dir, public_key).ok_or_else(|| invalid("no verified update manifest"))?;
    if !is_newer(&manifest.version, VERSION) {
        return Err(invalid("update is not newer than the running application"));
    }
    manifest.asset(target).cloned()
}

pub(super) fn authorize_download(dir: &Path, repo: &str, name: &str, url: &str, digest: &str) -> Result<(), Failure> {
    check_repo(repo)?;
    authorized_asset(dir, current_target()?, PUBLIC_KEY)?.check_request(name, url, digest)
}

/// Verify again after any wait for transfers or for the previous process to
/// exit. Stream the returned file to the Linux unpacker. On Windows, keep
/// the read-only sharing reservation alive until the installer has launched.
pub fn verify_staged_update(path: &Path) -> Result<std::fs::File, String> {
    let target = current_target().map_err(|e| e.message)?;
    verify_file(path, target, PUBLIC_KEY).map_err(|e| e.message)
}

fn verify_file(path: &Path, target: &str, public_key: &[u8]) -> Result<std::fs::File, Failure> {
    let dir = path.parent().ok_or_else(|| invalid("invalid update path"))?;
    let asset = authorized_asset(dir, target, public_key)?;
    open_verified(path, &asset)
}

/// Offline verification for release preparation and manual installations (including .deb).
/// The self-updater additionally requires a strictly newer release for its own platform.
pub fn verify_release_file(manifest: &[u8], signature: &[u8], path: &Path) -> Result<(), String> {
    bd_update_signature::verify(manifest, signature)?;
    let release: Manifest = serde_json::from_slice(manifest).map_err(|e| e.to_string())?;
    release.validate().map_err(|e| e.message)?;
    let asset = release
        .assets
        .iter()
        .find(|a| path.file_name() == Some(a.name.as_ref()))
        .ok_or("file missing from the signed manifest")?;
    open_verified(path, asset).map(drop).map_err(|e| e.message)
}

fn open_verified(path: &Path, asset: &Asset) -> Result<std::fs::File, Failure> {
    if path.file_name().and_then(|s| s.to_str()) != Some(asset.name.as_str())
        || !path.symlink_metadata().map_err(invalid)?.is_file()
    {
        return Err(invalid("unexpected staged update file"));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut file = options.open(path).map_err(invalid)?;
    let mut hash = Sha256::new();
    let size = std::io::copy(&mut (&mut file).take(MAX_UPDATE_BYTES + 1), &mut hash).map_err(invalid)?;
    if size == 0 || size > MAX_UPDATE_BYTES || format!("sha256:{:x}", hash.finalize()) != asset.digest {
        return Err(invalid("staged file does not match the signed update digest"));
    }
    file.rewind().map_err(invalid)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::spawn_mock_http_bytes;
    use bd_update_signature::testing::sign;
    use serde_json::{json, Value};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const PAYLOAD: &[u8] = b"installer from the approved build";
    const NEWER: &str = "77.1.3";

    fn manifest(version: &str) -> Value {
        let base = "https://github.com/keytrap-x86/BetterDrive/releases";
        let assets: Vec<_> = TARGETS
            .iter()
            .map(|target| {
                let name = format!("BetterDrive-{version}-{target}");
                json!({
                    "name": name,
                    "url": format!("{base}/download/v{version}/{name}"),
                    "digest": format!("sha256:{:x}", Sha256::digest(PAYLOAD)),
                })
            })
            .collect();
        json!({"page": format!("{base}/tag/v{version}"), "version": version, "assets": assets})
    }

    fn fixture(version: &str) -> (Vec<u8>, SignedCache) {
        // Pretty printing and a trailing newline exercise exact-byte preservation.
        let manifest = format!("{}\n", serde_json::to_string_pretty(&manifest(version)).unwrap());
        let (key, signature) = sign(manifest.as_bytes());
        (
            key,
            SignedCache {
                etag: Some("\"test\"".into()),
                manifest,
                signature: STANDARD.encode(signature),
            },
        )
    }

    #[tokio::test]
    async fn latest_release_checks_signature_and_reverifies_cache_on_304() {
        let dir = tempfile::tempdir().unwrap();
        let (key, mut entry) = fixture(NEWER);
        let body = entry.manifest.as_bytes().to_vec();
        let signature = STANDARD.decode(&entry.signature).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&hits);
        let (base, server) = spawn_mock_http_bytes(move |path, req| {
            let etag = req.to_ascii_lowercase().contains("if-none-match: \"test\"");
            match requests.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    assert_eq!(path, "/latest.json");
                    assert!(!etag);
                    (200, vec![("ETag".into(), "\"test\"".into())], body.clone())
                }
                1 => {
                    assert_eq!(path, "/latest.json.sig");
                    assert!(!etag);
                    (200, vec![], signature.clone())
                }
                n => {
                    assert_eq!(path, "/latest.json");
                    assert_eq!(etag, n == 2);
                    (304, vec![], vec![])
                }
            }
        })
        .await;
        let url = format!("{base}/latest.json");
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for _ in 0..2 {
            assert_eq!(fetch(&client, &url, dir.path(), &key).await.unwrap(), manifest(NEWER));
        }
        let cached = SignedCache::read(dir.path(), &key).unwrap().0;
        assert_eq!(cached.manifest, entry.manifest);
        assert!(SignedCache::read(dir.path(), PUBLIC_KEY).is_none());
        entry.manifest.push(' ');
        entry.save(dir.path()).unwrap();
        assert!(fetch(&client, &url, dir.path(), &key).await.is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn latest_release_rejects_replayed_valid_manifest_after_a_newer_release() {
        let dir = tempfile::tempdir().unwrap();
        let (key, previous) = fixture(NEWER);
        previous.save(dir.path()).unwrap();
        let (same_key, older) = fixture("77.1.2");
        assert_eq!(key, same_key);
        older.verify(&key).unwrap();
        let (base, server) = spawn_mock_http_bytes(move |path, _| match path.as_str() {
            "/latest.json" => (200, vec![], older.manifest.as_bytes().to_vec()),
            "/latest.json.sig" => (200, vec![], STANDARD.decode(&older.signature).unwrap()),
            other => panic!("unexpected URL {other}"),
        })
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let result = fetch(&client, &format!("{base}/latest.json"), dir.path(), &key).await;
        assert_eq!(result.unwrap_err().message, "update manifest rollback");
        assert_eq!(SignedCache::read(dir.path(), &key).unwrap().1.version, NEWER);
        server.abort();
    }

    #[tokio::test]
    async fn latest_release_fails_closed_on_missing_unsigned_tampered_or_oversized_metadata() {
        let (key, entry) = fixture(NEWER);
        let mut bad_signature = STANDARD.decode(&entry.signature).unwrap();
        bad_signature[0] ^= 1;
        let body = entry.manifest.into_bytes();
        for (status, data, sig_status, sig, count) in [
            (404, vec![], 200, vec![], 1),
            (500, vec![], 200, vec![], 1),
            (200, vec![b' '; MAX_MANIFEST_BYTES + 1], 200, vec![], 1),
            (200, body.clone(), 404, vec![], 2),
            (200, body.clone(), 200, vec![], 2),
            (200, body.clone(), 200, vec![0; SIGNATURE_LEN + 1], 2),
            (200, body, 200, bad_signature, 2),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let cache = dir.path().join(LATEST_RELEASE_CACHE_FILE);
            let legacy = json!({"source": "api", "repo": REPO, "payload": manifest(NEWER)}).to_string();
            std::fs::write(&cache, &legacy).unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let requests = Arc::clone(&hits);
            let (base, server) = spawn_mock_http_bytes(move |path, _| {
                requests.fetch_add(1, Ordering::SeqCst);
                match path.as_str() {
                    "/latest.json" => (status, vec![], data.clone()),
                    "/latest.json.sig" => (sig_status, vec![], sig.clone()),
                    other => panic!("unexpected fallback to {other}"),
                }
            })
            .await;
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            assert!(fetch(&client, &format!("{base}/latest.json"), dir.path(), &key)
                .await
                .is_err());
            assert_eq!(hits.load(Ordering::SeqCst), count);
            assert_eq!(std::fs::read_to_string(cache).unwrap(), legacy);
            assert!(SignedCache::read(dir.path(), &key).is_none());
            server.abort();
        }
    }

    #[test]
    fn manifest_requires_exact_version_tag_page_asset_and_platform() {
        let valid = |m| serde_json::from_value::<Manifest>(m).is_ok_and(|m| m.validate().is_ok());
        assert!(valid(manifest(NEWER)));
        assert!(valid(manifest(VERSION)));
        for bad in [
            "0.0.0",
            "v77.1.3",
            "77.1",
            "077.1.3",
            "77.1.3-beta",
            "77.1.3/..",
            "77.1.18446744073709551616",
        ] {
            assert!(!valid(manifest(bad)), "{bad}");
        }
        for page in [
            "https://github.com/other/BetterDrive/releases/tag/v77.1.3",
            "http://github.com/keytrap-x86/BetterDrive/releases/tag/v77.1.3",
            "https://github.com/keytrap-x86/BetterDrive/releases/tag/v77.1.2",
            "https://github.com.evil.example/keytrap-x86/BetterDrive/releases/tag/v77.1.3",
        ] {
            let mut bad = manifest(NEWER);
            bad["page"] = json!(page);
            assert!(!valid(bad), "{page}");
        }
        for (field, value) in [
            ("name", "other-windows-x64-setup.exe"),
            ("name", "../BetterDrive-77.1.3-windows-x64-setup.exe"),
            ("url", "https://example.com/installer.exe"),
            ("url", "https://github.com/keytrap-x86/BetterDrive/releases/download/v77.1.2/BetterDrive-77.1.3-windows-x64-setup.exe"),
            ("digest", "sha256:0123"),
        ] {
            let mut bad = manifest(NEWER);
            bad["assets"][0][field] = json!(value);
            assert!(!valid(bad), "{value}");
        }
        let mut bad = manifest(NEWER);
        bad["assets"][0] = bad["assets"][1].clone();
        assert!(!valid(bad));
        let mut bad = manifest(NEWER);
        bad["assets"].as_array_mut().unwrap().pop();
        assert!(!valid(bad));
    }

    #[test]
    fn signed_manifest_binds_all_download_parameters() {
        let dir = tempfile::tempdir().unwrap();
        let (key, entry) = fixture(NEWER);
        entry.save(dir.path()).unwrap();
        let asset = authorized_asset(dir.path(), WINDOWS_X64, &key).unwrap();
        let other = authorized_asset(dir.path(), WINDOWS_ARM64, &key).unwrap();
        asset.check_request(&asset.name, &asset.url, &asset.digest).unwrap();
        assert!(asset.check_request(&other.name, &asset.url, &asset.digest).is_err());
        assert!(asset.check_request(&asset.name, &other.url, &asset.digest).is_err());
        let forged = format!("sha256:{:x}", Sha256::digest(b"replacement"));
        assert!(asset.check_request(&asset.name, &asset.url, &forged).is_err());
    }

    #[test]
    fn staged_update_requires_the_signed_newer_target_and_rechecks_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let (key, entry) = fixture(NEWER);
        entry.save(dir.path()).unwrap();
        for target in [WINDOWS_X64, WINDOWS_ARM64, LINUX_X64] {
            let asset = authorized_asset(dir.path(), target, &key).unwrap();
            let path = dir.path().join(&asset.name);
            std::fs::write(&path, PAYLOAD).unwrap();
            let mut verified = verify_file(&path, target, &key).unwrap();
            let mut bytes = vec![];
            verified.read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, PAYLOAD);
            #[cfg(windows)]
            assert!(std::fs::write(&path, b"tampered").is_err());
            drop(verified);
            let wrong = if target == WINDOWS_X64 {
                WINDOWS_ARM64
            } else {
                WINDOWS_X64
            };
            assert!(verify_file(&path, wrong, &key).is_err());
            assert!(verify_staged_update(&path).is_err()); // A test key is never trusted in production.
            assert!(authorize_download(dir.path(), REPO, &asset.name, &asset.url, &asset.digest).is_err());
            std::fs::write(&path, b"tampered after download").unwrap();
            assert!(verify_file(&path, target, &key).is_err());
        }
        let (key, entry) = fixture(VERSION);
        entry.save(dir.path()).unwrap();
        assert!(SignedCache::read(dir.path(), &key).is_some());
        assert!(authorized_asset(dir.path(), WINDOWS_X64, &key).is_err());
    }
}
