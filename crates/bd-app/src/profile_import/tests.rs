//! Real temporary files and the normal job, with only the shell and engine
//! boundary replaced. Never query or redirect the tester's Windows folders.
use std::fs;
use std::sync::Mutex;

use bd_ffi::prefs::Prefs;
use serde_json::{json, Value};

use super::*;

mod completion;
mod progressive;

fn desktop_layout() -> Layout {
    Layout(vec![("résumé.txt".into(), -128, 24)])
}

struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    root: PathBuf,
    data: PathBuf,
    env: Mutex<Environment>,
    replies: Mutex<Value>,
    calls: Mutex<Vec<String>>,
    switches: Mutex<Vec<Folder>>,
    desktop_captures: Mutex<Vec<PathBuf>>,
    desktop_restores: Mutex<Vec<(PathBuf, Layout)>>,
    fail_switch: AtomicBool,
    fail_hydrate: AtomicBool,
    cancel_on_switch: AtomicBool,
    cancel: AtomicBool,
    progress: TaskProgress,
    marks: Mutex<std::collections::HashMap<PathBuf, (String, String)>>,
    interrupt_after: Mutex<Option<PathBuf>>,
    free: std::sync::atomic::AtomicU64,
    no_placeholder: AtomicBool,
}

impl Fixture {
    fn new() -> Self {
        Self::in_dir(tempfile::tempdir().unwrap())
    }

    fn in_dir(temp: tempfile::TempDir) -> Self {
        let home = temp.path().canonicalize().unwrap();
        let root = home.join("BetterDrive");
        let data = home.join("data");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&data).unwrap();
        let folders = Folder::ALL
            .into_iter()
            .map(|folder| {
                let path = home.join(folder.id());
                fs::create_dir(&path).unwrap();
                LiveFolder {
                    folder,
                    path: Some(path),
                    restriction: None,
                }
            })
            .collect();
        Self {
            _temp: temp,
            env: Mutex::new(Environment {
                active: true,
                data_dir: data.clone(),
                root: root.clone(),
                home: home.clone(),
                drive_id: "drive".into(),
                other_roots: Vec::new(),
                folders,
            }),
            root,
            data,
            home,
            replies: Mutex::new(json!({
                "prefs": Prefs::default(),
                "refresh": {},
                "account": {"driveId": "drive", "quotaTotal": 10000000, "quotaUsed": 2000000},
                "root": {"id": "root", "canAdd": true, "locked": false},
                "top_folders": [],
                "child": null,
            })),
            calls: Mutex::default(),
            switches: Mutex::default(),
            desktop_captures: Mutex::default(),
            desktop_restores: Mutex::default(),
            fail_switch: AtomicBool::new(false),
            fail_hydrate: AtomicBool::new(false),
            cancel_on_switch: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            progress: TaskProgress::default(),
            marks: Mutex::default(),
            interrupt_after: Mutex::default(),
            free: std::sync::atomic::AtomicU64::new(u64::MAX),
            no_placeholder: AtomicBool::new(false),
        }
    }

    fn job(&self) -> Job<'_> {
        Job {
            system: self,
            engine: self,
            cancel: &self.cancel,
            progress: &self.progress,
        }
    }

    fn preview(&self, ids: &[Folder]) -> Result<Preview, String> {
        let selection = ids.iter().map(|id| (*id, self.home.join(id.id()))).collect();
        let Response::Preview(plan) = self.job().run(Request::Preview { selection, upload: 0 })? else {
            panic!("no preview")
        };
        Ok(plan)
    }

    fn import(&self, plan: &Preview) -> Vec<Outcome> {
        let Response::Imported(results) = self.job().run(Request::Import(plan.clone())).unwrap() else {
            panic!("no results")
        };
        results
    }

    fn rows(&self) -> Vec<Row> {
        let Response::List { rows, .. } = self.job().run(Request::List).unwrap() else {
            panic!("no rows")
        };
        rows
    }

    fn availability(&self, id: Folder) -> Availability {
        self.rows()
            .into_iter()
            .find(|row| row.folder == id)
            .unwrap()
            .availability
    }

    fn live_path(&self, id: Folder) -> PathBuf {
        self.env
            .lock()
            .unwrap()
            .folders
            .iter()
            .find(|f| f.folder == id)
            .unwrap()
            .path
            .clone()
            .unwrap()
    }

    fn change_path(&self, id: Folder, path: PathBuf) {
        self.env
            .lock()
            .unwrap()
            .folders
            .iter_mut()
            .find(|f| f.folder == id)
            .unwrap()
            .path = Some(path);
    }

    fn records(&self) -> Vec<Record> {
        known_folders::read(&self.data).unwrap()
    }

    fn assert_untouched(&self) {
        assert!(self.switches.lock().unwrap().is_empty());
        assert!(self.records().is_empty());
        assert_eq!(fs::read_dir(&self.root).unwrap().count(), 0);
        assert!(fs::read_dir(&self.home).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".betterdrive-import-")));
    }
}

impl System for Fixture {
    fn available_space(&self, path: &Path) -> Option<u64> {
        match self.free.load(Ordering::Acquire) {
            u64::MAX => available_disk_space_at(path),
            n => Some(n),
        }
    }

    fn hold_online_file(&self, path: &Path) -> Result<fs::File, String> {
        fs::File::open(path).map_err(|e| io_error(path, e))
    }

