# ParchMint

**Purpose:** Write and organize novels on Windows, macOS, and Linux. ParchMint
keeps projects in ordinary local files and records save history without an
online account.

![In ParchMint, a writer attaches a lore document to Ask, opens the passage cited in the reply, and turns the conversation into a Research note before syncing the project.](docs/assets/parchmint-tour.gif)

Recorded in [ParchMint 0.2.1](https://github.com/pmarathe25/ParchMint/commit/2d9c26b2568da4d799c682926b0a69aea645229a) with a sample project and scripted AI replies. [Set up the assistant](docs/user-guide.md#use-the-assistant).

## Install

Download a Windows MSI, macOS DMG, or Linux DEB from
[GitHub Releases](https://github.com/pmarathe25/ParchMint/releases).
The [installation guide](docs/install.md) covers setup, updates, and removal.
Rust is needed only to build from source.

## Run from source

Use the pinned toolchain in [rust-toolchain.toml](rust-toolchain.toml):

```console
cargo run --locked -j 1 -p parchmint-desktop --bin parchmint
```

The desktop uses GPU rendering when a compatible adapter is available and
falls back to software rendering otherwise. Set `ICED_BACKEND=tiny-skia` to
force the software renderer for troubleshooting.

Build an optimized executable with:

```console
cargo build --release --locked -j 1 -p parchmint-desktop --bin parchmint
```

Output is `target/release/parchmint` on macOS and Linux or
`target/release/parchmint.exe` on Windows.
[Packaging](packaging/README.md) covers native installers and release builds.

## Development

For UI reviews, [launch and use the native application with a disposable project](tests/parchmint-ui-driver/USABILITY.md#launch-and-use-the-native-application).
The guide covers interactive review, screenshots, and reopening saved work.

Run compilation commands one at a time with one job on memory-limited machines:

```console
cargo check --workspace --all-targets --locked -j 1
cargo test --workspace --locked -j 1
cargo clippy --workspace --all-targets --locked -j 1 -- -D warnings
cargo fmt --all --check
```

`.cargo/config.toml` selects the software backend for deterministic UI tests;
the installed application still chooses the available GPU renderer.

## Documentation

- **Use ParchMint:** [User guide](docs/user-guide.md).
- **Understand the system:** [Architecture](docs/architecture/architecture.md).
- **Change a component:** [Documentation index](docs/README.md) and component READMEs.

Tests define supported behavior. [AGENTS.md](AGENTS.md) maps contributor instructions.

## License

ParchMint is licensed under the [GNU GPL, version 3 or later](LICENSE).
