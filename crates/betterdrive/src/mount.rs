//! `mount`: the signed-in OneDrive as on-demand files in File Explorer.
//!
//! The tree comes from the database (kept up to date from OneDrive's delta
//! feed), contents from OneDrive when a file is opened. Changes made in the
//! folder are sent to OneDrive only inside the write folder named on the
//! command line; without one, everything is read-only.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use bd_cloudfiles::{Entry, Presentation, Source};
use bd_ffi::write::{Guard, Op, Plan};
use bd_graph::GraphClient;
use bd_provider::Provider;
use bd_store::Store;
use bd_sync::observe_remote;

/// Children are read from the database this many at a time.
const PAGE: u32 = 500;
/// Local changes are looked at this often.
const TICK: std::time::Duration = std::time::Duration::from_secs(2);
/// OneDrive is asked for changes once in this many ticks (every 10 s).
const POLL_EVERY: u32 = 5;

struct Drive {
    provider: Mutex<Provider>,
    graph: GraphClient,
    runtime: tokio::runtime::Handle,
    drive_id: i64,
    /// Identifier of the only folder where changes are sent to OneDrive;
    /// `None` = read-only everywhere.
    write_folder: Option<String>,
}

impl Drive {
    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Provider>, String> {
        self.provider.lock().map_err(|_| "engine unavailable".to_string())
    }

    /// Checks a change against the write folder, without any network call.
    fn check(&self, op: Op) -> Result<Plan, String> {
        let provider = self.locked()?;
        let guard = Guard { store: provider.store(), drive: self.drive_id, scope: self.write_folder.as_deref() };
        guard.check(op).map_err(|e| e.to_string())
    }

    /// Sends a change that creates or updates an item; what OneDrive now holds.
    fn write(&self, op: Op) -> Result<Entry, String> {
        let plan = self.check(op)?;
        let done = self.runtime.block_on(plan.run(&mut self.graph.clone())).map_err(|e| e.to_string())?;
        let provider = self.locked()?;
        let guard = Guard { store: provider.store(), drive: self.drive_id, scope: self.write_folder.as_deref() };
        let item = guard.record(done).map_err(|e| e.to_string())?.ok_or("nothing was written")?;
        let item = provider.item(&item.id).map_err(|e| e.to_string())?.ok_or("the item is not visible")?;
        Ok(entry_of(item))
    }

    /// Checks again, sends to OneDrive, records what OneDrive did.
    fn send(&self, op: Op) -> Result<(), String> {
        let plan = self.check(op)?;
        // The lock is not held during the network call.
        let done = self.runtime.block_on(plan.run(&mut self.graph.clone())).map_err(|e| e.to_string())?;
        let provider = self.locked()?;
        let guard = Guard { store: provider.store(), drive: self.drive_id, scope: self.write_folder.as_deref() };
        guard.record(done).map(|_| ()).map_err(|e| e.to_string())
    }
}

impl Source for Drive {
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        let provider = self.locked()?;
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let page = provider.children(folder_id, cursor, PAGE).map_err(|e| e.to_string())?;
            entries.extend(page.items.into_iter().map(entry_of));
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        // Called from one of Windows' threads, never from the runtime's.
        self.runtime.block_on(self.graph.download_range(file_id, offset, len)).map_err(|e| e.to_string())
    }

    fn check_delete(&self, id: &str) -> Result<(), String> {
        self.check(Op::Delete { id: id.to_owned() }).map(|_| ())
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        self.send(Op::Delete { id: id.to_owned() })?;
        println!("Deleted on OneDrive.");
        Ok(())
    }

    fn check_move(&self, id: &str, parent_id: &str, name: &str) -> Result<(), String> {
        self.check(Op::Move { id: id.to_owned(), parent: parent_id.to_owned(), name: name.to_owned() }).map(|_| ())
    }

    fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), String> {
        self.send(Op::Move { id: id.to_owned(), parent: parent_id.to_owned(), name: name.to_owned() })?;
        println!("Renamed or moved on OneDrive: {name}");
        Ok(())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, String> {
        let entry = self.write(Op::CreateFolder { parent: parent_id.to_owned(), name: name.to_owned() })?;
        println!("Created on OneDrive: {name}");
        Ok(entry)
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, String> {
        let entry =
            self.write(Op::CreateFile { parent: parent_id.to_owned(), name: name.to_owned(), src: content.to_owned() })?;
        println!("Sent to OneDrive: {name}");
        Ok(entry)
    }

    fn replace(&self, id: &str, _version: &str, content: &Path) -> Result<Entry, String> {
        // The guard requires the version the database knows to still be OneDrive's.
        let entry = self.write(Op::Replace { id: id.to_owned(), src: content.to_owned(), base: None })?;
        println!("Updated on OneDrive: {}", entry.name);
        Ok(entry)
    }

    fn refused(&self, action: &str, what: &str, reason: &str) {
        println!("Not sent to OneDrive ({action} “{what}”): {reason}");
    }
}

fn entry_of(item: bd_provider::Item) -> Entry {
    Entry {
        modified: item.modified.as_deref().and_then(unix_seconds),
        id: item.id,
        name: item.name,
        is_folder: item.is_folder,
        size: item.size,
        version: item.content_version,
    }
}

fn unix_seconds(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso).ok().map(|t| t.timestamp())
}

