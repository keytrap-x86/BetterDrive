# Engine rules

When in doubt, both versions are kept; nothing is deleted permanently (files
removed from the folder go to a BetterDrive trash).

| Situation | Result |
| --- | --- |
| Modified on one side only | Propagated to the other |
| Modified on both sides, same content | Nothing to do |
| Modified on both sides, different content | The server version keeps the name, the local version becomes `name (conflict PC).ext` |
| Modified on one side, deleted on the other | The modified version survives |
| New file in a folder deleted on the other side | The folder is recreated with that file |
| Folder renamed or moved on the server | Renamed locally, without downloading again |
| File or folder renamed or moved locally | A single “move” on the server: same item (history, shares), no upload or deletion |
| Renamed on both sides | The server wins |
| Renamed locally to a name already taken on the server | Both are kept, the local item takes a conflict name |
| Name refused by OneDrive (`" * : < > ? / \ \|`, leading or trailing space, trailing dot, `CON`, `.lock`, `_vti_`, more than 255 characters, path longer than 400) | Reported with the reason, left in place, never renamed; the rest continues |
| Renamed locally to a refused name | Reported; the server keeps the old name |
| Two names that differ only by case | The second is reported, neither is overwritten |
| `desktop.ini`, `.DS_Store`, `Thumbs.db`, `*.tmp`, `~$*` | Ignored, like the official client |
| Identical file already present on both sides | Adopted without a transfer (taking over an existing folder) |

A random test (`crates/bd-sync/tests/engine.rs`) applies random changes on
both sides, syncs, then checks that both trees are identical and that no new
content disappeared. `BD_SEEDS=50000` for a long run.

A local rename is recognised through the system's file identifier (inode on
Unix, NTFS file index on Windows). When it cannot be (identifier unavailable,
file modified and renamed between two scans), it falls back to a creation
followed by a deletion. Within one pass, uploads and moves always go out before
server-side deletions: the server is never without a copy of the file, and the
old item goes to the OneDrive recycle bin (recoverable).

Known limits: the disk is scanned in full on each pass; names only the server
refuses (`forms` at the root of a SharePoint library, `#` and `%` with old
tenant settings) are not reported cleanly yet.
