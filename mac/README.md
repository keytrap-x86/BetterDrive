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

## Build and test locally

1. Fill in `Config.xcconfig` (team, app identifier, Entra application ID).
2. `xcodegen generate` in this folder.
3. Build the `BetterDrive` scheme. `build-rust.sh` builds the Rust libraries:
   `bd-ffi` (the engine) for the extension, `bd-app` (the window and the
   engine) for the app. A recent stable Rust is required.
4. Run the macOS unit tests (`BetterDriveTests`):
   `xcodebuild -project BetterDrive.xcodeproj -scheme BetterDriveTests test`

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

## Automated releases (GitHub Actions)

Pushing a version tag (`v*`, for example `v0.3.32`) runs the `macos` job on a
GitHub-hosted `macos-15` runner in `.github/workflows/ci.yml`:

1. Installs XcodeGen and Rust macOS targets (`aarch64-apple-darwin` and
   `x86_64-apple-darwin`), generates `BetterDrive.xcodeproj`, and runs the
   `BetterDriveTests` unit test suite.
2. Runs `mac/release.sh` with `VERSION` derived from the Git tag (`v*`) and
   `BUILD` derived from `CURRENT_PROJECT_VERSION` in `mac/project.yml`.
3. Builds a universal (Apple silicon + Intel) `Release` app, signs it and all
   nested Sparkle components with the Developer ID certificate in an ephemeral
   keychain, notarises and staples both the app and the `.dmg`, and generates a
   signed `appcast.xml` pointing to `BetterDrive-<version>-macos-universal.dmg`.
4. Uploads the notarised `.dmg` and `appcast.xml` artifacts so the `release`
   job publishes Windows, Linux and macOS downloads together automatically.
5. Cleans up the temporary keychain and key files in an `always()` step. Pull
   requests (including forks) only run unsigned builds and unit tests and never
   receive signing secrets.

### Required GitHub Actions secrets

Configure these repository secrets to enable automated macOS releases (and
rotate credentials without editing `mac/Config.xcconfig`):

| Secret | Required | Purpose |
| --- | --- | --- |
| `MACOS_CERT_P12_BASE64` | Yes | Base64-encoded Developer ID Application `.p12` certificate (`base64 -i cert.p12 \| pbcopy`). |
| `MACOS_CERT_PASSWORD` | Yes | Password protecting the `.p12` certificate. |
| `APPLE_NOTARY_KEY_BASE64` | Yes | Base64-encoded App Store Connect API `.p8` private key for `xcrun notarytool`. |
| `APPLE_NOTARY_KEY_ID` | Yes | App Store Connect API key ID. |
| `APPLE_NOTARY_ISSUER_ID` | Yes | App Store Connect API issuer UUID. |
| `SPARKLE_PRIVATE_KEY` | Yes | Sparkle EdDSA private key (exported via `dist/tools/generate_keys -x -`), passed to `generate_appcast --ed-key-file -` via stdin. |
| `MACOS_SIGN_IDENTITY` | Optional | Override signing identity (defaults to `Developer ID Application`). |
| `MACOS_DEVELOPMENT_TEAM` | Optional | Override `DEVELOPMENT_TEAM` from `mac/Config.xcconfig`. |
| `SPARKLE_PUBLIC_KEY` | Optional | Override `BD_UPDATE_PUBLIC_KEY` from `mac/Config.xcconfig`. |

## Local packaging and debugging

`./package.sh` builds `dist/BetterDrive-<version>.zip`: optimised, universal
(Apple silicon + Intel), signed with “Developer ID”. With
`NOTARY_PROFILE=<name>`, the app is also notarised by Apple, so it opens on any
Mac without a warning. The local profile is created once:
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
the EdDSA signature of `BetterDrive-<version>-macos-universal.dmg`, and
replaces itself (the Finder extension is inside the app and follows). That
repository must be public.

To generate or rotate Sparkle keys locally: run `./package.sh` (to copy the
Sparkle tools into `dist/tools`), run `dist/tools/generate_keys`, and copy the
public key into `BD_UPDATE_PUBLIC_KEY` (`Config.xcconfig`) or the
`SPARKLE_PUBLIC_KEY` secret. Store the exported private key in the
`SPARKLE_PRIVATE_KEY` repository secret (or keep it in your local keychain for
manual local runs).

To run a release build locally instead of CI:
`VERSION=0.3.32 BUILD=44 NOTARY_PROFILE=<profile> PUBLISH=1 ./release.sh`.
Without `PUBLISH=1`, the `.dmg` and `appcast.xml` are prepared in `dist/feed`.
