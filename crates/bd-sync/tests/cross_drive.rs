//! End-to-end integration tests for unified cross-drive shared folders and shortcuts.

use std::path::Path;

use bd_graph::{MemoryDrive, MEMORY_ROOT_ID as ROOT_ID};
use bd_model::{AccountKind, RemoteItem};
use bd_store::{MountSyncMode, Store, SHARED_WITH_ME_ROOT_ID};
use bd_sync::{discover_and_mount_shared_with_me, observe_mounts, observe_remote, Engine};

struct Harness {
    _dir: tempfile::TempDir,
    local: std::path::PathBuf,
    drive: i64,
    engine: Engine<MemoryDrive>,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        let trash = dir.path().join("trash");
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, Some("tenant-1"), "alice@contoso.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "DRV_PRIMARY").unwrap();
        let engine = Engine::new(store, MemoryDrive::new(), drive, local.clone(), trash, "test");
        Self {
            _dir: dir,
            local,
            drive,
            engine,
        }
    }

    async fn sync(&mut self) -> bd_sync::SyncReport {
        self.engine.sync_once().await.unwrap()
    }

    fn read_local(&self, rel: &str) -> Vec<u8> {
        std::fs::read(self.local.join(rel)).unwrap()
    }

    fn exists_local(&self, rel: &str) -> bool {
        self.local.join(rel).exists()
    }

    fn is_dir_local(&self, rel: &str) -> bool {
        self.local.join(rel).is_dir()
    }
}

#[tokio::test]
async fn folder_shortcut_syncs_as_directory_with_incremental_business_delta() {
    let mut h = Harness::new();

    // Primary drive has a regular file + a folder shortcut pointing to another drive.
    h.engine.remote.put_file(ROOT_ID, "mine.txt", b"primary").unwrap();

    let mut owner = MemoryDrive::new();
    let shared_dir = owner.put_folder(ROOT_ID, "ProjectAlpha").unwrap();
    let sub = owner.put_folder(&shared_dir, "Docs").unwrap();
    let f1 = owner.put_file(&shared_dir, "readme.txt", b"hello from owner").unwrap();
    let f2 = owner.put_file(&sub, "spec.txt", b"spec v1").unwrap();
    h.engine.remote.attach_remote_drive("DRV_OWNER", owner);

    h.engine
        .remote
        .put_shortcut(ROOT_ID, "ProjectAlpha", "DRV_OWNER", &shared_dir, true, 0)
        .unwrap();

    h.sync().await;

    // Folder shortcut MUST materialize as a real directory (not a 0-byte file!)
    // and its children must be hydrated from DRV_OWNER.
    assert!(h.is_dir_local("ProjectAlpha"));
    assert!(h.is_dir_local("ProjectAlpha/Docs"));
    assert_eq!(h.read_local("mine.txt"), b"primary");
    assert_eq!(h.read_local("ProjectAlpha/readme.txt"), b"hello from owner");
    assert_eq!(h.read_local("ProjectAlpha/Docs/spec.txt"), b"spec v1");

    // Incremental delta on DRV_OWNER: edit one file, add a new one, delete another.
    {
        let owner = h.engine.remote.remote_drive_mut("DRV_OWNER").unwrap();
        owner.write(&f1, b"hello v2").unwrap();
        owner.put_file(&shared_dir, "added.txt", b"brand new").unwrap();
        owner.remove(&f2).unwrap();
    }

    h.sync().await;

    assert_eq!(h.read_local("ProjectAlpha/readme.txt"), b"hello v2");
    assert_eq!(h.read_local("ProjectAlpha/added.txt"), b"brand new");
    assert!(!h.exists_local("ProjectAlpha/Docs/spec.txt"));
}

#[tokio::test]
async fn file_shortcut_downloads_real_bytes_from_target_drive() {
    let mut h = Harness::new();

    let mut owner = MemoryDrive::new();
    let content = b"real handbook bytes";
    let target_file = owner.put_file(ROOT_ID, "Handbook.txt", content).unwrap();
    h.engine.remote.attach_remote_drive("DRV_OWNER", owner);

    h.engine
        .remote
        .put_shortcut(
            ROOT_ID,
            "Handbook.txt",
            "DRV_OWNER",
            &target_file,
            false,
            content.len() as u64,
        )
        .unwrap();

    h.sync().await;

    assert_eq!(h.read_local("Handbook.txt"), content);
}

