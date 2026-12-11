//! JSON format of `driveItem: delta`. Only the useful fields are deserialized.

use bd_model::{DeltaPage, RemoteChange, RemoteItem};
use serde::Deserialize;

#[derive(Deserialize)]
struct WirePage {
    #[serde(default)]
    value: Vec<WireItem>,
    #[serde(rename = "@odata.nextLink")]
    next_link: Option<String>,
    #[serde(rename = "@odata.deltaLink")]
    delta_link: Option<String>,
}

#[derive(Deserialize)]
struct WireItem {
    id: String,
    // Absent for a deletion on OneDrive for Business.
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(rename = "eTag")]
    etag: Option<String>,
    #[serde(rename = "cTag")]
    ctag: Option<String>,
    #[serde(rename = "lastModifiedDateTime")]
    modified: Option<String>,
    #[serde(rename = "parentReference")]
    parent: Option<WireParent>,
    folder: Option<WireFolder>,
    file: Option<WireFile>,
    deleted: Option<serde::de::IgnoredAny>,
    root: Option<serde::de::IgnoredAny>,
    /// Present on a OneNote notebook (`{"type": "oneNote"}`), in addition to `folder`.
    package: Option<serde::de::IgnoredAny>,
    /// Present when the item is shared with others.
    shared: Option<serde::de::IgnoredAny>,
    /// SharePoint publication / check-out state (`level: "checkout"`, `checkedOutBy`).
    publication: Option<WirePublication>,
    /// Present on OneDrive shortcuts and `sharedWithMe` entries pointing into another drive.
    #[serde(rename = "remoteItem")]
    remote_item: Option<WireRemoteItem>,
}

#[derive(Deserialize)]
struct WireRemoteItem {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(rename = "parentReference")]
    parent: Option<WireParent>,
    folder: Option<WireFolder>,
    file: Option<WireFile>,
    package: Option<serde::de::IgnoredAny>,
    shared: Option<serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct WirePublication {
    #[serde(default)]
    level: Option<String>,
    #[serde(rename = "checkedOutBy")]
    checked_out_by: Option<WireIdentitySet>,
}

#[derive(Deserialize)]
struct WireIdentitySet {
    user: Option<WireUserIdentity>,
}

