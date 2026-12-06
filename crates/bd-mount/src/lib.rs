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
