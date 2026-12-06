//! Windows: the signed-in OneDrive served in File Explorer.
//!
//! [`Engine`] ties the Cloud Files adapter (`bd-cloudfiles`) to the engine's
//! database and to OneDrive: the tree comes from the database, contents from
//! OneDrive when a file is opened, and changes made in the folder are sent to
//! OneDrive only inside the write folder. It runs on its own thread, for the
//! app as for the command-line tool. Empty on other systems.

#[cfg(windows)]
mod engine;
#[cfg(windows)]
pub use engine::{is_registered, unregister, Config, Engine, Event, WriteFolder};

/// Frees the disk space of the files of `folder` that are safely on OneDrive.
/// Returns files and bytes freed.
#[cfg(windows)]
pub fn free_space(folder: &std::path::Path) -> (u64, u64) {
    bd_cloudfiles::free_space(folder)
}

/// Reads every file of `folder`, which downloads those kept online only.
/// For a helper process, never the one serving the folder.
#[cfg(windows)]
pub fn read_everything(folder: &std::path::Path) -> (u64, u64) {
    bd_cloudfiles::read_everything(folder)
}
