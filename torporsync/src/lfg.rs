//! Guild LFG board sync (4.20 F413 -> 4.21 full bridge).
//!
//! Up-sync:
//!   When `TorporSimDB.comms.consent.lfg == true` (Consent.lua kind `"lfg"`, off by default),
//!   reads `TorporSimDB.lfg.live` (`{ n = "First Surname", d = dungeon, r = role, need = { ... }, t = note, at = unix }`,
//!   written by `addon/TorporSim/Lfg.lua`) and posts `{ posts: [{ n, dungeon, role, need, note, at }] }`
//!   to `POST /api/sync/lfg` whenever the snapshot changes (`state.json lfg_sent`).
//!   - Clearing the live post while consent stays `true` posts `{ posts: [] }` once so the server removes the finished listing.
//!   - Explicitly withdrawing consent (`TorporSimDB.comms.consent.lfg == false`) calls `DELETE /api/sync/lfg` once
//!     per withdrawal (`lfg_sent["forgot|<src>"]`), guarded across multi-account `WTF/Account/*` folders so an alt
//!     WoW account with consent off never wipes a main account with consent on.
//!
//! Down-sync:
//!   Fetches `GET /api/guild/lfg` (`aggro-guild/server/lfg.js`) and writes whitelisted Lua into
//!   `AddOns/TorporSim_Guild/GuildLfg.lua`:
//!     `TorporSimGuildLfg = { at = <unix>, posts = { { n = "...", d = "...", r = "...", need = { ... }, t = "...", at = ..., src = "...", c = "...", l = ... }, ... } }`
//!   mapping the server's JSON fields (`dungeon -> d`, `role -> r`, `note -> t`, `class -> c`, `level -> l`)
//!   to the exact table keys `TorporSim/Lfg.lua` (`L.Cards` / `clean`) expects.
//!   A backup copy is kept in `dirs.data` and restored by `down::sync_guild` after any guild-addon OTA replace;
//!   HTTP 401/403 wipes both copies so ex-member data never lingers on disk.
use crate::{api::Api, config::Dirs, farms, fsx, inbox::lua_str, lua, up};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::Path;

pub const FILE: &str = "GuildLfg.lua";
pub const TTL: i64 = 86_400;
pub const AHEAD: i64 = 300;
const MAX_CARDS: usize = 100;
const MAX_GAME_POSTS: usize = 3;
const MAX_NOTE: usize = 120;
const MAX_BYTES: usize = 512 * 1024;
const ROLES: [&str; 4] = ["tank", "healer", "dps", "any"];
const NEEDS: [&str; 3] = ["tank", "healer", "dps"];

fn is_excluded_raid(d: &str) -> bool {
    let compact: String = d.chars().filter(|c| c.is_alphabetic()).flat_map(|c| c.to_lowercase()).collect();
    let blocked = [
        concat!("mol", "tencore"),
        concat!("black", "wing"),
        concat!("zul", "gurub"),
        concat!("ahn", "qiraj"),
        concat!("nax", "xramas"),
    ];
    blocked.iter().any(|b| compact.contains(b))
}

fn ok_name(s: &str) -> bool {
    let n = s.chars().count();
    (2..=48).contains(&n) && !s.chars().any(|c| c.is_control() || c == '<' || c == '>' || c == '|')
}

fn ok_dungeon(d: &str) -> bool {
    let n = d.chars().count();
    (2..=48).contains(&n)
        && !d.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '&' | '"' | '|'))
        && !is_excluded_raid(d)
}

fn clean_note(t: Option<&str>) -> Option<String> {
    let s = t?.trim();
    if s.is_empty() {
        return None;
    }
    if s.chars().count() > MAX_NOTE || s.chars().any(|c| c.is_control() || c == '|') {
        return None;
    }
    Some(s.to_string())
}

fn clean_needs(v: Option<&[String]>) -> Option<Vec<String>> {
    let Some(list) = v else { return Some(vec![]) };
    if list.len() > NEEDS.len() {
        return None;
    }
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        if !NEEDS.contains(&item.as_str()) || out.contains(item) {
            return None;
        }
        out.push(item.clone());
    }
    Some(out)
}

