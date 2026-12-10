<p align="center">
  <img src="docs/icon.png" width="104" alt="BetterDrive icon">
</p>
<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/wordmark-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="docs/wordmark-light.svg">
    <img src="docs/wordmark-light.svg" width="272" alt="BetterDrive">
  </picture>
</p>
<p align="center">
  A fast, ultra-lightweight OneDrive &amp; SharePoint client for Windows, macOS, and Linux, written in Rust.
</p>
<p align="center">
  <a href="https://github.com/keytrap-x86/BetterDrive/actions/workflows/ci.yml"><img src="https://github.com/keytrap-x86/BetterDrive/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="#licence"><img src="https://img.shields.io/badge/licence-MIT%20or%20Apache--2.0-564CE6" alt="Licence: MIT or Apache-2.0"></a>
  <a href="https://github.com/keytrap-x86/BetterDrive/releases/latest"><img src="https://img.shields.io/github/v/release/keytrap-x86/BetterDrive?color=564CE6" alt="Latest release"></a>
</p>

BetterDrive mounts your OneDrive and SharePoint libraries natively in **File Explorer**, **Finder**, and **Linux** (FUSE), downloads files on demand when you open them, and stays tiny while doing it: **~25–37 MB of RAM** on a 67,000-file drive (versus 2–4 GB measured on the official Microsoft OneDrive client). It connects directly to Microsoft Graph with **zero BetterDrive servers** and **zero telemetry**.

*BetterDrive is an independent open-source project and is not affiliated with Microsoft.*

---

## BetterDrive vs. Microsoft OneDrive — Feature Parity

| Feature | BetterDrive | Official OneDrive | Notes |
| --- | :---: | :---: | --- |
| **Memory footprint (67k–1M files)** | **~25–37 MB** | 2–4 GB | SQLite state on disk; no in-memory file tree |
| **Native Windows 10/11 integration** | ✅ | ✅ | Windows Cloud Files API (`bd-cloudfiles`) |
| **Native macOS 13+ integration** | ✅ | ✅ | Apple File Provider (`~/Library/CloudStorage`) |
| **Native Linux desktop app & mount** | ✅ | ❌ | On-demand FUSE mount + GPUI desktop app + `.deb`/archive |
| **Files on Demand (hydrate / free up space)** | ✅ | ✅ | Per-file & bulk *Download all* / *Free up space* with disk preflight check |
| **Real-time delta sync (create, edit, move, delete)** | ✅ | ✅ | Direct Microsoft Graph Socket.IO push notifications with automatic polling fallback (60 s safety / 10 s fallback) + safe conflict/refusal handling |
| **Personal, Work/School & SharePoint libraries** | ✅ | ✅ | Multi-account side by side + SharePoint browser *"Sync"* (`odopen://`) links on Windows, macOS & Linux |
| **Explorer / Finder context actions** | ✅ | ✅ | Dedicated `BetterDrive ▸` Explorer submenu (Win) & Finder actions (macOS): *Open with AutoSave*, *Share*, *Copy link*, *Manage access*, *View online*, *Version history* |
| **Microsoft Office AutoSave & Co-Authoring** | ✅ Win & macOS | ✅ | Native Office URI (`ms-word:`/`ms-excel:`/`ms-powerpoint:`) + atomic safe-save on Windows; Finder *Open with AutoSave* & in-app Office URI handoff on macOS (zero OneDrive dependency) |
| **Windows Known Folder Move (Desktop, Documents…)** | ✅ | ✅ | Guided reversible profile folder migration & OneDrive handoff |
| **Selective folder sync (Choose folders)** | ✅ | ✅ | Pick top-level folders kept on this computer |
| **Exclusions & bandwidth limits** | ✅ | Partial | Custom filename/extension patterns + separate download/upload KB/s caps |
| **Live Activity feed & real-time Developer Logs** | ✅ | ❌ | Virtualized transfer feed, retry/throttle countdowns, searchable live log stream |
| **Live RAM, CPU & Network telemetry chart** | ✅ | ❌ | Built-in GPU-painted sidebar sparkline (zero external monitoring needed) |
| **Browser OAuth 2.0 + PKCE sign-in** | ✅ | ✅ | Direct to Microsoft Entra ID (with Device Code fallback) |
| **Zero telemetry & fully open source** | ✅ | ❌ | MIT / Apache-2.0; zero analytics, no third-party servers |
| **Personal Vault & camera roll auto-backup** | ❌ | ✅ | Focused strictly on fast desktop file sync |
| **Windows Authenticode code signing** | ⚠️ Unsigned | ✅ | macOS universal DMG is Developer ID signed & Apple-notarized |