    fn publish_online(&self, parent: &Path, item: bd_ffi::known_folders::online::ProviderItem) -> Result<(), String> {
        let path = parent.join(&item.name);
        assert!(path.starts_with(&self.root));
        if item.is_folder {
            fs::create_dir(&path).map_err(|e| io_error(&path, e))?;
        } else {
            if self.no_placeholder.load(Ordering::Acquire) {
                return Err("placeholder failed".into());
            }
            // Only metadata, like an online-only file. No copy of the source.
            fs::File::create_new(&path)
                .and_then(|f| f.set_len(item.size))
                .map_err(|e| io_error(&path, e))?;
        }
        let version = item.content_version;
        self.marks.lock().unwrap().insert(path, (item.id.clone(), version));
        Ok(())
    }

    fn synced_identity(&self, path: &Path) -> Option<(String, String)> {
        if self
            .interrupt_after
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|p| !p.exists())
        {
            return None;
        }
        self.marks.lock().unwrap().get(path).cloned()
    }

    fn inspect(&self) -> Result<Environment, String> {
        Ok(self.env.lock().unwrap().clone())
    }

    fn capture_desktop(&self, source: &Path) -> Option<Layout> {
        assert_eq!(self.live_path(Folder::Desktop), source);
        self.desktop_captures.lock().unwrap().push(source.to_owned());
        Some(desktop_layout())
    }

    fn restore_desktop(&self, target: &Path, layout: Layout) {
        assert_eq!(self.live_path(Folder::Desktop), target);
        self.desktop_restores.lock().unwrap().push((target.to_owned(), layout));
    }

    fn redirect(&self, id: Folder, from: &Path, to: &Path) -> Result<(), String> {
        assert_eq!(self.live_path(id), from);
        assert!(to.is_dir());
        // A crash starting here must be recoverable. Both paths and the
        // write-ahead record must be available before invoking Windows.
        assert!(self
            .records()
            .iter()
            .any(|r| r.folder == id
                && ((r.original == from && r.target == to) || (r.target == from && r.original == to))));
        assert!(Journal::open(&self.data).is_err());
        if self.fail_switch.load(Ordering::Relaxed) {
            return Err("denied by shell".into());
        }
        self.change_path(id, to.to_owned());
        self.switches.lock().unwrap().push(id);
        if self.cancel_on_switch.load(Ordering::Relaxed) {
            self.cancel.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn hydrate(&self, path: &Path, _: &AtomicBool, _: &TaskProgress) -> Result<(), String> {
        assert!(self.records().iter().any(|r| r.target == path));
        if self.fail_hydrate.load(Ordering::Relaxed) {
            return Err("offline".into());
        }
        Ok(())
    }
}

impl EngineClient for Fixture {
    fn data_dir(&self) -> Option<&Path> {
        Some(&self.data)
    }

    fn call_raw(&self, request: &str) -> String {
        let req: Value = serde_json::from_str(request).unwrap();
        let op = req["op"].as_str().unwrap();
        self.calls.lock().unwrap().push(op.to_owned());
        let replies = self.replies.lock().unwrap();
        if op == "account" && req["cached"] != true {
            assert_eq!(req["expected_drive_id"], "drive");
            if let Some(late) = replies.get("during_publication") {
                if fs::read_dir(&self.data).unwrap().any(|entry| {
                    entry
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".profile-copy-")
                }) {
                    return late.to_string();
                }
            }
        }
        if op == "create_folder" && replies.get(op).is_none() {
            assert_eq!(req["require_online"], true);
            assert_eq!(req["parent"], "root");
            return json!({"ok":{
                "id":format!("id-{}", req["name"].as_str().unwrap()), "parent":"root", "name":req["name"],
                "folder":true, "canAdd":true, "shared":false, "locked":false,
            }})
            .to_string();
        }
        if op == "child" {
            assert_eq!(req["parent"], "root");
            if let Some(name) = replies["child"].as_str() {
                if req["name"] == name {
                    return json!({"ok":{"name": name, "id": "other"}}).to_string();
                }
                return json!({"ok":null}).to_string();
            }
        }
        let reply = replies.get(op).expect("unexpected engine write or operation");
        if reply.get("error").is_some() {
            return reply.to_string();
        }
        json!({"ok":reply}).to_string()
    }
}

#[test]
fn picker_sizes_are_read_only_and_quota_is_rechecked_before_heavy_work() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    let photos = f.home.join("Pictures");
    fs::create_dir(docs.join("Reports")).unwrap();
    fs::write(docs.join("Reports/report"), "12345").unwrap();
    fs::write(docs.join("desktop.ini"), "abc").unwrap();
    fs::write(photos.join("cover.png"), "1234").unwrap();
    let selection = vec![(Folder::Documents, docs), (Folder::Pictures, photos)];
    f.replies.lock().unwrap()["account"]["quotaRemaining"] = json!(8);
    let mut updates = Vec::new();
    let check = f
        .job()
        .check_space(&selection, &[], |p| updates.push(p.clone()))
        .unwrap();
    assert_eq!(updates[0].cloud_free, Some(8));
    assert!(updates
        .iter()
        .any(|p| p.measuring && p.insufficient() && p.folders.len() == 1));
    assert!(!check.measuring);
    assert_eq!(check.folders, [(Folder::Documents, 8, 5), (Folder::Pictures, 4, 4)]);
    assert_eq!((check.bytes, check.upload, check.cloud_free), (12, 9, Some(8)));
    assert!(check.insufficient());
    assert_eq!(*f.calls.lock().unwrap(), ["prefs", "account"]);

    f.replies.lock().unwrap()["account"]["quotaRemaining"] = json!(9);
    let check = f.job().check_space(&selection, &[], |_| {}).unwrap();
    assert!(!check.insufficient());
    let plan = f.preview(&[Folder::Documents, Folder::Pictures]).unwrap();
    assert_eq!(plan.space_check(), check);
    for request in [
        Request::Preview {
            selection,
            upload: check.upload,
        },
        Request::Import(plan),
    ] {
        f.calls.lock().unwrap().clear();
        f.replies.lock().unwrap()["account"]["quotaRemaining"] = json!(0);
        assert!(f.job().run(request).is_err());
        assert_eq!(*f.calls.lock().unwrap(), ["prefs", "account"]);
    }
    f.assert_untouched();
}