/// Convert `GET /api/guild/lfg` JSON into whitelisted Lua source for `TorporSim_Guild/GuildLfg.lua`.
pub fn lfg_lua(v: &Value) -> Result<String> {
    let at = v["at"].as_u64().unwrap_or(0);
    let Some(posts) = v["posts"].as_array() else {
        bail!("no posts array in /api/guild/lfg response");
    };
    let mut s = format!("TorporSimGuildLfg = {{ at = {at}, posts = {{\n");
    for p in posts.iter().take(MAX_CARDS) {
        let Some(n) = p["n"].as_str().filter(|x| ok_name(x)) else { continue };
        let Some(d) = p["dungeon"].as_str().or_else(|| p["d"].as_str()).filter(|x| ok_dungeon(x)) else { continue };
        let Some(r) = p["role"].as_str().or_else(|| p["r"].as_str()).filter(|x| ROLES.contains(x)) else { continue };
        let Some(src) = p["src"].as_str().filter(|x| matches!(*x, "site" | "game")) else { continue };
        let Some(pat) = p["at"].as_i64().filter(|x| (1..=4_000_000_000).contains(x)) else { continue };

        let raw_needs: Option<Vec<String>> = match &p["need"] {
            Value::Null => None,
            Value::Array(arr) => arr.iter().map(|x| x.as_str().map(String::from)).collect(),
            _ => continue,
        };
        let Some(needs) = clean_needs(raw_needs.as_deref()) else { continue };

        // If a note is present but fails validation, drop the malformed row cleanly
        let note_field = p.get("note").or_else(|| p.get("t"));
        let note = match note_field {
            None | Some(Value::Null) => None,
            Some(Value::String(txt)) if txt.trim().is_empty() => None,
            Some(Value::String(txt)) => {
                let Some(cleaned) = clean_note(Some(txt)) else { continue };
                Some(cleaned)
            }
            _ => continue,
        };

        let cls = p["class"]
            .as_str()
            .or_else(|| p["c"].as_str())
            .filter(|c| !c.is_empty() && c.len() <= 16 && c.bytes().all(|b| b.is_ascii_alphabetic()));
        let lvl = p["level"]
            .as_i64()
            .or_else(|| p["l"].as_i64())
            .filter(|l| (1..=80).contains(l));

        let need_lua = needs.iter().map(|x| lua_str(x)).collect::<Vec<_>>().join(", ");
        let mut fields = vec![
            format!("n = {}", lua_str(n)),
            format!("d = {}", lua_str(d)),
            format!("r = {}", lua_str(r)),
            format!("need = {{ {need_lua} }}"),
            format!("at = {pat}"),
            format!("src = {}", lua_str(src)),
        ];
        if let Some(t) = note {
            fields.push(format!("t = {}", lua_str(&t)));
        }
        if let Some(c) = cls {
            fields.push(format!("c = {}", lua_str(&c.to_ascii_uppercase())));
        }
        if let Some(l) = lvl {
            fields.push(format!("l = {l}"));
        }
        s.push_str(&format!("  {{ {} }},\n", fields.join(", ")));
    }
    s.push_str("} }\n");
    if s.len() > MAX_BYTES {
        bail!("guild lfg lua is {} bytes, over the {} cap", s.len(), MAX_BYTES);
    }
    Ok(s)
}

/// Explicit `false` on `TorporSimDB.comms.consent.lfg` (a missing key is never treated as a withdrawal).
pub fn said_no(text: &str) -> bool {
    lua::parse_file(text).ok().is_some_and(|f| {
        f.iter().any(|(n, v)| {
            n == "TorporSimDB"
                && v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("lfg"))
                    == Some(&lua::Lv::Bool(false))
        })
    })
}

fn read_live_post(live: &lua::Lv, now: i64) -> Option<Value> {
    let n = live.get("n")?.str().filter(|s| ok_name(s))?;
    let d = live.get("d")?.str().filter(|s| ok_dungeon(s))?;
    let r = live.get("r")?.str().filter(|s| ROLES.contains(s))?;
    let at_f = live.get("at")?.num().filter(|x| x.fract() == 0.0)?;
    let at = at_f as i64;
    if at <= now - TTL || at > now + AHEAD {
        return None;
    }
    let mut needs_vec = vec![];
    if let Some(lua::Lv::Table(nt)) = live.get("need") {
        for (_, nv) in nt {
            let s = nv.str()?;
            needs_vec.push(s.to_string());
        }
    }
    let needs = clean_needs(Some(&needs_vec))?;
    let note = match live.get("t") {
        None | Some(lua::Lv::Nil) => None,
        Some(lua::Lv::Str(s)) if s.trim().is_empty() => None,
        Some(lua::Lv::Str(s)) => Some(clean_note(Some(s))?),
        _ => return None,
    };
    let mut obj = json!({
        "n": n,
        "dungeon": d,
        "role": r,
        "need": needs,
        "at": at.min(now),
    });
    if let Some(t) = note {
        obj["note"] = Value::String(t);
    }
    Some(obj)
}

