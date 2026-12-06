//! Moving from the official OneDrive app: what the setup proposes, from what
//! the host found on this computer.

use std::path::Path;

/// Is `path` the folder itself or somewhere inside it? Case is ignored, as
/// Windows and (by default) macOS do.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn is_inside(path: &Path, folder: &Path) -> bool {
    let lower = |p: &Path| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    };
    let (path, folder) = (lower(path), lower(folder));
    !folder.is_empty() && path.len() >= folder.len() && path[..folder.len()] == folder[..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_inside_its_folder_whatever_the_case() {
        let folder = Path::new("/Users/Sam/OneDrive");
        assert!(is_inside(Path::new("/users/sam/onedrive/Desktop"), folder));
        assert!(is_inside(folder, folder));
        assert!(!is_inside(Path::new("/Users/Sam/OneDrive - Work/Desktop"), folder));
        assert!(!is_inside(Path::new("/Users/Sam"), folder));
        assert!(!is_inside(Path::new("/Users/Sam/Desktop"), Path::new("")));
    }
}