#[derive(Deserialize)]
struct WireUserIdentity {
    email: Option<String>,
    id: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct WireFolder {
    #[serde(rename = "childCount", default)]
    child_count: Option<u64>,
}

#[derive(Deserialize)]
struct WireParent {
    id: Option<String>,
    #[serde(rename = "driveId")]
    drive_id: Option<String>,
}

#[derive(Deserialize)]
struct WireFile {
    hashes: Option<WireHashes>,
}

#[derive(Deserialize)]
struct WireHashes {
    #[serde(rename = "quickXorHash")]
    quick_xor: Option<String>,
}

fn to_item(it: WireItem) -> RemoteItem {
    let is_root = it.root.is_some();
    let checked_out_by = it.publication.and_then(|p| {
        if p.level.as_deref().is_some_and(|l| l.eq_ignore_ascii_case("checkout")) {
            let who = p.checked_out_by.and_then(|set| set.user).and_then(|u| {
                u.email
                    .filter(|s| !s.is_empty())
                    .or_else(|| u.id.filter(|s| !s.is_empty()))
                    .or_else(|| u.display_name.filter(|s| !s.is_empty()))
            });
            // Even if Graph omits checkedOutBy details, preserve a sentinel so checkout state is known.
            Some(who.unwrap_or_else(|| "checked_out".to_owned()))
        } else {
            None
        }
    });
    let (
        remote_drive_id,
        remote_item_id,
        remote_is_folder,
        remote_size,
        remote_hash,
        remote_package,
        remote_shared,
        remote_name,
    ) = match it.remote_item {
        Some(ri) => (
            ri.parent.and_then(|p| p.drive_id).filter(|s| !s.is_empty()),
            ri.id.filter(|s| !s.is_empty()),
            ri.folder.is_some(),
            ri.size,
            ri.file.and_then(|f| f.hashes).and_then(|h| h.quick_xor),
            ri.package.is_some(),
            ri.shared.is_some(),
            ri.name.filter(|s| !s.is_empty()),
        ),
        None => (None, None, false, None, None, false, false, None),
    };
    let is_folder = it.folder.is_some() || is_root || remote_is_folder;
    let size = it.size.filter(|&s| s > 0).or(remote_size).unwrap_or(0);
    let name = it.name.filter(|s| !s.is_empty()).or(remote_name).unwrap_or_default();
    let quick_xor_hash = it.file.and_then(|f| f.hashes).and_then(|h| h.quick_xor).or(remote_hash);
    RemoteItem {
        // The root has no parent in our tree, even if Graph gives one.
        parent_id: if is_root { None } else { it.parent.and_then(|p| p.id) },
        name,
        is_folder,
        size,
        etag: it.etag,
        ctag: it.ctag,
        quick_xor_hash,
        modified: it.modified,
        package: it.package.is_some() || remote_package,
        shared: it.shared.is_some() || remote_shared,
        checked_out_by,
        remote_drive_id,
        remote_item_id,
        id: it.id,
    }
}

/// A single `driveItem`, as returned after an upload or a creation.
pub fn parse_item(body: &[u8]) -> Result<RemoteItem, serde_json::Error> {
    Ok(to_item(serde_json::from_slice(body)?))
}

/// A paged collection of `driveItem` objects, as returned by `/children` or `/sharedWithMe`.
pub fn parse_items_page(body: &[u8]) -> Result<(Vec<RemoteItem>, Option<String>), serde_json::Error> {
    let page: WirePage = serde_json::from_slice(body)?;
    let items = page
        .value
        .into_iter()
        .filter(|it| it.deleted.is_none())
        .map(to_item)
        .collect();
    Ok((items, page.next_link))
}

/// Page of folder children paired with whether each folder reports `childCount == 0`,
/// plus an optional `@odata.nextLink`.
pub type ChildrenPage = (Vec<(RemoteItem, bool)>, Option<String>);

/// Like [`parse_items_page`], also returning whether each folder reports `childCount == 0`
/// so lazy indexing can immediately mark empty folders as loaded with zero extra HTTP calls.
pub fn parse_children_page(body: &[u8]) -> Result<ChildrenPage, serde_json::Error> {
    let page: WirePage = serde_json::from_slice(body)?;
    let items = page
        .value
        .into_iter()
        .filter(|it| it.deleted.is_none())
        .map(|it| {
            let empty_folder = it.folder.as_ref().and_then(|f| f.child_count) == Some(0);
            (to_item(it), empty_folder)
        })
        .collect();
    Ok((items, page.next_link))
}

pub fn parse_delta_page(body: &[u8]) -> Result<DeltaPage, serde_json::Error> {
    let page: WirePage = serde_json::from_slice(body)?;
    let mut changes = Vec::with_capacity(page.value.len());
    for it in page.value {
        if it.deleted.is_some() {
            changes.push(RemoteChange::Deleted { id: it.id });
            continue;
        }
        changes.push(RemoteChange::Upsert(to_item(it)));
    }
    Ok(DeltaPage {
        changes,
        next_link: page.next_link,
        delta_link: page.delta_link,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_files_folders_root_and_deletions() {
        let body = br#"{
          "value": [
            {"id":"R","name":"root","root":{},"folder":{"childCount":2},
             "parentReference":{"driveId":"d","id":"X"}},
            {"id":"F","name":"Docs","folder":{"childCount":1},"parentReference":{"id":"R"},"eTag":"e1"},
            {"id":"A","name":"a.txt","size":42,"cTag":"c1","lastModifiedDateTime":"2026-01-02T03:04:05Z",
             "file":{"mimeType":"text/plain","hashes":{"quickXorHash":"AAAA"}},"parentReference":{"id":"F"}},
            {"id":"N","name":"Carnet","size":72374,"folder":{"childCount":3},"package":{"type":"oneNote"},
             "parentReference":{"id":"F"}},
            {"id":"Z","deleted":{"state":"deleted"}}
          ],
          "@odata.nextLink":"https://graph.microsoft.com/next"
        }"#;
        let page = parse_delta_page(body).unwrap();
        assert_eq!(page.changes.len(), 5);
        match &page.changes[3] {
            RemoteChange::Upsert(n) => assert!(n.package && n.is_folder, "OneNote notebook: folder and package"),
            _ => panic!(),
        }
        assert_eq!(page.next_link.as_deref(), Some("https://graph.microsoft.com/next"));
        assert!(page.delta_link.is_none());
        match &page.changes[0] {
            RemoteChange::Upsert(r) => assert!(r.is_folder && r.parent_id.is_none()),
            _ => panic!(),
        }
        match &page.changes[2] {
            RemoteChange::Upsert(a) => {
                assert_eq!(a.size, 42);
                assert_eq!(a.quick_xor_hash.as_deref(), Some("AAAA"));
                assert_eq!(a.parent_id.as_deref(), Some("F"));
                assert!(!a.is_folder);
            }
            _ => panic!(),
        }
        assert_eq!(page.changes[4], RemoteChange::Deleted { id: "Z".into() });
    }

    #[test]
    fn last_page_carries_delta_link() {
        let page = parse_delta_page(br#"{"value":[],"@odata.deltaLink":"dl"}"#).unwrap();
        assert_eq!(page.delta_link.as_deref(), Some("dl"));
    }

    #[test]
    fn parses_shared_facet() {
        let body = br#"{
          "value": [
            {"id":"S","name":"shared.docx","file":{},"shared":{"scope":"organization"},"parentReference":{"id":"R"}},
            {"id":"P","name":"private.docx","file":{},"parentReference":{"id":"R"}}
          ]
        }"#;
        let page = parse_delta_page(body).unwrap();
        match &page.changes[0] {
            RemoteChange::Upsert(s) => assert!(s.shared),
            _ => panic!(),
        }
        match &page.changes[1] {
            RemoteChange::Upsert(p) => assert!(!p.shared),
            _ => panic!(),
        }
    }

    #[test]
    fn parses_publication_checkout_facet() {
        let body = br#"{
          "value": [
            {"id":"C1","name":"locked.docx","file":{},"publication":{"level":"checkout","checkedOutBy":{"user":{"email":"bob@contoso.com","displayName":"Bob"}}},"parentReference":{"id":"R"}},
            {"id":"C2","name":"published.docx","file":{},"publication":{"level":"published"},"parentReference":{"id":"R"}}
          ]
        }"#;
        let page = parse_delta_page(body).unwrap();
        match &page.changes[0] {
            RemoteChange::Upsert(c1) => assert_eq!(c1.checked_out_by.as_deref(), Some("bob@contoso.com")),
            _ => panic!(),
        }
        match &page.changes[1] {
            RemoteChange::Upsert(c2) => assert_eq!(c2.checked_out_by, None),
            _ => panic!(),
        }
    }

    #[test]
    fn parses_remote_item_folder_and_file_shortcuts() {
        let body = br#"{
          "value": [
            {
              "id": "SHORTCUT_DIR",
              "name": "Team Docs",
              "size": 0,
              "parentReference": {"id": "R"},
              "remoteItem": {
                "id": "TARGET_DIR",
                "name": "Team Docs",
                "size": 4096,
                "folder": {"childCount": 3},
                "shared": {"scope": "organization"},
                "parentReference": {"driveId": "b!OWNER_DRIVE", "id": "OWNER_ROOT"}
              }
            },
            {
              "id": "SHORTCUT_FILE",
              "name": "Spec.pdf",
              "size": 0,
              "parentReference": {"id": "R"},
              "remoteItem": {
                "id": "TARGET_FILE",
                "size": 12345,
                "file": {"mimeType": "application/pdf", "hashes": {"quickXorHash": "Q123"}},
                "shared": {"scope": "users"},
                "parentReference": {"driveId": "b!OWNER_DRIVE", "id": "TARGET_DIR"}
              }
            }
          ]
        }"#;
        let page = parse_delta_page(body).unwrap();
        assert_eq!(page.changes.len(), 2);
        match &page.changes[0] {
            RemoteChange::Upsert(dir) => {
                assert!(dir.is_folder, "folder shortcut must be treated as a folder");
                assert!(dir.is_remote_shortcut());
                assert_eq!(dir.remote_drive_id.as_deref(), Some("b!OWNER_DRIVE"));
                assert_eq!(dir.remote_item_id.as_deref(), Some("TARGET_DIR"));
                assert_eq!(dir.size, 4096);
                assert!(dir.shared);
            }
            _ => panic!(),
        }
        match &page.changes[1] {
            RemoteChange::Upsert(file) => {
                assert!(!file.is_folder);
                assert!(file.is_remote_shortcut());
                assert_eq!(file.remote_drive_id.as_deref(), Some("b!OWNER_DRIVE"));
                assert_eq!(file.remote_item_id.as_deref(), Some("TARGET_FILE"));
                assert_eq!(file.size, 12345);
                assert_eq!(file.quick_xor_hash.as_deref(), Some("Q123"));
                assert!(file.shared);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn parses_shared_with_me_items_page() {
        let body = br#"{
          "value": [
            {
              "id": "SWM1",
              "name": "External Project",
              "remoteItem": {
                "id": "EXT_FOLDER",
                "folder": {"childCount": 2},
                "shared": {"scope": "users"},
                "parentReference": {"driveId": "DRIVE_EXT"}
              }
            }
          ],
          "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/drive/sharedWithMe?$skiptoken=abc"
        }"#;
        let (items, next) = parse_items_page(body).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].is_folder);
        assert!(items[0].shared);
        assert_eq!(items[0].remote_drive_id.as_deref(), Some("DRIVE_EXT"));
        assert_eq!(items[0].remote_item_id.as_deref(), Some("EXT_FOLDER"));
        assert_eq!(
            next.as_deref(),
            Some("https://graph.microsoft.com/v1.0/me/drive/sharedWithMe?$skiptoken=abc")
        );
    }

