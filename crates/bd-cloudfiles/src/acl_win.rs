//! Windows NTFS file attribute (`FILE_ATTRIBUTE_READONLY`) and managed
//! directory DACL helpers for enforcing SharePoint read-only permissions locally.
//!
//! Design principles:
//! - On **files**: sets or clears `FILE_ATTRIBUTE_READONLY` so Office, Notepad,
//!   VS Code, and Explorer open read-only SharePoint files in Read-Only mode.
//! - On **folders**: Windows ignores `FILE_ATTRIBUTE_READONLY` on directories for
//!   write protection, so we apply an explicit, **non-inheriting** (`NO_INHERITANCE`)
//!   `DENY_ACCESS` ACE for the current user blocking ONLY
//!   `FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_DELETE_CHILD`.
//!   - Because it is non-inheriting, writable subfolders inside a read-only parent
//!     (SharePoint broken inheritance) remain 100% writable.
//!   - `READ_CONTROL`, `WRITE_DAC`, `FILE_LIST_DIRECTORY`, `FILE_TRAVERSE`, and
//!     attribute reads/writes stay allowed so Explorer lists cleanly, Cloud Files
//!     hydrates/dehydrates cleanly, and BetterDrive can always lift the ACE.
//! - Removal is surgical (`DeleteAce` matching our exact ACE type, flags, mask,
//!   and current-user SID) so pre-existing Allow or inherited ACEs are never touched.
//! - [`clear_all_readonly_state`] strips every managed Deny ACE and file read-only
//!   flag when unregistering a sync root so unlinking never strands locked files.

use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_SUCCESS, HANDLE, HLOCAL};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, DENY_ACCESS, EXPLICIT_ACCESS_W,
    NO_MULTIPLE_TRUSTEE, SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    AclSizeInformation, DeleteAce, EqualSid, GetAce, GetAclInformation, GetLengthSid, GetTokenInformation, TokenUser,
    ACCESS_DENIED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, NO_INHERITANCE,
    PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileAttributesW, SetFileAttributesW, FILE_ADD_FILE, FILE_ADD_SUBDIRECTORY, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD, INVALID_FILE_ATTRIBUTES,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// `ACCESS_DENIED_ACE_TYPE` constant from WinNT (`winnt.h`).
const ACCESS_DENIED_ACE_TYPE: u8 = 1;

/// Exact directory write bits denied for the current user on read-only SharePoint folders.
const DIR_READONLY_DENY_MASK: u32 = FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY | FILE_DELETE_CHILD;

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

/// Returns a 4-byte-aligned raw SID buffer for the current Windows user, cached once per process.
fn current_user_sid() -> Option<&'static [u32]> {
    static SID: OnceLock<Option<Vec<u32>>> = OnceLock::new();
    SID.get_or_init(|| {
        // SAFETY: `OpenProcessToken` returns an owned token handle closed before every return;
        // `buf` is pointer-aligned and sized to `needed` bytes for `GetTokenInformation(TokenUser)`;
        // `aligned` is 4-byte aligned and sized to `GetLengthSid(user.User.Sid)` bytes.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let needed_usize = needed as usize;
            if needed_usize < std::mem::size_of::<TOKEN_USER>() {
                CloseHandle(token);
                return None;
            }
            // Pointer-aligned buffer so `TOKEN_USER` is properly aligned on both x64 and ARM64.
            let mut buf = vec![0usize; needed_usize.div_ceil(std::mem::size_of::<usize>())];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), needed, &mut needed);
            CloseHandle(token);
            if ok == 0 {
                return None;
            }
            let user = std::ptr::read_unaligned(buf.as_ptr().cast::<TOKEN_USER>());
            if user.User.Sid.is_null() {
                return None;
            }
            let len = GetLengthSid(user.User.Sid) as usize;
            if len == 0 {
                return None;
            }
            // Win32 `SID` contains `u32 SubAuthority[]` and requires 4-byte (`DWORD`) alignment.
            let mut aligned = vec![0u32; len.div_ceil(4)];
            std::ptr::copy_nonoverlapping(user.User.Sid.cast::<u8>(), aligned.as_mut_ptr().cast::<u8>(), len);
            Some(aligned)
        }
    })
    .as_deref()
}