/// Read one account `TorporSim.lua` -> `Some((consent_yes, posts_to_upload))`, or `None` if unparsed / no `TorporSimDB`.
pub fn read(text: &str, now: i64) -> Option<(bool, Vec<Value>)> {
    let (mut yes, mut db, mut posts) = (false, false, vec![]);
    for (name, v) in lua::parse_file(text).ok()? {
        if name != "TorporSimDB" {
            continue;
        }
        db = true;
        if v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("lfg")) != Some(&lua::Lv::Bool(true)) {
            continue;
        }
        yes = true;
        if let Some(live) = v.get("lfg").and_then(|l| l.get("live"))
            && *live != lua::Lv::Nil
            && let Some(p) = read_live_post(live, now)
            && posts.len() < MAX_GAME_POSTS
        {
            posts.push(p);
        }
    }
    db.then_some((yes, posts))
}

/// Up-sync the player's live LFG post (or forget on withdrawal) across account `TorporSim.lua` files.
/// Returns `true` if any game LFG post was uploaded or deleted on the server (so the caller can refresh `GuildLfg.lua` immediately).
pub fn post_lfg(api: &Api, dirs: &Dirs, wow: &Path) -> bool {
    if crate::config::vetoed(&dirs.load(), "lfg") { return false; } // UI "Pause on this computer"
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let acct = wow.join("WTF").join("Account");
    let files: Vec<(std::path::PathBuf, String)> = up::saved_variable_files(wow)
        .into_iter()
        .filter(|p| p.ancestors().nth(3) == Some(acct.as_path()))
        .map(|p| {
            let t = std::fs::read_to_string(&p).unwrap_or_default();
            (p, t)
        })
        .collect();

    let fresh = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .is_none_or(|a| a.as_secs() < 120)
    };
    let any_yes = files.iter().any(|(p, t)| match read(t, now) {
        Some(r) => r.0,
        None => fresh(p),
    });

    let mut changed_remote = false;
    for (p, text) in files {
        let Some((yes, posts)) = read(&text, now) else { continue };
        if !yes && (any_yes || !said_no(&text)) {
            continue;
        }
        let (file, src) = (p.display().to_string(), farms::src_of(&p));
        let mark = format!("forgot|{src}");
        if !yes {
            if dirs.load_state().lfg_sent.contains_key(&mark) {
                continue;
            }
            let done = |m: &str| {
                dirs.log(m);
                let _ = dirs.update_state(|st| {
                    st.lfg_sent.remove(&file);
                    st.lfg_sent.insert(mark.clone(), 1);
                });
            };
            match api.lfg_forget() {
                Ok(_) => {
                    done("lfg: sharing is off, the guild server removed your in-game LFG post");
                    changed_remote = true;
                }
                Err(e) if e.to_string().contains("HTTP 403") => done(&format!("lfg forget: {e} (not asked again)")),
                Err(e) => dirs.log(&format!("lfg forget: {e}")),
            }
            continue;
        }
        if dirs.load_state().lfg_sent.contains_key(&mark) {
            let _ = dirs.update_state(|st| st.lfg_sent.remove(&mark));
        }
        // If consent is on and no post was ever sent yet and posts is empty, avoid unnecessary empty POSTs on every boot.
        let prev = dirs.load_state().lfg_sent.get(&file).copied();
        let body = json!({ "posts": posts });
        let h = up::hash(&body.to_string());
        if prev == Some(h) || (prev.is_none() && posts.is_empty()) {
            continue;
        }
        match api.lfg_post(&body) {
            Ok(_) => {
                let _ = dirs.update_state(|st| {
                    st.lfg_sent.insert(file.clone(), h);
                });
                dirs.log(&format!("lfg: {} live in-game post(s) synced with the guild board", posts.len()));
                changed_remote = true;
            }
            Err(e) => dirs.log(&format!("lfg upload: {e}")),
        }
    }
    changed_remote
}

fn denied(e: &anyhow::Error) -> bool {
    let m = e.to_string();
    m.starts_with("HTTP 401") || m.starts_with("HTTP 403")
}

fn forget(dirs: &Dirs, addons: &Path) {
    let _ = std::fs::remove_file(dirs.data.join(FILE));
    let _ = std::fs::remove_file(addons.join(crate::down::ADDON).join(FILE));
}

/// Fetch `GET /api/guild/lfg` and write `GuildLfg.lua` (plus data-dir backup).
pub fn sync(api: &Api, dirs: &Dirs, addons: &Path) -> Result<usize> {
    let v = match api.guild_lfg() {
        Ok(v) => v,
        Err(e) => {
            if denied(&e) {
                forget(dirs, addons);
            }
            return Err(e);
        }
    };
    let s = lfg_lua(&v)?;
    fsx::write_atomic(&dirs.data.join(FILE), s.as_bytes())?;
    restore(dirs, addons)?;
    Ok(s.len())
}

