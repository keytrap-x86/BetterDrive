# Product

<!-- impeccable:product-schema 1 -->

## Platform

adaptive

## Users

- **Primary:** Enterprise and IT teams deploying OneDrive and SharePoint across managed Windows, macOS, and Linux fleets (e.g., via Intune silent installers, work and school Microsoft 365 accounts, SharePoint document libraries, and large multi-hundred-thousand-file drives).
- **Secondary:** End users on managed fleets and individual personal OneDrive users replacing the heavy official client.

## Product Purpose

BetterDrive is an independent, open-source OneDrive and SharePoint client written in Rust that replaces the resource-heavy official Microsoft client (~2–4 GB RAM on large drives) with native on-demand files at ~25–37 MB of memory.

Success means IT teams can deploy and manage BetterDrive reliably across fleets without memory or CPU drag, and users get transparent native file-manager access with full-drive two-way sync, pre-network permission guards, and clear diagnostics without data loss.

## Positioning

BetterDrive keeps the entire remote file tree in an on-disk SQLite database rather than in memory, pairing a single compact Rust engine with each operating system's native on-demand file API (Windows Cloud Files, macOS File Provider, Linux FUSE 3). It runs with zero telemetry and no BetterDrive servers (talking directly to Microsoft Graph), and enforces a pre-network write guard with transparent refusal reporting and never-silent conflict or filename handling.

## Operating Context

- **Desktop client (`crates/bd-app`):** One shared Rust/GPUI desktop application adapting to macOS 13+, Windows 10/11 (x64 and ARM64), and Linux (x86_64 `.deb` and per-user archive).
- **Native file-manager integrations:** File Provider extension in Finder (macOS), Cloud Files API in File Explorer (Windows), and FUSE 3 mount (Linux).
- **Core workflows:**
  - Fleet deployment (Authenticode-signed Inno Setup per-user silent installer `/VERYSILENT` with verified self-updates on Windows; signed/notarized DMG with Sparkle on macOS; `.deb` or user archive on Linux) and optional custom Entra ID app registration (`BD_CLIENT_ID`).
  - First-run onboarding: Microsoft browser OAuth 2.0 with PKCE sign-in (with device-code fallback), folder name/location setup, launch-at-login, and optional reversible takeover of the official OneDrive client (importing rate limits, exclusions, and Windows Known Folders).
  - Day-to-day background operation via menu bar / system tray, with on-demand hydration, freeing space, and downloading all files.
  - Multi-account and SharePoint library management across Windows, macOS, and Linux (including SharePoint browser *"Sync"* / `odopen://` links).
  - Diagnostics and control: live Activity feed (per-file progress, throttling waits, recent history with item actions), Write access scope and refusal journal, exclusions, download/upload rate limits, selective top-folder visibility, and self-updates.

## Capabilities and Constraints

- **Confirmed capabilities:**
  - Full Microsoft Graph delta-feed reading with direct Socket.IO push notifications, automatic polling fallback (60 s safety poll when connected, 10 s fallback when disconnected), and on-demand file downloads.
  - Full-drive two-way writes by default (`WriteScope::All`), enforcing OneDrive/SharePoint permissions (`items.read_only`, granular permissions, checkout locks) and safety guards before any network call, with optional CLI scopes (`WriteScope::Folder`, `WriteScope::ReadOnly`) and translatable refusal reporting.
  - Cross-platform multi-account and SharePoint document library support on Windows, macOS, and Linux (including `odopen://` sync links).
  - Browser OAuth 2.0 with PKCE sign-in (with device-code fallback).
  - Native sharing and context actions in File Explorer (`BetterDrive ▸` submenu on Windows) and Finder (macOS) — *Share*, *Copy link*, *Manage access*, *View online*, *Version history* — plus in-app Activity menu actions on Linux.
  - Microsoft Office AutoSave and co-authoring via Office URI handoff (`ms-word:`/`ms-excel:`/`ms-powerpoint:`) on Windows (with atomic safe-save handling) and macOS (Finder *Open with AutoSave* and in-app menus).
  - Pause/resume, filename/extension exclusions, download/upload bandwidth limits, top-level folder selection, storage quota view, unlink computer, and desktop notifications.
  - Bilingual interface (English and French) following the system locale, with light and dark modes following the system appearance.
  - Authenticode-signed Windows releases (via Azure Artifact Signing with GitHub OIDC) and `WinVerifyTrust` signature + publisher verification before silent self-updates.
- **Strategic trajectory:** Completing remaining platform parity (macOS double-click Office XPC co-authoring) while preserving safety-first guarantees (nothing silently renamed, local deletions moved to BetterDrive trash and remote deletions to the OneDrive recycle bin, conflicts keep both copies).
- **Hard constraints:** Zero telemetry, no intermediary servers, open-source MIT or Apache-2.0 licence, and strict honesty about current platform maturity.
- **Not yet shipped / unverified (must not be claimed as complete):**
  - macOS double-click Office XPC co-authoring (`NSFileProviderServicing`).
  - Shared folders, Personal Vault, and camera roll auto-backup.
  - Real-hardware end-to-end verification on Windows desktop/installer, Linux desktop/tray, and work/school Entra ID tenants (currently verified via CI automated tests and real personal accounts on macOS/Windows).

## Brand Commitments

- **Name & affiliation:** **BetterDrive** — independent open-source project, explicitly not affiliated with Microsoft.
- **Voice:** Plain, transparent, understated, and candid about maturity and limits in both English and French. No marketing hype or inflated claims.
- **Existing assets:** App icon (`docs/icon.png`), cloud glyph (`crates/bd-app/assets/bd/cloud.svg`), Windows tray/app icons (`crates/bd-app/windows/BetterDrive.ico`, `crates/bd-app/windows/tray-32.rgba`).

## Evidence on Hand

- **Real macOS measurement (`README.md`):** Personal OneDrive with 66,923 files in 1,258 folders (13.9 GB) — 80 s first read (0.9 s CPU), 37 MB peak RAM during read, 24 MB SQLite database, 30 MB window at rest, 4–30 MB File Provider extension.
- **Simulated Linux x86_64 release benchmarks (`README.md`):** 100,000 items in 0.9 s (25 MB peak RAM, 31 MB DB); 1,000,000 items in 7.3 s (25 MB peak RAM, 291 MB DB).
- **Author baseline comparison (`README.md`):** Official OneDrive client measured at 2–4 GB RAM on a drive of over a million files.
- **Existing product docs & captures:** `README.md`, `docs/engine.md`, `CHANGELOG.md`, and window captures in `docs/screenshots/` (`sync-light.png`, `sync-dark.png`, `setup-light.png`, `account-dark.png`).
- **Absences future work must not fabricate:** No enterprise customer names or logos, testimonials, case studies, compliance certifications, pricing tiers, press quotes, or real-tenant work-account benchmarks.

## Product Principles

1. **Stay light at scale:** Keep memory footprint (~30 MB) and startup overhead minimal even on million-file drives.
2. **Safe by default, honest about status:** Protect user data with explicit guards, report refusals and throttling plainly, and never overclaim unverified features.
3. **Respect native OS workflows:** File Explorer, Finder, and Linux file managers are where people work with files; the BetterDrive window is a calm control and diagnostics surface.
4. **Built for fleets and multi-account clarity:** Treat silent deployment, work/school accounts, SharePoint libraries, and custom Entra ID tenants as first-class needs.
5. **Direct, transparent, private:** Use plain English and French copy with zero telemetry, zero silent renames, and reversible migration from the official client.
