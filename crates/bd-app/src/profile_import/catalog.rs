//! Resolve an unused destination against the local tree and the unfiltered
//! OneDrive inventory, then reserve it on the server before publication.
use std::path::PathBuf;

use bd_ffi::known_folders::{Folder, Record};
use bd_ffi::prefs::Prefs;
use rust_i18n::t;
use serde_json::{json, Value};

use super::{changed, exists, overlaps, Environment};
use crate::state::{call, human_size, EngineClient};

/// Read the unfiltered top-level folder inventory as well as 'child'. The
/// provider hides selective-sync exclusions and its own Cloud Files callbacks
/// cannot be relied on to enumerate every placeholder from this process.
pub(super) struct Catalog<'a> {
    engine: &'a dyn EngineClient,
    pub(super) account: String,
    pub(super) root_id: String,
    folders: Vec<String>,
    pub(super) cloud_free: Option<u64>,
    pub(super) prefs: Prefs,
}

pub(super) enum CatalogRead {
    Refresh,
    Review(u64),
    Cached,
    BeforeSwitch,
}

fn account_and_prefs(
    engine: &dyn EngineClient,
    env: &Environment,
    mode: &CatalogRead,
) -> Result<(Value, Prefs), String> {
    let prefs: Prefs = serde_json::from_value(call(engine, "prefs", json!({}))?).map_err(|_| changed())?;
    if prefs.paused {
        return Err(t!("profile.paused").into_owned());
    }
    let saved =
        Prefs::load_checked(&env.data_dir).map_err(|e| t!("profile.prefs", error = e.to_string()).into_owned())?;
    if saved != prefs {
        return Err(changed());
    }
    let query = match mode {
        CatalogRead::Cached => json!({"cached":true}),
        CatalogRead::Refresh | CatalogRead::Review(_) | CatalogRead::BeforeSwitch => {
            json!({"expected_drive_id":env.drive_id})
        }
    };
    let account = call(engine, "account", query)?;
    if account["driveId"].as_str() != Some(&env.drive_id) {
        return Err(changed());
    }
    Ok((account, prefs))
}

fn capacity(account: &Value) -> (Option<u64>, bool) {
    if matches!(account["quotaState"].as_str(), Some("exceeded" | "full")) {
        return (Some(0), true);
    }
    // The provider can report a different allowance from total minus used.
    // Missing counters must never turn into an apparent zero-byte usage.
    let remaining = account["quotaRemaining"].as_u64().or_else(|| {
        let total = account["quotaTotal"].as_u64()?;
        Some(total.saturating_sub(account["quotaUsed"].as_u64()?))
    });
    (remaining, false)
}

fn check_quota(free: Option<u64>, upload: u64) -> Result<(), String> {
    if let Some(free) = free.filter(|free| upload > *free) {
        return Err(t!("profile.quota", need = human_size(upload), free = human_size(free)).into_owned());
    }
    Ok(())
}

/// A checked live account read, without a drive delta refresh or destination lookups.
pub(super) fn quota(engine: &dyn EngineClient, env: &Environment) -> Result<(Option<u64>, bool), String> {
    let (account, _) = account_and_prefs(engine, env, &CatalogRead::Refresh)?;
    Ok(capacity(&account))
}

impl<'a> Catalog<'a> {
    pub(super) fn load(engine: &'a dyn EngineClient, env: &Environment, mode: CatalogRead) -> Result<Self, String> {
        let (account, prefs) = account_and_prefs(engine, env, &mode)?;
        let (cloud_free, full) = capacity(&account);
        if full {
            return Err(t!("profile.quota_full").into_owned());
        }
        // Quota may have fallen since selection or review. Check it before
        // delta refresh and the first file open, then recheck the actual sum.
        if let CatalogRead::Review(upload) = mode {
            check_quota(cloud_free, upload)?;
        }
        if matches!(mode, CatalogRead::Refresh | CatalogRead::Review(_)) {
            call(engine, "refresh", json!({}))?;
        }
        let root = call(engine, "root", json!({}))?;
        if root["canAdd"] != true || root["locked"] != false {
            return Err(t!("profile.readonly").into_owned());
        }
        let root_id = root["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(changed)?
            .to_owned();
        let top = call(engine, "top_folders", json!({}))?;
        let folders = top
            .as_array()
            .ok_or_else(changed)?
            .iter()
            .map(|row| row["name"].as_str().map(str::to_lowercase).ok_or_else(changed))
            .collect::<Result<_, _>>()?;
        let account = [&account["email"], &account["name"]]
            .into_iter()
            .filter_map(|value| value.as_str())
            .find(|s| !s.trim().is_empty())
            .unwrap_or(&env.drive_id)
            .to_owned();
        Ok(Self {
            engine,
            account,
            root_id,
            folders,
            cloud_free,
            prefs,
        })
    }

    pub(super) fn check_quota(&self, upload: u64) -> Result<(), String> {
        check_quota(self.cloud_free, upload)
    }

    pub(super) fn destination(&self, env: &Environment, id: Folder) -> Result<PathBuf, String> {
        // Never merge personal files into a pre-existing, possibly shared folder.
        // A different name is presented for explicit approval before copying.
        for name in id.destinations() {
            if self.prefs.excludes_path(&name) {
                return Err(t!("profile.excluded", path = name).into_owned());
            }
            let target = env.root.join(&name);
            if target.to_string_lossy().encode_utf16().count() >= 260 {
                return Err(t!("profile.long_path", path = target.display().to_string()).into_owned());
            }
            let reserved = env
                .folders
                .iter()
                .filter_map(|f| f.path.as_ref())
                .any(|p| overlaps(p, &target));
            if !reserved
                && !self.folders.contains(&name.to_lowercase())
                && !exists(&target)?
                && call(self.engine, "child", json!({"parent": self.root_id, "name": name}))?.is_null()
            {
                return Ok(target);
            }
        }
        Err(t!("profile.no_name").into_owned())
    }

    pub(super) fn reserve(&self, record: &Record) -> Result<Record, String> {
        let name = record.target.file_name().and_then(|n| n.to_str()).ok_or_else(changed)?;
        // A late conflict must fail on the server as well as on disk. In particular,
        // never let the watcher adopt an existing, possibly shared remote folder.
        let created = call(
            self.engine,
            "create_folder",
            json!({
                "parent": self.root_id, "name": name, "require_online": true,
            }),
        )
        .map_err(|error| t!("profile.reserve", folder = name, error = error).into_owned())?;
        let remote_id = self.folder_id(name, &created)?;
        Ok(Record {
            remote_id: remote_id.to_owned(),
            ..record.clone()
        })
    }

    pub(super) fn confirm(&self, record: &Record) -> Result<(), String> {
        let name = record.target.file_name().and_then(|n| n.to_str()).ok_or_else(changed)?;
        let remote = call(self.engine, "child", json!({"parent":self.root_id, "name":name}))?;
        if self.folder_id(name, &remote)? != record.remote_id {
            return Err(changed());
        }
        Ok(())
    }

    fn folder_id<'b>(&self, name: &str, item: &'b Value) -> Result<&'b str, String> {
        if item["folder"] != true
            || item["parent"] != self.root_id
            || item["name"] != name
            || item["canAdd"] != true
            || item["shared"] != false
            || item["locked"] != false
            || self.prefs.excludes_path(name)
        {
            return Err(changed());
        }
        item["id"]
            .as_str()
            .filter(|id| !id.is_empty() && !self.prefs.hides(id))
            .ok_or_else(changed)
    }
}