#[test]
fn estimates_are_reusable_but_cannot_authorize_import_or_hide_a_changed_location() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    let selection = [
        (Folder::Documents, docs.clone()),
        (Folder::Desktop, f.home.join("Desktop")),
    ];
    fs::write(docs.join("a"), "12").unwrap();
    f.replies.lock().unwrap()["account"] = json!({"driveId":"drive", "quotaTotal":3});
    let estimate = f.job().check_space(&selection[..1], &[], |_| {}).unwrap();
    assert_eq!(estimate.cloud_free, None);
    fs::write(docs.join("a"), "12345").unwrap();
    f.replies.lock().unwrap()["account"]["quotaUsed"] = json!(0);
    let reused = f.job().check_space(&selection, &estimate.folders, |_| {}).unwrap();
    assert_eq!((reused.upload, reused.cloud_free), (2, Some(3)));
    assert!(f.job().check_space(&selection, &[], |_| {}).unwrap().insufficient());
    assert!(f
        .job()
        .run(Request::Preview {
            selection: selection.to_vec(),
            upload: reused.upload
        })
        .is_err());
    f.replies.lock().unwrap()["account"]["quotaTotal"] = json!(0);
    let empty = f.job().check_space(&selection, &[], |_| {}).unwrap();
    assert_eq!(empty.cloud_free, Some(0));
    assert!(empty.insufficient());
    f.replies.lock().unwrap()["account"]["quotaState"] = json!("exceeded");
    assert!(f.job().check_space(&selection, &[], |_| {}).unwrap().full);
    f.change_path(Folder::Documents, f.home.join("Desktop"));
    assert!(f.job().check_space(&selection, &estimate.folders, |_| {}).is_err());
    f.assert_untouched();
}

#[test]
fn cancelling_a_size_check_stops_before_the_next_directory() {
    let f = Fixture::new();
    let selection = [(Folder::Documents, f.home.join("Documents"))];
    let result = f
        .job()
        .check_space(&selection, &[], |_| f.cancel.store(true, Ordering::Release));
    assert!(result.is_err());
    assert_eq!(*f.calls.lock().unwrap(), ["prefs", "account"]);
    f.assert_untouched();
}

#[test]
fn listing_and_review_never_write_or_redirect() {
    let f = Fixture::new();
    fs::create_dir_all(f.home.join("Documents/empty/nested")).unwrap();
    fs::write(f.home.join("Documents/notes.txt"), "hello").unwrap();
    fs::write(f.home.join("Documents/desktop.ini"), "xyz").unwrap();
    assert_eq!(f.rows().len(), 6);
    assert!(f.rows().iter().all(|r| matches!(r.availability, Availability::Local)));
    assert!(f.calls.lock().unwrap().is_empty());
    let plan = f.preview(&[Folder::Documents]).unwrap();
    assert_eq!(plan.files, 2);
    assert_eq!(plan.bytes, 8);
    assert_eq!(plan.cloud_free, Some(8000000));
    assert_eq!(plan.items[0].summary.local_only, 1);
    assert_eq!(plan.items[0].summary.upload, 5);
    assert_eq!(plan.items[0].record.target, f.root.join("Documents"));
    assert_eq!(fs::read_dir(&f.data).unwrap().count(), 0);
    f.assert_untouched();
}

#[test]
fn round_trip_preserves_cloud_edits_old_writers_empty_directories_and_unchecked_folders() {
    let f = Fixture::new();
    let source = f.home.join("Documents");
    let file = "notes é 🦀.txt";
    let content = vec![37u8; 700000];
    fs::create_dir_all(source.join("empty/nested")).unwrap();
    fs::write(source.join(file), &content).unwrap();
    fs::write(source.join(".hidden"), "local data").unwrap();
    fs::write(source.join("removed.txt"), "previous").unwrap();
    fs::write(f.home.join("Desktop/secret"), "unchecked").unwrap();
    let plan = f.preview(&[Folder::Documents, Folder::Music]).unwrap();
    assert!(f.import(&plan).iter().all(|o| o.result.is_ok()));
    let record = f.records().remove(0);
    assert_eq!(f.live_path(Folder::Documents), record.target);
    assert_eq!(fs::read(record.target.join(file)).unwrap(), content);
    assert!(record.target.join("empty/nested").is_dir());
    assert_eq!(fs::read(record.target.join(".hidden")).unwrap(), b"local data");
    assert_eq!(fs::read(source.join(file)).unwrap(), content);
    assert!(!f.root.join("Desktop").exists());
    assert_eq!(f.live_path(Folder::Desktop), f.home.join("Desktop"));
    assert!(f.root.join("Music").is_dir());
    assert!(matches!(f.availability(Folder::Documents), Availability::Imported(_)));
    assert!(disconnect_guard(&f.data).is_err());
    assert!(f.preview(&[Folder::Documents]).is_err());
    assert!(f.job().run(Request::Forget(record.clone())).is_err());

    fs::write(record.target.join(file), "edited").unwrap();
    fs::write(record.target.join("new.txt"), "new").unwrap();
    fs::remove_file(record.target.join("removed.txt")).unwrap();
    fs::write(source.join("old-writer.txt"), "still here").unwrap();
    fs::create_dir(f.home.join("Documents (BetterDrive backup)")).unwrap();
    let Response::Restored(Some(backup)) = f.job().run(Request::Restore(record.clone())).unwrap() else {
        panic!("no backup")
    };
    assert_eq!(backup, f.home.join("Documents (BetterDrive backup 2)"));
    assert_eq!(f.live_path(Folder::Documents), source);
    assert_eq!(fs::read(source.join(file)).unwrap(), b"edited");
    assert_eq!(fs::read(source.join("new.txt")).unwrap(), b"new");
    assert_eq!(fs::read(record.target.join(file)).unwrap(), b"edited");
    assert!(!source.join("removed.txt").exists());
    assert_eq!(fs::read(backup.join(file)).unwrap(), content);
    assert_eq!(fs::read(backup.join("old-writer.txt")).unwrap(), b"still here");
    assert_eq!(fs::read(backup.join("removed.txt")).unwrap(), b"previous");
    assert_eq!(f.records().len(), 1);
    let remaining = f.records().remove(0);
    assert_eq!(remaining.folder, Folder::Music);
    assert!(disconnect_guard(&f.data).is_err());
    f.job().run(Request::Restore(remaining)).unwrap();
    assert!(disconnect_guard(&f.data).is_ok());
    assert!(f.records().is_empty());
}