    #[test]
    fn parses_children_page_with_empty_folder_detection() {
        let body = br#"{
          "value": [
            {
              "id": "DIR_EMPTY",
              "name": "Empty",
              "folder": {"childCount": 0},
              "parentReference": {"id": "ROOT"}
            },
            {
              "id": "DIR_FULL",
              "name": "Projects",
              "folder": {"childCount": 14},
              "parentReference": {"id": "ROOT"}
            },
            {
              "id": "FILE_1",
              "name": "notes.txt",
              "size": 128,
              "file": {"hashes": {"quickXorHash": "Q123"}},
              "parentReference": {"id": "ROOT"}
            }
          ],
          "@odata.nextLink": "https://graph.microsoft.com/v1.0/me/drive/items/ROOT/children?$skiptoken=p2"
        }"#;
        let (items, next) = parse_children_page(body).unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].0.id, "DIR_EMPTY");
        assert!(items[0].0.is_folder);
        assert!(items[0].1, "childCount == 0 must be marked empty");
        assert_eq!(items[1].0.id, "DIR_FULL");
        assert!(items[1].0.is_folder);
        assert!(!items[1].1, "childCount > 0 must not be marked empty");
        assert_eq!(items[2].0.id, "FILE_1");
        assert!(!items[2].0.is_folder);
        assert!(!items[2].1);
        assert_eq!(
            next.as_deref(),
            Some("https://graph.microsoft.com/v1.0/me/drive/items/ROOT/children?$skiptoken=p2")
        );
    }
}
