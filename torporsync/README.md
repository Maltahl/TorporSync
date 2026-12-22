# TorporSync

Companion for TorporSim and aggro.torpor.dk. `torporsync ui | update | link | run | status | install | unlink | backup | restore`, `--wow <folder>` to override discovery.
Protocol: docs/plans/2026-12-07-sync-protocol.md, section "TorporSync". Build: `cargo build --release` (Linux needs libdbus-1-dev).
Idea of the inbox addons credits Forever AI Companion (MIT, github.com/lucasmenares/forever-ai-companion); no code ported.

## The window (`torporsync ui`, also what a double-click opens)
A local page on `127.0.0.1` (random port, never a network address) served by this program: Status, Game folder (detected installs incl. Wine/Proton/Heroic/CrossOver prefixes + a folder browser), Account, Privacy, Characters, Log, Updates. Security: a one-use launch code opens a session cookie, every change needs a CSRF header, the Host must be exactly `127.0.0.1:<port>`, a strict Content-Security-Policy is on every answer, and the sync token, ntfy topic and webhook never reach the page (the log view hides anything that looks like a secret). `torporsync ui --no-browser` prints `UI <url>` instead of opening a browser; `--headless-check` starts the server, fetches its pages over loopback and exits 0 (CI). `torporsync ui --shortcut` makes a launcher (Linux .desktop, Windows Start menu .lnk, macOS ~/Applications/TorporSync.app).

## How questions arrive
`/john` in the game draws a strip of black/white cells at the top of the screen and takes a screenshot; `torporsync run` watches `<wow>/Screenshots`, decodes the strip, sends the question and deletes that screenshot (screenshots without a strip are never touched). Format: protocol doc section 6.

## Phone alerts (optional, off by default)
In the game type `/tsimphone on` (`/tsimphone test` queues a test). TorporSim then leaves a short list in its SavedVariables (what happened: ready check, group invite, queue popped; no names, gold or mail). TorporSync sends each new one to your own phone, from this computer only; nothing goes to aggro.torpor.dk. Set where in the config file (`config.json`, same place as Voice):
`{"ntfy_topic": "my-secret-topic", "discord_webhook": "https://discord.com/api/webhooks/..."}` (either or both; `ntfy_topic` may also be a full https URL of your own ntfy server). The topic and webhook are secrets: do not share them. SavedVariables are written at /reload or logout, so alerts arrive then, not live. Alerts older than an hour are dropped.

## Voice (optional)
Answers can be spoken: install [Piper](https://github.com/rhasspy/piper) and `ffmpeg`, then set the voice model in the config file (`torporsync status` shows where the data lives; the config is `config.json` in the OS config dir under `torporsync`):
`{"piper_model": "/path/to/voice.onnx", "piper": "/path/to/piper"}` (`piper` only when it is not on PATH). Each answer is written into one of 60 pre-shipped ogg slots in `AddOns/TorporSim/Voice` (each is used once, because the game keeps a sound it has played); after 60 answers the slots come back a day after the last one. Without these, answers are text only. In the addon the option "John speaks" (`johnSpeaks`) turns the playback off.

## Config backup (F336)
`torporsync backup [addon...]` copies TorporSim's SavedVariables (plus addons you name once, e.g. `backup Bagnon`; `--forget Bagnon` drops one) into the data folder's `backups/`. It runs only while WoW is closed (the game writes these files at logout), keeps the last 10 and skips a copy when nothing changed; `torporsync run` takes one at start when the game is closed. `torporsync restore` lists them, `torporsync restore N` shows the files, asks for `yes`, backs up the current files first and puts them back. Nothing is uploaded.
