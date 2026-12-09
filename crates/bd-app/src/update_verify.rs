//! Authenticode signature verification and publisher Subject DN pinning for
//! Windows self-updates.
//!
//! Azure Artifact Signing rotates short-lived leaf certificates every few days,
//! so verification pins the stable publisher Subject DN (and, when the running
//! executable is itself signed, also requires an exact Subject DN match with
//! the running binary) rather than a leaf certificate thumbprint.
//!
//! Policy evaluation and DN parsing are compiled on all platforms so unit tests
//! run in Linux CI as well as Windows CI; the native `WinVerifyTrust` backend
//! is compiled under `#[cfg(windows)]`.

#![cfg_attr(not(windows), allow(dead_code))]

use std::fmt;
use std::path::Path;

use rust_i18n::t;

/// Default pinned publisher Subject DN when `BD_WINDOWS_PUBLISHER_DN` is not
/// overridden at compile time.
pub const DEFAULT_PUBLISHER_DN: &str = "CN=BetterDrive";

/// Returns the expected BetterDrive publisher Subject DN configured for this
/// build (falling back to [`DEFAULT_PUBLISHER_DN`] when unset or empty).
pub fn expected_publisher_dn() -> &'static str {
    match option_env!("BD_WINDOWS_PUBLISHER_DN") {
        Some(dn) if !dn.trim().is_empty() => dn.trim(),
        _ => DEFAULT_PUBLISHER_DN,
    }
}

/// Parsed X.500 / RFC 4514 Subject Distinguished Name as normalized
/// `(UPPERCASE_KEY, lowercase_value)` Relative Distinguished Name pairs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubjectDn {
    rdns: Vec<(String, String)>,
}

impl SubjectDn {
    /// Parses a comma-separated X.500 Subject DN such as
    /// `CN=BetterDrive, O="BetterDrive, Inc.", L=Paris, C=FR`.
    ///
    /// Returns `None` if the input is empty or contains a malformed RDN.
    pub fn parse(input: &str) -> Option<Self> {
        let mut rdns = Vec::new();
        let mut current = String::new();
        let mut in_quotes = false;
        let mut chars = input.chars().peekable();

        let push_part = |part: &str, out: &mut Vec<(String, String)>| -> bool {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                return false;
            }
            let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
                return false;
            };
            let key = raw_key.trim().to_ascii_uppercase();
            if key.is_empty() {
                return false;
            }
            let val = unquote_rdn_value(raw_val.trim()).to_lowercase();
            if val.is_empty() {
                return false;
            }
            out.push((key, val));
            true
        };

        while let Some(ch) = chars.next() {
            match ch {
                '\\' if !in_quotes => {
                    let escaped = chars.next()?;
                    current.push(escaped);
                }
                '"' => {
                    if in_quotes && chars.peek() == Some(&'"') {
                        // RFC 1779 / Windows CertNameToStrW escaped quote inside quotes.
                        chars.next();
                        current.push('"');
                    } else {
                        in_quotes = !in_quotes;
                        current.push('"');
                    }
                }
                ',' if !in_quotes => {
                    if !push_part(&current, &mut rdns) {
                        return None;
                    }
                    current.clear();
                }
                _ => current.push(ch),
            }
        }
        if in_quotes || !push_part(&current, &mut rdns) || rdns.is_empty() {
            return None;
        }
        rdns.sort();
        Some(Self { rdns })
    }

    /// Returns `true` if every RDN in `pinned` is present in `self` (respecting
    /// multiplicity and ignoring RDN ordering and letter case).
    pub fn matches_pinned(&self, pinned: &SubjectDn) -> bool {
        if pinned.rdns.is_empty() {
            return false;
        }
        let mut remaining = self.rdns.clone();
        for required in &pinned.rdns {
            if let Some(pos) = remaining.iter().position(|r| r == required) {
                remaining.swap_remove(pos);
            } else {
                return false;
            }
        }
        true
    }

    /// Returns `true` if `self` and `other` have the exact same set of RDNs
    /// (order-independent, case-insensitive).
    pub fn matches_exact(&self, other: &SubjectDn) -> bool {
        self.rdns == other.rdns
    }
}

