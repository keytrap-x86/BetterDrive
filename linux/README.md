# BetterDrive on Linux

The OneDrive appears as a folder, `~/BetterDrive`. It is a FUSE mount served
by the app: nothing takes disk space until it is opened, and what was opened
is kept in a cache that the app can empty ("Free up space").

## Install

### Debian, Ubuntu, and relatives (signed APT repository — `amd64` and `arm64`)

Add the GPG-signed BetterDrive APT repository once so future releases arrive through `apt upgrade` (or `unattended-upgrades`):

```sh
curl -fsSL https://keytrap-x86.github.io/BetterDrive/apt/pubkey.gpg | sudo gpg --dearmor -o /usr/share/keyrings/betterdrive.gpg
echo "deb [signed-by=/usr/share/keyrings/betterdrive.gpg] https://keytrap-x86.github.io/BetterDrive/apt stable main" | sudo tee /etc/apt/sources.list.d/betterdrive.list
sudo apt update && sudo apt install betterdrive
```

You can also install a `.deb` package directly from GitHub Releases:

- `sudo apt install ./BetterDrive-<version>-linux-amd64.deb` (x86_64)
- `sudo apt install ./BetterDrive-<version>-linux-arm64.deb` (ARM64)

System `.deb` installs (`/usr/bin/betterdrive-app`) disable built-in self-updates so APT remains the single source of truth.

### Any distribution, per-user archive (`x86_64` and `aarch64`)

Without administrator rights, unpack either:

- `BetterDrive-<version>-linux-x86_64.tar.gz` (x86_64)
- `BetterDrive-<version>-linux-aarch64.tar.gz` (ARM64)

and run `./install.sh` (`./install.sh --remove` undoes it). Installs under `~/.local/bin/betterdrive-app` check for and apply future archive updates automatically on both `x86_64` and `aarch64`. The folder needs the `fuse3` package.

All Linux packages come out of the `linux-app` job of the CI workflow.

## What the app does on Linux

- Serves the folder while it runs. Closing the window leaves it running where
  the desktop has a tray (KDE, Ubuntu, most others; GNOME needs the
  AppIndicator extension). Without a tray, closing the window quits.
- Starts at sign-in if asked (an entry in `~/.config/autostart`).
- Takes over from the open source `onedrive` client if it is there: reads its
  rate limit and its skip lists, stops its user service and keeps it from
  starting. Its folder and its configuration are left alone, and "Bring
  OneDrive back" in the app undoes the stop.

## Where things are

| What | Where |
| --- | --- |
| Sign-in, database, preferences | `~/.local/share/BetterDrive` |
| Contents already opened | `~/.local/share/BetterDrive/folder/contents` |
| New files waiting to be sent, and files that are never sent | `~/.local/share/BetterDrive/folder/aside` |

## From a terminal

    betterdrive login
    betterdrive scan
    betterdrive mount --write-folder "BetterDrive-Test"

`mount` serves the folder until Ctrl-C. Without `--write-folder` everything is
read-only. If a stopped program left the folder unreachable ("Transport
endpoint is not connected"), `betterdrive unmount` takes it away.

## How changes are handled

- A change that is not allowed (outside the write folder, a name OneDrive
  refuses) fails at once with "Permission denied" in the program that tried it.
- New and modified files are sent two seconds after the last write, once
  closed. Without network they wait, also across a restart.
- A file changed here and on OneDrive at the same time is kept twice: OneDrive's
  version under the name, this computer's as `name (conflict).ext`.
- Working files of programs (lock files, `*.swp`, `*~`, `.goutputstream-*`…)
  and the exclusions set in the app stay on this computer.

## Good to know

- Desktop search programs (Baloo, Tracker/LocalSearch, `updatedb`) only get
  the files that are already on this computer; otherwise they would download
  the whole drive to index it.
- A file manager that draws thumbnails downloads the pictures it shows.
- There are no status icons on files: a file not yet downloaded looks like
  any other, and opens after its download.
- The trash of the desktop does not apply: a deleted file goes to OneDrive's
  recycle bin.

## Build

    sudo apt install libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libfontconfig1-dev fuse3
    cargo build --release -p bd-app -p betterdrive
    cargo test -p bd-fuse        # mounts a real folder in front of a drive held in memory
