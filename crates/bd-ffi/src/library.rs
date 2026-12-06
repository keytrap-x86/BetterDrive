//! SharePoint libraries: the "Sync" button of a library opens an
//! `odopen://sync?…` link that names the site and the library. A library is
//! served like one more account: its own data folder, its own folder on the
//! computer, signed in as the work account that opened the link.

use std::path::{Path, PathBuf};

use bd_model::AccountKind;
use bd_store::Store;
use serde::{Deserialize, Serialize};

use crate::profiles;

/// In the data folder of an account that is a library.
pub const FILE: &str = "library.json";
/// In the app's data folder: a link another copy of the app was started with.
const PENDING_FILE: &str = "pending-link";

/// What a "Sync" link says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncLink {
    /// `contoso.sharepoint.com`
    pub host: String,
    pub web_url: String,
    pub site_id: String,
    pub web_id: String,
    pub list_id: String,
    /// Title of the site, then of the library, as SharePoint shows them.
    pub site: String,
    pub library: String,
    /// The account the browser was signed in with.
    pub email: String,
}

impl SyncLink {
    /// `Site - Library`, the name OneDrive gives the folder.
    pub fn title(&self) -> String {
        match (self.site.is_empty(), self.library.is_empty()) {
            (false, false) => format!("{} - {}", self.site, self.library),
            (false, true) => self.site.clone(),
            _ => self.library.clone(),
        }
    }
}

/// Is this argument a "Sync" link?
pub fn is_link(text: &str) -> bool {
    text.get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("odopen:"))
}

fn guid(text: &str) -> Option<String> {
    let id = text.trim().trim_start_matches('{').trim_end_matches('}').to_lowercase();
    let well_formed = id.len() == 36
        && id.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    well_formed.then_some(id)
}

/// Reads a "Sync" link. `None` for anything that does not name a library of
/// a SharePoint site reached over https.
pub fn parse(link: &str) -> Option<SyncLink> {
    if !is_link(link) {
        return None;
    }
    let url = url::Url::parse(link.trim()).ok()?;
    let value = |wanted: &str| {
        url.query_pairs()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    };
    let web = url::Url::parse(&value("webUrl")).ok()?;
    if web.scheme() != "https" {
        return None;
    }
    Some(SyncLink {
        host: web.host_str()?.to_lowercase(),
        web_url: web.as_str().trim_end_matches('/').to_owned(),
        site_id: guid(&value("siteId"))?,
        web_id: guid(&value("webId"))?,
        list_id: guid(&value("listId"))?,
        site: value("webTitle"),
        library: value("listTitle"),
        email: value("userEmail").to_lowercase(),
    })
}

/// The library an account's data folder is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Library {
    /// The drive of the library in Microsoft Graph.
    pub drive_id: String,
    pub list_id: String,
    pub title: String,
    pub web_url: String,
    /// The account it is read as.
    pub email: String,
    /// Profile number of the owning work account whose `token.json` is shared
    /// (avoiding duplicate copies that race on refresh-token rotation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_profile: Option<u32>,
}

/// The library of this data folder; `None` for a OneDrive.
pub fn load(data_dir: &Path) -> Option<Library> {
    serde_json::from_slice(&std::fs::read(data_dir.join(FILE)).ok()?).ok()
}

/// Resolves the `token.json` path for `data_dir`. SharePoint libraries share
/// their owning work account's `token.json` (serialized via `token.json.lock`)
/// instead of keeping a stale copy that races on refresh-token rotation.
pub fn token_path(data_dir: &Path) -> PathBuf {
    if let Some(lib) = load(data_dir) {
        let shared = profiles::shared_dir(data_dir);
        if let Some(num) = lib.account_profile {
            let parent = if num <= 1 {
                shared.clone()
            } else {
                shared.join(profiles::ACCOUNTS_DIR).join(num.to_string())
            };
            let candidate = parent.join("token.json");
            if candidate.exists() {
                return candidate;
            }
        }
        // Fallback for libraries created before `account_profile` existed: match by email.
        if !lib.email.is_empty() {
            for dir in profiles::all(&shared) {
                if dir == data_dir || load(&dir).is_some() {
                    continue;
                }
                let ok_email = std::fs::read(dir.join(crate::ACCOUNT_FILE))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| v["email"].as_str().map(str::to_owned))
                    .is_some_and(|e| e.eq_ignore_ascii_case(&lib.email));
                if ok_email && dir.join("token.json").exists() {
                    return dir.join("token.json");
                }
            }
        }
    }
    data_dir.join("token.json")
}

/// The data folder that already serves this library, if one does.
pub fn find(root: &Path, list_id: &str) -> Option<PathBuf> {
    profiles::all(root)
        .into_iter()
        .find(|dir| load(dir).is_some_and(|library| library.list_id == list_id))
}