/// Sets or clears `FILE_ATTRIBUTE_READONLY` on a regular file (no-op for directories).
pub(crate) fn set_file_readonly(path: &Path, read_only: bool) -> bool {
    let wide = wide_path(path);
    // SAFETY: NUL-terminated UTF-16 path.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_DIRECTORY != 0) {
        return false;
    }
    let currently_ro = attrs & FILE_ATTRIBUTE_READONLY != 0;
    if currently_ro == read_only {
        return true;
    }
    let next = if read_only {
        attrs | FILE_ATTRIBUTE_READONLY
    } else {
        attrs & !FILE_ATTRIBUTE_READONLY
    };
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path living through the call.
    unsafe { SetFileAttributesW(wide.as_ptr(), next) != 0 }
}

/// Returns `true` if `path` is a regular file carrying `FILE_ATTRIBUTE_READONLY`.
pub(crate) fn is_file_readonly(path: &Path) -> bool {
    let wide = wide_path(path);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 path living through the call.
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES
        && (attrs & FILE_ATTRIBUTE_DIRECTORY == 0)
        && (attrs & FILE_ATTRIBUTE_READONLY != 0)
}

/// RAII guard that temporarily clears `FILE_ATTRIBUTE_READONLY` on a file while
/// BetterDrive updates, dehydrates, renames, or removes it, restoring the flag on Drop
/// unless [`disarm`](Self::disarm) is called.
pub(crate) struct WritableFileGuard {
    path: Option<std::path::PathBuf>,
}

