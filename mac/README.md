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

## Windows and Linux update signing

The release Mac needs macOS 26 or newer, a compatible Secure Enclave, the
Swift toolchain, Rust and an authenticated GitHub CLI. The two update keys
are independent of Apple Developer ID and Sparkle. The login keychain
stores only the device-wrapped references under
`io.github.keytrap-x86.betterdrive.release`, account `updates-v1`.
The keys require local user authentication. Keep the signer separate from
the source checkout. Never give GitHub credentials access to these keys.

### Publish a version

1. Merge the reviewed version bump and changelog through a pull request.
   Create a new `vX.Y.Z` tag on that commit. Wait for the tag workflow to
   complete and inspect the draft. It should contain exactly the four
   Windows and Linux files. Check the workflow and sources you are approving.
2. On the release Mac, use a clean, trusted checkout of that tag. Compare the
   full commit ID with the one independently reviewed. Run from the repo root.

```sh
export CONFIRM_UPDATE_COMMIT='<full reviewed 40-character commit SHA>'
VERSION=X.Y.Z BUILD='increasing-integer' NOTARY_PROFILE='profile' PUBLISH=1 ./mac/release.sh
```

Replace the placeholders before running. Omitting `PUBLISH=1` prepares
only the local Mac files. The publisher checks the tag and the successful
workflow run, downloads that run's four artifacts, matches their hashes to
the draft, and builds `latest.json`. This still relies on the integrity of
the reviewed code, build environment and dependencies. Verify the version
and commit in the macOS prompt before accepting. A Rust verifier checks
the signatures and all four files before upload. The publisher then
requires GitHub release immutability, checks the complete draft again, and
verifies the published asset digests and immutable flag. The local GitHub CLI
must be able to read the repository's release immutability setting. If interrupted after
upload, inspect the draft and preserve verified files. Never overwrite a
published version. Use a new version for corrections.

### Verify a Windows or Linux download

Use a previously trusted checkout containing the pinned public keys.
Obtain `latest.json`, `latest.json.sig` and the file from the same
release. This also covers the manually installed Debian package.

```sh
cargo run --locked -p bd-ffi --example verify-update -- latest.json latest.json.sig BetterDrive-X.Y.Z-linux-amd64.deb
```

The command exits unsuccessfully if the file, name, release metadata or
either signature fails verification. Check that the selected version is the
one you intend to install. For managed devices running v0.8.0 or earlier,
use a trusted deployment channel to install the first verifying client.
Those clients do not authenticate the handoff themselves.

### Key custody

The installed signer can check the pinned keys without publishing anything.

```sh
signer="$HOME/Library/Application Support/BetterDrive Release/update-signer"
"$signer" check crates/bd-update-signature/update-v1.pub
```

The following steps are **only** for initial provisioning on a new project
or a planned key replacement. Review the Swift source independently first.
The signer refuses to overwrite an existing keychain entry or public file.

```sh
umask 077
mkdir -p "$(dirname "$signer")"
test ! -e "$signer" && swiftc -O mac/UpdateSigner.swift -o "$signer"
"$signer" init new-update-v1.pub
```

Only public keys belong in the repository. The public file is the 65-byte
uncompressed P-256 point followed by the 1,952-byte ML-DSA-65 key.
The detached signature contains 64 bytes of ECDSA P-256 (r || s, SHA-256)
over the UTF-8 prefix `BetterDrive updates v1`, one zero byte and the exact
manifest, then 3,309 bytes of ML-DSA-65 over that manifest with the same
prefix as FIPS 204 context. The manifest includes the release version, tag
URL, artifact names, URLs and SHA-256 digests. Both signatures must verify.

The keys are device-bound. A copied keychain cannot move them to a new Mac.
Before replacing the Mac, ship a transition client containing the new public
keys in a release authenticated by the **old** keys. Plan support for clients
that miss the transition. Loss of either key without a transition requires
a trusted out-of-band reinstall. Never relax verification to recover access.
