//! Guild wants (owner 2026-12-09): `GET /api/guild/wants` (aggro server/wants.js: the items guild members who said yes to consent "wants"
//! planned or wished for, with their gain %) -> `AddOns/TorporSim_Guild/Wants.lua` (`TorporSimWants = { at, items = { [id] = { { n = "Bo Smith",
//! g = 5.1 } } } }`), read by the addon's loot roll advice (Rolls.lua: "Bo wants it"). Every hour; a copy kept in the data dir to put back
//! after a guild-addon replace. Names and numbers are whitelisted here: the JSON becomes Lua source.
use crate::{api::Api, config::Dirs, fsx, inbox::lua_str};
use anyhow::{Result, bail};
use serde_json::Value;
use std::path::Path;

pub const FILE: &str = "Wants.lua";
const MAX_ITEMS: usize = 5000;
const MAX_PER_ITEM: usize = 20;
const MAX_BYTES: usize = 2 << 20;

pub fn wants_lua(v: &Value) -> Result<String> {
    let at = v["at"].as_u64().unwrap_or(0);
    let mut s = format!("TorporSimWants = {{ at = {at}, items = {{\n");
    let Some(items) = v["wants"].as_object() else { bail!("no wants in the answer") };
    for (id, list) in items.iter().take(MAX_ITEMS) {
        if id.is_empty() || id.len() > 8 || !id.bytes().all(|c| c.is_ascii_digit()) { continue }
        let Some(list) = list.as_array() else { continue };
        let mut row = vec![];
        for w in list.iter().take(MAX_PER_ITEM) {
            let Some(n) = w["n"].as_str().filter(|n| !n.is_empty() && n.chars().count() <= 48) else { continue };
            let g = w["g"].as_f64().filter(|g| g.is_finite() && *g > -100.0 && *g < 1000.0).map(|g| format!(", g = {:.1}", g)).unwrap_or_default();
            row.push(format!("{{ n = {}{g} }}", lua_str(n)));
        }
        if !row.is_empty() { s.push_str(&format!("[{id}] = {{ {} }},\n", row.join(", "))); }
    }
    s.push_str("} }\n");
    if s.len() > MAX_BYTES { bail!("wants are {} bytes, over the {} cap", s.len(), MAX_BYTES) }
    Ok(s)
}

/// Fetch the guild's wants and write them (and the data-dir copy). -> bytes written
/// Not a member (any more) or unlinked (HTTP 401/403): both copies go, so no guildmate's list stays behind.
pub fn sync(api: &Api, dirs: &Dirs, addons: &Path) -> Result<usize> {
    let v = match api.guild_wants() {
        Ok(v) => v,
        Err(e) => {
            if denied(&e) { forget(dirs, addons) }
            return Err(e);
        }
    };
    let s = wants_lua(&v)?;
    fsx::write_atomic(&dirs.data.join(FILE), s.as_bytes())?;
    restore(dirs, addons)?;
    Ok(s.len())
}

pub(crate) fn denied(e: &anyhow::Error) -> bool { let m = e.to_string(); m.starts_with("HTTP 401") || m.starts_with("HTTP 403") }

fn forget(dirs: &Dirs, addons: &Path) {
    let _ = std::fs::remove_file(dirs.data.join(FILE));
    let _ = std::fs::remove_file(addons.join(crate::down::ADDON).join(FILE));
}

/// Put the kept file into TorporSim_Guild (after a guild-addon replace dropped it); nothing when there is none or no guild addon.
pub fn restore(dirs: &Dirs, addons: &Path) -> Result<()> {
    let d = addons.join(crate::down::ADDON);
    match std::fs::read(dirs.data.join(FILE)) {
        Ok(b) if d.is_dir() => fsx::write_atomic(&d.join(FILE), &b),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lua;
    use serde_json::json;

    #[test]
    fn wants_lua_whitelists_and_parses() {
        let v = json!({ "at": 7, "wants": { "12345": [{ "n": "Bo Smith", "g": 5.14 }, { "n": "Al\"]] os.exit()" }, { "n": "", "g": 1 }, { "g": 2 }],
            "x\"]]": [{ "n": "Evil" }], "678": [{ "n": "Cy", "g": 1e9 }] } });
        let s = wants_lua(&v).unwrap();
        let p = lua::parse_file(&s).unwrap();
        assert_eq!(p[0].0, "TorporSimWants");
        let items = p[0].1.get("items").unwrap();
        let lua::Lv::Table(t) = items else { panic!() };
        assert_eq!(t.len(), 2, "bad keys dropped: {s}");
        assert!(s.contains("g = 5.1") && !s.contains("Evil") && !s.contains("1000000000"), "{s}");
        assert!(wants_lua(&json!({ "at": 1 })).is_err(), "no wants: nothing written");
    }

    #[test]
    fn denied_is_401_or_403_only() {
        assert!(denied(&anyhow::anyhow!("HTTP 403: not a member")) && denied(&anyhow::anyhow!("HTTP 401: x")));
        assert!(!denied(&anyhow::anyhow!("HTTP 500: x")) && !denied(&anyhow::anyhow!("network: down")));
    }
}
