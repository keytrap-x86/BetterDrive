//! Preferences through the bridge: folders left out of this computer,
//! excluded names, and unlinking. One test, in its own process: the
//! preferences in force are shared by the whole process.

use bd_ffi::Bridge;
use bd_model::{AccountKind, RemoteChange, RemoteItem};
use bd_store::Store;
use serde_json::{json, Value};

fn item(id: &str, parent: Option<&str>, name: &str, folder: bool) -> RemoteChange {
    RemoteChange::Upsert(RemoteItem {
        id: id.into(),
        parent_id: parent.map(Into::into),
        name: name.into(),
        is_folder: folder,
        size: 7,
        etag: Some(format!("e-{id}")),
        ctag: None,
        quick_xor_hash: None,
        modified: None,
        package: false,
        shared: false,
        checked_out_by: None,
        remote_drive_id: None,
        remote_item_id: None,
    })
}

fn ask(bridge: &Bridge, request: Value) -> Value {
    serde_json::from_str(&bridge.call(&request.to_string())).unwrap()
}

fn names(reply: &Value) -> Vec<String> {
    let mut names: Vec<String> = reply["ok"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn preferences_change_what_the_bridge_shows_and_sends() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let account = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(account, "d").unwrap();
        store
            .apply_delta_page(
                drive,
                &[
                    item("R", None, "root", true),
                    item("D", Some("R"), "Docs", true),
                    item("P", Some("R"), "Pictures", true),
                    item("A", Some("D"), "a.txt", false),
                    item("B", Some("P"), "b.jpg", false),
                ],
                None,
                Some("end"),
            )
            .unwrap();
    }
    let bridge = Bridge::open(dir.path()).unwrap();

    // Defaults: everything is shown, nothing is paused or limited.
    let prefs = ask(&bridge, json!({"op": "prefs"}));
    assert_eq!(prefs["ok"]["paused"], false);
    assert_eq!(
        names(&ask(&bridge, json!({"op": "children", "parent": "R"}))),
        ["Docs", "Pictures"]
    );
    let folders = ask(&bridge, json!({"op": "top_folders"}));
    assert_eq!(folders["ok"].as_array().unwrap().len(), 2);
    assert!(folders["ok"].as_array().unwrap().iter().all(|f| f["shown"] == true));

    // Leaving Pictures out hides it and what it holds, and reports them as
    // gone to a system that already listed them.
    let anchor = ask(&bridge, json!({"op": "anchor"}))["ok"].as_i64().unwrap();
    let saved = ask(
        &bridge,
        json!({"op": "set_prefs", "prefs": {
            "hidden_folders": ["P"],
            "exclude": [" .lnk ", "*", "*.db-wal"],
            "upload_limit_kbps": 125
        }}),
    );
    assert_eq!(saved["ok"]["exclude"], json!(["*.lnk", "*.db-wal"]));
    assert_eq!(bd_graph::limits::get(), (0, 125 * 1024));
    assert_eq!(names(&ask(&bridge, json!({"op": "children", "parent": "R"}))), ["Docs"]);
    assert!(ask(&bridge, json!({"op": "item", "id": "B"}))["ok"].is_null());
    assert_eq!(ask(&bridge, json!({"op": "item", "id": "A"}))["ok"]["name"], "a.txt");
    let changes = ask(&bridge, json!({"op": "changes", "anchor": anchor}));
    let gone: Vec<&str> = changes["ok"]["deleted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        gone.contains(&"P") && gone.contains(&"B"),
        "hidden items not reported gone: {changes}"
    );
    let folders = ask(&bridge, json!({"op": "top_folders"}));
    let shown = folders["ok"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["shown"] == true)
        .count();
    assert_eq!(shown, 1);

    // An excluded name is never sent.
    let local = dir.path().join("shortcut.lnk");
    std::fs::write(&local, b"x").unwrap();
    let refused = ask(
        &bridge,
        json!({"op": "create_file", "parent": "D", "name": "shortcut.lnk", "src": local}),
    );
    assert_eq!(refused["code"], "ignored", "{refused}");

    // Showing the folder again brings it back.
    ask(&bridge, json!({"op": "set_prefs", "prefs": {}}));
    assert_eq!(
        names(&ask(&bridge, json!({"op": "children", "parent": "R"}))),
        ["Docs", "Pictures"]
    );
    assert_eq!(bd_graph::limits::get(), (0, 0));

    // Unlinking forgets the account and what was read from it.
    assert!(ask(&bridge, json!({"op": "sign_out"}))["error"].is_null());
    let status = ask(&bridge, json!({"op": "status"}));
    assert_eq!(status["ok"]["ready"], false);
    assert_eq!(ask(&bridge, json!({"op": "root"}))["code"], "not_signed_in");
    assert!(!dir.path().join("write-scope").exists());
    assert!(Store::open(&dir.path().join("state.db"))
        .unwrap()
        .list_drives()
        .unwrap()
        .is_empty());
}