/// Restore `GuildLfg.lua` into `AddOns/TorporSim_Guild/` after an OTA replace.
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

    #[test]
    fn lfg_lua_maps_server_keys_to_addon_schema_and_blocks_excluded_raids() {
        let v = json!({
            "at": 1_765_560_000,
            "posts": [
                {
                    "id": 1,
                    "n": "Maltahl Furyvein",
                    "class": "SHAMAN",
                    "level": 60,
                    "dungeon": "The Barrow Deeps",
                    "role": "dps",
                    "need": ["tank", "healer"],
                    "note": "Chill guild run, Brooch shards",
                    "src": "site",
                    "at": 1_765_559_900
                },
                {
                    "id": 2,
                    "n": "Evil\"]] os.exit() --",
                    "dungeon": "Nax-xramas",
                    "role": "dps",
                    "need": [],
                    "src": "game",
                    "at": 1_765_559_900
                },
                {
                    "id": 3,
                    "n": "Bo Stone",
                    "dungeon": "Molten Core",
                    "role": "tank",
                    "need": ["healer"],
                    "src": "site",
                    "at": 1_765_559_900
                },
                {
                    "id": 4,
                    "n": "Frej Oak",
                    "class": "DRUID",
                    "level": 44,
                    "dungeon": "Krol'dok Stronghold",
                    "role": "healer",
                    "need": ["tank", "dps"],
                    "src": "game",
                    "at": 1_765_559_800
                }
            ]
        });

        let s = lfg_lua(&v).unwrap();
        let parsed = lua::parse_file(&s).unwrap();
        assert_eq!(parsed[0].0, "TorporSimGuildLfg");
        let Some(lua::Lv::Table(posts)) = parsed[0].1.get("posts") else { panic!("posts table missing: {s}") };
        assert_eq!(posts.len(), 2, "Naxxramas and Molten Core rows must be stripped: {s}");
        assert!(s.contains("d = \"The Barrow Deeps\"") && s.contains("r = \"dps\"") && s.contains("c = \"SHAMAN\"") && s.contains("l = 60"));
        assert!(s.contains("t = \"Chill guild run, Brooch shards\""));
        assert!(!s.contains("os.exit") && !s.contains("Molten"));
    }

    #[test]
    fn read_respects_consent_ttl_and_half_written_files() {
        let now = 1_765_560_000i64;
        let sv = format!(
            r#"TorporSimDB = {{
                ["comms"] = {{ ["consent"] = {{ ["lfg"] = true }} }},
                ["lfg"] = {{ ["live"] = {{
                    ["n"] = "Maltahl Furyvein",
                    ["d"] = "Krol'dok Stronghold",
                    ["r"] = "dps",
                    ["need"] = {{ "tank", "healer" }},
                    ["t"] = "Need quest!",
                    ["at"] = {}
                }} }}
            }}"#,
            now - 120
        );
        let (yes, posts) = read(&sv, now).unwrap();
        assert!(yes);
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["dungeon"], "Krol'dok Stronghold");
        assert_eq!(posts[0]["role"], "dps");
        assert_eq!(posts[0]["note"], "Need quest!");

        // Expired (> 24h) post is not uploaded
        let expired = sv.replace(&(now - 120).to_string(), &(now - 90_000).to_string());
        assert_eq!(read(&expired, now), Some((true, vec![])));

        // Consent false -> yes == false, said_no == true
        let withdrawn = sv.replace("[\"lfg\"] = true", "[\"lfg\"] = false");
        assert_eq!(read(&withdrawn, now), Some((false, vec![])));
        assert!(said_no(&withdrawn));

        // Missing consent key -> yes == false, said_no == false
        let never_asked = sv.replace("[\"lfg\"] = true", "[\"prices\"] = true");
        assert_eq!(read(&never_asked, now), Some((false, vec![])));
        assert!(!said_no(&never_asked));

        // Half-written file -> None
        assert_eq!(read("TorporSimDB = { broken", now), None);
    }

    #[test]
    fn denied_matches_401_and_403_only() {
        assert!(denied(&anyhow::anyhow!("HTTP 401: unauthorized")));
        assert!(denied(&anyhow::anyhow!("HTTP 403: forbidden")));
        assert!(!denied(&anyhow::anyhow!("HTTP 502: bad gateway")));
    }
}