#[test]
fn all_six_shell_paths_round_trip_independently_including_a_custom_location() {
    let f = Fixture::new();
    let photos = f.home.join("Archives/Photos de famille");
    fs::create_dir_all(&photos).unwrap();
    f.change_path(Folder::Pictures, photos.clone());
    let selection: Vec<_> = f
        .rows()
        .into_iter()
        .map(|row| {
            assert!(matches!(row.availability, Availability::Local));
            let path = row.path.unwrap();
            fs::write(path.join("same-name.txt"), row.folder.id()).unwrap();
            (row.folder, path)
        })
        .collect();
    let Response::Preview(plan) = f
        .job()
        .run(Request::Preview {
            selection: selection.clone(),
            upload: 0,
        })
        .unwrap()
    else {
        panic!("no review");
    };
    assert_eq!(plan.files, 6);
    assert!(f.import(&plan).iter().all(|result| result.result.is_ok()));
    assert_eq!(f.records().len(), 6);
    assert!(f
        .rows()
        .iter()
        .all(|row| matches!(row.availability, Availability::Imported(_))));
    for (count, (folder, original)) in selection.into_iter().rev().enumerate() {
        let record = f.records().into_iter().find(|r| r.folder == folder).unwrap();
        assert_eq!(f.live_path(folder), record.target);
        assert_eq!(
            fs::read_to_string(record.target.join("same-name.txt")).unwrap(),
            folder.id()
        );
        assert_eq!(record.original, original);
        assert!(disconnect_guard(&f.data).is_err());
        f.job().run(Request::Restore(record)).unwrap();
        assert_eq!(f.live_path(folder), original);
        assert_eq!(f.records().len(), 5 - count);
    }
    assert_eq!(f.live_path(Folder::Pictures), photos);
    assert!(disconnect_guard(&f.data).is_ok());
}

#[test]
fn never_merge_into_local_hidden_shared_or_file_conflicts() {
    let f = Fixture::new();
    f.replies.lock().unwrap()["top_folders"] = json!([{"id":"hidden","name":"dESkTop","shown":false}]);
    f.replies.lock().unwrap()["child"] = json!("Desktop (BetterDrive 2)");
    fs::create_dir(f.root.join("Desktop (BetterDrive)")).unwrap();
    fs::write(f.root.join("Desktop (BetterDrive)/prior.txt"), "cloud").unwrap();
    fs::write(f.home.join("Desktop/prior.txt"), "local").unwrap();
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    assert_eq!(plan.items[0].record.target, f.root.join("Desktop (BetterDrive 3)"));
    assert!(f.import(&plan)[0].result.is_ok());
    assert_eq!(
        fs::read(f.root.join("Desktop (BetterDrive)/prior.txt")).unwrap(),
        b"cloud"
    );
    assert_eq!(
        fs::read(f.root.join("Desktop (BetterDrive 3)/prior.txt")).unwrap(),
        b"local"
    );
}

#[test]
fn added_removed_renamed_or_resized_sources_invalidate_confirmation() {
    let f = Fixture::new();
    let file = f.home.join("Pictures/test.png");
    fs::write(&file, "a").unwrap();
    let plan = f.preview(&[Folder::Pictures]).unwrap();
    fs::write(&file, "larger").unwrap();
    assert!(f.job().run(Request::Import(plan)).is_err());
    let plan = f.preview(&[Folder::Pictures]).unwrap();
    fs::rename(&file, file.with_file_name("new.png")).unwrap();
    assert!(f.job().run(Request::Import(plan)).is_err());
    let plan = f.preview(&[Folder::Pictures]).unwrap();
    fs::create_dir(f.home.join("Pictures/late")).unwrap();
    assert!(f.job().run(Request::Import(plan)).is_err());
    f.assert_untouched();
}

#[test]
fn late_destination_or_shell_change_requires_a_new_review() {
    let f = Fixture::new();
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    fs::write(f.root.join("Desktop"), "another party").unwrap();
    assert!(f.job().run(Request::Import(plan)).is_err());
    assert_eq!(fs::read(f.root.join("Desktop")).unwrap(), b"another party");
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    f.change_path(Folder::Desktop, f.home.join("elsewhere"));
    assert!(f.job().run(Request::Import(plan)).is_err());
    assert!(f.records().is_empty());
    assert!(f.switches.lock().unwrap().is_empty());
}

