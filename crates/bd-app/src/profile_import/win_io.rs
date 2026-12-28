//! Windows file semantics used by the local Known Folder importer.
use std::ffi::c_void;
use std::fs::{Metadata, OpenOptions};
use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::{Component, Path, Prefix};
use std::sync::atomic::{AtomicBool, Ordering};

use rust_i18n::t;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Storage::FileSystem::{
    CopyFileExW, FileAttributeTagInfo, GetDriveTypeW, GetFileInformationByHandleEx, MoveFileExW, SetFileAttributesW,
    COPY_FILE_COPY_SYMLINK, COPY_FILE_FAIL_IF_EXISTS, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_HIDDEN,
    FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
    FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, MOVEFILE_WRITE_THROUGH,
    PROGRESS_CANCEL, PROGRESS_CONTINUE,
};
use windows_sys::Win32::System::SystemServices::{
    IO_REPARSE_TAG_CLOUD, IO_REPARSE_TAG_CLOUD_MASK, IO_REPARSE_TAG_MOUNT_POINT,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

use super::{
    io_error,
    tree::{unsafe_entry, Location},
};
use crate::host::TaskProgress;

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

fn extended(path: &Path) -> Vec<u16> {
    if let Some(Component::Prefix(p)) = path.components().next() {
        if matches!(p.kind(), Prefix::Disk(_)) {
            return r"\\?\".encode_utf16().chain(wide(path)).collect();
        }
    }
    wide(path)
}

pub(super) fn fixed_disk(path: &Path) -> Result<(), String> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return Err(unsafe_entry(path));
    };
    let (Prefix::Disk(disk) | Prefix::VerbatimDisk(disk)) = prefix.kind() else {
        return Err(unsafe_entry(path));
    };
    let root = [disk as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root is a NUL-terminated drive root, live for this call.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return Err(t!("profile.fixed_disk").into_owned());
    }
    Ok(())
}

// The ancestors have already been checked without following links. Reject
// alternate DOS spellings (including short names) that could bypass the
// nesting checks against another folder or a provider root.
pub(super) fn verify_resolved(path: &Path) -> Result<(), String> {
    let resolved = path.canonicalize().map_err(|e| io_error(path, e))?;
    if !super::same(&resolved, path) {
        return Err(unsafe_entry(path));
    }
    Ok(())
}

pub(super) enum Readiness {
    Metadata,
    Contents,
}

fn reparse_tag(path: &Path) -> io::Result<u32> {
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: file stays open, and the output buffer matches the selected type and size.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileAttributeTagInfo,
            (&mut tag as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of_val(&tag) as u32,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(tag.ReparseTag)
    }
}

pub(super) fn check_entry(
    path: &Path,
    meta: &Metadata,
    location: Location,
    readiness: Readiness,
) -> Result<(), String> {
    let cloud = location == Location::BetterDrive;
    let attrs = meta.file_attributes();
    if attrs & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        return Err(t!("profile.encrypted", path = path.display().to_string()).into_owned());
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && (!cloud
            || reparse_tag(path).map_err(|e| io_error(path, e))? & !IO_REPARSE_TAG_CLOUD_MASK != IO_REPARSE_TAG_CLOUD)
    {
        return Err(unsafe_entry(path));
    }
    if matches!(readiness, Readiness::Contents)
        && (attrs & (FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN) != 0
            || (meta.is_file() && attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0)
            || (cloud && meta.is_dir() && bd_cloudfiles::takeover::is_dir_unpopulated_path(path))
            || (cloud && meta.is_file() && !bd_cloudfiles::takeover::is_fully_hydrated_on_disk(path)))
    {
        return Err(t!("profile.online_only", path = path.display().to_string()).into_owned());
    }
    Ok(())
}

/// Old Windows compatibility junctions under Documents lead to *other* Known
/// Folders. Following one would silently include a folder the user did not pick.
pub(super) fn is_compatibility_link(path: &Path, meta: &Metadata) -> bool {
    const FLAGS: u32 = FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM;
    meta.file_attributes() & FLAGS == FLAGS
        && path.file_name().and_then(|n| n.to_str()).is_some_and(|s| {
            ["My Music", "My Pictures", "My Videos"]
                .iter()
                .any(|name| s.eq_ignore_ascii_case(name))
        })
        && reparse_tag(path).is_ok_and(|tag| tag == IO_REPARSE_TAG_MOUNT_POINT)
}