fn unquote_rdn_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1].trim().to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Low-level result returned by the OS Authenticode trust provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustOutcome {
    /// Full certificate chain and file integrity verified; contains the leaf
    /// signer certificate's X.500 Subject DN.
    Valid { subject_dn: String },
    /// File has no Authenticode signature (`TRUST_E_NOSIGNATURE`).
    Unsigned,
    /// File digest does not match the embedded signature (`TRUST_E_BAD_DIGEST`).
    Tampered,
    /// Signature or certificate chain is not trusted (expired, revoked,
    /// untrusted root, explicit distrust, etc.) with the Win32 HRESULT code.
    Untrusted(u32),
    /// Signature verified, but the signer certificate Subject DN could not be
    /// extracted from the trust state.
    MissingSubject,
}

/// Failure returned when a downloaded Windows update fails signature or
/// publisher verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyError {
    Unsigned,
    Tampered,
    Untrusted(u32),
    MissingSubject,
    WrongPublisher { actual: String, expected: String },
    RunningExecutableMismatch { actual: String, running: String },
    InvalidExpectedPublisher(String),
}

impl VerifyError {
    /// Localized user-facing error message suitable for the Settings status note.
    pub fn user_message(&self) -> String {
        match self {
            Self::Unsigned => t!("error.update_unsigned").into_owned(),
            Self::Tampered => t!("error.update_tampered").into_owned(),
            Self::Untrusted(code) => t!("error.update_untrusted", code = format!("0x{code:08X}")).into_owned(),
            Self::MissingSubject => t!("error.update_missing_subject").into_owned(),
            Self::WrongPublisher { .. }
            | Self::RunningExecutableMismatch { .. }
            | Self::InvalidExpectedPublisher(_) => t!("error.update_wrong_publisher").into_owned(),
        }
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsigned => write!(f, "installer is not digitally signed"),
            Self::Tampered => write!(f, "installer signature digest mismatch (tampered)"),
            Self::Untrusted(code) => write!(f, "installer certificate chain untrusted (0x{code:08X})"),
            Self::MissingSubject => write!(f, "installer signer Subject DN missing"),
            Self::WrongPublisher { actual, expected } => {
                write!(f, "installer publisher '{actual}' does not match expected '{expected}'")
            }
            Self::RunningExecutableMismatch { actual, running } => {
                write!(f, "installer publisher '{actual}' does not match running executable '{running}'")
            }
            Self::InvalidExpectedPublisher(expected) => {
                write!(f, "invalid expected publisher DN configuration: '{expected}'")
            }
        }
    }
}

/// Abstraction over Windows `WinVerifyTrust` so verification logic can be unit
/// tested on all platforms with mock trust outcomes.
pub trait TrustBackend {
    fn inspect_file(&self, path: &Path) -> TrustOutcome;
    /// Returns the verified Subject DN of the currently running BetterDrive
    /// executable when it is itself Authenticode-signed, or `None` for unsigned
    /// development builds.
    fn current_exe_publisher(&self) -> Option<String>;
}

/// Verifies `path` using `backend`, pins against `expected_dn` (and the running
/// executable's own verified publisher DN when signed), and deletes `path` on
/// any failure while logging the reason.
pub fn verify_installer_with_backend(
    path: &Path,
    expected_dn: &str,
    backend: &dyn TrustBackend,
) -> Result<String, VerifyError> {
    let result = evaluate_installer(path, expected_dn, backend);
    if let Err(ref err) = result {
        bd_activity::log_error(
            "update",
            "",
            format!("Blocked Windows update {}: {err}", path.display()),
        );
        eprintln!("BetterDrive: blocked Windows update {}: {err}", path.display());
        let _ = std::fs::remove_file(path);
    }
    result
}

fn evaluate_installer(path: &Path, expected_dn: &str, backend: &dyn TrustBackend) -> Result<String, VerifyError> {
    let expected = SubjectDn::parse(expected_dn)
        .ok_or_else(|| VerifyError::InvalidExpectedPublisher(expected_dn.to_owned()))?;

    let subject_dn = match backend.inspect_file(path) {
        TrustOutcome::Valid { subject_dn } => subject_dn,
        TrustOutcome::Unsigned => return Err(VerifyError::Unsigned),
        TrustOutcome::Tampered => return Err(VerifyError::Tampered),
        TrustOutcome::Untrusted(code) => return Err(VerifyError::Untrusted(code)),
        TrustOutcome::MissingSubject => return Err(VerifyError::MissingSubject),
    };

    let actual = SubjectDn::parse(&subject_dn).ok_or(VerifyError::MissingSubject)?;
    if !actual.matches_pinned(&expected) {
        return Err(VerifyError::WrongPublisher {
            actual: subject_dn,
            expected: expected_dn.to_owned(),
        });
    }

    if let Some(running_dn_str) = backend.current_exe_publisher() {
        let running = SubjectDn::parse(&running_dn_str).ok_or(VerifyError::MissingSubject)?;
        if !actual.matches_exact(&running) {
            return Err(VerifyError::RunningExecutableMismatch {
                actual: subject_dn,
                running: running_dn_str,
            });
        }
    }

    Ok(subject_dn)
}

