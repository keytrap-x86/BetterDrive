# Changelog

What changed in each version of BetterDrive. The release notes on GitHub are
taken from this file.

## [0.1.7]

### Fixed
- Windows: the app starts on a fresh Windows. It no longer needs the
  Microsoft C runtime (VCRUNTIME140.dll) to be installed.
- Windows: folders are filled in the background before they are opened
  (names, sizes and dates only), so the Status column and the cloud icons
  show on the first visit.
- "Quit BetterDrive" closes the window at once, even while a large folder is
  being read.
- Windows: the notification area icon is put back whenever it is missing
  while the app runs, and Quit never leaves the app running without it.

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