#[tokio::test]
async fn personal_onedrive_falls_back_to_paged_children_and_detects_deletions() {
    let mut h = Harness::new();

    let mut owner = MemoryDrive::new();
    owner.set_reject_item_delta(true);
    let shared_dir = owner.put_folder(ROOT_ID, "FamilyPhotos").unwrap();
    let sub = owner.put_folder(&shared_dir, "2026").unwrap();
    let p1 = owner.put_file(&shared_dir, "cover.jpg", b"jpeg-cover").unwrap();
    let _p2 = owner.put_file(&sub, "trip.jpg", b"jpeg-trip").unwrap();
    h.engine.remote.attach_remote_drive("DRV_PERSONAL", owner);

    let sc = h
        .engine
        .remote
        .put_shortcut(ROOT_ID, "FamilyPhotos", "DRV_PERSONAL", &shared_dir, true, 0)
        .unwrap();

    h.sync().await;

    let mount = h.engine.store.get_mount_by_anchor(h.drive, &sc).unwrap().unwrap();
    assert_eq!(mount.sync_mode, MountSyncMode::Children);
    assert_eq!(h.read_local("FamilyPhotos/cover.jpg"), b"jpeg-cover");
    assert_eq!(h.read_local("FamilyPhotos/2026/trip.jpg"), b"jpeg-trip");

    // Delete one file and add another on the target personal drive; children refresh must detect both.
    {
        let owner = h.engine.remote.remote_drive_mut("DRV_PERSONAL").unwrap();
        owner.remove(&p1).unwrap();
        owner.put_file(&sub, "beach.jpg", b"jpeg-beach").unwrap();
    }

    h.sync().await;

    assert!(!h.exists_local("FamilyPhotos/cover.jpg"));
    assert_eq!(h.read_local("FamilyPhotos/2026/trip.jpg"), b"jpeg-trip");
    assert_eq!(h.read_local("FamilyPhotos/2026/beach.jpg"), b"jpeg-beach");
}

#[tokio::test]
async fn shared_with_me_discovery_mounts_and_syncs_under_virtual_root() {
    let mut h = Harness::new();

    let mut owner = MemoryDrive::new();
    let shared_dir = owner.put_folder(ROOT_ID, "Marketing").unwrap();
    owner.put_file(&shared_dir, "plan.txt", b"q4 plan").unwrap();
    h.engine.remote.attach_remote_drive("DRV_MKT", owner);
    h.engine.remote.add_shared_with_me(RemoteItem {
        id: "SWM_MKT".into(),
        parent_id: None,
        name: "Marketing".into(),
        is_folder: true,
        size: 0,
        etag: Some("e-swm-mkt".into()),
        ctag: None,
        quick_xor_hash: None,
        modified: None,
        package: false,
        shared: true,
        checked_out_by: None,
        remote_drive_id: Some("DRV_MKT".into()),
        remote_item_id: Some(shared_dir),
    });

    observe_remote(&mut h.engine.remote, &mut h.engine.store, h.drive, |_| {})
        .await
        .unwrap();
    let mounted = discover_and_mount_shared_with_me(&mut h.engine.remote, &mut h.engine.store, h.drive)
        .await
        .unwrap();
    assert_eq!(mounted, 1);
    assert!(h
        .engine
        .store
        .remote_get(h.drive, SHARED_WITH_ME_ROOT_ID)
        .unwrap()
        .is_some());

    h.sync().await;

    assert!(h.is_dir_local("Shared with me/Marketing"));
    assert_eq!(h.read_local("Shared with me/Marketing/plan.txt"), b"q4 plan");
}

