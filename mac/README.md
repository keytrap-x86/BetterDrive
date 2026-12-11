# BetterDrive for macOS

An app and a File Provider extension: BetterDrive appears in Finder under
“Locations”, lists the OneDrive without downloading anything, and fetches a
file when it is opened.

**Full-drive writes by default (`WriteScope::All`).** Writes (create, modify,
rename, move, delete from Finder) are allowed across the entire drive and
respect OneDrive and SharePoint permissions (`items.read_only`, granular
permissions, checkout locks, and Graph 403/423 responses). The engine
(`crates/bd-ffi/src/write.rs`) enforces permissions and safety checks before
any network call; optional CLI scopes (`WriteScope::Folder` and
`WriteScope::ReadOnly`) can still restrict writes to a single folder or disable
them completely (when restricted to a folder, the write folder itself cannot be
renamed, moved, or deleted). Guard rails: an unseen version is never
overwritten (eTag), names refused by OneDrive are reported, `.DS_Store` and
`._*` files are never sent, and deletions go to the OneDrive recycle bin.

Known limit: permission and optional folder-scope checks are judged from the
tree known in the database until the next delta refresh.

## Build

1. Fill in `Config.xcconfig` (team, app identifier, Entra application ID).
2. `xcodegen generate` in this folder.
3. Build the `BetterDrive` scheme. `build-rust.sh` builds the Rust libraries:
   `bd-ffi` (the engine) for the extension, `bd-app` (the window and the
   engine) for the app. A recent stable Rust is required.

The Debug build has its own identifier (`.dev`), its own data and no updates:
it can run next to the installed app.

On the development machine, build with `xcodebuild` without
`-derivedDataPath`: macOS binds the Finder folder to the location of the
extension that created it, and deleting that copy makes the folder unusable.

## First launch

Sign in from the app (browser OAuth 2.0 with PKCE, with a device-code fallback
where the Microsoft page opens and the code is copied), then enable the folder. If the folder stays empty, allow
BetterDrive in System Settings > General > Login Items & Extensions > File
Providers. The app and the extension share a data folder in the app group
container (`state.db`, `token.json`, `settings.json`).

## App window

The window is written in Rust with GPUI (GPUI Kit), in `crates/bd-app`: the
same code will serve Windows and Linux. The macOS app only keeps the system
services in Swift (`App/Host.swift`): Finder folder, menu bar icon, updates,
launch at login. Interface strings are in `crates/bd-app/locales` (English and
French); the language follows the system unless one is chosen. Appearance
follows the system, or is set to light or dark.

`build-rust.sh bd-app` builds the window and the engine into
`target/xcode/libbd_app.a` and writes the system libraries to link into
`libbd_app.ldflags`.

To see the window alone, without Xcode: `cargo run -p bd-app -- --demo`.

To inspect a static library: `nm -gU --no-llvm-bc libbd_ffi.a` (Apple's `nm`
does not read the bitcode rustc adds to it).

## Distribute

`./package.sh` builds `dist/BetterDrive-<version>.zip`: optimised, universal
(Apple silicon + Intel), signed with “Developer ID”. With
`NOTARY_PROFILE=<name>`, the app is also notarised by Apple, so it opens on any
Mac without a warning. The profile is created once:
`xcrun notarytool store-credentials <name> --apple-id <e-mail> --team-id <team>`.
Rust's Intel target must be installed: `rustup target add x86_64-apple-darwin`.

`VERSION=<version> NOTARY_PROFILE=<profile> ./dmg.sh` then wraps that app in
`dist/BetterDrive-<version>.dmg`, a disk image with a shortcut to
Applications, signed and notarised in turn. `./release.sh` publishes this
notarised universal disk image (`BetterDrive-<version>-macos-universal.dmg`)
and runs `generate_appcast` against it, so the same `.dmg` serves both first
installs and Sparkle updates.

## Updates

The app updates itself with [Sparkle](https://sparkle-project.org): it reads
`appcast.xml` in the latest release of the `BD_UPDATE_REPO` repository, checks
the EdDSA signature of the `.dmg`, then replaces itself (the Finder extension
is inside the app and follows). That repository must be public.

Once: `./package.sh` (to get the tools in `dist/tools`), then
`dist/tools/generate_keys`, and copy the public key it prints into
`BD_UPDATE_PUBLIC_KEY` (`Config.xcconfig`). The private key stays in the
keychain.

Each version: `VERSION=0.0.2 BUILD=2 NOTARY_PROFILE=<profile> PUBLISH=1 ./release.sh`.
With `PUBLISH=1`, the script also downloads the Linux `.tar.gz` and Windows
`.exe` assets from the CI draft release, signs each one offline with the same
Keychain Ed25519 key (`dist/tools/sign_update -p`), uploads the detached `.sig`
files alongside the Mac files, and publishes the release. Linux and Windows
clients verify those `.sig` files against the pinned public key(s) in
`UPDATE_PUBLIC_KEYS` (`crates/bd-ffi/src/lib.rs`), which must be updated
together with `BD_UPDATE_PUBLIC_KEY` (`Config.xcconfig`) when rotating keys.
Without `PUBLISH=1`, the Mac files are prepared in `dist/feed` and the manual
signing/publishing commands are printed.
