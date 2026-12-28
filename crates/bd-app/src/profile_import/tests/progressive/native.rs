//! Use the actual Cloud Files filter, publication and file locking. Redirection
//! targets only the fake shell. No account or real known folder is involved.
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::Arc;

use bd_cloudfiles::{Entry, Presentation, Source};

use super::*;

struct Mounted<'a>(&'a Fixture);

impl System for Mounted<'_> {
    fn inspect(&self) -> Result<Environment, String> {
        self.0.inspect()
    }

    fn redirect(&self, id: Folder, from: &Path, to: &Path) -> Result<(), String> {
        self.0.redirect(id, from, to)
    }

    fn hydrate(&self, _: &Path, _: &AtomicBool, _: &TaskProgress) -> Result<(), String> {
        panic!("a progressive move should not hydrate the folder")
    }

    fn publish_online(&self, parent: &Path, item: ProviderItem) -> Result<(), String> {
        bd_mount::publish_profile_placeholder(parent, item)
    }

    fn synced_identity(&self, path: &Path) -> Option<(String, String)> {
        bd_cloudfiles::synced_identity(path)
    }
}

// Transfer publishes every placeholder explicitly. Make downloads impossible
// until after the move, then serve only the bytes the simulated drive received.
#[derive(Default)]
struct Downloads {
    requested: AtomicBool,
    contents: Mutex<HashMap<String, Vec<u8>>>,
}

impl Source for Downloads {
    fn children(&self, _: &str) -> Result<Vec<Entry>, String> {
        Ok(Vec::new())
    }

    fn read(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        self.requested.store(true, Ordering::SeqCst);
        let contents = self.contents.lock().unwrap();
        let data = contents.get(id).ok_or("no download during import")?;
        let end = (offset + len).min(data.len() as u64);
        Ok(data[offset as usize..end as usize].to_vec())
    }
}

struct Registration(Presentation);

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = bd_cloudfiles::unregister(&self.0);
    }
}

#[test]
fn verifies_then_removes_and_can_download_from_a_real_windows_placeholder() {
    // Windows refuses to register a sync root inside %TEMP%.
    let exe = std::env::current_exe().unwrap();
    let dir = tempfile::tempdir_in(exe.parent().unwrap()).unwrap();
    let root = dir.path().join("BetterDrive");
    let f = Fixture::in_dir(dir);
    let registration = Registration(Presentation {
        provider: "BetterDriveProfileTest".into(),
        account: format!("progressive-{}", std::process::id()),
        display_name: "BetterDrive profile test".into(),
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        shared_icon: String::new(),
        shared_label: "Shared".into(),
        readonly_icon: String::new(),
        readonly_label: "Read-only".into(),
        version: "0.0.1".into(),
    });
    let downloads = Arc::new(Downloads::default());
    let _mount = bd_cloudfiles::mount(&root, &registration.0, "root", downloads.clone(), None).unwrap();
    let data: Vec<u8> = (0..1_100_071).map(|i| (i % 251) as u8).collect();
    let original = f.home.join("Documents/été.bin");
    fs::write(&original, &data).unwrap();
    let (record, cloud) = prepare(&f);
    let system = Mounted(&f);
    let job = Job {
        system: &system,
        ..f.job()
    };
    cloud.no_ack.set(true);
    assert!(job.progress_move(&record, &cloud).is_err());
    assert!(fs::read(&original).unwrap() == data);
    assert_eq!(f.live_path(Folder::Documents), record.original);

    cloud.no_ack.set(false);
    let result = job.progress_move(&record, &cloud).unwrap();
    assert_eq!(result.movement, MoveState::Complete { leftovers: false });
    assert_eq!(cloud.count("été.bin"), 1);
    assert!(!record.original.exists());
    let target = record.target.join("été.bin");
    let (id, version) = bd_cloudfiles::synced_identity(&target).unwrap();
    assert_eq!(version, bd_hash::hash_bytes(&data));
    assert!(!bd_cloudfiles::takeover::is_fully_hydrated_on_disk(&target));
    assert!(!downloads.requested.load(Ordering::SeqCst));
    let mut conflicting = cloud.known(&record, &cloud.fresh(&id).unwrap()).unwrap();
    conflicting.content_version.push_str("-other");
    assert!(system.publish_online(&record.target, conflicting).is_err());
    assert_eq!(bd_cloudfiles::synced_identity(&target), Some((id, version)));

    // A separate process opens the file, the same way a normal application would.
    *downloads.contents.lock().unwrap() = cloud.bytes.into_inner();
    let out = f._temp.path().join("retrieved.bin");
    let powershell =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let copy = Command::new(powershell)
        .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "[IO.File]::Copy($env:BD_SRC,$env:BD_OUT)",
        ])
        .env("BD_SRC", root.join(target.strip_prefix(&f.root).unwrap()))
        .env("BD_OUT", &out)
        .output()
        .unwrap();
    assert!(copy.status.success(), "{}", String::from_utf8_lossy(&copy.stderr));
    assert!(downloads.requested.load(Ordering::SeqCst));
    assert!(fs::read(out).unwrap() == data);
}