#[test]
fn rejects_empty_duplicate_tampered_and_out_of_scope_requests() {
    let f = Fixture::new();
    assert!(f.preview(&[]).is_err());
    assert!(f.preview(&[Folder::Videos, Folder::Videos]).is_err());
    assert!(f
        .job()
        .run(Request::Preview {
            selection: vec![(Folder::Desktop, f.data.clone())],
            upload: 0
        })
        .is_err());
    let mut plan = f.preview(&[Folder::Downloads]).unwrap();
    plan.items[0].record.target = f.home.join("wrong");
    assert!(f.job().run(Request::Import(plan)).is_err());
    assert!(!f.home.join("wrong").exists());
    f.assert_untouched();
}

#[test]
fn refuse_an_unverified_account_read_only_session_pause_offline_exclusion_or_quota() {
    let f = Fixture::new();
    fs::write(f.home.join("Desktop/list.txt"), "data").unwrap();
    let original = f.replies.lock().unwrap().clone();
    for (op, value) in [
        ("account", json!({"driveId": "different"})),
        ("account", json!({"driveId": "drive", "quotaState":"exceeded"})),
        (
            "account",
            json!({"driveId":"drive", "quotaTotal": 100, "quotaUsed": 99}),
        ),
        ("root", json!({"id":"root", "locked":true, "canAdd":true})),
        ("root", json!({"id":"root", "canAdd":false})),
        ("prefs", json!({"paused": true})),
        ("prefs", json!({"exclude":["*.txt"]})),
        ("prefs", json!({"exclude_paths":["Desktop"]})),
        ("refresh", json!({"error":"offline"})),
        ("top_folders", json!([{}])),
        ("child", json!({"error":"offline"})),
    ] {
        f.replies.lock().unwrap().clone_from(&original);
        if op == "prefs" {
            serde_json::from_value::<Prefs>(value.clone())
                .unwrap()
                .save(&f.data)
                .unwrap();
        } else {
            Prefs::default().save(&f.data).unwrap();
        }
        f.replies.lock().unwrap()[op] = value;
        assert!(f.preview(&[Folder::Desktop]).is_err(), "{op}");
    }
    assert!(check_space(&f.root, u64::MAX).is_err());
    f.assert_untouched();
}

#[test]
fn refuses_overlaps_other_providers_policy_missing_directories_and_other_accounts() {
    let f = Fixture::new();
    let id = Folder::Pictures;
    for path in [
        &f.root,
        &f.home,
        &f.data,
        &f.home.join("Documents"),
        &f.home.join("missing"),
    ] {
        f.change_path(id, path.clone());
        assert!(matches!(f.availability(id), Availability::Blocked(_)));
    }
    let path = f.home.join("Pictures");
    f.change_path(id, path.clone());
    f.env.lock().unwrap().other_roots.push(path.join("another cloud"));
    assert!(matches!(f.availability(id), Availability::Blocked(_)));
    f.env.lock().unwrap().other_roots.clear();
    f.env.lock().unwrap().folders[2].restriction = Some("policy".into());
    assert!(matches!(f.availability(id), Availability::Blocked(e) if e == "policy"));
    f.env.lock().unwrap().folders[2].restriction = None;
    let mut other = f.preview(&[id]).unwrap().items.remove(0).record;
    other.account = 2;
    other.remote_id = "other-id".into();
    Journal::open(&f.data).unwrap().remember(other.clone()).unwrap();
    assert!(matches!(f.availability(id), Availability::Blocked(_)));
    assert!(f.job().run(Request::Forget(other.clone())).is_err());
    assert!(f.job().run(Request::Restore(other)).is_err());
    assert!(disconnect_guard(&f.data).is_ok());
}

#[test]
fn locked_journal_cancelled_scan_or_invalid_name_leaves_no_changes() {
    let f = Fixture::new();
    let id = Folder::Desktop;
    let plan = f.preview(&[id]).unwrap();
    let held = Journal::open(&f.data).unwrap();
    assert!(f.job().run(Request::Import(plan.clone())).is_err());
    drop(held);
    f.cancel.store(true, Ordering::Relaxed);
    assert!(f.job().run(Request::Import(plan)).is_err());
    f.cancel.store(false, Ordering::Relaxed);
    fs::write(f.home.join("Desktop/.lock"), "reserved").unwrap();
    assert!(f.preview(&[id]).is_err());
    f.assert_untouched();
}

#[test]
fn failed_shell_switch_keeps_both_trees_and_needs_explicit_recovery() {
    let f = Fixture::new();
    let id = Folder::Desktop;
    fs::write(f.home.join("Desktop/doc.txt"), "mine").unwrap();
    let plan = f.preview(&[id]).unwrap();
    f.fail_switch.store(true, Ordering::Relaxed);
    assert!(f.import(&plan)[0].result.is_err());
    let Availability::Detached(record) = f.availability(id) else {
        panic!("no recovery")
    };
    assert_eq!(fs::read(record.original.join("doc.txt")).unwrap(), b"mine");
    assert_eq!(fs::read(record.target.join("doc.txt")).unwrap(), b"mine");
    assert_eq!(f.live_path(id), record.original);
    assert!(f.preview(&[id]).is_err());
    assert!(f.job().run(Request::Restore(record.clone())).is_err());
    f.job().run(Request::Forget(record.clone())).unwrap();
    assert!(f.records().is_empty());
    assert!(record.target.join("doc.txt").exists());
    assert_ne!(f.preview(&[id]).unwrap().items[0].record.target, record.target);
}

