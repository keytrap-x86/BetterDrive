//! Discovery tool for Windows Microsoft Office desktop co-authoring integration.
//!
//! Read-only diagnostic tool. Run on a Windows machine with the official OneDrive
//! client installed (Personal and/or Business):
//!
//!   cargo run --manifest-path tools/probe-office-service-win/Cargo.toml -- [path-to-file ...]
//!
//! What it dumps:
//! 1. Full recursive contents of `HKCU\SOFTWARE\SyncEngines\Providers` (and HKLM if present),
//!    including `Handler`, `HashAlgorithm`, `MountPoint`, `UrlNamespace`, `WOPIServiceId`,
//!    `WOPIUserId`, `CID`, plus `CLSID\<Handler>` server registration details.
//! 2. Summary of `HKCU\SOFTWARE\Microsoft\OneDrive\Accounts` (non-secret metadata only).
//! 3. For each provided file path:
//!    - Local digests (SHA-512, SHA-256, QuickXorHash)
//!    - Matching `SyncEngines\Providers` mount point
//!    - Direct COM `IStorageProviderHandler::GetPropertyHandlerFromPath` +
//!      `IStorageProviderPropertyHandler::RetrieveProperties` dump (if a Handler CLSID is found)
//!    - Windows Shell `SHGetPropertyStoreFromParsingName` dump for `System.StorageProvider*` keys.