/// Verifies a downloaded Windows installer via `WinVerifyTrust` and publisher
/// Subject DN pinning. Deletes the file and returns a localized error message
/// if verification fails.
#[cfg(windows)]
pub fn verify_windows_installer(path: &Path) -> Result<(), String> {
    let backend = win_impl::WinTrustBackend;
    verify_installer_with_backend(path, expected_publisher_dn(), &backend)
        .map(|_| ())
        .map_err(|err| err.user_message())
}

#[cfg(windows)]
mod win_impl {
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        INVALID_HANDLE_VALUE, TRUST_E_BAD_DIGEST, TRUST_E_NOSIGNATURE, TRUST_E_PROVIDER_UNKNOWN,
        TRUST_E_SUBJECT_FORM_UNKNOWN,
    };
    use windows_sys::Win32::Security::Cryptography::{
        CertNameToStrW, CERT_NAME_STR_REVERSE_FLAG, CERT_X500_NAME_STR, X509_ASN_ENCODING,
    };
    use windows_sys::Win32::Security::WinTrust::{
        WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData,
        WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
        WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
        WTD_REVOKE_WHOLECHAIN, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    };

    use super::{TrustBackend, TrustOutcome};

    pub struct WinTrustBackend;

    impl TrustBackend for WinTrustBackend {
        fn inspect_file(&self, path: &Path) -> TrustOutcome {
            inspect_authenticode(path)
        }

        fn current_exe_publisher(&self) -> Option<String> {
            let exe = std::env::current_exe().ok()?;
            match inspect_authenticode(&exe) {
                TrustOutcome::Valid { subject_dn } => Some(subject_dn),
                _ => None,
            }
        }
    }

    fn wide_path(path: &Path) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    /// RAII guard ensuring `WTD_STATEACTION_CLOSE` is always called on the
    /// `WINTRUST_DATA` handle returned by `WinVerifyTrust`.
    struct TrustStateGuard {
        action: windows_sys::core::GUID,
        data: WINTRUST_DATA,
    }

    impl Drop for TrustStateGuard {
        fn drop(&mut self) {
            if !self.data.hWVTStateData.is_null() {
                self.data.dwStateAction = WTD_STATEACTION_CLOSE;
                // SAFETY: `self.data` was initialized by `WinVerifyTrust` with
                // `WTD_STATEACTION_VERIFY` and has not yet been closed.
                unsafe {
                    let _ = WinVerifyTrust(
                        INVALID_HANDLE_VALUE,
                        &mut self.action,
                        (&mut self.data as *mut WINTRUST_DATA).cast(),
                    );
                }
            }
        }
    }

    pub(crate) fn inspect_authenticode(path: &Path) -> TrustOutcome {
        let wide = wide_path(path);
        let mut file_info = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: wide.as_ptr(),
            hFile: std::ptr::null_mut(),
            pgKnownSubject: std::ptr::null_mut(),
        };

        let mut guard = TrustStateGuard {
            action: WINTRUST_ACTION_GENERIC_VERIFY_V2,
            data: WINTRUST_DATA {
                cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
                dwUIChoice: WTD_UI_NONE,
                fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
                dwUnionChoice: WTD_CHOICE_FILE,
                Anonymous: WINTRUST_DATA_0 { pFile: &mut file_info },
                dwStateAction: WTD_STATEACTION_VERIFY,
                dwProvFlags: WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT,
                ..Default::default()
            },
        };

        // SAFETY: `file_info` and `wide` outlive `guard` (which closes state on drop).
        let status = unsafe {
            WinVerifyTrust(
                INVALID_HANDLE_VALUE,
                &mut guard.action,
                (&mut guard.data as *mut WINTRUST_DATA).cast(),
            )
        };

        if status != 0 {
            return match status {
                s if s == TRUST_E_NOSIGNATURE
                    || s == TRUST_E_SUBJECT_FORM_UNKNOWN
                    || s == TRUST_E_PROVIDER_UNKNOWN =>
                {
                    TrustOutcome::Unsigned
                }
                s if s == TRUST_E_BAD_DIGEST => TrustOutcome::Tampered,
                other => TrustOutcome::Untrusted(other as u32),
            };
        }

        // SAFETY: `status == 0` guarantees `hWVTStateData` holds valid provider
        // state until `guard` drops and calls `WTD_STATEACTION_CLOSE`.
        let subject_dn = unsafe { extract_subject_dn(guard.data.hWVTStateData) };
        match subject_dn {
            Some(dn) => TrustOutcome::Valid { subject_dn: dn },
            None => TrustOutcome::MissingSubject,
        }
    }

    unsafe fn extract_subject_dn(state_data: windows_sys::Win32::Foundation::HANDLE) -> Option<String> {
        if state_data.is_null() {
            return None;
        }
        let prov_data = WTHelperProvDataFromStateData(state_data);
        if prov_data.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(prov_data, 0, 0, 0);
        if signer.is_null() {
            return None;
        }
        let cert = WTHelperGetProvCertFromChain(signer, 0);
        if cert.is_null() {
            return None;
        }
        let cert_ctx = (*cert).pCert;
        if cert_ctx.is_null() {
            return None;
        }
        let cert_info = (*cert_ctx).pCertInfo;
        if cert_info.is_null() {
            return None;
        }
        let flags = CERT_X500_NAME_STR | CERT_NAME_STR_REVERSE_FLAG;
        let len = CertNameToStrW(
            X509_ASN_ENCODING,
            &(*cert_info).Subject,
            flags,
            std::ptr::null_mut(),
            0,
        );
        if len <= 1 {
            return None;
        }
        let mut buf = vec![0u16; len as usize];
        let written = CertNameToStrW(
            X509_ASN_ENCODING,
            &(*cert_info).Subject,
            flags,
            buf.as_mut_ptr(),
            len,
        );
        if written <= 1 {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let dn = String::from_utf16_lossy(&buf[..end]).trim().to_owned();
        if dn.is_empty() { None } else { Some(dn) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct MockBackend {
        outcome: TrustOutcome,
        running_exe_dn: Option<String>,
    }

    impl TrustBackend for MockBackend {
        fn inspect_file(&self, _path: &Path) -> TrustOutcome {
            self.outcome.clone()
        }

        fn current_exe_publisher(&self) -> Option<String> {
            self.running_exe_dn.clone()
        }
    }

    fn temp_installer_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bd-update-verify-test-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("BetterDrive-setup.exe");
        std::fs::write(&file, b"fake-installer-bytes").expect("write temp installer");
        file
    }

    #[test]
    fn subject_dn_parses_reordered_quoted_and_mixed_case_rdns() {
        let a = SubjectDn::parse(r#"CN=BetterDrive, O="BetterDrive, Inc.", L=Paris, C=FR"#).unwrap();
        let b = SubjectDn::parse(r#"c=fr, l=Paris, o="BetterDrive, Inc.", cn=betterdrive"#).unwrap();
        assert!(a.matches_exact(&b));

        let pin = SubjectDn::parse("CN=BetterDrive, C=FR").unwrap();
        assert!(a.matches_pinned(&pin));

        let wrong_pin = SubjectDn::parse("CN=OtherPublisher, C=FR").unwrap();
        assert!(!a.matches_pinned(&wrong_pin));
    }

    #[test]
    fn subject_dn_rejects_malformed_inputs() {
        assert!(SubjectDn::parse("").is_none());
        assert!(SubjectDn::parse("   ").is_none());
        assert!(SubjectDn::parse("BetterDrive").is_none());
        assert!(SubjectDn::parse("CN=").is_none());
        assert!(SubjectDn::parse("=BetterDrive").is_none());
        assert!(SubjectDn::parse("CN=\"unclosed").is_none());
    }

    #[test]
    fn accepts_valid_signed_installer_matching_expected_and_running_publisher() {
        let file = temp_installer_file("valid");
        let backend = MockBackend {
            outcome: TrustOutcome::Valid {
                subject_dn: "CN=BetterDrive, O=BetterDrive, L=Paris, C=FR".into(),
            },
            // Simulates a rotated Azure Artifact Signing leaf cert with identical Subject DN
            // (different RDN formatting order).
            running_exe_dn: Some("C=FR, L=Paris, O=BetterDrive, CN=BetterDrive".into()),
        };

        let verified = verify_installer_with_backend(&file, "CN=BetterDrive, O=BetterDrive", &backend);
        assert!(verified.is_ok());
        assert!(file.exists(), "verified installer must not be deleted");
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn accepts_valid_signed_installer_when_running_dev_binary_is_unsigned() {
        let file = temp_installer_file("dev-unsigned-self");
        let backend = MockBackend {
            outcome: TrustOutcome::Valid {
                subject_dn: "CN=BetterDrive, O=BetterDrive, C=FR".into(),
            },
            running_exe_dn: None,
        };

        let verified = verify_installer_with_backend(&file, "CN=BetterDrive", &backend);
        assert!(verified.is_ok());
        assert!(file.exists());
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn rejects_unsigned_installer_and_deletes_file() {
        let file = temp_installer_file("unsigned");
        let backend = MockBackend {
            outcome: TrustOutcome::Unsigned,
            running_exe_dn: Some("CN=BetterDrive, C=FR".into()),
        };

        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &backend).unwrap_err();
        assert_eq!(err, VerifyError::Unsigned);
        assert!(!file.exists(), "unsigned installer must be deleted");
        assert!(!err.user_message().is_empty());
    }

    #[test]
    fn rejects_tampered_installer_and_deletes_file() {
        let file = temp_installer_file("tampered");
        let backend = MockBackend {
            outcome: TrustOutcome::Tampered,
            running_exe_dn: Some("CN=BetterDrive, C=FR".into()),
        };

        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &backend).unwrap_err();
        assert_eq!(err, VerifyError::Tampered);
        assert!(!file.exists(), "tampered installer must be deleted");
        assert!(!err.user_message().is_empty());
    }

    #[test]
    fn rejects_untrusted_chain_and_deletes_file() {
        let file = temp_installer_file("untrusted");
        let backend = MockBackend {
            outcome: TrustOutcome::Untrusted(0x800B_0109),
            running_exe_dn: None,
        };

        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &backend).unwrap_err();
        assert_eq!(err, VerifyError::Untrusted(0x800B_0109));
        assert!(!file.exists(), "untrusted installer must be deleted");
        assert!(err.user_message().contains("0x800B0109"));
    }

    #[test]
    fn rejects_valid_signature_from_unexpected_publisher_and_deletes_file() {
        let file = temp_installer_file("wrong-publisher");
        let backend = MockBackend {
            outcome: TrustOutcome::Valid {
                subject_dn: "CN=Unrelated Vendor, O=Unrelated Vendor LLC, C=US".into(),
            },
            running_exe_dn: None,
        };

        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &backend).unwrap_err();
        assert!(matches!(err, VerifyError::WrongPublisher { .. }));
        assert!(!file.exists(), "wrong-publisher installer must be deleted");
    }

    #[test]
    fn rejects_when_installer_publisher_differs_from_signed_running_exe() {
        let file = temp_installer_file("running-mismatch");
        let backend = MockBackend {
            outcome: TrustOutcome::Valid {
                subject_dn: "CN=BetterDrive, O=Impostor Org, C=US".into(),
            },
            running_exe_dn: Some("CN=BetterDrive, O=BetterDrive, C=FR".into()),
        };

        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &backend).unwrap_err();
        assert!(matches!(err, VerifyError::RunningExecutableMismatch { .. }));
        assert!(!file.exists(), "mismatched installer must be deleted");
    }

    #[test]
    fn rejects_missing_subject_dn_and_deletes_file() {
        let file = temp_installer_file("missing-subject");
        let backend = MockBackend {
            outcome: TrustOutcome::MissingSubject,
            running_exe_dn: None,
        };

        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &backend).unwrap_err();
        assert_eq!(err, VerifyError::MissingSubject);
        assert!(!file.exists(), "installer with unreadable signer must be deleted");
        assert!(!err.user_message().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn win_verify_trust_rejects_unsigned_temp_file() {
        let file = temp_installer_file("win-real-unsigned");
        let err = verify_installer_with_backend(&file, "CN=BetterDrive", &win_impl::WinTrustBackend)
            .unwrap_err();
        assert_eq!(err, VerifyError::Unsigned);
        assert!(!file.exists(), "unsigned file must be removed after WinVerifyTrust rejection");
    }
}