#[test]
fn failed_hydration_or_manually_changed_shell_never_overwrites_a_folder() {
    let f = Fixture::new();
    let id = Folder::Videos;
    let plan = f.preview(&[id]).unwrap();
    assert!(f.import(&plan)[0].result.is_ok());
    let record = f.records().remove(0);
    fs::write(record.original.join("safe"), "old").unwrap();
    f.fail_hydrate.store(true, Ordering::Relaxed);
    assert!(f.job().run(Request::Restore(record.clone())).is_err());
    assert_eq!(f.live_path(id), record.target);
    assert_eq!(fs::read(record.original.join("safe")).unwrap(), b"old");
    assert_eq!(f.records(), vec![record.clone()]);
    f.fail_hydrate.store(false, Ordering::Relaxed);
    f.change_path(id, f.home.join("manual"));
    assert!(f.job().run(Request::Restore(record.clone())).is_err());
    assert!(matches!(f.availability(id), Availability::Detached(_)));
    f.change_path(id, record.target.clone());
    assert!(f.job().run(Request::Forget(record)).is_err());
}

#[cfg(unix)]
#[test]
fn links_cycles_and_replaced_ancestors_are_never_followed() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let dir = f.home.join("Desktop");
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    symlink(&f.data, dir.join("secret")).unwrap();
    assert!(f.job().check_space(&[(Folder::Desktop, dir)], &[], |_| {}).is_err());
    assert!(f.preview(&[Folder::Desktop]).is_err());
    assert!(f.job().run(Request::Import(plan)).is_err());
    symlink(&f.home, f.home.join("Documents/loop")).unwrap();
    assert!(f.preview(&[Folder::Documents]).is_err());
    symlink(&f.home, f.home.join("alias")).unwrap();
    f.change_path(Folder::Music, f.home.join("alias/Music"));
    assert!(matches!(f.availability(Folder::Music), Availability::Blocked(_)));
    f.assert_untouched();
}

#[cfg(windows)]
#[test]
fn windows_locked_files_block_import_and_native_copy_preserves_alternate_streams() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let f = Fixture::new();
    let file = f.home.join("Desktop/download.bin");
    fs::write(&file, "abc").unwrap();
    let stream = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    fs::write(f.home.join("Desktop/download.bin:Zone.Identifier"), stream).unwrap();
    let locked = fs::OpenOptions::new().read(true).share_mode(0).open(file).unwrap();
    let quick = f
        .job()
        .check_space(&[(Folder::Desktop, f.home.join("Desktop"))], &[], |_| {})
        .unwrap();
    assert_eq!(quick.upload, 3);
    assert!(f.preview(&[Folder::Desktop]).is_err());
    drop(locked);
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    assert!(f.import(&plan)[0].result.is_ok());
    assert_eq!(
        fs::read(f.root.join("Desktop/download.bin:Zone.Identifier")).unwrap(),
        stream
    );
}

#[cfg(windows)]
#[test]
fn windows_native_publish_never_replaces_even_an_empty_destination() {
    let f = Fixture::new();
    let to = f.root.join("Desktop");
    fs::create_dir(&to).unwrap();
    assert!(win_io::move_new(&f.home.join("Desktop"), &to).is_err());
    assert!(f.home.join("Desktop").is_dir());
    assert!(to.is_dir());
}

#[test]
fn conflict_or_untrusted_cloud_reservation_never_publishes_files() {
    let f = Fixture::new();
    fs::write(f.home.join("Desktop/private"), "secret").unwrap();
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    for reply in [
        json!({"error":"late name conflict", "code":"name_taken"}),
        json!({"folder":true, "id":"a", "parent":"root", "name":"Desktop", "canAdd":true, "shared":true, "locked":false}),
        json!({"folder":true, "id":"a", "parent":"root", "name":"Desktop", "canAdd":true}),
        json!({"folder":true, "id":"a", "parent":"root", "name":"Desktop", "canAdd":true, "shared":false, "locked":true}),
        json!({"folder":true, "id":"a", "parent":"other", "name":"Desktop", "canAdd":true, "shared":false, "locked":false}),
        json!({"folder":true, "id":"a", "parent":"root", "name":"renamed", "canAdd":true, "shared":false, "locked":false}),
        json!({"folder":true, "id":"local:42", "parent":"root", "name":"Desktop", "canAdd":true, "shared":false, "locked":false}),
        Value::Null,
    ] {
        f.replies.lock().unwrap()["create_folder"] = reply;
        assert!(f.import(&plan)[0].result.is_err());
        f.assert_untouched();
    }
}

#[test]
fn losing_the_account_or_running_out_of_quota_after_copying_never_exposes_the_stage() {
    let f = Fixture::new();
    fs::write(f.home.join("Desktop/project"), "private").unwrap();
    let plan = f.preview(&[Folder::Desktop]).unwrap();
    for late in [
        json!({"error":"offline"}),
        json!({"ok":{"driveId":"another"}}),
        json!({"ok":{"driveId":"drive", "quotaTotal":100, "quotaUsed":99}}),
    ] {
        f.replies.lock().unwrap()["during_publication"] = late;
        assert!(f.import(&plan)[0].result.is_err());
        assert!(f.calls.lock().unwrap().iter().all(|op| op != "create_folder"));
        assert_eq!(fs::read(f.home.join("Desktop/project")).unwrap(), b"private");
        assert!(!f.root.join("Desktop").exists());
        assert!(fs::read_dir(&f.data)
            .unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().starts_with('.')));
        f.assert_untouched();
    }
}

