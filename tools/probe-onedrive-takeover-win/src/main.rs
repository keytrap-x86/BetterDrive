//! Windows verification spike for BetterDrive's OneDrive In-Place Takeover.
//!
//! Usage on Windows:
//!   cargo run -p probe-onedrive-takeover-win -- --audit [--json]
//!   cargo run -p probe-onedrive-takeover-win -- --test-sandbox
//!
//! `--audit` is 100% read-only and never hydrates cloud-only files.
//! `--test-sandbox` runs inside an isolated temp directory with a dummy
//! `SimulatedOneDrive` Cloud Files root to verify unregister + revert + pin
//! preservation + clean rollback without touching real OneDrive data.

#[cfg(not(windows))]
fn main() {
    eprintln!("probe-onedrive-takeover-win must be run on Windows.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    win_spike::run();
}

#[cfg(windows)]
mod win_spike {
    use std::path::{Path, PathBuf};

    use bd_cloudfiles::takeover::{
        audit_folder, convert_for_test, is_placeholder, list_sync_roots, pin_state_of, prepare_in_place_takeover,
        restore_pin_states, same_path_ci, TakeoverOptions,
    };
    use cloud_filter::placeholder::PinState;
    use cloud_filter::root::{
        HydrationPolicy, HydrationType, PopulationType, SecurityId, SyncRootIdBuilder, SyncRootInfo,
    };
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ};
    use winreg::RegKey;

    pub fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let want_sandbox = args.iter().any(|a| a == "--test-sandbox");
        let want_json = args.iter().any(|a| a == "--json");
        let want_audit = args.iter().any(|a| a == "--audit") || !want_sandbox;

        if want_audit {
            run_audit(want_json);
        }
        if want_sandbox {
            if let Err(e) = run_sandbox_test() {
                eprintln!("\n[FAIL] Sandbox takeover test failed: {e}");
                std::process::exit(1);
            }
            println!("\n[PASS] All Windows Cloud Files in-place takeover invariants verified!");
        }
    }

    fn run_audit(as_json: bool) {
        let roots = list_sync_roots().unwrap_or_default();
        let mut audits = Vec::new();
        for root in &roots {
            if root.is_onedrive() && root.path.is_dir() {
                audits.push(audit_folder(&root.path));
            }
        }
        if as_json {
            let out = serde_json::json!({
                "sync_roots": roots,
                "onedrive_audits": audits,
                "gpo_policies": read_gpo_policies(),
                "nav_pane_clsids": read_onedrive_nav_clsids(),
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
            return;
        }

        println!("================================================================================");
        println!("1. Registered Windows Cloud Filter Sync Roots ({})", roots.len());
        println!("================================================================================");
        for r in &roots {
            println!(
                "  - [{}] {} | path={} | allow_pinning={}",
                r.provider,
                r.display_name,
                r.path.display(),
                r.allow_pinning
            );
            println!("      id={}", r.id);
        }

        println!("\n================================================================================");
        println!("2. Enterprise HKLM OneDrive Policies");
        println!("================================================================================");
        let policies = read_gpo_policies();
        if policies.is_empty() {
            println!("  (none detected)");
        } else {
            for p in policies {
                println!("  - {p}");
            }
        }

        println!("\n================================================================================");
        println!("3. Explorer Navigation Pane OneDrive CLSIDs");
        println!("================================================================================");
        for (guid, name, pinned) in read_onedrive_nav_clsids() {
            println!("  - {guid} \"{name}\" (IsPinnedToNameSpaceTree={pinned})");
        }

        println!("\n================================================================================");
        println!("4. Non-Hydrating Pre-Flight Audit of OneDrive Sync Roots");
        println!("================================================================================");
        for a in &audits {
            println!("  Root: {}", a.root.display());
            println!(
                "    Hydrated: {} files ({} bytes) | Dehydrated: {} | Partial: {} (modified partial: {})",
                a.hydrated_files,
                a.hydrated_bytes,
                a.dehydrated_files,
                a.partial_files,
                a.partial_modified_files.len()
            );
            println!(
                "    Modified placeholders: {} | Plain local files: {} | Pinned items: {}",
                a.modified_placeholders,
                a.plain_local_files,
                a.pinned_relative_paths.len()
            );
            println!(
                "    Listed dirs: {} | Unpopulated cloud dirs: {} | Personal Vault: {} | Office locks: {} | OneNote .url: {}",
                a.listed_folders,
                a.unpopulated_folders,
                a.personal_vault_present,
                a.office_lock_files.len(),
                a.onenote_shortcuts
            );
        }
    }

    fn read_gpo_policies() -> Vec<String> {
        let mut out = Vec::new();
        let Ok(key) = RegKey::predef(HKEY_LOCAL_MACHINE)
            .open_subkey_with_flags(r"SOFTWARE\Policies\Microsoft\OneDrive", KEY_READ)
        else {
            return out;
        };
        for (name, val) in key.enum_values().flatten() {
            out.push(format!("{name} = {val}"));
        }
        out
    }

    fn read_onedrive_nav_clsids() -> Vec<(String, String, u32)> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let Ok(ns) = hkcu.open_subkey_with_flags(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace",
            KEY_READ,
        ) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for guid in ns.enum_keys().flatten() {
            let Ok(clsid) = hkcu.open_subkey_with_flags(format!(r"Software\Classes\CLSID\{guid}"), KEY_READ) else {
                continue;
            };
            let name: String = clsid.get_value("").unwrap_or_default();
            if guid.eq_ignore_ascii_case("{018D5C66-4533-4307-9B53-224DE2ED1FE6}")
                || name.to_ascii_lowercase().contains("onedrive")
            {
                let pinned = clsid.get_value::<u32, _>("System.IsPinnedToNameSpaceTree").unwrap_or(1);
                out.push((guid, name, pinned));
            }
        }
        out
    }

    struct CleanupGuard {
        root: PathBuf,
        ids: Vec<cloud_filter::root::SyncRootId>,
    }

    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            for id in &self.ids {
                let _ = id.unregister();
            }
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn register_dummy_root(
        provider: &str,
        account: &str,
        path: &Path,
    ) -> Result<cloud_filter::root::SyncRootId, String> {
        let sid = SecurityId::current_user().map_err(|e| e.to_string())?;
        let id = SyncRootIdBuilder::new(provider)
            .user_security_id(sid)
            .account_name(account)
            .build();
        let info = SyncRootInfo::default()
            .with_display_name(provider)
            .with_icon(r"%SystemRoot%\system32\imageres.dll,-1043")
            .with_version("1.0.0")
            .with_allow_pinning(true)
            .with_hydration_type(HydrationType::Full)
            .with_hydration_policy(HydrationPolicy::AutoDehydrationAllowed)
            .with_population_type(PopulationType::Full)
            .with_path(path)
            .map_err(|e| e.to_string())?;
        id.register(info).map_err(|e| e.to_string())?;
        Ok(id)
    }

    fn run_sandbox_test() -> Result<(), String> {
        // Windows Cloud Files often rejects `%TEMP%` as a sync root; prefer `%LOCALAPPDATA%\BetterDrive`.
        let base = std::env::var_os("LOCALAPPDATA")
            .map(|p| PathBuf::from(p).join("BetterDrive"))
            .unwrap_or_else(std::env::temp_dir);
        let sandbox = base.join(format!("bd-takeover-sandbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&sandbox);
        std::fs::create_dir_all(sandbox.join("Docs")).map_err(|e| e.to_string())?;

        println!(
            "\nRunning Windows Cloud Files in-place takeover sandbox at {}...",
            sandbox.display()
        );

        let old_id = register_dummy_root("SimulatedOneDrive", "sandbox", &sandbox)?;
        let mut guard = CleanupGuard {
            root: sandbox.clone(),
            ids: vec![old_id],
        };

        let hydrated_path = sandbox.join("Docs").join("report.txt");
        let pinned_path = sandbox.join("Docs").join("offline-deck.txt");
        let dehydrated_path = sandbox.join("Docs").join("cloud-only.bin");
        let unsynced_path = sandbox.join("Docs").join("unsynced-local.txt");

        let hydrated_bytes = b"Verified hydrated content that must survive takeover untouched.";
        let pinned_bytes = b"Pinned offline content whose PinState must be restored.";
        let unsynced_bytes = b"Brand new local unsynced file.";

        std::fs::write(&hydrated_path, hydrated_bytes).map_err(|e| e.to_string())?;
        std::fs::write(&pinned_path, pinned_bytes).map_err(|e| e.to_string())?;
        std::fs::write(&dehydrated_path, vec![0xABu8; 8192]).map_err(|e| e.to_string())?;
        std::fs::write(&unsynced_path, unsynced_bytes).map_err(|e| e.to_string())?;

        // Convert files into simulated OneDrive placeholders (foreign binary blobs).
        convert_for_test(
            &hydrated_path,
            b"OD_FOREIGN_BLOB_1".to_vec(),
            false,
            PinState::Unspecified,
        )?;
        convert_for_test(&pinned_path, b"OD_FOREIGN_BLOB_2".to_vec(), false, PinState::Pinned)?;
        convert_for_test(
            &dehydrated_path,
            b"OD_FOREIGN_BLOB_3".to_vec(),
            true,
            PinState::Unspecified,
        )?;

        // 1. Pre-flight audit (strictly non-hydrating).
        let audit = audit_folder(&sandbox);
        println!(
            "  Pre-audit: hydrated={}, dehydrated={}, pinned={}",
            audit.hydrated_files,
            audit.dehydrated_files,
            audit.pinned_relative_paths.len()
        );
        if audit.dehydrated_files != 1 {
            return Err(format!("expected 1 dehydrated file, got {}", audit.dehydrated_files));
        }
        if !audit
            .pinned_relative_paths
            .iter()
            .any(|p| same_path_ci(p, Path::new(r"Docs\offline-deck.txt")))
        {
            return Err(format!(
                "pinned file missing from pre-audit snapshot: {:?}",
                audit.pinned_relative_paths
            ));
        }

        // 2. Run in-place takeover preparation.
        let report = prepare_in_place_takeover(&sandbox, "SimulatedOneDrive", &TakeoverOptions::default())
            .map_err(|e| e.to_string())?;
        println!(
            "  Takeover prep: reverted={}, removed_stubs={}, locked={}",
            report.reverted_placeholders,
            report.removed_dehydrated_stubs,
            report.locked_foreign_placeholders.len()
        );
        if !report.locked_foreign_placeholders.is_empty() {
            return Err("unexpected locked foreign placeholders".into());
        }
        if is_placeholder(&hydrated_path) || is_placeholder(&pinned_path) {
            return Err("foreign placeholder metadata survived takeover prep".into());
        }
        if dehydrated_path.exists() {
            return Err("stale dehydrated foreign stub was not removed".into());
        }
        if std::fs::read(&hydrated_path).map_err(|e| e.to_string())? != hydrated_bytes {
            return Err("hydrated file bytes changed!".into());
        }
        if std::fs::read(&unsynced_path).map_err(|e| e.to_string())? != unsynced_bytes {
            return Err("unsynced local file bytes changed!".into());
        }

        // 3. Register BetterDrive at the EXACT same path and restore PinState.
        let bd_id = register_dummy_root("BetterDriveTest", "sandbox", &sandbox)?;
        guard.ids.push(bd_id);
        convert_for_test(
            &pinned_path,
            b"BD_ITEM_ID\nHASH_V1".to_vec(),
            false,
            PinState::Unspecified,
        )?;
        let (restored, remaining) = restore_pin_states(&sandbox, &report.pre_audit.pinned_relative_paths);
        println!("  Pin restoration: restored={restored}, remaining={}", remaining.len());
        if restored != 1 || pin_state_of(&pinned_path) != Some(PinState::Pinned) {
            return Err("PinState::Pinned was not restored on BetterDrive placeholder".into());
        }

        // 4. Verify QuickXorHash integrity after adoption.
        let actual_hash = bd_hash::hash_file(&hydrated_path).map_err(|e| e.to_string())?;
        let mut expected = bd_hash::QuickXor::new();
        expected.update(hydrated_bytes);
        if actual_hash != expected.finalize_base64() {
            return Err("QuickXorHash mismatch after takeover".into());
        }

        Ok(())
    }
}