impl WritableFileGuard {
    pub(crate) fn acquire(path: &Path) -> Self {
        if is_file_readonly(path) && set_file_readonly(path, false) {
            Self {
                path: Some(path.to_owned()),
            }
        } else {
            Self { path: None }
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for WritableFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.path.take() {
            let _ = set_file_readonly(&p, true);
        }
    }
}

/// Returns the indices of BetterDrive's exact managed Deny ACEs in `dacl`.
///
/// # Safety
/// `dacl`, if non-null, must point to a valid Win32 `ACL` structure that remains
/// live for the duration of the call, and `user_sid` must point to a valid Win32 `SID`.
unsafe fn find_managed_deny_aces(dacl: *const ACL, user_sid: PSID) -> Vec<u32> {
    if dacl.is_null() {
        return Vec::new();
    }
    let mut size_info = std::mem::zeroed::<ACL_SIZE_INFORMATION>();
    if GetAclInformation(
        dacl,
        (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
        std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
        AclSizeInformation,
    ) == 0
    {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for idx in 0..size_info.AceCount {
        let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        if GetAce(dacl, idx, &mut ace_ptr) == 0 || ace_ptr.is_null() {
            continue;
        }
        let header = std::ptr::read_unaligned(ace_ptr.cast::<ACE_HEADER>());
        if header.AceType != ACCESS_DENIED_ACE_TYPE
            || header.AceFlags != 0
            || usize::from(header.AceSize) < std::mem::size_of::<ACCESS_DENIED_ACE>()
        {
            continue;
        }
        let ace = &*(ace_ptr.cast::<ACCESS_DENIED_ACE>());
        if ace.Mask == DIR_READONLY_DENY_MASK {
            let ace_sid = (&ace.SidStart as *const u32) as PSID;
            if EqualSid(ace_sid, user_sid) != 0 {
                matches.push(idx);
            }
        }
    }
    matches
}

/// Read back the protected ACL on the same handle. An empty directory on
/// a volume that ignores protection must never receive profile data.
fn verify_staging_acl(handle: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Security::Authorization::GetSecurityInfo;
    use windows_sys::Win32::Security::{GetSecurityDescriptorControl, IsValidAcl, SE_DACL_PROTECTED};

    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut acl: *mut ACL = std::ptr::null_mut();
    let (mut control, mut revision) = (0, 0);
    // SAFETY: the directory handle stays open. GetSecurityInfo returns the
    // ACL inside the descriptor, which we release after its last use.
    let protected = unsafe {
        let err = GetSecurityInfo(
            handle.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut acl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if err != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(err as i32));
        }
        let ok = !sd.is_null()
            && !acl.is_null()
            && GetSecurityDescriptorControl(sd, &mut control, &mut revision) != 0
            && control & SE_DACL_PROTECTED != 0
            && IsValidAcl(acl) != 0
            && (*acl).AceCount == 2;
        LocalFree(sd as HLOCAL);
        ok
    };
    if !protected {
        return Err(std::io::Error::other("could not verify private staging permissions"));
    }
    Ok(())
}

/// Protect a newly created, empty staging directory before the app puts any
/// personal data into it. A custom mount's parent may be a shared volume root.
/// Only this user and LocalSystem need to access the new tree. Keep the handle
/// open without delete sharing until the staging directory is ready to publish.
pub fn protect_profile_staging_dir(path: &Path) -> std::io::Result<std::fs::File> {
    use std::io;
    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Security::Authorization::{SetSecurityInfo, SET_ACCESS};
    use windows_sys::Win32::Security::{
        CreateWellKnownSid, WinLocalSystemSid, PROTECTED_DACL_SECURITY_INFORMATION, SECURITY_MAX_SID_SIZE,
        SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ALL_ACCESS, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ,
        FILE_SHARE_WRITE, WRITE_DAC,
    };

    // SetSecurityInfo can enumerate the directory when applying inheritable
    // entries. FILE_GENERIC_READ includes FILE_LIST_DIRECTORY and READ_CONTROL
    // for the ACL check. Attribute access alone is insufficient.
    let handle = std::fs::OpenOptions::new()
        .access_mode(WRITE_DAC | FILE_GENERIC_READ)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = handle.metadata()?;
    if !meta.is_dir()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || std::fs::read_dir(path)?.next().is_some()
    {
        return Err(io::Error::other("expected an empty staging directory"));
    }
    let user = current_user_sid().ok_or_else(|| io::Error::other("cannot determine user SID"))?;
    let mut system = [0u32; SECURITY_MAX_SID_SIZE as usize / 4];
    let mut size = SECURITY_MAX_SID_SIZE;
    let null = std::ptr::null_mut();
    // SAFETY: both SID buffers are DWORD-aligned, large enough and live through
    // SetEntriesInAclW. The DACL belongs to LocalAlloc and is freed exactly once.
    unsafe {
        if CreateWellKnownSid(WinLocalSystemSid, null, system.as_mut_ptr().cast(), &mut size) == 0 {
            return Err(io::Error::last_os_error());
        }
        let entries = [user.as_ptr() as PSID, system.as_mut_ptr().cast()].map(|sid| EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            Trustee: TRUSTEE_W {
                pMultipleTrustee: std::ptr::null_mut(),
                MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: sid.cast(),
            },
        });
        let mut dacl = std::ptr::null_mut();
        let err = SetEntriesInAclW(entries.len() as u32, entries.as_ptr(), std::ptr::null(), &mut dacl);
        if err != ERROR_SUCCESS || dacl.is_null() {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
        let err = SetSecurityInfo(
            handle.as_raw_handle() as HANDLE,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null,
            null,
            dacl,
            std::ptr::null(),
        );
        LocalFree(dacl as HLOCAL);
        if err != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(err as i32));
        }
    }
    verify_staging_acl(&handle)?;
    if std::fs::read_dir(path)?.next().is_some() {
        return Err(io::Error::other("staging directory changed while applying permissions"));
    }
    Ok(handle)
}

#[test]
fn private_staging_supports_nested_copies_and_blocks_replacement_before_publication() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    let stage = dir.join(".betterdrive-import-test");
    let published = dir.join("Documents");
    std::fs::create_dir(&stage).unwrap();
    let guard = protect_profile_staging_dir(&stage).expect("protect staging directory");
    std::fs::create_dir(stage.join("photos")).unwrap();
    std::fs::write(stage.join("photos/test.jpg"), b"fixture").unwrap();
    assert!(std::fs::rename(&stage, &published).is_err());
    drop(guard);
    assert!(protect_profile_staging_dir(&stage).is_err());
    std::fs::rename(&stage, &published).unwrap();
    assert_eq!(std::fs::read(published.join("photos/test.jpg")).unwrap(), b"fixture");
}