---

## Current App UI & Highlights

BetterDrive's native desktop window is built with [GPUI](https://www.gpui.rs) and styled around the **Horizon Dusk** palette (Light & Dark modes following the OS, bundled IBM Plex Sans & Mono typography, English & French):

- **3-page streamlined navigation** — **Overview**, **Activity** (*Transfers* & *Logs*), and **Settings** (*Preferences*, *Notifications*, *About*, plus collapsible *Migration & diagnostics*).
- **Glanceable Overview** — Compact hero card with a single primary **Open folder** action, quick pause/refresh/online controls, a 2-column **Cloud storage / On this device** strip (powered by Apple's instant `enumeratorForMaterializedItems()` on macOS), a **Recent files** card with per-item context menus, and 3 collapsed progressive-disclosure accordions (*Folders & offline storage*, *Transfer rules*, *Account & connection*).
- **Live RAM, CPU & Network sparkline** — Lightweight 1 Hz GPU-painted Bézier chart fading seamlessly into the sidebar rail, tracking real process memory footprint, CPU usage, and transfer throughput with clickable series focus chips.
- **Fluid, accessible motion** — Sliding segmented selectors, sliding sidebar drive & navigation plates, animated toggles, stroke-drawn animated checkboxes, directional page/tab transitions, and zero-CLS floating bottom-right snackbars — all automatically respecting OS **Reduce Motion** settings.
- **Pixel-perfect platform icons** — Horizon Dusk translucent 3-lobe Liquid Glass cloud tailored per platform: Apple HIG macOS `AppIcon` (`16`–`1024` px) + monochrome Finder sidebar & menu bar symbols, transparent cloud-only 8-size Windows Explorer & system tray icon, and Linux desktop/tray assets.

> **Want to preview the UI locally without signing in?** Run `cargo run -p bd-app -- --demo` (supports `BD_THEME=light|dark`, `BD_LANG=en|fr`, `BD_PAGE=sync|activity|logs|settings`).

---

## Platform Support Matrix

| Capability | Windows 10 / 11 | macOS 13+ | Linux |
| --- | --- | --- | --- |
| On-demand folder in file manager | ✅ Cloud Files API | ✅ File Provider | ✅ FUSE |
| Automatic remote sync & two-way writes | ✅ | ✅ | ✅ |
| Multiple accounts & SharePoint libraries | ✅ | ✅ | ✅ |
| Context menu (*Open with AutoSave*, *Share*, *Copy link*, *Manage access*, *View online*, *Version history*) | ✅ `BetterDrive ▸` submenu | ✅ Finder actions | ✅ Dolphin, Nemo, Nautilus & in-app menu (emblems via `nautilus-python` / `nemo-python`) |
| Microsoft Office AutoSave & Co-Authoring | ✅ Double-click + context menu | ✅ Finder *Open with AutoSave* + in-app menu | — |
| Local disk usage & *Free up space* / *Download all* | ✅ | ✅ Instant index + Finder | ✅ |
| Pause, exclusions, bandwidth limits, folder picker | ✅ | ✅ | ✅ |
| Reversible OneDrive handoff & profile migration | ✅ Full (incl. Known Folders) | ✅ Quit + Login Items link | ✅ `onedrive` service |
| Packaging & auto-updates | Winget, Scoop, per-user `.exe` installer (x64 & ARM64), SHA-256 self-update | Homebrew Cask (`auto_updates true`), signed & notarized universal `.dmg` + Sparkle | Signed APT repo & `.deb` (`amd64`/`arm64`); per-user `.tar.gz` self-update (`x86_64`/`aarch64`) |

---

## Install

Install BetterDrive via your platform's package manager or download the latest release directly from [GitHub Releases](https://github.com/keytrap-x86/BetterDrive/releases/latest).

### Package Managers

- **Windows — Winget** (x64 & ARM64, silent Inno Setup flags built in):
  ```powershell
  winget install BetterDrive.BetterDrive
  ```
- **Windows — Scoop** (x64 & ARM64):
  ```powershell
  scoop bucket add betterdrive https://github.com/keytrap-x86/scoop-betterdrive
  scoop install betterdrive
  ```
- **macOS — Homebrew Cask** (Apple silicon & Intel; Sparkle handles in-app updates):
  ```sh
  brew install --cask keytrap-x86/tap/betterdrive
  ```
- **Debian / Ubuntu — Signed APT Repository** (`amd64` & `arm64`, updates via `apt upgrade`):
  ```sh
  curl -fsSL https://keytrap-x86.github.io/BetterDrive/apt/pubkey.gpg | sudo gpg --dearmor -o /usr/share/keyrings/betterdrive.gpg
  echo "deb [signed-by=/usr/share/keyrings/betterdrive.gpg] https://keytrap-x86.github.io/BetterDrive/apt stable main" | sudo tee /etc/apt/sources.list.d/betterdrive.list
  sudo apt update && sudo apt install betterdrive
  ```

### Direct Downloads

| Your computer | File |
| --- | --- |
| Mac (Apple silicon or Intel) | `BetterDrive-x.y.z-macos-universal.dmg` |
| Windows 10 or 11 (Intel / AMD x64) | `BetterDrive-x.y.z-windows-x64-setup.exe` |
| Windows on ARM (ARM64) | `BetterDrive-x.y.z-windows-arm64-setup.exe` |
| Linux, any distribution (x86_64) | `BetterDrive-x.y.z-linux-x86_64.tar.gz` |
| Linux, any distribution (ARM64) | `BetterDrive-x.y.z-linux-aarch64.tar.gz` |
| Debian or Ubuntu (amd64) | `BetterDrive-x.y.z-linux-amd64.deb` |
| Debian or Ubuntu (arm64) | `BetterDrive-x.y.z-linux-arm64.deb` |

- **macOS:** Open the `.dmg` and drag **BetterDrive** to `Applications`. Updates are delivered automatically via Sparkle.
- **Windows:** Run the setup program (per-user, no admin required; SmartScreen may prompt while unsigned). Silent fleet deploy:
  ```powershell
  BetterDrive-x.y.z-windows-x64-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART
  ```
- **Linux:** Use the signed APT repository above for automatic `apt upgrade` updates, install a `.deb` directly (`sudo apt install ./BetterDrive-x.y.z-linux-amd64.deb` or `arm64.deb`), or on any distribution extract the `.tar.gz` (`x86_64` or `aarch64`) and run `./install.sh` for per-user self-updates (see [linux/README.md](linux/README.md)).

On first launch, BetterDrive opens Microsoft sign-in in your browser, optionally migrates settings and profile folders from the official OneDrive app, and mounts your drive right away.

---

## How It Works

```text
 OneDrive / SharePoint (Microsoft Graph)
        │  delta feed, range downloads, guarded uploads
        ▼
 ┌──────────────────────────────────────────────────┐
 │ Engine (Rust)                                    │
 │  bd-graph    Graph client, Retry-After, limits   │
 │  bd-store    SQLite: remote tree on disk         │
 │  bd-sync     observer & two-way reconciliation   │
 │  bd-activity transfer journal, logs, byte stats  │
 │  bd-ffi      C bridge, Office integration, prefs │
 └───────────────┬──────────────────────┬───────────┘
                 │                      │
     bd-mount + bd-cloudfiles     mac/FileProvider
     Windows Cloud Files API      macOS File Provider
     bd-mount + bd-fuse (Linux)         │
                 │                      │
      File Explorer / Linux       Finder
```

The remote tree is enumerated once via Microsoft Graph's delta feed and stored in SQLite; subsequent sync cycles fetch only changes. Listings and file ranges are served directly from SQLite or streamed on demand from Graph without holding the file tree in RAM.

| Crate | Role |
| --- | --- |
| `bd-model` | Shared types and OneDrive naming/validation rules |
| `bd-store` | SQLite WAL state database |
| `bd-auth` | Microsoft OAuth 2.0 + PKCE loopback & device-code sign-in |
| `bd-graph` | Microsoft Graph client, throttling, bandwidth limits, and in-memory test double |
| `bd-hash` | `quickXorHash` (OneDrive content hash) |
| `bd-sync` | Delta observer and two-way reconciliation engine |
| `bd-activity` | Transfer journal, live log stream, and throughput counters |
| `bd-provider` | OS-agnostic File Provider / Cloud Files / FUSE query layer |
| `bd-ffi` | C ABI bridge, preferences, SharePoint link handling, and Office integration |
| `bd-cloudfiles` | Windows Cloud Files API adapter (incl. atomic Office safe-save handling) |
| `bd-fuse` | Linux on-demand FUSE filesystem adapter |
| `bd-mount` | Background sync + filesystem mount host (Windows & Linux) |
| `bd-app` | GPUI desktop window, telemetry sparkline, setup wizard, tray & Explorer integration |
| `betterdrive` | Standalone command-line tool |

Detailed reconciliation and Office integration notes live in [docs/engine.md](docs/engine.md) and [docs/office-integration.md](docs/office-integration.md).

---

## Measurements

Real personal account — **66,923 files** in 1,258 folders (13.9 GB) on macOS:

| Metric | BetterDrive |
| --- | --- |
| Initial full enumeration | 80 s (0.9 s CPU) |
| Peak memory during enumeration | 37 MB |
| SQLite database on disk | 24 MB |
| App window at rest | ~29–30 MB |
| File Provider extension at rest | 4–30 MB |

Simulated drive (no network, Linux x86_64 release build):

| Items | Peak memory | Database on disk | Duration |
| --- | --- | --- | --- |
| 100,000 | 25 MB | 31 MB | 0.9 s |
| 1,000,000 | 25 MB | 291 MB | 7.3 s |

---

## Build from Source

Requires a recent stable Rust toolchain:

```sh
cargo test --workspace --exclude bd-app
cargo run -p bd-app -- --demo          # Interactive Horizon Dusk UI with sample data
cargo run --release -p betterdrive -- bench --items 1000000
```

- **Windows app & installer:** `cargo build --release -p bd-app -p betterdrive`, then `ISCC /DAppVersion=x.y.z windows\installer.iss` ([Inno Setup](https://jrsoftware.org/isinfo.php)).
- **macOS app:** See [mac/README.md](mac/README.md) (`mac/package.sh`, `mac/dmg.sh`, `mac/release.sh`).
- **Linux app & packages:** See [linux/README.md](linux/README.md) (requires `libxkbcommon-dev`, `libxkbcommon-x11-dev`, and `fuse3`).

To use your own Microsoft Entra ID application, register a public client (accounts in any organizational directory and personal accounts, redirect URI `http://localhost`, public client flows enabled, delegated scopes `Files.ReadWrite`, `User.Read`, `offline_access`, plus `Files.ReadWrite.All` and `Sites.ReadWrite.All` for SharePoint libraries) and set `BD_CLIENT_ID`.

### Command Line

```sh
betterdrive login --client-id <application ID>
betterdrive scan                         # Reads the drive; prints peak memory & DB size
betterdrive preview --folder <folder>    # Dry run showing what sync would do
betterdrive mount                        # Windows/Linux: serve the drive on demand
```

---

## Contributing

Issues and pull requests are welcome. Source strings are written in English and translations live in `crates/bd-app/locales`. Tests run locally without a Microsoft account against an in-memory simulated OneDrive.

## Licence

Dual-licensed under **MIT** or **Apache-2.0**, at your option.
