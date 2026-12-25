# TorporSync

Desktop sync companion for the [TorporSim](https://github.com/Maltahl/TorporSim) WoW Forever addon and the guild site.
TorporSync 0.7.0 goes with TorporSim 4.29.0: update both together.

## Download
Get the binary for your system from the latest [release](../../releases/latest):
- Windows: `torporsync-windows-x86_64.exe`
- macOS (Apple silicon and Intel): `torporsync-macos-universal`
- Linux: `torporsync-linux-x86_64`

TorporSync is not code-signed yet. Windows SmartScreen: More info, then Run anyway. macOS Gatekeeper: right-click, Open.

## Use
Double-click (or run `torporsync` with no command): TorporSync opens its window in your web browser (a page served by TorporSync on
your own computer, `127.0.0.1` only; it is not on the internet). It finds WoW, lets you pick the game folder (or browse for it), links this computer to your
aggro.torpor.dk account once, then keeps running while you play. Leave the console window open; closing it stops TorporSync.
The window has Status, Game folder, Account, Privacy (your in-game answers, read-only, plus a "Pause on this computer" switch per upload kind),
Characters (an upload switch per character), Log and Updates (TorporSync itself, and the guild addon). Updating TorporSync is only ever a button press
(or `torporsync update`); it checks the download against the site's size and checksum first. `torporsync --no-ui` keeps the old console-only flow.

**When it syncs:** the game writes its file only at a `/reload` or logout. That moment TorporSync fetches what the guild site has for you (raids, sign-ups, orders, your lists, LFG,
loot wishes, the auction prices of this hour), sends what you did in the game, and fetches once more what that changed. TorporSim takes the news in seconds after the `/reload`, so one
`/reload` syncs both ways. In between it asks the site every ten minutes, and TorporSim looks again every 45 minutes while you play.

Open it like any program (made on your computer, so Windows and macOS do not flag it):
- Windows: press "Make a shortcut" on the Status screen (or run `torporsync ui --shortcut`); "TorporSync" is then in the Start menu.
- macOS: the same button makes `~/Applications/TorporSync.app`; open it from Launchpad or Spotlight.
- Linux: the same button makes `~/.local/share/applications/torporsync.desktop`; it shows up in your applications menu.

Other commands:
- `torporsync sync` / `torporsync sync --now`: one up and down pass right away (what the running program does on its ticks), then exit.
  Up: your character exports and everything else you said yes to in the addon. Down: the guild addon, and all the site has for the game.
  The log is `torporsync.log` in TorporSync's data folder.
- `torporsync ui` opens the window (starts it when it is not running; a second copy is never started), `torporsync update` installs the newest TorporSync.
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