/// Returns `true` if `dir` currently carries BetterDrive's managed read-only Deny ACE.
pub(crate) fn has_dir_readonly_acl(dir: &Path) -> bool {
    let Some(sid_bytes) = current_user_sid() else {
        return false;
    };
    let wide = wide_path(dir);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; `sd` is freed with `LocalFree` before return.
    unsafe {
        let err = GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if err != ERROR_SUCCESS {
            return false;
        }
        let found = !find_managed_deny_aces(dacl, sid_bytes.as_ptr() as PSID).is_empty();
        if !sd.is_null() {
            LocalFree(sd as HLOCAL);
        }
        found
    }
}

/// Applies or removes BetterDrive's explicit non-inheriting Deny-Create ACE on `dir`.
pub(crate) fn set_dir_readonly_acl(dir: &Path, read_only: bool) -> bool {
    let Some(sid_bytes) = current_user_sid() else {
        return false;
    };
    let mut wide = wide_path(dir);
    let mut old_dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; all Win32-allocated descriptors/ACLs are freed via `LocalFree`.
    unsafe {
        let err = GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut old_dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if err != ERROR_SUCCESS {
            return false;
        }
        let user_sid = sid_bytes.as_ptr() as PSID;
        let existing = find_managed_deny_aces(old_dacl, user_sid);

        let ok = if read_only {
            if !existing.is_empty() {
                true
            } else if old_dacl.is_null() {
                // Never construct a Deny-only DACL from a NULL (unrestricted) DACL,
                // which would implicitly deny all access including read and WRITE_DAC.
                false
            } else {
                let ea = EXPLICIT_ACCESS_W {
                    grfAccessPermissions: DIR_READONLY_DENY_MASK,
                    grfAccessMode: DENY_ACCESS,
                    grfInheritance: NO_INHERITANCE,
                    Trustee: TRUSTEE_W {
                        pMultipleTrustee: std::ptr::null_mut(),
                        MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
                        TrusteeForm: TRUSTEE_IS_SID,
                        TrusteeType: TRUSTEE_IS_USER,
                        ptstrName: user_sid.cast(),
                    },
                };
                let mut new_dacl: *mut ACL = std::ptr::null_mut();
                let set_err = SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl);
                if set_err == ERROR_SUCCESS && !new_dacl.is_null() {
                    let apply_err = SetNamedSecurityInfoW(
                        wide.as_mut_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        new_dacl,
                        std::ptr::null_mut(),
                    );
                    LocalFree(new_dacl as HLOCAL);
                    apply_err == ERROR_SUCCESS
                } else {
                    false
                }
            }
        } else if existing.is_empty() {
            true
        } else {
            // Surgically copy `old_dacl` and delete ONLY our exact managed Deny ACE(s)
            // in reverse index order, preserving all other Allow, Deny, and Inherited ACEs.
            let mut size_info = std::mem::zeroed::<ACL_SIZE_INFORMATION>();
            let got_size = !old_dacl.is_null()
                && GetAclInformation(
                    old_dacl,
                    (&mut size_info as *mut ACL_SIZE_INFORMATION).cast(),
                    std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                ) != 0;
            let in_use = size_info.AclBytesInUse as usize;
            let total_bytes = if got_size {
                usize::from((*old_dacl).AclSize).max(in_use)
            } else {
                0
            };
            let words = total_bytes.div_ceil(4);
            let alloc_bytes = words * 4;
            if got_size && in_use >= std::mem::size_of::<ACL>() && alloc_bytes <= usize::from(u16::MAX) {
                // DWORD-aligned buffer sized to cover the full `ACL.AclSize` (not just `AclBytesInUse`).
                let mut copy = vec![0u32; words];
                std::ptr::copy_nonoverlapping(old_dacl.cast::<u8>(), copy.as_mut_ptr().cast::<u8>(), in_use);
                let acl_ptr = copy.as_mut_ptr().cast::<ACL>();
                (*acl_ptr).AclSize = alloc_bytes as u16;
                let mut deleted_all = true;
                for &idx in existing.iter().rev() {
                    if DeleteAce(acl_ptr, idx) == 0 {
                        deleted_all = false;
                    }
                }
                if deleted_all {
                    let apply_err = SetNamedSecurityInfoW(
                        wide.as_mut_ptr(),
                        SE_FILE_OBJECT,
                        DACL_SECURITY_INFORMATION,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        acl_ptr,
                        std::ptr::null_mut(),
                    );
                    apply_err == ERROR_SUCCESS
                } else {
                    false
                }
            } else {
                false
            }
        };

        if !sd.is_null() {
            LocalFree(sd as HLOCAL);
        }
        ok
    }
}