pub(super) fn move_new(source: &Path, target: &Path) -> io::Result<()> {
    // SAFETY: both UTF-16 paths live through the synchronous call. No replace
    // or cross-volume fallback, even if a destination appeared since preview.
    if unsafe {
        MoveFileExW(
            extended(source).as_ptr(),
            extended(target).as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn copy_directory_attributes(source: &Path, target: &Path) -> Result<(), String> {
    let meta = source.symlink_metadata().map_err(|e| io_error(source, e))?;
    let attrs = meta.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_READONLY);
    // SAFETY: target is a new, private staging directory. Path is NUL terminated.
    if attrs != 0 && unsafe { SetFileAttributesW(extended(target).as_ptr(), attrs) } == 0 {
        return Err(io_error(target, io::Error::last_os_error()));
    }
    Ok(())
}

struct Copy<'a> {
    cancel: &'a AtomicBool,
    progress: &'a TaskProgress,
    bytes: u64,
    files: u64,
}

// SAFETY: this is only supplied to CopyFileExW by copy_new. Its final
// parameter must point at that call's Copy context for the duration of the call.
unsafe extern "system" fn on_copy(
    _: i64,
    transferred: i64,
    _: i64,
    _: i64,
    _: u32,
    _: u32,
    _: HANDLE,
    _: HANDLE,
    data: *const c_void,
) -> u32 {
    // SAFETY: the synchronous copy owns this immutable context until the last callback.
    let ctx = unsafe { &*data.cast::<Copy<'_>>() };
    if ctx.cancel.load(Ordering::Relaxed) {
        return PROGRESS_CANCEL;
    }
    ctx.progress
        .update(ctx.files, ctx.bytes.saturating_add(transferred.max(0) as u64), "");
    PROGRESS_CONTINUE
}

/// Preserve native file attributes and alternate data streams (including
/// Zone.Identifier). Never opt in to an unencrypted destination or overwrite.
pub(super) fn copy_new(
    source: &Path,
    target: &Path,
    cancel: &AtomicBool,
    progress: &TaskProgress,
    bytes: u64,
    files: u64,
) -> io::Result<()> {
    let context = Copy {
        cancel,
        progress,
        bytes,
        files,
    };
    // SAFETY: UTF-16 paths and callback context are valid until CopyFileExW returns.
    let ok = unsafe {
        CopyFileExW(
            extended(source).as_ptr(),
            extended(target).as_ptr(),
            Some(on_copy),
            (&context as *const Copy<'_>).cast(),
            std::ptr::null_mut(),
            COPY_FILE_FAIL_IF_EXISTS | COPY_FILE_COPY_SYMLINK,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// A file checked early in a large tree can still be edited while later files
/// are being verified. A single latched change is enough to invalidate the job.
pub(super) struct ChangeWatch(HANDLE);

impl ChangeWatch {
    pub(super) fn start(path: &Path) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::Storage::FileSystem::{
            FindFirstChangeNotificationW, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        };
        let flags = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_SIZE;
        // SAFETY: NUL-terminated drive-local directory, watched recursively. No
        // access-time notifications, as our own reads would trigger those.
        let handle = unsafe { FindFirstChangeNotificationW(extended(path).as_ptr(), 1, flags) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io_error(path, io::Error::last_os_error()));
        }
        Ok(Self(handle))
    }

    pub(super) fn unchanged(&self) -> Result<(), String> {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the handle is held by this guard. Only a non-signalled
        // notification permits publication, including after a wait failure.
        if unsafe { WaitForSingleObject(self.0, 0) } != WAIT_TIMEOUT {
            return Err(super::changed());
        }
        Ok(())
    }
}

impl Drop for ChangeWatch {
    fn drop(&mut self) {
        // SAFETY: FindFirstChangeNotificationW succeeded and this is its sole owner.
        unsafe { windows_sys::Win32::Storage::FileSystem::FindCloseChangeNotification(self.0) };
    }
}

/// Keep each directory in the traversal chain stable until recursion returns.
/// No delete sharing means it cannot be replaced with a junction mid-copy.
pub(super) fn hold_directory(path: &Path, location: Location) -> Result<std::fs::File, String> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, FILE_SHARE_READ, FILE_SHARE_WRITE};
    // Attribute-only opens do not participate in every sharing check. Ask
    // for directory read access, without enumerating or following the link.
    let handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| io_error(path, e))?;
    let meta = handle.metadata().map_err(|e| io_error(path, e))?;
    if !meta.is_dir() {
        return Err(unsafe_entry(path));
    }
    check_entry(path, &meta, location, Readiness::Metadata)?;
    Ok(handle)
}

/// A file name and a timestamp are insufficient to identify an original. Use
/// the volume and the full 128-bit file ID, and guard against reuse with the
/// original creation time. Failure to identify a file blocks the move.
pub(super) fn identity(file: &std::fs::File) -> io::Result<super::inventory::Identity> {
    use windows_sys::Win32::Storage::FileSystem::{FileIdInfo, FILE_ID_INFO};
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the live file handle and the exact FILE_ID_INFO buffer outlive the call.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if info.FileId.Identifier == [0; 16] {
        return Err(io::Error::other("missing file ID"));
    }
    Ok(super::inventory::Identity {
        volume: info.VolumeSerialNumber,
        object: info.FileId.Identifier,
        created: file.metadata()?.creation_time(),
    })
}

pub(super) fn modified(file: &std::fs::File) -> io::Result<u64> {
    Ok(file.metadata()?.last_write_time())
}

/// Request removal rights up front, but do not mark the file for deletion
/// until the two locked handles have passed every check. Never follow links.
pub(super) fn open_original(path: &Path) -> io::Result<std::fs::File> {
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_SHARE_READ};
    OpenOptions::new()
        .access_mode(FILE_GENERIC_READ | DELETE)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
}

