//! Linux adapter: shows a drive as an on-demand folder, through FUSE.
//!
//! The folder is a mount point: nothing in it takes disk space until it is
//! read. A [`Source`](bd_cloudfiles::Source) says what each folder contains
//! and gives the bytes of a file when a program reads them; what was read
//! stays in a cache that can be emptied at any time.
//!
//! Changes made in the folder are put to the source before they happen:
//! one that it refuses fails with "permission denied" in the program that
//! tried it. New and modified files are sent once they have settled.
//!
//! The helpers below build everywhere; `mount` exists on Linux only.

#[cfg(target_os = "linux")]
mod cache;
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod mount;
#[cfg(target_os = "linux")]
pub use cache::ItemStatus;
#[cfg(target_os = "linux")]
pub use mount::{mount, release, Mount, Options};

/// Is this the name of a working file that programs create beside the file
/// they edit (lock files, swap files, files written before a rename)? Such
/// files stay on this computer.
pub fn is_scratch(name: &str) -> bool {
    name.starts_with(".goutputstream-")
        || name.starts_with(".~lock.")
        || name.starts_with(".#")
        || name.starts_with(".nfs")
        || name.starts_with(".fuse_hidden")
        || name.starts_with(".Trash-")
        || name.starts_with(".trash-")
        || name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with(".swo")
        || name.ends_with(".part")
        || name.ends_with(".crdownload")
        || name.ends_with(".betterdrive-move")
        || name == "4913"
        || name == ".directory"
}

/// Is this the name of a program that reads every file it finds to index it
/// (desktop search, `locate`)? Left alone, such a program would download the
/// whole drive; it only gets the files that are already on this computer.
pub fn is_indexer(program: &str) -> bool {
    // The kernel keeps the first 15 characters of a program's name.
    const INDEXERS: [&str; 9] = [
        "baloo_file",
        "baloo_file_extr",
        "tracker-extract",
        "tracker-miner-f",
        "localsearch-3",
        "localsearch-ext",
        "recollindex",
        "updatedb",
        "plocate",
    ];
    INDEXERS.iter().any(|known| program.starts_with(known))
}

/// The name under which a modification is kept when OneDrive holds another
/// one: `report (conflict).txt`, then `report (conflict 2).txt`.
pub fn conflict_name(name: &str, n: u32) -> String {
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    if n <= 1 {
        format!("{stem} (conflict){extension}")
    } else {
        format!("{stem} (conflict {n}){extension}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn working_files_of_programs_are_recognised() {
        for name in [
            ".goutputstream-AB12CD",
            ".~lock.report.odt#",
            "notes.txt~",
            ".notes.txt.swp",
            "4913",
        ] {
            assert!(is_scratch(name), "{name}");
        }
        for name in ["report.odt", "swp", "part", "a~b.txt"] {
            assert!(!is_scratch(name), "{name}");
        }
    }

    #[test]
    fn indexers_are_recognised_by_their_program_name() {
        assert!(is_indexer("baloo_file_extr"));
        assert!(is_indexer("tracker-miner-f"));
        assert!(is_indexer("updatedb.plocat"));
        assert!(!is_indexer("nautilus"));
        assert!(!is_indexer("cat"));
    }

    #[test]
    fn a_conflict_keeps_the_extension() {
        assert_eq!(conflict_name("report.txt", 1), "report (conflict).txt");
        assert_eq!(conflict_name("report.tar.gz", 2), "report.tar (conflict 2).gz");
        assert_eq!(conflict_name("Makefile", 1), "Makefile (conflict)");
        assert_eq!(conflict_name(".profile", 3), ".profile (conflict 3)");
    }
}
