<p align="center">
  <img src="docs/icon.png" width="96" alt="BetterDrive">
</p>
<h1 align="center">BetterDrive</h1>
<p align="center">
  A lightweight OneDrive client for Windows, macOS and Linux, written in Rust.
</p>
<p align="center">
  <a href="https://github.com/keytrap-x86/BetterDrive/actions/workflows/ci.yml"><img src="https://github.com/keytrap-x86/BetterDrive/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="#licence"><img src="https://img.shields.io/badge/licence-MIT%20or%20Apache--2.0-blue" alt="Licence: MIT or Apache-2.0"></a>
  <a href="https://github.com/keytrap-x86/BetterDrive/releases/latest"><img src="https://img.shields.io/github/v/release/keytrap-x86/BetterDrive" alt="Latest release"></a>
</p>

<p align="center">
  <img src="docs/screenshots/sync-light.png" width="720" alt="The BetterDrive window: sync status, files on demand, excluded files, transfer limits">
</p>

BetterDrive shows your OneDrive in File Explorer and Finder, downloads files
when you open them, and stays small while doing it: about 30 MB of memory on a
drive of 67,000 files. The official client was measured at 2 to 4 GB on a
drive of over a million files, which is why this project exists. It is an
independent open-source project, not affiliated with Microsoft.

