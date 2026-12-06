//! `mount`: the signed-in OneDrive as on-demand files in File Explorer.
//! Read-only: the tree comes from the last `scan`, contents from OneDrive
//! when a file is opened, and nothing is ever sent to OneDrive.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use bd_cloudfiles::{Entry, Presentation, Source};
use bd_graph::GraphClient;
use bd_provider::Provider;
use bd_store::Store;
use bd_sync::observe_remote;

/// Children are read from the database this many at a time.
const PAGE: u32 = 500;

struct Drive {
    provider: Mutex<Provider>,
    graph: GraphClient,
    runtime: tokio::runtime::Handle,
}

impl Source for Drive {
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        let provider = self
            .provider
            .lock()
            .map_err(|_| "engine unavailable".to_string())?;
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let page = provider
                .children(folder_id, cursor, PAGE)
                .map_err(|e| e.to_string())?;
            entries.extend(page.items.into_iter().map(|item| Entry {
                modified: item.modified.as_deref().and_then(unix_seconds),
                id: item.id,
                name: item.name,
                is_folder: item.is_folder,
                size: item.size,
                version: item.content_version,
            }));
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        // Called from one of Windows' threads, never from the runtime's.
        self.runtime
            .block_on(self.graph.download_range(file_id, offset, len))
            .map_err(|e| e.to_string())
    }
}

fn unix_seconds(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso)
        .ok()
        .map(|t| t.timestamp())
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

/// OneDrive is asked for changes this often.
const POLL: std::time::Duration = std::time::Duration::from_secs(10);

/// Serves `folder` until Ctrl-C. `updates` is a second connection to the
/// same database: it records OneDrive's changes while `provider` answers Windows.
pub async fn run(
    folder: &Path,
    provider: Provider,
    mut updates: Store,
    drive_id: i64,
    graph: GraphClient,
    account: &str,
) -> Result<()> {
    let root = provider.root().context("the OneDrive has not been read yet: run `betterdrive scan` first")?;
    std::fs::create_dir_all(folder).with_context(|| format!("creating {}", folder.display()))?;
    let mut delta = graph.clone();
    let drive = Arc::new(Drive { provider: Mutex::new(provider), graph, runtime: tokio::runtime::Handle::current() });
    let mounted = bd_cloudfiles::mount(folder, &presentation(account), &root.id, drive)
        .with_context(|| format!("mounting {}", folder.display()))?;
    println!("OneDrive is available in {} (read-only).", mounted.path().display());
    println!("Files are downloaded when opened. Press Ctrl-C to stop.");

    // The folder may be behind if OneDrive changed while nothing was serving it.
    let mut first = true;
    let mut ticks = tokio::time::interval(POLL);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = ticks.tick() => {}
        }
        let changed = match observe_remote(&mut delta, &mut updates, drive_id, |_| {}).await {
            Ok(scan) => scan.upserted + scan.deleted > 0,
            Err(e) => {
                tracing::warn!(error = %e, "OneDrive could not be read, trying again later");
                continue;
            }
        };
        if !changed && !first {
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
        assert_eq!(
            super::unix_seconds("2023-11-14T22:13:20Z"),
            Some(1_700_000_000)
        );
        assert_eq!(
            super::unix_seconds("2023-11-14T22:13:20.123Z"),
            Some(1_700_000_000)
        );
        assert_eq!(super::unix_seconds("yesterday"), None);
    }
}
