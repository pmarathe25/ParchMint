# Release packaging

**Purpose:** Build Windows MSI, macOS DMG, and Linux DEB packages and publish
version-tagged builds to [GitHub Releases](https://github.com/pmarathe25/ParchMint/releases).
See [installation](../docs/install.md) for supported downloads and user instructions.

## Publish a release

Set `workspace.package.version` in `Cargo.toml`, update `Cargo.lock`, and commit.
Use a numeric `major.minor.patch` version, with fields no greater than 255, 255,
and 65535. The packager rejects prerelease and build suffixes to preserve the
same version and upgrade ordering across platforms.

Push an annotated tag matching that version. For version 0.1.1:

```console
git tag -a v0.1.1 -m "ParchMint 0.1.1"
git push origin main v0.1.1
```

Alternatively, push a release branch from the merged, current `main` commit.
For version 0.1.3:

```console
git push origin main:release/v0.1.3
```

[Start release](../.github/workflows/start-release.yml) validates the branch against
Cargo.toml and the current remote main commit. It creates the annotated tag,
refuses conflicting or lightweight existing tags, and dispatches CI on that tag.
This uses the repository's `GITHUB_TOKEN` with `contents: write` and `actions: write`.
The explicit dispatch starts CI because tag pushes made with that token do not
automatically trigger another workflow.

[CI](../.github/workflows/ci.yml) publishes after workspace checks and all three
packages pass. It checks the tag against Cargo.toml, verifies checksums, and
creates a release with installers, SHA-256 files, generated notes, and an
installation link. Branch and pull-request builds retain Actions artifacts.
Manual CI runs on branches also retain artifacts; manual runs on version tags
perform the same checks and publication as tag pushes. Existing releases are not overwritten. On a rerun, CI accepts an
existing release only when it targets the same commit and contains every
expected installer and SHA-256 file; an incomplete or inconsistent release
fails validation.

The publish job uses `GITHUB_TOKEN` with `contents: write`. Tagged releases require
Developer ID signing and notarization. Configure these Actions
secrets: `MACOS_CERTIFICATE_P12_BASE64`, `MACOS_CERTIFICATE_PASSWORD`,
`MACOS_SIGNING_IDENTITY`, `MACOS_APPLE_ID`, `MACOS_APP_PASSWORD` (an app-specific
password), and `MACOS_TEAM_ID`. CI imports the certificate into a temporary
keychain and removes it after packaging. Missing or incomplete credentials stop publication.
Non-tag builds retain ad hoc signatures for development.

Windows tagged releases require `WINDOWS_CERTIFICATE_PFX_BASE64` and
`WINDOWS_CERTIFICATE_PASSWORD` Actions secrets containing a publicly trusted
code-signing certificate and its private key, when the certificate provider permits
PFX export. CI imports it into the runner's current-user certificate store, signs
and verifies the executable and MSI with SHA-256 and an RFC 3161 timestamp, then
removes the certificate. Hardware-backed or cloud certificates need a compatible
provider-specific signing integration instead. Signed builds can still encounter
SmartScreen reputation checks.

For a local notarized distribution build,
set `PARCHMINT_MACOS_SIGNING_IDENTITY` to your installed Developer ID identity,
`PARCHMINT_MACOS_NOTARY_PROFILE` to a `notarytool` keychain profile, and
`PARCHMINT_REQUIRE_NOTARIZATION=1`. The packager signs the completed app bundle,
verifies it, creates and verifies the DMG, signs and notarizes it, and staples the
ticket before calculating its checksum. See [Apple's distribution guide](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution).

The Windows executable, application windows, and all native packages use the
icons in `packaging/icons`, converted from the supplied ParchMint artwork.

## Publish the signed APT repository

GitHub Pages serves the latest release's Linux package and its signed APT
metadata. The release workflow deploys it after publishing. To deploy an
existing release or retry a failed deployment, run **Publish APT repository**
from the Actions tab on `main`. Both entry points fetch the current latest
release. A deployment failure leaves the GitHub release available.

1. Set **Settings → Pages → Build and deployment → Source** to **GitHub
   Actions**. Allow `main` and release tags to deploy to the `github-pages`
   environment if deployment restrictions are configured.
2. Create a dedicated OpenPGP signing key and keep a protected backup. Add the
   ASCII-armored secret key and its passphrase as secrets in the `github-pages` environment. Use
   `APT_SIGNING_KEY` and `APT_SIGNING_PASSPHRASE`. Set the environment variable
   `APT_SIGNING_FINGERPRINT` to the primary key's full 40-character fingerprint
   without spaces.
3. Publish the fingerprint in the installation guide. Before changing the
   signing key, distribute the new public key and fingerprint to users.
4. Deploy the archive and follow the installation guide on Ubuntu 24.04 to
   confirm that APT accepts the signature and installs ParchMint.

## Prepare the host

Use Python 3.11 or later, the pinned Rust toolchain, and the target OS:

| Host | Packaging tool |
| --- | --- |
| Linux | `dpkg-dev`: `sudo apt install dpkg-dev` |
| macOS | System `hdiutil` |
| Windows | .NET 8 SDK and `dotnet tool install --global wix --version 5.0.2` |

Fetch sources for the dependency notices before packaging:

```console
cargo fetch --locked
```

## Build a package

On Linux:

```console
cargo build --release --locked -j 1 -p parchmint-desktop --bin parchmint
python3 -m unittest discover -s packaging -p 'test_*.py'
python3 packaging/package.py --binary target/release/parchmint --platform linux --output release
```

On macOS, use the same commands with `--platform macos`.
For Windows, use a fresh PowerShell session and link the C runtime statically so
users need no separate Visual C++ redistributable:

```powershell
$env:RUSTFLAGS = "-C target-feature=+crt-static"
cargo build --release --locked -j 1 --target x86_64-pc-windows-msvc -p parchmint-desktop --bin parchmint
Remove-Item Env:RUSTFLAGS
python -m unittest discover -s packaging -p 'test_*.py'
python packaging/package.py --binary target/x86_64-pc-windows-msvc/release/parchmint.exe --platform windows --output release
```

Build the desktop crate alone: workspace feature unification can enable harness
code and detailed diagnostics. Normal release diagnostics record warnings and
errors; `--no-default-features` omits logging.

Architecture defaults to the host. `--architecture` labels a compatible executable
built for another target. The packager runs `--version` and rejects a binary
that differs from Cargo.toml. Existing package or checksum outputs are refused.

## Package contents and checks

Packages include the executable, application and font licenses, installation and
user guides, and locked dependency notices. The inventory includes build and test
dependencies without installing their executables. Cached Cargo metadata is read
as UTF-8 on every OS. `source.json` records the source revision, version, and dirty
state; keep that source revision available when distributing the package.

| Package | Installed layout and integration |
| --- | --- |
| MSI | Program Files and Start menu shortcut; Windows Installer upgrades and removal |
| DMG | App bundle and Applications shortcut; notices in `Contents/Resources` |
| DEB | `/usr/bin/parchmint`, application menu entry, and `/usr/share/doc/parchmint` |

Keep the MSI `UpgradeCode` in [package.wxs](windows/package.wxs) stable.
`dpkg-shlibdeps` derives Linux linked dependencies; the packager adds windowing
libraries loaded at runtime. CI builds Linux on Ubuntu 24.04.

Each package has a SHA-256 sidecar. CI tests release log filtering and Linux and
Windows installation/removal. On an Apple silicon macOS runner,
`verify_macos.py` mounts the DMG, copies the app to a temporary Applications
directory, and ejects the image. It verifies the installed signature, architecture,
system-only dependencies, resources, and version, then captures the native editor
in both themes and Overview. The dark editor launch uses LaunchServices, as Finder
does. These captures are retained as Actions artifacts. This verifies the installed
application; development builds with an ad hoc signature still require the user's Gatekeeper approval.
