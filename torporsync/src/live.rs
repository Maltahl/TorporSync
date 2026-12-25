//! What the site has, into the running game. The game reads the files of TorporSim_Guild at a login or /reload only, so a /reload showed what lay on this disk before it, and the
//! answers to what it had just sent waited for the next one. The same files therefore also go into the last inbox addons, which the addon loads one after the other some seconds
//! after the /reload and then every 45 minutes (addon/TorporSim/Live.lua): `TorporSimInboxNN = { live = 1, TorporSimSync = {..}, TorporSimGuildLfg = {..}, .. }`, each part as it
//! stands in its own file. Nobody tells us which slots the game has read already, so all of them carry the newest. How new they are says Sync.lua's own `ts`.
use crate::{down, dues, fsx, inbox, lfg, lua, prices, ratings, wants};
use anyhow::Result;
use std::path::Path;

/// (the global a file sets, the file in TorporSim_Guild); the addon takes no other name (Live.lua PARTS)
const PARTS: [(&str, &str); 6] = [("TorporSimSync", "Sync.lua"), ("TorporSimGuildLfg", lfg::FILE), ("TorporSimWants", wants::FILE), ("TorporSimRatings", ratings::FILE), ("TorporSimDues", dues::FILE), ("TorporSimPriceNow", prices::NOW)];

/// Write the slots when there is something new in them, or `always`: after a /reload the game wants to hear that nothing changed, too. -> written
pub fn push(addons: &Path, always: bool) -> Result<bool> {
    if !addons.join(inbox::slot_name(inbox::SLOTS)).is_dir() { return Ok(false) } // inbox::install makes them when TorporSync starts
    let mut body = String::new();
    for (name, file) in PARTS {
        let Ok(t) = std::fs::read_to_string(addons.join(down::ADDON).join(file)) else { continue };
        // one broken part would cost the game all of them
        if let (Some(v), true) = (t.strip_prefix(name).and_then(|x| x.trim_start().strip_prefix('=')), lua::parse_file(&t).is_ok_and(|f| f.len() == 1)) { body.push_str(&format!("{name} = {},\n", v.trim())) }
    }
    if !body.starts_with(PARTS[0].0) { return Ok(false) }
    let text = |n| format!("{} = {{ live = 1,\n{body}}}\n", inbox::slot_name(n).replace('_', ""));
    // the same but for Sync.lua's own time is no news
    let news = |t: &str| t.split_once(" ts = ").map(|(a, b)| format!("{a}{}", b.trim_start_matches(|c: char| c.is_ascii_digit())));
    if !always && std::fs::read_to_string(inbox::slot_file(addons, inbox::SLOTS)).is_ok_and(|old| news(&old) == news(&text(inbox::SLOTS))) { return Ok(false) }
    let mut r = Ok(true);
    for n in inbox::ANSWERS + 1..=inbox::SLOTS {
        // one the game reads this very moment (Windows keeps such a file) does not cost the others
        if let Err(e) = fsx::write_atomic(&inbox::slot_file(addons, n), text(n).as_bytes()) { r = Err(e) }
    }
    r
}