/// RAII guard that temporarily lifts BetterDrive's managed read-only Deny ACE on
/// a directory while BetterDrive creates, renames, or removes placeholders inside it,
/// restoring the ACE on Drop unless [`disarm`](Self::disarm) is called.
pub(crate) struct WritableDirGuard {
    dir: Option<std::path::PathBuf>,
}

impl WritableDirGuard {
    pub(crate) fn acquire(dir: &Path) -> Self {
        if has_dir_readonly_acl(dir) && set_dir_readonly_acl(dir, false) {
            Self {
                dir: Some(dir.to_owned()),
            }
        } else {
            Self { dir: None }
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.dir = None;
    }
}

impl Drop for WritableDirGuard {
    fn drop(&mut self) {
        if let Some(d) = self.dir.take() {
            let _ = set_dir_readonly_acl(&d, true);
        }
    }
}

/// Removes all BetterDrive-managed read-only directory Deny ACEs and file
/// `FILE_ATTRIBUTE_READONLY` attributes under `root` (walking only already-populated
/// directories so cloud-only folders are never hydrated). Called when unregistering
/// a sync root so unlinking never leaves locked folders or files behind.
pub fn clear_all_readonly_state(root: &Path) {
    if !root.exists() {
        return;
    }
    let started = std::time::Instant::now();
    let mut dirs_visited = 0u64;
    let mut dirs_unlisted = 0u64;
    let mut acls_cleared = 0u64;
    let mut files_cleared = 0u64;

    let mut stack = vec![(root.to_owned(), true)];
    while let Some((dir, check_listed)) = stack.pop() {
        if check_listed && !crate::windows::is_dir_listed(&dir) {
            dirs_unlisted += 1;
            continue;
        }
        dirs_visited += 1;
        if set_dir_readonly_acl(&dir, false) {
            acls_cleared += 1;
        }
        let Ok(entries) = crate::windows::find_dir_entries_with_size(&dir) else {
            continue;
        };
        for (name, attrs, reparse_tag, _) in entries {
            let is_symlink = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
                && (reparse_tag == crate::windows::IO_REPARSE_TAG_SYMLINK
                    || reparse_tag == crate::windows::IO_REPARSE_TAG_MOUNT_POINT);
            if is_symlink {
                continue;
            }
            let p = dir.join(name);
            if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                match crate::windows::dir_is_populated_from_attr_tag(attrs, reparse_tag) {
                    Some(true) => stack.push((p, false)),
                    Some(false) => {
                        dirs_unlisted += 1;
                    }
                    None => stack.push((p, true)),
                }
            } else if attrs & FILE_ATTRIBUTE_READONLY != 0 && set_file_readonly(&p, false) {
                files_cleared += 1;
            }
        }
    }
    tracing::info!(
        target: "bd_cloudfiles::acl",
        op = "clear_all_readonly_state",
        dirs_visited,
        dirs_unlisted,
        acls_cleared,
        files_cleared,
        duration_ms = started.elapsed().as_millis() as u64,
        "cleared read-only state"
    );
}
