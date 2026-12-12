# TorporSync

Desktop sync companion for the [TorporSim](https://github.com/Maltahl/TorporSim) WoW Forever addon and the guild site.
TorporSync 0.4.0 goes with TorporSim 4.20.0: update both together.

## Download
Get the binary for your system from the latest [release](../../releases/latest):
- Windows: `torporsync-windows-x86_64.exe`
- macOS (Apple silicon and Intel): `torporsync-macos-universal`
- Linux: `torporsync-linux-x86_64`

TorporSync is not code-signed yet. Windows SmartScreen: More info, then Run anyway. macOS Gatekeeper: right-click, Open.

## Build
`cd torporsync && cargo build --release` (Rust stable). CI builds all three on every tag `v*` (`.github/workflows/torporsync.yml`).

## License
GPL-3.0-or-later, see [LICENSE](LICENSE).
