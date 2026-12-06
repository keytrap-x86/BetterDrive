# Changelog

What changed in each version of BetterDrive. The release notes on GitHub are
taken from this file.

## [0.2.0]

### Added
- New app icon and glacial cyan-cobalt palette across macOS, Windows, and Linux.
- Subtle, interruptible animations for inline disclosures (*Excluded files*, *Bandwidth limits*, *Choose folders*), confirmation notices, device-code reveal, and first-run setup — respecting the OS Reduce Motion setting live on macOS, Windows, and Linux.
- Virtualized scrolling for the Recent Activity list and top-level folder picker so large histories and drives stay responsive.
- Keyboard shortcuts (`Cmd/Ctrl+1`–`6`, `Cmd/Ctrl+P`, `Cmd/Ctrl+R`, `Cmd/Ctrl+0`, `Cmd/Ctrl+Q`), Activity filters (*All* / *Errors* and per-account), inline confirmation before removing a folder or downloading all files, and one-click *Copy diagnostics* on the About page.

### Changed
- Redesigned desktop layout with calmer neutral chrome, collapsed *Transfer rules* summaries, clearer first-run setup guidance, and wider sidebar spacing for French and English labels.

### Fixed
- Hardened SQLite, HTTP/Graph, FUSE, Cloud Files, FFI, and macOS File Provider internals (atomicity, timeout/retry safety, symlink/path checks, and zero Clippy warnings across the workspace).
- Spinners rotate at constant linear speed and show a clear loading label under Reduce Motion.

## [0.1.6]

### Added
- The About page says what the update check is doing: checking, up to date,
  downloading, waiting for the transfers in progress, or why it failed.
- Releases have one file per platform, named
  `BetterDrive-<version>-<system>-<architecture>`, and the Mac app comes as a
  disk image.

### Fixed
- Windows: the Status column and the cloud icons show the first time a folder
  is opened, not only after leaving it and coming back.
- A click on "Check for updates" installs a downloaded update right away
  instead of waiting for a quiet moment.

## [0.1.4]

### Added
- Windows and Linux: updates install themselves. The download is checked
  against the SHA-256 published with the release.
- Adding a SharePoint library asks for the folder's name and where it goes.

### Fixed
- Windows: a SharePoint library read with an account that already has its
  OneDrive folder gets its own folder instead of sharing that one's
  registration.
- Nothing is read from OneDrive before the first sync is started.

## [0.1.2]

### Added
- The "Sync" button of a SharePoint library adds it with its own folder
  (Windows and Linux).

## [0.1.1]

### Added
- Several accounts on one computer, each with its own named folder.
- Activity page: what is in progress, file by file, and what happened.
- The first sync starts on a click, with its progress shown.
- Windows and Linux apps, with installers.
