use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bd_adapter_core::{Sent, Source, Wakeup, SETTLE};
use fuser::{BackgroundSession, Config, INodeNo, MountOption};

use crate::cache::Cache;
use crate::fs::{Fs, Shared};

pub struct Options {
    /// Where the drive appears. Created if missing; must be empty.
    pub folder: PathBuf,
    /// Where contents read and files waiting to be sent are kept.
    pub data: PathBuf,
    /// Identifier of the folder of the source shown at the top.
    pub root_id: String,
    /// How long a written file must stay quiet before being uploaded.
    /// `None` uses the production default (`bd_adapter_core::SETTLE`, 400 ms).
    pub settle: Option<Duration>,
}

/// The folder being served. Dropping it takes the folder away; what was
/// read and what waits to be sent stay in the data folder.
pub struct Mount {
    shared: Arc<Shared>,
    folder: PathBuf,
    session: Option<BackgroundSession>,
}

/// Takes away a mount that a stopped program left behind.
pub fn release(folder: &Path) {
    for tool in ["fusermount3", "fusermount"] {
        let done = std::process::Command::new(tool)
            .args(["-u", "-z"])
            .arg(folder)
            .stderr(std::process::Stdio::null())
            .status();
        if done.is_ok_and(|status| status.success()) {
            return;
        }
    }
}

/// Is a file system left behind at this path ("transport endpoint is not connected")?
fn is_broken(folder: &Path) -> bool {
    std::fs::metadata(folder).is_err_and(|e| e.raw_os_error() == Some(libc::ENOTCONN))
}

pub fn mount(options: &Options, source: Arc<dyn Source>, on_local_change: Option<Wakeup>) -> Result<Mount, String> {
    let folder = &options.folder;
    if is_broken(folder) {
        release(folder);
    }
    std::fs::create_dir_all(folder).map_err(|e| format!("creating {}: {e}", folder.display()))?;
    let occupied = std::fs::read_dir(folder)
        .map_err(|e| format!("reading {}: {e}", folder.display()))?
        .next()
        .is_some();
    if occupied {
        return Err(format!(
            "{} is not empty: the drive needs an empty folder",
            folder.display()
        ));
    }
    bd_model::private_fs::create_private_dir_all(&options.data)
        .map_err(|e| format!("creating {}: {e}", options.data.display()))?;
    let cache = Cache::open(&options.data.join("contents")).map_err(|e| format!("opening the cache: {e}"))?;
    let aside = options.data.join("aside");
    bd_model::private_fs::create_private_dir_all(&aside).map_err(|e| format!("creating {}: {e}", aside.display()))?;
    let shared = Shared::new_with_settle(
        source,
        &options.root_id,
        cache,
        aside,
        on_local_change,
        options.settle.unwrap_or(SETTLE),
    );
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("betterdrive".into()),
        MountOption::Subtype("betterdrive".into()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
    ];
    // Several programs read at once, and a download must not hold a listing.
    config.n_threads = Some(8);
    let started = std::time::Instant::now();
    let session = fuser::spawn_mount(Fs(shared.clone()), folder, &config).map_err(|e| {
        shared.shutdown();
        tracing::error!(
            target: "bd::fuse",
            duration_ms = started.elapsed().as_millis() as u64,
            err = %e,
            "FUSE mount failed"
        );
        if e.kind() == std::io::ErrorKind::NotFound {
            "FUSE is not installed: install the fuse3 package".to_owned()
        } else {
            format!("mounting {}: {e}", folder.display())
        }
    })?;
    tracing::info!(
        target: "bd::fuse",
        duration_ms = started.elapsed().as_millis() as u64,
        "FUSE mounted"
    );
    Ok(Mount {
        shared,
        folder: folder.clone(),
        session: Some(session),
    })
}

impl Mount {
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// Dispatches settled creations and modifications into the bounded upload
    /// worker pool without blocking on in-flight transfers. Returns completed
    /// counts since the last call plus the earliest pending settle deadline.
    pub fn dispatch_local_changes(&self) -> Sent {
        self.shared.dispatch_local_changes()
    }

    /// Sends what was created or modified in the folder and has settled,
    /// waiting for dispatched uploads in the bounded worker pool to finish.
    pub fn send_local_changes(&self) -> Sent {
        self.shared.send_local_changes()
    }

    /// The source changed: folders are listed again at their next use.
    pub fn refresh(&self) {
        self.shared.refresh();
        if let Some(session) = &self.session {
            let notifier = session.notifier();
            for ino in self.shared.remote_inodes() {
                let _ = notifier.inval_inode(INodeNo(ino), 0, 0);
            }
        }
    }

    /// Frees the disk space of the contents that are safely in the source.
    /// Returns files and bytes freed.
    pub fn free_space(&self) -> (u64, u64) {
        self.shared.cache().free()
    }

    /// Frees the disk space of one idle, clean file at `relative` path inside
    /// the mount. Returns bytes freed (0 if online-only, open, dirty, or missing).
    pub fn free_file(&self, relative: &Path) -> u64 {
        self.shared.free_file(relative)
    }

    /// Returns the local sync/cache state of an item at `relative` path inside
    /// the mount without triggering any download or hydration.
    pub fn item_status(&self, relative: &Path) -> crate::ItemStatus {
        self.shared.item_status(relative)
    }

    /// Waits for queued background mutations (`mkdir`, `remove`, `rename`) to finish.
    pub fn flush_mutations(&self) {
        self.shared.flush_mutations();
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let started = std::time::Instant::now();
        if let Some(session) = self.session.take() {
            if let Err(err) = session.umount_and_join() {
                tracing::warn!(
                    target: "bd::fuse",
                    err = %err,
                    "FUSE umount_and_join failed; forcing lazy unmount"
                );
                release(&self.folder);
            }
        }
        self.shared.shutdown();
        tracing::info!(
            target: "bd::fuse",
            duration_ms = started.elapsed().as_millis() as u64,
            "FUSE unmounted"
        );
    }
}