#[tokio::test]
async fn recursive_shortcut_cycle_is_broken_cleanly_without_infinite_loop() {
    let mut h = Harness::new();

    let mut owner = MemoryDrive::new();
    owner.set_reject_item_delta(true);
    let shared_dir = owner.put_folder(ROOT_ID, "LoopRoot").unwrap();
    owner.put_file(&shared_dir, "ok.txt", b"safe").unwrap();
    // Self-referential shortcut inside LoopRoot pointing back to LoopRoot!
    owner
        .put_shortcut(&shared_dir, "LoopBack", "DRV_LOOP", &shared_dir, true, 0)
        .unwrap();
    h.engine.remote.attach_remote_drive("DRV_LOOP", owner);

    h.engine
        .remote
        .put_shortcut(ROOT_ID, "LoopRoot", "DRV_LOOP", &shared_dir, true, 0)
        .unwrap();

    h.sync().await;

    assert_eq!(h.read_local("LoopRoot/ok.txt"), b"safe");
    // Only one mount should exist (the cyclic LoopBack shortcut must not spawn nested mounts).
    assert_eq!(h.engine.store.list_mounts(h.drive).unwrap().len(), 1);
}

#[tokio::test]
async fn revoked_share_marks_mount_inaccessible_without_crashing_or_deleting_other_local_files() {
    let mut h = Harness::new();

    h.engine.remote.put_file(ROOT_ID, "keep-me.txt", b"untouched").unwrap();

    let mut owner = MemoryDrive::new();
    let shared_dir = owner.put_folder(ROOT_ID, "Secret").unwrap();
    owner.put_file(&shared_dir, "notes.txt", b"secret notes").unwrap();
    h.engine.remote.attach_remote_drive("DRV_SECRET", owner);

    let sc = h
        .engine
        .remote
        .put_shortcut(ROOT_ID, "Secret", "DRV_SECRET", &shared_dir, true, 0)
        .unwrap();

    h.sync().await;
    assert_eq!(h.read_local("keep-me.txt"), b"untouched");
    assert_eq!(h.read_local("Secret/notes.txt"), b"secret notes");

    // Revoke access on the target drive (HTTP 403).
    h.engine
        .remote
        .remote_drive_mut("DRV_SECRET")
        .unwrap()
        .set_revoked(true);

    // Sync must succeed cleanly, mark the mount inaccessible, and leave local files outside the share untouched.
    h.sync().await;

    let mount = h.engine.store.get_mount_by_anchor(h.drive, &sc).unwrap().unwrap();
    assert!(mount.inaccessible);
    assert_eq!(h.read_local("keep-me.txt"), b"untouched");
}

#[tokio::test]
async fn read_only_shared_folder_blocks_local_writes_gracefully() {
    let mut h = Harness::new();

    let mut owner = MemoryDrive::new();
    let shared_dir = owner.put_folder(ROOT_ID, "ReadOnlyShare").unwrap();
    owner.put_file(&shared_dir, "info.txt", b"read only").unwrap();
    owner.set_read_only(true);
    h.engine.remote.attach_remote_drive("DRV_RO", owner);

    let sc = h
        .engine
        .remote
        .put_shortcut(ROOT_ID, "ReadOnlyShare", "DRV_RO", &shared_dir, true, 0)
        .unwrap();

    h.sync().await;
    assert_eq!(h.read_local("ReadOnlyShare/info.txt"), b"read only");

    // User creates a local file inside the read-only mounted share.
    let local_new = Path::new(&h.local).join("ReadOnlyShare/local-draft.txt");
    std::fs::write(&local_new, b"my draft").unwrap();

    let report = h.sync().await;
    assert_eq!(report.uploaded, 0);

    // Mount is now marked read-only, local file was NOT deleted, and remote drive did not receive it.
    let mount = h.engine.store.get_mount_by_anchor(h.drive, &sc).unwrap().unwrap();
    assert!(mount.read_only);
    assert_eq!(std::fs::read(&local_new).unwrap(), b"my draft");
    assert!(
        !h.engine
            .remote
            .remote_drive_mut("DRV_RO")
            .unwrap()
            .snapshot()
            .contains_key("ReadOnlyShare/local-draft.txt")
    );

    // Subsequent observe_mounts continues to work cleanly.
    observe_mounts(&mut h.engine.remote, &mut h.engine.store, h.drive, |_| {})
        .await
        .unwrap();
}