#[test]
fn cancelling_between_folders_reports_each_unstarted_folder_without_mutating_it() {
    let f = Fixture::new();
    f.cancel_on_switch.store(true, Ordering::Relaxed);
    let plan = f
        .preview(&[Folder::Pictures, Folder::Downloads, Folder::Music])
        .unwrap();
    let results = f.import(&plan);
    assert_eq!(results.len(), 3);
    assert!(results[0].result.is_ok());
    assert!(results[1].result.is_err());
    assert!(results[2].result.is_err());
    assert_eq!(f.records().len(), 1);
    assert_eq!(f.live_path(Folder::Downloads), f.home.join("Downloads"));
    assert_eq!(f.live_path(Folder::Music), f.home.join("Music"));
    assert!(!f.root.join("Downloads").exists());
    assert_eq!(
        f.calls.lock().unwrap().iter().filter(|s| *s == "create_folder").count(),
        1
    );
}

#[test]
fn missing_or_replaced_drive_can_only_recover_the_originals() {
    let f = Fixture::new();
    assert!(resolve_drive(&f.root, Err("no drive".into()), None).is_err());
    let plan = f.preview(&[Folder::Documents]).unwrap();
    assert!(f.import(&plan)[0].result.is_ok());
    let record = known_folders::binding(&f.data).unwrap().unwrap();
    let stored = |id: &str| Ok((id.to_string(), "person".to_string()));
    assert_eq!(
        resolve_drive(&f.root, stored("drive"), Some(record.clone())).unwrap(),
        (f.root.clone(), "drive".into(), Some("person".into()))
    );
    for (root, stored) in [
        (f.root.clone(), Err("no drive".to_string())),
        (f.root.clone(), stored("another")),
        (f.home.join("changed"), stored("drive")),
    ] {
        let (actual, drive_id, user) = resolve_drive(&root, stored, Some(record.clone())).unwrap();
        assert_eq!(actual, f.root);
        assert_eq!(drive_id, record.drive_id);
        assert!(user.is_none());
    }
    f.env.lock().unwrap().active = false;
    assert!(f.job().run(Request::Restore(record.clone())).is_err());
    f.job().run(Request::UseOriginal(record.clone())).unwrap();
    assert_eq!(f.live_path(Folder::Documents), record.original);
    assert!(record.target.is_dir());
}

#[test]
fn desktop_icons_follow_successful_shell_changes_in_both_directions() {
    let f = Fixture::new();
    fs::write(f.home.join("Desktop/résumé.txt"), "hello").unwrap();
    let plan = f.preview(&[Folder::Desktop, Folder::Documents]).unwrap();
    assert!(f.desktop_captures.lock().unwrap().is_empty());
    assert!(f.import(&plan).iter().all(|result| result.result.is_ok()));
    let record = f.records().into_iter().find(|r| r.folder == Folder::Desktop).unwrap();
    assert_eq!(
        f.desktop_captures.lock().unwrap().as_slice(),
        std::slice::from_ref(&record.original)
    );
    f.fail_switch.store(true, Ordering::Relaxed);
    assert!(f.job().run(Request::UseOriginal(record.clone())).is_err());
    assert_eq!(
        *f.desktop_restores.lock().unwrap(),
        [(record.target.clone(), desktop_layout())]
    );
    f.fail_switch.store(false, Ordering::Relaxed);
    f.job().run(Request::Restore(record.clone())).unwrap();
    assert_eq!(
        *f.desktop_captures.lock().unwrap(),
        [record.original.clone(), record.target.clone(), record.target.clone()]
    );
    assert_eq!(
        *f.desktop_restores.lock().unwrap(),
        [(record.target, desktop_layout()), (record.original, desktop_layout())]
    );
}

#[test]
fn explicit_local_recovery_works_even_with_the_mount_stopped() {
    let f = Fixture::new();
    let id = Folder::Desktop;
    fs::write(f.home.join("Desktop/notes"), "initial").unwrap();
    let plan = f.preview(&[id]).unwrap();
    assert!(f.import(&plan)[0].result.is_ok());
    let record = f.records().remove(0);
    fs::write(record.target.join("notes"), "latest").unwrap();
    f.env.lock().unwrap().active = false;
    f.fail_hydrate.store(true, Ordering::Relaxed);
    assert!(matches!(f.availability(id), Availability::Imported(_)));
    assert!(f.job().run(Request::Restore(record.clone())).is_err());
    assert_eq!(f.live_path(id), record.target);
    assert!(matches!(
        f.job().run(Request::UseOriginal(record.clone())),
        Ok(Response::UsedOriginal)
    ));
    assert_eq!(f.live_path(id), record.original);
    assert_eq!(fs::read(record.target.join("notes")).unwrap(), b"latest");
    assert_eq!(fs::read(record.original.join("notes")).unwrap(), b"initial");
    assert!(f.records().is_empty());
    assert!(matches!(f.job().run(Request::List), Ok(Response::Inactive)));
}

#[test]
fn a_deleted_backup_must_be_restored_from_current_data() {
    let f = Fixture::new();
    let id = Folder::Desktop;
    assert!(f.import(&f.preview(&[id]).unwrap())[0].result.is_ok());
    let record = f.records().remove(0);
    fs::write(record.target.join("new"), "latest").unwrap();
    fs::remove_dir(&record.original).unwrap();
    assert!(f.job().run(Request::UseOriginal(record.clone())).is_err());
    assert!(matches!(
        f.job().run(Request::Restore(record.clone())),
        Ok(Response::Restored(None))
    ));
    assert_eq!(fs::read(record.original.join("new")).unwrap(), b"latest");
    assert!(f.records().is_empty());
}

