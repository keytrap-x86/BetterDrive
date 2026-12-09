//! Several accounts on one computer: one data folder per account.
//!
//! The first account lives in the app's data folder itself, as it always
//! did. Each further account gets `accounts/<number>/` inside it, with its
//! own database, sign-in, write folder and folder name. What belongs to the
//! app rather than to an account (preferences, the activity journal) stays
//! in the first folder, which is the "shared" one.

use std::path::{Path, PathBuf};

/// Sub-folder of the app's data folder that holds the further accounts.
pub const ACCOUNTS_DIR: &str = "accounts";

/// The app's data folder, from the data folder of any account.
pub fn shared_dir(data_dir: &Path) -> PathBuf {
    match data_dir.parent() {
        Some(parent) if parent.file_name().is_some_and(|name| name == ACCOUNTS_DIR) && number(data_dir) > 1 => {
            parent.parent().unwrap_or(data_dir).to_owned()
        }
        _ => data_dir.to_owned(),
    }
}

/// 1 for the first account, then the number in `accounts/<number>`.
pub fn number(data_dir: &Path) -> u32 {
    let in_accounts = data_dir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == ACCOUNTS_DIR);
    let numbered = data_dir
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.parse::<u32>().ok())
        .filter(|&n| n > 1);
    match (in_accounts, numbered) {
        (true, Some(n)) => n,
        _ => 1,
    }
}

/// The data folder of every account, the first one first.
pub fn all(root: &Path) -> Vec<PathBuf> {
    let mut further: Vec<(u32, PathBuf)> = std::fs::read_dir(root.join(ACCOUNTS_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .map(|path| (number(&path), path))
        .filter(|(n, _)| *n > 1)
        .collect();
    further.sort();
    std::iter::once(root.to_owned())
        .chain(further.into_iter().map(|(_, path)| path))
        .collect()
}

/// Makes the data folder of one more account.
pub fn add(root: &Path) -> std::io::Result<PathBuf> {
    let next = all(root).iter().map(|dir| number(dir)).max().unwrap_or(1) + 1;
    let accounts = root.join(ACCOUNTS_DIR);
    bd_model::private_fs::create_private_dir_all(&accounts)?;
    let dir = accounts.join(next.to_string());
    bd_model::private_fs::create_private_dir_all(&dir)?;
    Ok(dir)
}

/// Forgets a further account: its database, sign-in and settings. Nothing
/// changes on OneDrive. The first account's folder is the app's: refused.
pub fn remove(data_dir: &Path) -> std::io::Result<()> {
    if number(data_dir) == 1 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the first account's folder holds the app's data",
        ));
    }
    std::fs::remove_dir_all(data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_further_account_has_its_folder() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        assert_eq!(all(root), vec![root.to_owned()]);
        assert_eq!((number(root), shared_dir(root)), (1, root.to_owned()));

        let second = add(root).unwrap();
        let third = add(root).unwrap();
        assert_eq!(second, root.join("accounts").join("2"));
        assert_eq!((number(&third), shared_dir(&third)), (3, root.to_owned()));
        assert_eq!(all(root), vec![root.to_owned(), second.clone(), third.clone()]);

        // A removed number is not reused while a later one exists.
        remove(&second).unwrap();
        assert_eq!(add(root).unwrap(), root.join("accounts").join("4"));
        assert!(remove(root).is_err());
        assert!(root.exists());

        // A folder that only looks like an account folder is its own.
        let other = root.join("accounts").join("notes");
        std::fs::create_dir_all(&other).unwrap();
        assert_eq!((number(&other), shared_dir(&other)), (1, other.clone()));
        assert_eq!(all(root).len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn added_profile_dirs_are_0700_without_touching_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = tempfile::tempdir().unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let data_dir = parent.path().join("BetterDrive");
        bd_model::private_fs::create_private_dir_all(&data_dir).unwrap();

        let second = add(&data_dir).unwrap();
        let accounts_dir = data_dir.join(ACCOUNTS_DIR);

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(parent.path()),
            0o755,
            "parent dir above data_dir must not be modified"
        );
        assert_eq!(mode(&data_dir) & 0o077, 0);
        assert_eq!(mode(&accounts_dir) & 0o077, 0);
        assert_eq!(mode(&second) & 0o077, 0);
    }
}
