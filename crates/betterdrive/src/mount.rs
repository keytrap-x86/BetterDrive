//! `mount`: the signed-in OneDrive as a folder of on-demand files (File
//! Explorer on Windows, a FUSE mount on Linux).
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
pub async fn run(data_dir: &Path, folder: &Path, read_only: bool, write_folder: Option<&str>) -> Result<()> {
    let write_mode = if read_only {
        WriteFolder::None
    } else if let Some(path) = write_folder {
        WriteFolder::Path(path.to_owned())
    } else {
        WriteFolder::All
    };
    let config = Config {
        data_dir: data_dir.to_owned(),
        folder: folder.to_owned(),
        write_folder: write_mode,
        poll: true,
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        on_event: Arc::new(print),
    };
    // Starting waits for the system: keep it off the async threads.
    let engine = tokio::task::block_in_place(|| Engine::start(config)).map_err(|e| anyhow!(e))?;
    println!("OneDrive is available in {}.", engine.folder().display());
    if read_only {
        println!("Read-only: nothing is sent to OneDrive.");
    } else if let Some(path) = write_folder {
        println!("Changes are sent to OneDrive inside “{path}” only. Everything else is read-only.");
    } else {
        println!("Changes are synced with OneDrive according to your permissions.");
    }
    println!("Files are downloaded when opened. Press Ctrl-C to stop.");
    tokio::signal::ctrl_c().await?;
    tokio::task::block_in_place(|| engine.stop());
    #[cfg(windows)]
    println!("Stopped. The folder stays; files not yet downloaded open again after the next `mount`.");
    #[cfg(not(windows))]
    println!("Stopped. The folder is empty until the next `mount`; what was downloaded is kept.");
    Ok(())
}

/// Removes the folder's registration with the system. Nothing changes on OneDrive.
pub fn unmount(data_dir: &Path) -> Result<()> {
    bd_mount::unregister(data_dir).map_err(|e| anyhow!(e))?;
    #[cfg(windows)]
    println!("Registration removed. Downloaded files stay as ordinary files; the others are gone from the folder.");
    #[cfg(not(windows))]
    println!("The folder is no longer served.");
    Ok(())
}

/// Removes registrations for the main account and every additional account profile.
pub fn unmount_all(root: &Path) -> Result<()> {
    #[cfg(windows)]
    let journal = {
        let journal = bd_ffi::known_folders::Journal::open(root)?;
        if !journal.records().is_empty() {
            return Err(anyhow!(
                "Restore your Windows folders in BetterDrive before removing all registrations."
            ));
        }
        journal
    };
    let dirs = bd_ffi::profiles::all(root);
    let mut first_err: Option<anyhow::Error> = None;
    for dir in dirs {
        #[cfg(windows)]
        let result = bd_mount::unregister_with_journal(&dir, &journal);
        #[cfg(not(windows))]
        let result = bd_mount::unregister(&dir);
        if let Err(e) = result {
            if first_err.is_none() {
                first_err = Some(anyhow!("{}: {e}", dir.display()));
            }
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => {
            #[cfg(windows)]
            println!(
                "Registrations removed. Downloaded files stay as ordinary files; the others are gone from the folders."
            );
            #[cfg(not(windows))]
            println!("Folders are no longer served.");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unmount_and_unmount_all_report_error_on_unregistered_data_dirs() {
        let base = std::env::temp_dir().join(format!("bd-cli-mount-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("accounts/2")).unwrap();
        std::fs::create_dir_all(base.join("accounts/3")).unwrap();

        let err = unmount(&base).unwrap_err();
        assert!(!err.to_string().is_empty());

        let err_all = unmount_all(&base).unwrap_err();
        assert!(
            err_all.to_string().contains(&base.display().to_string()),
            "unexpected error: {err_all}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn print_handles_all_event_variants_without_panicking() {
        print(Event::Sent {
            action: "upload",
            what: "report.txt".into(),
        });
        print(Event::Refused {
            action: "delete".into(),
            what: "locked.txt".into(),
            reason: "read-only".into(),
        });
        print(Event::Trouble("temporary issue".into()));
    }
}