/// Keep the synced placeholder stable without requesting its contents. Under
/// low disk space an implicit hydration would defeat the whole transfer.
pub(super) fn hold_placeholder(path: &Path) -> Result<std::fs::File, String> {
    use windows_sys::Win32::Storage::FileSystem::{FILE_READ_DATA, FILE_SHARE_READ};
    // Request read access for sharing enforcement on the reparse point,
    // but issue metadata queries only. Never read or hydrate its data.
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_READ_DATA)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| io_error(path, e))?;
    let meta = file.metadata().map_err(|e| io_error(path, e))?;
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Err(unsafe_entry(path));
    }
    check_entry(path, &meta, Location::BetterDrive, Readiness::Metadata)?;
    Ok(file)
}

fn zone(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(stream)?;
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(io::Error::other("unexpected Zone.Identifier size"));
    }
    Ok(bytes)
}

/// Named streams are not covered by the OneDrive checksum. Keep originals
/// with custom streams. Windows' download-zone metadata is allowed only if
/// the BetterDrive copy still carries the very same local metadata.
pub(super) fn streams_safe(source: &Path, target: &Path) -> bool {
    use windows_sys::Win32::Foundation::{ERROR_HANDLE_EOF, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard, WIN32_FIND_STREAM_DATA,
    };
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let ptr = (&mut data as *mut WIN32_FIND_STREAM_DATA).cast();
    let end = || io::Error::last_os_error().raw_os_error() == Some(ERROR_HANDLE_EOF as i32);
    // SAFETY: source is held against replacement and the buffer has the size
    // and alignment specified by FindStreamInfoStandard.
    let handle = unsafe { FindFirstStreamW(extended(source).as_ptr(), FindStreamInfoStandard, ptr, 0) };
    if handle == INVALID_HANDLE_VALUE {
        return end();
    }
    let safe = loop {
        let n = data
            .cStreamName
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(data.cStreamName.len());
        let name = String::from_utf16_lossy(&data.cStreamName[..n]);
        if !name.eq_ignore_ascii_case("::$DATA")
            && !(name.eq_ignore_ascii_case(":Zone.Identifier:$DATA")
                && matches!((zone(source), zone(target)), (Ok(a), Ok(b)) if a == b))
        {
            break false;
        }
        // SAFETY: reuse the same data buffer and the live enumeration handle.
        if unsafe { FindNextStreamW(handle, ptr) } == 0 {
            break end();
        }
    };
    // SAFETY: close the enumeration handle once, including on unsupported streams.
    unsafe { FindClose(handle) };
    safe
}

/// Delete only the object that was just checked. This also handles empty
/// directories; the OS refuses nonempty ones. No path-based or recursive
/// deletion fallback, even for access errors or sharing violations.
pub(super) fn dispose(file: std::fs::File) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfo, FileDispositionInfoEx, SetFileInformationByHandle, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX,
    };
    let handle = file.as_raw_handle() as HANDLE;
    let read_only = file.metadata()?.file_attributes() & FILE_ATTRIBUTE_READONLY != 0;
    // SAFETY: the class matches the respective structure, whose address is
    // valid for this synchronous call. The handle was opened with DELETE.
    let ok = unsafe {
        if read_only {
            let info = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            };
            SetFileInformationByHandle(
                handle,
                FileDispositionInfoEx,
                (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
                size_of_val(&info) as u32,
            )
        } else {
            let info = FILE_DISPOSITION_INFO { DeleteFile: true };
            SetFileInformationByHandle(
                handle,
                FileDispositionInfo,
                (&info as *const FILE_DISPOSITION_INFO).cast(),
                size_of_val(&info) as u32,
            )
        }
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    drop(file);
    Ok(())
}
