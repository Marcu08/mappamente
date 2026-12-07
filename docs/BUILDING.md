# Building and packaging Mappamente

## Supported toolchain

- Minimum Rust: **1.95** (declared as `rust-version` in `Cargo.toml`, inherited
  by every workspace crate). The value comes from the highest `rust-version` in
  the locked dependency tree: egui/eframe 0.37.
- Edition: 2024. `Cargo.lock` is committed and CI always uses `--locked`.
- Local builds use whatever toolchain is installed (verified with 1.97.0).
  CI pins 1.95 explicitly; there is deliberately no `rust-toolchain.toml`,
  so developers are not forced to download a specific toolchain.

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
cargo build --release --locked -p mappamente --bin mappamente-desktop
```

## Linux prerequisites

eframe/egui need X11/Wayland development headers at build time. On Debian and
Ubuntu:

```bash
sudo apt-get update
sudo apt-get install -y \
  libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev \
  libx11-dev libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev
```

`fontdb` parses font configuration with the pure-Rust `fontconfig-parser`
crate: `libfontconfig1-dev` is **not** a build requirement. A running graphical
session (X11 or Wayland) is required to open the GUI; the CLI and MCP binaries
are headless.

At runtime the OS credential store is optional. On Linux `keyring` talks to a
D-Bus Secret Service provider; if none is available, set the provider's API key
environment variable instead. No credential is written to `.mappa` files.

## Windows and macOS

- Windows x64: Visual Studio Build Tools with the MSVC C++ workload (standard
  `x86_64-pc-windows-msvc` Rust host). The GUI registers `.mappa` per user,
  without administrator rights.
- macOS: Xcode Command Line Tools. CI builds `aarch64-apple-darwin` on
  `macos-latest`; Intel targets are not built or verified.
- macOS archives contain the raw executable, **not** a `.app` bundle. No code
  signing or notarisation is performed: distributing the binary may require
  the user to allow it in Gatekeeper. Apple credentials are not handled by CI.
- Windows binaries import `VCRUNTIME140.dll` and the Universal C Runtime. The
  archive does **not** bundle the Microsoft Visual C++ runtime; install the
  Microsoft Visual C++ 2015-2022 Redistributable (x64), or use a Windows image
  that already provides it. Compatibility with a clean Windows installation
  without that runtime has not been verified in this environment.

## Fonts and text rendering

The editor uses `Inter, Segoe UI, system-ui, sans-serif`; exports use the same
CSS family through `resvg`/`fontdb`. Inter is not bundled, so the effective
font is the first available family on the host: Segoe UI on Windows, the system
UI font on macOS, and usually a Sans/DejaVu family on Linux. Line wrapping is
computed from font metrics, so labels may occupy slightly different widths
across systems. Missing fonts fall back to a system font and never abort an
export. No proprietary font is redistributed.

## Packaging

CI produces one archive per platform, with the version read from
`cargo pkgid -p mappamente` (a single source of truth):

| Platform | Archive | Contents |
| --- | --- | --- |
| Windows x64 | `Mappamente-<version>-windows-x64.zip` | `mappamente-desktop.exe` desktop with embedded icon, `mappamente.exe` CLI, `mappamente-mcp.exe`, `assets/mappamente.ico`, `docs/`, README, CHANGELOG, licenses |
| Linux x64 | `Mappamente-<version>-linux-x64.tar.gz` | `mappamente-desktop` desktop, `mappamente` CLI, `mappamente-mcp`, `docs/`, README, CHANGELOG, licenses |
| macOS arm64 | `Mappamente-<version>-macos-arm64.zip` | `mappamente-desktop` desktop, `mappamente` CLI, `mappamente-mcp`, `docs/`, README, CHANGELOG, licenses |

The `docs/` directory contains the files linked from README: `BUILDING.md`,
`cli.md`, `design.md`, `file-format.md`, `logo.svg` and the two preview
images. The source-tree helper scripts under `scripts/` are not included in
binary archives; they are for building and packaging from a checkout.

The Windows packaging step runs `scripts/embed-icon.ps1` on
`mappamente-desktop.exe` before creating the archive and fails if the PE
resource directory does not contain both `RT_ICON` and `RT_GROUP_ICON`.

Each archive has a sibling `.sha256` file generated with SHA-256. Archives are
uploaded as GitHub Actions artifacts; CI never creates a Release or a tag.
No system libraries are bundled: Linux users must install the packages above.

## Configuration in tests

The platform config directory is resolved once at startup (`ConfigDir::system`)
and passed explicitly to the editor, so `ui.conf` and `recent.json` consumers
have no hidden dependency on process environment. Tests pass a `ConfigDir`
pointing at a temporary path; no test mutates environment variables, which
keeps parallel test runs independent.

## Dependency policy

`deny.toml` allows only permissive licenses (MIT, Apache-2.0, BSD, ISC, Unicode,
OFL and similar), restricts sources to crates.io and records **no advisory
exceptions**. Duplicate crate versions produce warnings, not build failures.
CI runs both `cargo audit` and `cargo deny check`; a newly reported advisory
must be triaged explicitly rather than ignored. At the time of writing
`cargo audit` reports **no vulnerability** and seven `unmaintained` warnings
(`chrono`, `instant`, `rustybuzz`, `ttf-parser`, `zbus_names`, `zvariant`,
`zvariant_derive`), all transitive and with no fixed upgrade available. They
are warnings, not suppressed advisories: no `audit.toml` ignore list and no
`deny.toml` exception exists.

## Verification status

The Windows build and the full test suite were executed locally. Linux tests,
build and packaging were executed on Ubuntu 26.04.1 in WSL2; the GUI was started
with software rendering through WSLg, while the hardware-accelerated path was
not verified. macOS was not verified. The GitHub Actions workflow has not run on
this candidate because no push was performed. A green Windows run does not imply
that the other platforms passed.