> [!IMPORTANT]
> BetterDrive is young. Reading is complete and safe to try next to the
> official client. Sending changes to OneDrive works, and is limited to one
> folder you choose until it has seen more use. See [Status](#status).

## Features

- **Files on demand.** The whole drive is listed at once; a file takes disk
  space only after it is opened. Free up space or download everything in one
  click (Windows, Linux), or per file from Finder (macOS).
- **Native integration.** Cloud Files API on Windows, File Provider on macOS:
  the folder, its status icons and its context menus are the system's own.
  On Linux the folder is a FUSE mount that every program and file manager sees.
- **Safe by default.** Read-only until you open a folder for writing. A change
  outside that folder is refused before any network call, and listed in the
  window with its reason. Nothing is ever renamed behind your back.
- **Several accounts.** A personal and a work account side by side, each with
  its own sign-in and its own folder, named as you like (Windows and Linux).
- **You see what happens.** The Activity page names each file being sent or
  downloaded and how far it is, says when Microsoft asks to wait and for how
  long, and keeps the list of what was done, refused or failed.
- **Settings you expect.** Pause, excluded names and extensions, download and
  upload limits, choice of folders shown on this computer, storage gauge,
  unlink this computer, notifications, launch at sign-in.
- **Moving from OneDrive.** The first-run setup finds the official app, takes
  over the settings it can read, stops it and keeps it from starting again.
  OneDrive stays installed and can be brought back from the About page.
- **Light.** One small engine in Rust, a SQLite database, no tree held in
  memory. The window is drawn with [GPUI](https://www.gpui.rs).
- **English and French**, light and dark, following the system.

<p align="center">
  <img src="docs/screenshots/setup-light.png" width="420" alt="First-run setup">
  <img src="docs/screenshots/account-dark.png" width="420" alt="Account page, dark appearance">
</p>

## Status

| | Windows 10/11 | macOS 13+ | Linux |
| --- | --- | --- | --- |
| Folder in the file manager, files on demand | Yes | Yes | Yes (FUSE) |
| Changes on OneDrive appear by themselves (10 s) | Yes | Yes | Yes |
| Create, modify, rename, move, delete (in the folder open for writing) | Yes | Yes | Yes |
| Pause, exclusions, transfer limits, choice of folders | Yes | Yes | Yes |
| Free up space, download all | Yes | From Finder | Yes |
| Status icons on files | Yes | Yes | No |
| Installer | Setup program, per user, silent install | Signed and notarised disk image | `.deb`, or an archive with a per-user installer |
| Updates | Installed by the app (checked against the release's SHA-256) | Installed by the app (Sparkle) | Installed by the app from the archive; the `.deb` is notified |
| Stop the OneDrive client already there, reversible | Yes | Quit only: its login item is yours to switch off | Yes (the open source `onedrive` client's service) |
| Code signing | Not signed yet | Developer ID, notarised | Not applicable |

Not there yet: writing anywhere on the drive without choosing a folder,
shared folders, sharing dialog, Office co-authoring handoff. SharePoint
libraries: the "Sync" button of a library adds it with its own folder on
Windows and Linux (not on the Mac yet).

What has been verified so far:

- macOS: used on a real personal account (reading, files on demand, writing in
  one folder, automatic updates).
- Windows: listing and files on demand on a real personal account; writing,
  refreshing and freeing space by automated tests against a real Cloud Files
  folder on the CI. The app window, the installer and the move from OneDrive
  build on the CI and have not been tried on a real PC yet.
- Linux: reading on demand, every kind of change, conflicts, working without
  network and restarts by automated tests on a real FUSE mount, in front of a
  simulated OneDrive. Not tried against a real account yet, and the tray icon
  has not been seen on a real desktop.
- Work and school accounts use the same code and have not been tested.

## Install

Take the file for your computer from the
[latest release](https://github.com/keytrap-x86/BetterDrive/releases/latest).
BetterDrive updates itself afterwards.

| Your computer | File |
| --- | --- |
| Mac (Apple silicon or Intel) | `BetterDrive-x.y.z-macos-universal.dmg` |
| Windows 10 or 11 (Intel or AMD) | `BetterDrive-x.y.z-windows-x64-setup.exe` |
| Windows on ARM | `BetterDrive-x.y.z-windows-arm64-setup.exe` |
| Linux, any distribution | `BetterDrive-x.y.z-linux-x86_64.tar.gz` |
| Debian or Ubuntu | `BetterDrive-x.y.z-linux-amd64.deb` |

**Windows.** Run the setup program. It installs for the current user,
without administrator rights, and is not code-signed yet: Windows SmartScreen
warns on first run. For a fleet (Intune and the like):

```
BetterDrive-x.y.z-windows-x64-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
```

**Linux.** Debian, Ubuntu and relatives: `sudo apt install ./BetterDrive-x.y.z-linux-amd64.deb`
(updated by hand). Any distribution, for the current user and without
administrator rights: unpack the archive and run `./install.sh`.
Details in [linux/README.md](linux/README.md).

**macOS.** Open the disk image and drag BetterDrive to Applications.

On first launch BetterDrive asks you to sign in with your Microsoft account,
then proposes what to set up on this computer. Nothing is sent to anyone but
Microsoft: there is no telemetry and no server of ours.

## How it works

```
 OneDrive (Microsoft Graph)
        │  delta feed, range downloads, guarded uploads
        ▼
 ┌───────────────────────────────────────────────┐
 │ engine (Rust)                                 │
 │  bd-graph   Graph client, Retry-After, limits │
 │  bd-store   SQLite: the remote tree on disk   │
 │  bd-sync    observer and reconciliation       │
 │  bd-ffi     guarded writes, preferences       │
 └───────────────┬───────────────────┬───────────┘
                 │                   │
     bd-mount + bd-cloudfiles    mac/FileProvider
     Windows Cloud Files API     macOS File Provider
     bd-mount + bd-fuse (Linux)      │
                 │                   │
      File Explorer, Linux folder  Finder
```

The remote tree is read once through the delta feed and kept in SQLite; later
reads only fetch what changed. The system asks for folder listings and file
contents when it needs them, and the engine answers from the database or from
OneDrive. A change made in the folder goes through one guard that checks it
against the known tree and the folder open for writing before anything is
sent.

| Crate | Role |
| --- | --- |
| `bd-model` | Shared types, OneDrive naming rules |
| `bd-store` | SQLite state database |
| `bd-auth` | Microsoft sign-in (device code flow) |
| `bd-graph` | Graph client: delta, transfers, limits; a simulated OneDrive for tests |
| `bd-hash` | `quickXorHash`, OneDrive's content hash |
| `bd-sync` | Remote observer and two-way reconciliation engine |
| `bd-provider` | Answers for the system integrations |
| `bd-ffi` | The engine behind one C bridge; guarded writes; preferences |
| `bd-cloudfiles` | Windows Cloud Files adapter |
| `bd-fuse` | Linux adapter: an on-demand folder through FUSE |
| `bd-mount` | The signed-in drive served as a folder (Windows, Linux) |
| `bd-app` | The window (GPUI), setup, tray icon, migration |
| `betterdrive` | Command-line tool |

The rules the reconciliation engine follows (conflicts, renames, refused
names) are in [docs/engine.md](docs/engine.md).

## Measurements

Real personal account, 66,923 files in 1,258 folders, 13.9 GB, macOS:

| | BetterDrive |
| --- | --- |
| First read of the whole drive | 80 s, 0.9 s of CPU |
| Peak memory during that read | 37 MB |
| Database on disk | 24 MB |
| Window at rest | 30 MB |
| File Provider extension at rest | 4 to 30 MB |

Simulated drive, no network, Linux x86_64, release build:

| Items | Peak memory | Database on disk | Duration |
| --- | --- | --- | --- |
| 100,000 | 25 MB | 31 MB | 0.9 s |
| 1,000,000 | 25 MB | 291 MB | 7.3 s |

## Build from source

A recent stable Rust is all the engine needs.

```sh
cargo test --workspace --exclude bd-app
cargo run -p bd-app -- --demo          # the window, with sample data
cargo run --release -p betterdrive -- bench --items 1000000
```

- **Windows app and installer:** `cargo build --release -p bd-app -p betterdrive`,
  then `ISCC /DAppVersion=x.y.z windows\installer.iss`
  ([Inno Setup](https://jrsoftware.org/isinfo.php)). The CI does both on every
  push and keeps the installer as an artifact.
- **macOS app:** see [mac/README.md](mac/README.md) (`mac/package.sh`,
  `mac/dmg.sh`).
- **Linux app and packages:** see [linux/README.md](linux/README.md). The
  window needs `libxkbcommon-dev` and `libxkbcommon-x11-dev`, the folder
  `fuse3`. The CI builds the `.deb` and the archive on every push.

To use your own Microsoft application instead of the project's, register a
public client in Entra ID (accounts in any directory and personal accounts,
Mobile and desktop redirect URI `http://localhost`, public client flows allowed
for device-code fallback, delegated permissions `Files.ReadWrite`, `User.Read`,
`offline_access`, and optionally `Files.ReadWrite.All` + `Sites.ReadWrite.All`
for SharePoint libraries) and set `BD_CLIENT_ID`.

### Command line

```sh
betterdrive login --client-id <application ID>
betterdrive scan                         # reads the drive; prints peak memory and database size
betterdrive preview --folder <folder>    # dry run: what a sync would do, changing nothing
betterdrive mount                        # Windows, Linux: serve the drive as a folder, read-only
betterdrive mount --write-folder Notes   # same, sending changes made inside Notes
```

## Contributing

Issues and pull requests are welcome. The code, its comments and the source
strings are in English; translations live in `crates/bd-app/locales`. Tests
run without a Microsoft account: the engine is exercised against a simulated
OneDrive, the Windows adapter against a real Cloud Files folder and the Linux
adapter against a real FUSE mount on the CI.

## Licence

MIT or Apache-2.0, at your option.
