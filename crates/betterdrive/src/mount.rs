//! `mount`: the signed-in OneDrive as on-demand files in File Explorer.
//! The work is done by `bd-mount`, as in the app; this prints what happens.

use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use bd_mount::{Config, Engine, Event, WriteFolder};

fn print(event: Event) {
    match event {
        Event::Sent { action, what } => println!("Sent to OneDrive ({action}): {what}"),
        Event::Refused { action, what, reason } => println!("Not sent to OneDrive ({action} “{what}”): {reason}"),
        Event::Refreshed(done) => println!(
            "Updated: {} new, {} changed, {} renamed, {} removed, {} left as they are.",
            done.created, done.updated, done.renamed, done.removed, done.skipped
        ),
        Event::Trouble(text) => eprintln!("{text}"),
    }
}

/// Serves `folder` until Ctrl-C.
pub async fn run(data_dir: &Path, folder: &Path, write_folder: Option<&str>) -> Result<()> {
    let config = Config {
        data_dir: data_dir.to_owned(),
        folder: folder.to_owned(),
        write_folder: write_folder.map_or(WriteFolder::None, |path| WriteFolder::Path(path.to_owned())),
        poll: true,
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        on_event: Arc::new(print),
    };
    // Starting waits for Windows: keep it off the async threads.
    let engine = tokio::task::block_in_place(|| Engine::start(config)).map_err(|e| anyhow!(e))?;
    println!("OneDrive is available in {}.", engine.folder().display());
    match write_folder {
        Some(path) => println!("Changes are sent to OneDrive inside “{path}” only. Everything else is read-only."),
        None => println!("Read-only: nothing is sent to OneDrive."),
    }
    println!("Files are downloaded when opened. Press Ctrl-C to stop.");
    tokio::signal::ctrl_c().await?;
    tokio::task::block_in_place(|| engine.stop());
    println!("Stopped. The folder stays; files not yet downloaded open again after the next `mount`.");
    Ok(())
}

/// Removes the folder's registration with Windows. Nothing changes on OneDrive.
pub fn unmount(data_dir: &Path) -> Result<()> {
    bd_mount::unregister(data_dir).map_err(|e| anyhow!(e))?;
    println!("Registration removed. Downloaded files stay as ordinary files; the others are gone from the folder.");
    Ok(())
}
