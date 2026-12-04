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

APT authenticates repository metadata, not individual DEB signatures. After a
GitHub release is published, CI builds a signed APT repository containing the
latest Linux package and deploys it to GitHub Pages. The APT job rejects a rerun
for an older release. It is a separate deployment: an APT failure does not undo
an already published GitHub release; rerun the tagged CI workflow after fixing it.

### Configure the APT repository

1. In repository **Settings → Pages → Build and deployment**, select **GitHub
   Actions** as the source. Allow version tags to deploy to the `github-pages`
   environment if deployment restrictions are configured.
2. On a trusted machine with GnuPG, create a dedicated signing key with
   `gpg --full-generate-key`. Choose RSA, at least 3072 bits, a passphrase, and
   an appropriate expiry. Keep a secure backup of the private key and passphrase.
3. Run `gpg --list-secret-keys --keyid-format long` and record the full primary
   fingerprint. Verify and publish this fingerprint independently of GitHub
   Pages so users can authenticate the public key before trusting it.
4. In **Settings → Secrets and variables → Actions**, add repository secrets
   `APT_SIGNING_KEY` (the ASCII-armored private key, including its signing
   subkey if used) and `APT_SIGNING_PASSPHRASE`. Set repository variable
   `APT_SIGNING_FINGERPRINT` to the full 40-character primary fingerprint,
   without spaces. For example, with GitHub CLI authenticated to this repository,
   `gpg --armor --export-secret-keys FINGERPRINT | gh secret set APT_SIGNING_KEY`
   sends the key directly to GitHub. Set the passphrase with
   `gh secret set APT_SIGNING_PASSPHRASE` and enter it at the prompt. Do not put
   either secret in source control or chat.
5. After the signing credentials for all three platforms are configured, publish
   a tagged release. The APT job verifies both metadata signatures before Pages
   deployment. The archive contains only the latest release; updates replace the
   previous package. Key rotation requires communicating and installing a new
   trusted key before changing this configuration.

For a local notarized distribution build,
set `PARCHMINT_MACOS_SIGNING_IDENTITY` to your installed Developer ID identity,
`PARCHMINT_MACOS_NOTARY_PROFILE` to a `notarytool` keychain profile, and
`PARCHMINT_REQUIRE_NOTARIZATION=1`. The packager signs the completed app bundle,
verifies it, creates and verifies the DMG, signs and notarizes it, and staples the
ticket before calculating its checksum. See [Apple's distribution guide](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution).

The Windows executable, application windows, and all native packages use the
icons in `packaging/icons`, converted from the supplied ParchMint artwork.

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