#[test]
fn failed_restore_redirection_keeps_old_and_new_versions_and_allows_retry() {
    let f = Fixture::new();
    let id = Folder::Music;
    fs::write(f.home.join("Music/list"), "original").unwrap();
    assert!(f.import(&f.preview(&[id]).unwrap())[0].result.is_ok());
    let record = f.records().remove(0);
    fs::write(record.target.join("list"), "today").unwrap();
    f.fail_switch.store(true, Ordering::Relaxed);
    assert!(f.job().run(Request::Restore(record.clone())).is_err());
    assert_eq!(f.records(), vec![record.clone()]);
    assert_eq!(f.live_path(id), record.target);
    assert_eq!(fs::read(record.target.join("list")).unwrap(), b"today");
    assert_eq!(
        fs::read(f.home.join("Music (BetterDrive backup)/list")).unwrap(),
        b"original"
    );
    f.fail_switch.store(false, Ordering::Relaxed);
    f.job().run(Request::Restore(record.clone())).unwrap();
    assert_eq!(f.live_path(id), record.original);
    assert_eq!(fs::read(record.original.join("list")).unwrap(), b"today");
    assert!(f.records().is_empty());
}

#[test]
fn resuming_an_interrupted_switch_checks_identity_and_contents_without_uploading_twice() {
    let f = Fixture::new();
    let id = Folder::Desktop;
    fs::write(f.home.join("Desktop/project"), "before").unwrap();
    let plan = f.preview(&[id]).unwrap();
    f.fail_switch.store(true, Ordering::Relaxed);
    assert!(f.import(&plan)[0].result.is_err());
    let record = f.records().remove(0);
    f.fail_switch.store(false, Ordering::Relaxed);
    let resume = || f.job().run(Request::Resume(record.clone()));
    let mut child = json!({
        "folder":true, "name":"Desktop", "parent":"root", "id":"different",
        "shared":false, "canAdd":true, "locked":false,
    });
    f.replies.lock().unwrap()["child"] = child.clone();
    assert!(resume().is_err());
    child["id"] = json!(record.remote_id);
    f.replies.lock().unwrap()["child"] = child;
    // Same size, different bytes. A metadata-only check would miss this.
    fs::write(record.target.join("project"), "edited").unwrap();
    assert!(resume().is_err());
    fs::write(record.target.join("project"), "before").unwrap();
    fs::create_dir(record.target.join("extra")).unwrap();
    assert!(resume().is_err());
    fs::remove_dir(record.target.join("extra")).unwrap();
    assert_eq!(f.live_path(id), record.original);
    assert!(matches!(resume(), Ok(Response::Imported(_))));
    assert_eq!(f.live_path(id), record.target);
    assert!(resume().is_err());
    assert_eq!(
        f.calls.lock().unwrap().iter().filter(|s| *s == "create_folder").count(),
        1
    );
}

#[test]
fn invalid_preferences_and_unavailable_or_nested_roots_fail_closed() {
    let f = Fixture::new();
    let id = Folder::Downloads;
    fs::write(f.data.join(bd_ffi::prefs::PREFS_FILE), b"{ broken").unwrap();
    assert!(f.preview(&[id]).is_err());
    Prefs::default().save(&f.data).unwrap();
    f.env.lock().unwrap().active = false;
    assert!(f.preview(&[id]).is_err());
    f.env.lock().unwrap().active = true;
    f.env.lock().unwrap().root = f.home.join("Documents/BetterDrive");
    fs::create_dir(f.home.join("Documents/BetterDrive")).unwrap();
    assert!(f.preview(&[id]).is_err());
    f.assert_untouched();
}

#[cfg(windows)]
#[test]
fn late_edit_after_verification_is_detected_before_publication() {
    let f = Fixture::new();
    let id = Folder::Pictures;
    let input = f.home.join("Pictures/test.png");
    fs::write(&input, "abc").unwrap();
    let item = f.preview(&[id]).unwrap().items.remove(0);
    let prefs = Prefs::default();
    let stage = stage_tree(
        &f.job(),
        &item.record.original,
        &f.data,
        Some((id, &item.record.target, &prefs)),
        &item.summary,
    )
    .unwrap();
    fs::write(input, "changed while waiting for OneDrive").unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while stage.unchanged().is_ok() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(tree::publish(stage, &item.record.target).is_err());
    f.assert_untouched();
}

#[test]
fn crash_receipts_only_reveal_real_inactive_stages_on_expected_volumes() {
    let f = Fixture::new();
    let interrupted = f.data.join(".betterdrive-import-genuine");
    let other = f.home.join("Music/.betterdrive-import-outside");
    let in_use = f.home.join(".betterdrive-import-active");
    for (n, path) in [&interrupted, &other, &in_use].into_iter().enumerate() {
        fs::create_dir(path).unwrap();
        fs::write(
            f.data.join(format!(".profile-copy-{n}.json")),
            serde_json::to_vec(path).unwrap(),
        )
        .unwrap();
    }
    f.change_path(Folder::Desktop, in_use);
    let held = Journal::open(&f.data).unwrap();
    assert!(f.job().run(Request::List).is_err());
    drop(held);
    let Response::List { incomplete, .. } = f.job().run(Request::List).unwrap() else {
        panic!("no list")
    };
    assert_eq!(incomplete, vec![interrupted.clone()]);
    assert!(interrupted.is_dir());
    assert!(other.is_dir());
}

#[test]
fn review_binds_the_account_and_stops_before_writing_an_unapproved_drive() {
    let f = Fixture::new();
    f.replies.lock().unwrap()["account"]["email"] = json!("alice@example.com");
    let plan = f.preview(&[Folder::Downloads]).unwrap();
    assert_eq!(plan.account, "alice@example.com");
    f.replies.lock().unwrap()["account"]["email"] = json!("bob@example.com");
    assert!(f.job().run(Request::Import(plan)).is_err());
    assert!(!f.calls.lock().unwrap().iter().any(|op| op == "create_folder"));
    f.assert_untouched();
}