fn presentation(account: &str) -> Presentation {
    Presentation {
        provider: "BetterDrive".into(),
        // `!` separates the parts of a registration's identity.
        account: account.replace('!', "_"),
        display_name: "BetterDrive".into(),
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// The identifier of the folder at `path` (segments separated by `/` or `\`) in OneDrive.
fn folder_at(provider: &Provider, drive_id: i64, root_id: &str, path: &str) -> Result<String> {
    let mut id = root_id.to_owned();
    for segment in path.split(['/', '\\']).filter(|s| !s.is_empty()) {
        let child = provider.store().remote_child(drive_id, &id, segment)?;
        let child = child.filter(|c| c.is_folder && !c.deleted);
        id = child.with_context(|| format!("the folder “{path}” does not exist in OneDrive"))?.id;
    }
    anyhow::ensure!(id != root_id, "the write folder cannot be the whole OneDrive");
    Ok(id)
}

/// Serves `folder` until Ctrl-C. `updates` is a second connection to the
/// same database: it records OneDrive's changes while `provider` answers Windows.
pub async fn run(
    folder: &Path,
    provider: Provider,
    mut updates: Store,
    drive_id: i64,
    graph: GraphClient,
    account: &str,
    write_folder: Option<&str>,
) -> Result<()> {
    let root = provider.root().context("the OneDrive has not been read yet: run `betterdrive scan` first")?;
    // The write folder is named by its path in OneDrive and must exist there.
    let write_id = match write_folder {
        Some(path) => Some(folder_at(&provider, drive_id, &root.id, path)?),
        None => None,
    };
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut delta = graph.clone();
    let drive = Arc::new(Drive {
        provider: Mutex::new(provider),
        graph,
        runtime: tokio::runtime::Handle::current(),
        drive_id,
        write_folder: write_id,
    });
    let mounted = bd_cloudfiles::mount(folder, &presentation(account), &root.id, drive)
        .with_context(|| format!("mounting {}", folder.display()))?;
    println!("OneDrive is available in {}.", mounted.path().display());
    match write_folder {
        Some(path) => println!(
            "Changes are sent to OneDrive inside “{path}” only. Everything else is read-only."
        ),
        None => println!("Read-only: nothing is sent to OneDrive."),
    }
    println!("Files are downloaded when opened. Press Ctrl-C to stop.");

    // The folder may be behind if OneDrive changed while nothing was serving it.
    let mut first = true;
    let mut ticks = tokio::time::interval(TICK);
    let mut tick = 0u32;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = ticks.tick() => {}
        }
        // What was created or modified in the folder goes first.
        tokio::task::block_in_place(|| mounted.send_local_changes());
        tick += 1;
        if tick % POLL_EVERY != 1 && !mounted.is_stale() {
            continue;
        }
        let changed = match observe_remote(&mut delta, &mut updates, drive_id, |_| {}).await {
            Ok(scan) => scan.upserted + scan.deleted > 0,
            Err(e) => {
                tracing::warn!(error = %e, "OneDrive could not be read, trying again later");
                continue;
            }
        };
        if !changed && !first && !mounted.is_stale() {
            continue;
        }
        first = false;
        // The refresh walks the folder: keep it off the async threads.
        match tokio::task::block_in_place(|| mounted.refresh()) {
            Ok(done) if done != Default::default() => println!(
                "Updated: {} new, {} changed, {} renamed, {} removed, {} left as they are.",
                done.created, done.updated, done.renamed, done.removed, done.skipped
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "the folder could not be refreshed"),
        }
    }
    drop(mounted);
    println!("Stopped. The folder stays; files not yet downloaded open again after the next `mount`.");
    Ok(())
}

/// Removes the folder's registration with Windows. Nothing changes on OneDrive.
pub fn unmount(account: &str) -> Result<()> {
    bd_cloudfiles::unregister(&presentation(account))?;
    println!("Registration removed. Downloaded files stay as ordinary files; the others are gone from the folder.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn graph_dates_become_unix_seconds() {
        assert_eq!(super::unix_seconds("2023-11-14T22:13:20Z"), Some(1_700_000_000));
        assert_eq!(super::unix_seconds("2023-11-14T22:13:20.123Z"), Some(1_700_000_000));
        assert_eq!(super::unix_seconds("yesterday"), None);
    }
}