/// Makes the data folder of a library: signed in as the account of
/// `account_dir`, with the drive already known. Nothing is read yet.
pub fn create(root: &Path, account_dir: &Path, library: &Library) -> Result<PathBuf, String> {
    let dir = profiles::add(root).map_err(|e| e.to_string())?;
    let mut library = library.clone();
    library.account_profile = Some(profiles::number(account_dir));
    let made = (|| -> Result<(), String> {
        if !account_dir.join("token.json").exists() {
            return Err("the owning account is not signed in".into());
        }
        let json = serde_json::to_vec_pretty(&library).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(FILE), json).map_err(|e| e.to_string())?;
        // Shown before anything is read from the network.
        let shown =
            serde_json::json!({ "name": library.title, "email": library.email, "driveType": "documentLibrary" });
        std::fs::write(dir.join(crate::ACCOUNT_FILE), shown.to_string()).map_err(|e| e.to_string())?;
        let store = Store::open(&dir.join("state.db")).map_err(|e| e.to_string())?;
        let account = store
            .upsert_account(AccountKind::Business, None, &library.email)
            .map_err(|e| e.to_string())?;
        store
            .upsert_drive(account, &library.drive_id)
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    match made {
        Ok(()) => Ok(dir),
        Err(e) => {
            let _ = profiles::remove(&dir);
            Err(e)
        }
    }
}

/// Leaves a link for the copy of the app that runs (or is about to).
pub fn leave(root: &Path, link: &str) {
    let _ = std::fs::create_dir_all(root);
    let _ = std::fs::write(root.join(PENDING_FILE), link.trim());
}

/// The link left by [`leave`], once.
pub fn take(root: &Path) -> Option<String> {
    let path = root.join(PENDING_FILE);
    let link = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    Some(link).filter(|link| !link.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "odopen://sync/?userEmail=Sam%40contoso.com&siteId=%7B11111111-2222-3333-4444-555555555555%7D&webId=%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D&webTitle=Team%20Space&webTemplate=64&webUrl=https%3A%2F%2Fcontoso.sharepoint.com%2Fsites%2Fteam&onPrem=0&libraryType=3&listId=%7B99999999-8888-7777-6666-555555555555%7D&listTitle=Documents&scope=OPENLIST&version=1";

    #[test]
    fn a_sync_link_names_the_library() {
        let link = parse(LINK).unwrap();
        assert_eq!(link.host, "contoso.sharepoint.com");
        assert_eq!(link.web_url, "https://contoso.sharepoint.com/sites/team");
        assert_eq!(link.site_id, "11111111-2222-3333-4444-555555555555");
        assert_eq!(link.web_id, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        assert_eq!(link.list_id, "99999999-8888-7777-6666-555555555555");
        assert_eq!(link.title(), "Team Space - Documents");
        assert_eq!(link.email, "sam@contoso.com");
    }

    #[test]
    fn anything_else_is_not_a_library() {
        assert!(parse("https://contoso.sharepoint.com/sites/team").is_none());
        assert!(parse("odopen://sync/?webUrl=https%3A%2F%2Fcontoso.sharepoint.com").is_none());
        // An id that could slip something else into a request is refused.
        assert!(parse(&LINK.replace("11111111-2222-3333-4444-555555555555", "x/../../me")).is_none());
        assert!(parse(&LINK.replace("https%3A", "http%3A")).is_none());
    }

    #[test]
    fn a_library_gets_its_own_data_folder() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(root.join("token.json"), b"{}").unwrap();
        let library = Library {
            drive_id: "b!drive".into(),
            list_id: "99999999-8888-7777-6666-555555555555".into(),
            title: "Team Space - Documents".into(),
            web_url: "https://contoso.sharepoint.com/sites/team".into(),
            email: "sam@contoso.com".into(),
            account_profile: None,
        };
        let dir = create(root, root, &library).unwrap();
        assert_eq!(dir, root.join("accounts").join("2"));
        let mut expected = library.clone();
        expected.account_profile = Some(1);
        assert_eq!(load(&dir), Some(expected));
        assert_eq!(token_path(&dir), root.join("token.json"));
        assert!(!dir.join("token.json").exists(), "library shares parent token.json");
        assert!(load(root).is_none());
        assert_eq!(find(root, &library.list_id), Some(dir.clone()));
        let store = Store::open(&dir.join("state.db")).unwrap();
        assert_eq!(store.list_drives().unwrap().len(), 1);

        leave(root, LINK);
        assert_eq!(take(root).as_deref(), Some(LINK));
        assert!(take(root).is_none());
    }
}
