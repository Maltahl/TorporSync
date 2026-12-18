# TorporSync

Desktop sync companion for the [TorporSim](https://github.com/Maltahl/TorporSim) WoW Forever addon and the guild site.
TorporSync 0.6.0 goes with TorporSim 4.23.0: update both together.

## Download
Get the binary for your system from the latest [release](../../releases/latest):
- Windows: `torporsync-windows-x86_64.exe`
- macOS (Apple silicon and Intel): `torporsync-macos-universal`
- Linux: `torporsync-linux-x86_64`

TorporSync is not code-signed yet. Windows SmartScreen: More info, then Run anyway. macOS Gatekeeper: right-click, Open.

## Use
Double-click (or run `torporsync` with no command): it finds WoW, sets up, links this computer to your aggro.torpor.dk account once,
then keeps running while you play. Other commands:
- `torporsync sync` / `torporsync sync --now`: one up and down pass right away (what the running program does on its ticks), then exit.
  Up: your character exports, orders, price and route uploads you said yes to in the addon. Down: the guild board, LFG, updates.
  The log is `torporsync.log` in TorporSync's data folder.
- `torporsync status`, `torporsync link`, `torporsync unlink`, `torporsync install`, `torporsync backup`, `torporsync restore`: see `torporsync --help`.

What goes up is always behind the addon's own consent boxes. Dungeon routes (consent "routes"): your finished dungeon runs (floors,
boss kill times and spots, clicked objects, rares seen) without any player names; turning the box off makes the guild server forget them.
Player ratings (consent "ratings"): only the ratings you chose to share with your guild (thumb, tags, weight; a note only if you also ticked "Share note") go up,
never a private note; the guild's rating totals (2+ raters, no rater names) come down into the guild addon. Turning the box off makes the guild server forget your ratings
and removes the totals from this computer.

## Build
`cd torporsync && cargo build --release` (Rust stable). CI builds all three on every tag `v*` (`.github/workflows/torporsync.yml`).

## License
GPL-3.0-or-later, see [LICENSE](LICENSE).