#[cfg(not(windows))]
fn main() {
    eprintln!("probe-office-service-win must be run on Windows.");
    eprintln!("On macOS, build and run tools/probe-office-service-macos instead.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    win_probe::run();
}

#[cfg(windows)]
mod win_probe {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use base64::Engine as _;
    use sha2::{Digest, Sha256, Sha512};
    use winreg::enums::{RegType, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::{RegKey, RegValue};

    // ----- Minimal Win32 / COM FFI definitions (zero external feature fragility) -----

    #[allow(clippy::upper_case_acronyms)]
    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    impl GUID {
        const fn from_u128(v: u128) -> Self {
            Self {
                data1: (v >> 96) as u32,
                data2: (v >> 80) as u16,
                data3: (v >> 64) as u16,
                data4: (v as u64).to_be_bytes(),
            }
        }

        fn format(&self) -> String {
            format!(
                "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
                self.data1,
                self.data2,
                self.data3,
                self.data4[0],
                self.data4[1],
                self.data4[2],
                self.data4[3],
                self.data4[4],
                self.data4[5],
                self.data4[6],
                self.data4[7],
            )
        }
    }

    #[allow(clippy::upper_case_acronyms)]
    #[repr(C)]
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct PROPERTYKEY {
        fmtid: GUID,
        pid: u32,
    }

    // IID_IStorageProviderHandler = {162C6FB5-44D3-435B-903D-E613FA093FB5}
    const IID_ISTORAGE_PROVIDER_HANDLER: GUID = GUID::from_u128(0x162C6FB5_44D3_435B_903D_E613FA093FB5);
    // IID_IPropertyStore = {886D8EEB-8CF2-4446-8D02-CDBA1DBDCF99}
    const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886D8EEB_8CF2_4446_8D02_CDBA1DBDCF99);

    const FMTID_STORAGE_PROVIDER_1: GUID = GUID::from_u128(0xB2F9B9D6_FEC4_4DD5_94D7_8957488C807B);
    const FMTID_STORAGE_PROVIDER_2: GUID = GUID::from_u128(0xFCEFF153_E839_4CF3_A9E7_EA22832094B8);

    const KNOWN_PKEYS: &[(&str, PROPERTYKEY)] = &[
        (
            "PKEY_StorageProviderId",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 2,
            },
        ),
        (
            "PKEY_StorageProviderFileIdentifier",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 3,
            },
        ),
        (
            "PKEY_StorageProviderFileVersion",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 4,
            },
        ),
        (
            "PKEY_StorageProviderFileChecksum",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 5,
            },
        ),
        (
            "PKEY_StorageProviderFileVersionWaterline",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 7,
            },
        ),
        (
            "PKEY_StorageProviderFileFlags",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 8,
            },
        ),
        (
            "PKEY_StorageProviderCallerVersionInformation",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_1,
                pid: 9,
            },
        ),
        (
            "PKEY_StorageProviderFileRemoteUri",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_2,
                pid: 112,
            },
        ),
        (
            "PKEY_StorageProviderCustomStates",
            PROPERTYKEY {
                fmtid: FMTID_STORAGE_PROVIDER_2,
                pid: 115,
            },
        ),
    ];

    fn pkey_name(key: &PROPERTYKEY) -> String {
        for (name, known) in KNOWN_PKEYS {
            if known == key {
                return format!("{name} ({}, {})", key.fmtid.format(), key.pid);
            }
        }
        format!("{}, {}", key.fmtid.format(), key.pid)
    }

    // PROPVARIANT is 24 bytes on 64-bit Windows (16 bytes on 32-bit); 32-byte zeroed buffer covers both.
    #[allow(clippy::upper_case_acronyms)]
    #[repr(C)]
    struct PROPVARIANT {
        vt: u16,
        reserved1: u16,
        reserved2: u16,
        reserved3: u16,
        data1: usize,
        data2: usize,
    }

    impl PROPVARIANT {
        fn empty() -> Self {
            Self {
                vt: 0,
                reserved1: 0,
                reserved2: 0,
                reserved3: 0,
                data1: 0,
                data2: 0,
            }
        }
    }

    #[repr(C)]
    struct IUnknownVtbl {
        query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    #[repr(C)]
    struct IStorageProviderHandlerVtbl {
        base: IUnknownVtbl,
        get_property_handler_from_path: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
        get_property_handler_from_uri: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
        get_property_handler_from_file_id: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IStorageProviderPropertyHandlerVtbl {
        base: IUnknownVtbl,
        retrieve_properties: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, u32, *mut *mut c_void) -> i32,
        save_properties: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
    }

    #[repr(C)]
    struct IPropertyStoreVtbl {
        base: IUnknownVtbl,
        get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
        get_at: unsafe extern "system" fn(*mut c_void, u32, *mut PROPERTYKEY) -> i32,
        get_value: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> i32,
        set_value: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *const PROPVARIANT) -> i32,
        commit: unsafe extern "system" fn(*mut c_void) -> i32,
    }

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const GUID,
            outer: *mut c_void,
            clsctx: u32,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> i32;
        fn CLSIDFromString(lpsz: *const u16, pclsid: *mut GUID) -> i32;
        fn PropVariantClear(pvar: *mut PROPVARIANT) -> i32;
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHGetPropertyStoreFromParsingName(
            path: *const u16,
            pbc: *mut c_void,
            flags: u32,
            riid: *const GUID,
            ppv: *mut *mut c_void,
        ) -> i32;
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const CLSCTX_ALL: u32 = 0x17;
    const GPS_DEFAULT: u32 = 0x0;

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    struct ProviderEntry {
        provider_name: String,
        subkey_name: String,
        handler_clsid: Option<String>,
        hash_algorithm: Option<String>,
        mount_point: String,
    }

    fn format_reg_value(val: &RegValue) -> String {
        match &val.vtype {
            RegType::REG_SZ | RegType::REG_EXPAND_SZ => {
                let u16s: Vec<u16> = val
                    .bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| u16::from_le_bytes(*c))
                    .collect();
                let s = String::from_utf16_lossy(&u16s);
                format!("REG_SZ \"{}\"", s.trim_end_matches('\0'))
            }
            RegType::REG_DWORD if val.bytes.len() >= 4 => {
                let n = u32::from_le_bytes([val.bytes[0], val.bytes[1], val.bytes[2], val.bytes[3]]);
                format!("REG_DWORD {n} (0x{n:08x})")
            }
            RegType::REG_QWORD if val.bytes.len() >= 8 => {
                let n = u64::from_le_bytes(val.bytes[..8].try_into().unwrap());
                format!("REG_QWORD {n} (0x{n:016x})")
            }
            RegType::REG_BINARY => {
                format!("REG_BINARY (len={}) {}", val.bytes.len(), hex(&val.bytes))
            }
            other => format!("{other:?} (len={}) {}", val.bytes.len(), hex(&val.bytes)),
        }
    }

    fn dump_reg_tree(key: &RegKey, prefix: &str, indent: usize) {
        let pad = " ".repeat(indent);
        println!("{pad}[{prefix}]");
        for item in key.enum_values().flatten() {
            let (name, val) = item;
            let shown_name = if name.is_empty() { "(Default)" } else { &name };
            println!("{pad}  {shown_name} = {}", format_reg_value(&val));
        }
        for sub_name in key.enum_keys().flatten() {
            if let Ok(sub) = key.open_subkey_with_flags(&sub_name, KEY_READ) {
                dump_reg_tree(&sub, &format!("{prefix}\\{sub_name}"), indent + 2);
            }
        }
    }

    fn dump_clsid_info(clsid: &str) {
        println!("  CLSID registration for {clsid}:");
        for (hive_name, root) in [
            (
                "HKCU\\Software\\Classes\\CLSID",
                RegKey::predef(HKEY_CURRENT_USER)
                    .open_subkey_with_flags(format!("Software\\Classes\\CLSID\\{clsid}"), KEY_READ),
            ),
            (
                "HKCR\\CLSID",
                RegKey::predef(HKEY_CLASSES_ROOT).open_subkey_with_flags(format!("CLSID\\{clsid}"), KEY_READ),
            ),
        ] {
            if let Ok(key) = root {
                dump_reg_tree(&key, &format!("{hive_name}\\{clsid}"), 4);
            }
        }
    }

    fn collect_providers() -> Vec<ProviderEntry> {
        let mut out = Vec::new();
        let Ok(providers_key) =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(r"SOFTWARE\SyncEngines\Providers", KEY_READ)
        else {
            return out;
        };
        for prov_name in providers_key.enum_keys().flatten() {
            let Ok(prov_key) = providers_key.open_subkey_with_flags(&prov_name, KEY_READ) else {
                continue;
            };
            let handler: Option<String> = prov_key.get_value("Handler").ok();
            let hash_alg: Option<String> = prov_key.get_value("HashAlgorithm").ok();
            if let Some(ref clsid) = handler {
                dump_clsid_info(clsid);
            }
            for sub_name in prov_key.enum_keys().flatten() {
                let Ok(sub_key) = prov_key.open_subkey_with_flags(&sub_name, KEY_READ) else {
                    continue;
                };
                if let Ok(mp) = sub_key.get_value::<String, _>("MountPoint") {
                    out.push(ProviderEntry {
                        provider_name: prov_name.clone(),
                        subkey_name: sub_name,
                        handler_clsid: handler.clone(),
                        hash_algorithm: hash_alg.clone(),
                        mount_point: mp,
                    });
                }
            }
        }
        out
    }

    struct LocalHashes {
        sha512: Vec<u8>,
        sha256: Vec<u8>,
        quick_xor: Vec<u8>,
    }

    fn compute_local_hashes(path: &Path) -> Option<LocalHashes> {
        let data = std::fs::read(path).ok()?;
        let sha512 = Sha512::digest(&data).to_vec();
        let sha256 = Sha256::digest(&data).to_vec();
        let mut qx = bd_hash::QuickXor::new();
        qx.update(&data);
        let quick_xor = qx.finalize().to_vec();
        Some(LocalHashes {
            sha512,
            sha256,
            quick_xor,
        })
    }

    unsafe fn format_propvariant(pv: &PROPVARIANT, local: Option<&LocalHashes>) -> String {
        const VT_EMPTY: u16 = 0;
        const VT_I4: u16 = 3;
        const VT_BSTR: u16 = 8;
        const VT_BOOL: u16 = 11;
        const VT_UI4: u16 = 19;
        const VT_LPWSTR: u16 = 31;
        const VT_VECTOR_UI1: u16 = 0x1000 | 17; // VT_VECTOR | VT_UI1
        const VT_BLOB: u16 = 65;

        match pv.vt {
            VT_EMPTY => "VT_EMPTY".into(),
            VT_I4 => format!("VT_I4 {}", pv.data1 as i32),
            VT_UI4 => format!("VT_UI4 {} (0x{:08x})", pv.data1 as u32, pv.data1 as u32),
            VT_BOOL => format!("VT_BOOL {}", (pv.data1 as i16) != 0),
            VT_LPWSTR | VT_BSTR => {
                let ptr = pv.data1 as *const u16;
                if ptr.is_null() {
                    format!("vt={} (null)", pv.vt)
                } else {
                    let mut len = 0usize;
                    while *ptr.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(ptr, len);
                    let text = String::from_utf16_lossy(slice);
                    format!("vt={} \"{}\"", pv.vt, text)
                }
            }
            VT_VECTOR_UI1 | VT_BLOB => {
                // Both CAUB (VT_VECTOR|VT_UI1) and BLOB share layout: { ULONG cElems/cbSize; BYTE* pElems/pBlobData; }
                let count = (pv.data1 as u32) as usize;
                let ptr = pv.data2 as *const u8;
                if ptr.is_null() || count == 0 {
                    return format!("vt=0x{:x} (empty)", pv.vt);
                }
                let bytes = std::slice::from_raw_parts(ptr, count);
                let mut note = String::new();
                if let Some(lh) = local {
                    if bytes == lh.sha512.as_slice() {
                        note = " [MATCHES local SHA512 raw]".into();
                    } else if bytes == lh.sha256.as_slice() {
                        note = " [MATCHES local SHA256 raw]".into();
                    } else if bytes == lh.quick_xor.as_slice() {
                        note = " [MATCHES local QuickXorHash raw]".into();
                    }
                }
                format!(
                    "vt=0x{:x} (len={}) hex={} b64={}{note}",
                    pv.vt,
                    count,
                    hex(bytes),
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                )
            }
            other => format!("vt=0x{other:x} (raw data1=0x{:x}, data2=0x{:x})", pv.data1, pv.data2),
        }
    }

    unsafe fn dump_property_store(store: *mut c_void, local: Option<&LocalHashes>) {
        let vtbl = &*(*(store as *const *const IPropertyStoreVtbl));
        let mut count = 0u32;
        let hr = (vtbl.get_count)(store, &mut count);
        if hr < 0 {
            println!("  IPropertyStore::GetCount failed: 0x{:08X}", hr as u32);
            return;
        }
        println!("  IPropertyStore has {count} properties:");
        for i in 0..count {
            let mut key = PROPERTYKEY {
                fmtid: GUID::from_u128(0),
                pid: 0,
            };
            if (vtbl.get_at)(store, i, &mut key) < 0 {
                continue;
            }
            let mut pv = PROPVARIANT::empty();
            let hr_val = (vtbl.get_value)(store, &key, &mut pv);
            if hr_val >= 0 {
                println!("    {} => {}", pkey_name(&key), format_propvariant(&pv, local));
                PropVariantClear(&mut pv);
            } else {
                println!("    {} => GetValue failed (0x{:08X})", pkey_name(&key), hr_val as u32);
            }
        }
    }

    unsafe fn probe_com_handler(clsid_str: &str, file_path: &str, local: Option<&LocalHashes>) {
        println!("\n--- COM IStorageProviderHandler ({clsid_str}) ---");
        let w_clsid = wide(clsid_str);
        let mut clsid = GUID::from_u128(0);
        let hr = CLSIDFromString(w_clsid.as_ptr(), &mut clsid);
        if hr < 0 {
            println!("  CLSIDFromString failed: 0x{:08X}", hr as u32);
            return;
        }
        let mut handler: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &clsid,
            std::ptr::null_mut(),
            CLSCTX_ALL,
            &IID_ISTORAGE_PROVIDER_HANDLER,
            &mut handler,
        );
        if hr < 0 || handler.is_null() {
            println!(
                "  CoCreateInstance(IStorageProviderHandler) failed: 0x{:08X}",
                hr as u32
            );
            return;
        }
        let h_vtbl = &*(*(handler as *const *const IStorageProviderHandlerVtbl));
        let w_path = wide(file_path);
        let mut prop_handler: *mut c_void = std::ptr::null_mut();
        let hr = (h_vtbl.get_property_handler_from_path)(handler, w_path.as_ptr(), &mut prop_handler);
        if hr < 0 || prop_handler.is_null() {
            println!("  GetPropertyHandlerFromPath failed: 0x{:08X}", hr as u32);
            (h_vtbl.base.release)(handler);
            return;
        }
        let ph_vtbl = &*(*(prop_handler as *const *const IStorageProviderPropertyHandlerVtbl));
        let keys: Vec<PROPERTYKEY> = KNOWN_PKEYS.iter().map(|(_, k)| *k).collect();
        let mut prop_store: *mut c_void = std::ptr::null_mut();
        let hr = (ph_vtbl.retrieve_properties)(prop_handler, keys.as_ptr(), keys.len() as u32, &mut prop_store);
        if hr < 0 || prop_store.is_null() {
            println!("  RetrieveProperties failed: 0x{:08X}", hr as u32);
        } else {
            dump_property_store(prop_store, local);
            let ps_vtbl = &*(*(prop_store as *const *const IPropertyStoreVtbl));
            (ps_vtbl.base.release)(prop_store);
        }
        (ph_vtbl.base.release)(prop_handler);
        (h_vtbl.base.release)(handler);
    }

    unsafe fn probe_shell_properties(file_path: &str, local: Option<&LocalHashes>) {
        println!("\n--- Shell SHGetPropertyStoreFromParsingName (StorageProvider keys) ---");
        let w_path = wide(file_path);
        let mut store: *mut c_void = std::ptr::null_mut();
        let hr = SHGetPropertyStoreFromParsingName(
            w_path.as_ptr(),
            std::ptr::null_mut(),
            GPS_DEFAULT,
            &IID_IPROPERTY_STORE,
            &mut store,
        );
        if hr < 0 || store.is_null() {
            println!("  SHGetPropertyStoreFromParsingName failed: 0x{:08X}", hr as u32);
            return;
        }
        let vtbl = &*(*(store as *const *const IPropertyStoreVtbl));
        for (name, pkey) in KNOWN_PKEYS {
            let mut pv = PROPVARIANT::empty();
            let hr_val = (vtbl.get_value)(store, pkey, &mut pv);
            if hr_val >= 0 && pv.vt != 0 {
                println!("  {name} => {}", format_propvariant(&pv, local));
                PropVariantClear(&mut pv);
            }
        }
        (vtbl.base.release)(store);
    }

    pub fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();

        println!("================================================================================");
        println!("1. Registry: HKCU\\SOFTWARE\\SyncEngines\\Providers");
        println!("================================================================================");
        if let Ok(key) =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(r"SOFTWARE\SyncEngines\Providers", KEY_READ)
        {
            dump_reg_tree(&key, r"HKCU\SOFTWARE\SyncEngines\Providers", 0);
        } else {
            println!("(not found)");
        }

        if let Ok(key) =
            RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(r"SOFTWARE\SyncEngines\Providers", KEY_READ)
        {
            println!("\n[HKLM\\SOFTWARE\\SyncEngines\\Providers]");
            dump_reg_tree(&key, r"HKLM\SOFTWARE\SyncEngines\Providers", 0);
        }

        println!("\n================================================================================");
        println!("2. Registry: HKCU\\SOFTWARE\\Microsoft\\OneDrive\\Accounts (metadata)");
        println!("================================================================================");
        if let Ok(accounts) =
            RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(r"SOFTWARE\Microsoft\OneDrive\Accounts", KEY_READ)
        {
            for acc in accounts.enum_keys().flatten() {
                if let Ok(sub) = accounts.open_subkey_with_flags(&acc, KEY_READ) {
                    println!("  [{acc}]");
                    for field in [
                        "Business",
                        "UserFolder",
                        "Cid",
                        "UserEmail",
                        "ServiceEndpointUri",
                        "TenantId",
                        "DisplayName",
                        "TeamSiteSPOResourceId",
                    ] {
                        if let Ok(val) = sub.get_raw_value(field) {
                            println!("    {field} = {}", format_reg_value(&val));
                        }
                    }
                }
            }
        } else {
            println!("(not found)");
        }

        let providers = collect_providers();

        if args.is_empty() {
            println!("\nTip: pass one or more synced Office file paths to also probe COM & Shell properties:");
            println!("  probe-office-service-win.exe \"C:\\Users\\...\\OneDrive\\Test.docx\"");
            return;
        }

        unsafe {
            let _ = CoInitializeEx(std::ptr::null_mut(), COINIT_APARTMENTTHREADED);
        }

        for path_str in &args {
            println!("\n================================================================================");
            println!("3. File Probe: {path_str}");
            println!("================================================================================");
            let path = Path::new(path_str);
            let local = compute_local_hashes(path);
            if let Some(ref lh) = local {
                println!("  Local SHA512       ({} B): {}", lh.sha512.len(), hex(&lh.sha512));
                println!("  Local SHA256       ({} B): {}", lh.sha256.len(), hex(&lh.sha256));
                println!(
                    "  Local QuickXorHash ({} B): {} (b64={})",
                    lh.quick_xor.len(),
                    hex(&lh.quick_xor),
                    base64::engine::general_purpose::STANDARD.encode(&lh.quick_xor),
                );
            } else {
                println!("  (could not read local bytes)");
            }

            let lower_path = path_str.to_ascii_lowercase();
            let mut matched_clsid: Option<String> = None;
            for p in &providers {
                if !p.mount_point.is_empty() && lower_path.starts_with(&p.mount_point.to_ascii_lowercase()) {
                    println!(
                        "  Matched SyncEngine: {}\\{} (MountPoint={}, Handler={:?}, HashAlgorithm={:?})",
                        p.provider_name, p.subkey_name, p.mount_point, p.handler_clsid, p.hash_algorithm
                    );
                    if matched_clsid.is_none() {
                        matched_clsid = p.handler_clsid.clone();
                    }
                }
            }

            unsafe {
                if let Some(ref clsid) = matched_clsid {
                    probe_com_handler(clsid, path_str, local.as_ref());
                } else {
                    println!("  No Handler CLSID found for this file's MountPoint.");
                }
                probe_shell_properties(path_str, local.as_ref());
            }
        }

        unsafe {
            CoUninitialize();
        }
    }
}
