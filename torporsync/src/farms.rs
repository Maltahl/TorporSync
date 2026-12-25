//! Guild-measured mob loot. A member who said yes to farm sharing (`TorporSimDB.comms.consent.farms == true`, Consent.lua kind "farms",
//! off by default) has their own loot per mob (`TorporSimDB.farmLoot[mob] = { k = kills, c = copper, i = { [item] = qty }, sk = { k, i } }`,
//! addon Farms.lua) sent to `POST /api/sync/farms` as `{ src, mobs: [{ n, k, c, i: [[id, qty]], sk?: { k, i } }] }`. The record is a
//! running total, so each upload is the file's whole snapshot (src = FNV-1a of the WoW account folder name: stable across Rust releases
//! and a moved WoW folder), sent only when it changed (`state.json farm_sent`: per file the hash of what went up). Consent withdrawn (an
//! explicit No): `DELETE /api/sync/farms?src=` once per withdrawal, for that src only (`farm_sent["forgot|<src>"]`).
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::path::Path;

pub const MAX_MOBS: usize = 3000; // the server's cap
const MAX_BYTES: usize = 800_000; // the site's proxy refuses a body over 1,000,000 bytes, and this one is a snapshot: it cannot go in parts
const MAX_ITEMS: usize = 100;

fn int(v: &lua::Lv, lo: i64, hi: i64) -> Option<i64> {
    v.num().filter(|n| n.fract() == 0.0 && *n >= lo as f64 && *n <= hi as f64).map(|n| n as i64)
}
/// `{ k, c?, i }` -> `(k, c, [[id, qty]])` within the server's bounds; None when the kills are missing
fn part(v: &lua::Lv) -> Option<(i64, i64, Vec<[i64; 2]>)> {
    let k = int(v.get("k")?, 0, 100_000)?;
    let c = v.get("c").and_then(|c| int(c, 0, k * 2_000_000)).unwrap_or(0);
    let mut items = vec![];
    if let Some(lua::Lv::Table(t)) = v.get("i") {
        for (id, q) in t {
            if let (Some(id), Some(q)) = (int(id, 1, 10_000_000), int(q, 1, k * 100)) { items.push([id, q]) }
        }
    }
    items.sort_by(|a, b| b[1].cmp(&a[1]).then(a[0].cmp(&b[0])));
    items.truncate(MAX_ITEMS);
    items.sort();
    Some((k, c, items))
}

/// One TorporSim.lua -> (consent "farms" given, the mobs as the server takes them); None when the file does not parse or has no
/// TorporSimDB (WoW half-way through writing it: never read as consent withdrawn).
pub fn read(text: &str) -> Option<(bool, Vec<Value>)> {
    let (mut out, mut yes, mut db) = (vec![], false, false);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        if v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("farms")) != Some(&lua::Lv::Bool(true)) { continue }
        yes = true;
        let Some(lua::Lv::Table(mobs)) = v.get("farmLoot") else { continue };
        for (n, r) in mobs {
            let Some(n) = n.str().filter(|n| (2..=64).contains(&n.chars().count()) && !n.starts_with('#')) else { continue }; // "#<npcId>": a mob whose name is not known yet stays local
            let Some((k, c, i)) = part(r) else { continue };
            let sk = r.get("sk").and_then(part).filter(|s| s.0 > 0);
            if k == 0 && sk.is_none() { continue } // nothing looted or skinned
            let (k, c, i) = if k == 0 { (0, 0, vec![]) } else { (k, c, i) }; // only skinned: no loot row
            let mut m = json!({ "n": n, "k": k, "c": c, "i": i });
            if let Some((sk, _, si)) = sk { m["sk"] = json!({ "k": sk, "i": si }) }
            out.push(m);
        }
    }
    // the most killed first, so a cut at MAX_MOBS or MAX_BYTES keeps the best-measured mobs
    out.sort_by(|a, b| b["k"].as_i64().cmp(&a["k"].as_i64()).then(a["n"].as_str().cmp(&b["n"].as_str())));
    out.truncate(MAX_MOBS);
    let mut bytes = 0;
    out.retain(|m| { bytes += m.to_string().len() + 1; bytes <= MAX_BYTES });
    db.then_some((yes, out))
}

pub const MAX_RUNS: usize = 60; // the addon keeps the last 60 recaps
const NEEDS_GOLD: i64 = 10_000_000_000; // 1 million gold in copper: the server's cap

/// The finished farms (`TorporSimDB.farmRuns`, Session.lua recaps) for the guild results page, newest first: `{ at, secs, value, kills,
/// zone, cls?, lvl?, top? }`. Farm, duration, gold, most looted item, class and level only: never bags, a position or a name.
/// A recap out of bounds is left out. Called only for a file that gave consent "farms".
pub fn read_runs(text: &str) -> Vec<Value> {
    let Ok(file) = lua::parse_file(text) else { return vec![] };
    let mut out = vec![];
    for (name, v) in file.iter() {
        if name != "TorporSimDB" { continue }
        // finished farms went up only under consent version 2 (Consent.lua farms 2: its text names them)
        if v.get("comms").and_then(|c| c.get("ver")).and_then(|c| c.get("farms")).and_then(|x| x.num()).unwrap_or(1.0) < 2.0 { continue }
        let Some(lua::Lv::Table(runs)) = v.get("farmRuns") else { continue };
        for (_, r) in runs {
            let (Some(at), Some(secs), Some(value), Some(kills)) = (r.get("at").and_then(|v| int(v, 1, 4_102_444_800)), r.get("secs").and_then(|v| int(v, 120, 86_400)),
                r.get("value").and_then(|v| int(&lua::Lv::Num(v.num()?.round()), 0, NEEDS_GOLD)), r.get("kills").and_then(|v| int(v, 0, 100_000))) else { continue };
            let Some(zone) = r.get("zone").and_then(|z| z.str()).filter(|z| (2..=64).contains(&z.chars().count())) else { continue };
            let mut m = json!({ "at": at, "secs": secs, "value": value, "kills": kills, "zone": zone });
            if let Some(c) = r.get("cls").and_then(|c| c.str()).filter(|c| (3..=12).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_uppercase())) { m["cls"] = json!(c) }
            if let Some(l) = r.get("lvl").and_then(|v| int(v, 1, 60)) { m["lvl"] = json!(l) }
            if let Some(t) = r.get("top").and_then(|v| int(v, 1, 10_000_000)) { m["top"] = json!(t) }
            out.push(m);
        }
    }
    out.sort_by(|a, b| b["at"].as_i64().cmp(&a["at"].as_i64()));
    out.truncate(MAX_RUNS);
    out
}

/// 64-bit FNV-1a (fixed, unlike std's DefaultHasher)
pub fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}
/// the file's src: `…/WTF/Account/<ACCOUNT>/SavedVariables/TorporSim.lua` -> fnv(ACCOUNT), else fnv(the whole path)
pub fn src_of(p: &Path) -> String {
    let acc = p.parent().and_then(|d| d.parent()).and_then(|d| d.file_name()).and_then(|n| n.to_str());
    format!("{:016x}", fnv(acc.unwrap_or(&p.display().to_string())))
}
/// Send each consenting file's snapshot when it changed; forget on the server when consent was withdrawn after sharing. Errors are logged.
pub fn post_farms(api: &Api, dirs: &Dirs, wow: &Path) {
    for p in up::saved_variable_files(wow) {
        let Ok(text) = up::read_sv(&p) else { continue };
        let Some((yes, mobs)) = read(&text) else { continue };
        let (file, src) = (p.display().to_string(), src_of(&p));
        // consent withdrawn (an explicit No): the server forgets this src once per withdrawal, whether or not this install remembers
        // sharing it (lost state.json, reinstall, moved folder, another install); "forgot|<src>" marks it done, a new Yes clears it
        let mark = format!("forgot|{src}");
        if !yes {
            if dirs.load_state().farm_sent.contains_key(&mark) || up::consent(&text, "farms") != Some(false) { continue }
            let done = |m: &str| { dirs.log(m); let _ = dirs.update_state(|st| { st.farm_sent.remove(&file); st.farm_sent.insert(mark.clone(), 1); }); };
            match api.farms_forget(&src) {
                Ok(_) => done("farms: sharing is off, the guild server forgot them"),
                Err(e) if e.to_string().contains("HTTP 403") => done(&format!("farms forget: {e} (not asked again)")),
                Err(e) => dirs.log(&format!("farms forget: {e}")), // tried again next pass
            }
            continue;
        }
        if crate::config::vetoed(&dirs.load(), "farms") { continue } // UI "Pause on this computer": a No above still counts
        if dirs.load_state().farm_sent.contains_key(&mark) { let _ = dirs.update_state(|st| st.farm_sent.remove(&mark)); }
        let body = json!({ "src": src, "mobs": mobs, "runs": read_runs(&text) });
        let h = up::hash(&body.to_string());
        if dirs.load_state().farm_sent.get(&file) == Some(&h) { continue }
        match api.farms(&body) {
            Ok(_) => {
                let _ = dirs.update_state(|st| { st.farm_sent.insert(file.clone(), h); });
                dirs.log(&format!("farms: loot of {} mobs and {} finished farms shared with the guild", body["mobs"].as_array().map_or(0, |m| m.len()), body["runs"].as_array().map_or(0, |m| m.len())));
            }
            Err(e) => dirs.log(&format!("farms upload: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true } }, ["farmLoot"] = {
        ["Defias Thug"] = { ["k"] = 30, ["c"] = 600, ["i"] = { [2589] = 9, [-1] = 2, [3] = 0.5 }, ["sk"] = { ["k"] = 4, ["i"] = { [2318] = 5 } } },
        ["Kobold Miner"] = { ["k"] = 0, ["c"] = 0, ["i"] = {} }, ["x"] = { ["k"] = 3 }, ["Wolf"] = { ["k"] = 50, ["c"] = 0 },
        ["Bear"] = { ["k"] = 0, ["c"] = 0, ["i"] = {}, ["sk"] = { ["k"] = 2, ["i"] = { [2318] = 2 } } } } }"#;

    #[test]
    fn read_needs_consent_and_keeps_only_sane_records() {
        let (yes, m) = read(SV).unwrap();
        assert!(yes);
        assert_eq!(m.len(), 3, "no kills and a 1-letter name are left out: {m:?}");
        assert_eq!(m[0], json!({ "n": "Wolf", "k": 50, "c": 0, "i": [] }), "the most killed first");
        assert_eq!(m[1], json!({ "n": "Defias Thug", "k": 30, "c": 600, "i": [[2589, 9]], "sk": { "k": 4, "i": [[2318, 5]] } }));
        assert_eq!(m[2], json!({ "n": "Bear", "k": 0, "c": 0, "i": [], "sk": { "k": 2, "i": [[2318, 2]] } }), "only skinned: kept");
        assert_eq!(read(&SV.replace("= true }", "= false }")), Some((false, vec![])));
        assert_eq!(read(&SV.replace("[\"farms\"]", "[\"prices\"]")), Some((false, vec![])), "price consent is not farm consent");
        assert_eq!(read("garbage {{"), None, "a half-written file is not consent withdrawn");
    }

    #[test]
    fn unnamed_number_records_never_leave_the_machine() {
        let sv = SV.replace("[\"x\"]", "[\"#1234\"] = { [\"k\"] = 40, [\"c\"] = 9 }, [\"x\"]");
        let (_, m) = read(&sv).unwrap();
        assert!(m.iter().all(|r| !r["n"].as_str().unwrap().starts_with('#')), "a #<npcId> record stays local: {m:?}");
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn src_is_the_account_folder_and_stable() {
        assert_eq!(fnv("a"), 0xaf63_dc4c_8601_ec8c, "FNV-1a 64 test vector");
        let a = src_of(Path::new("/x/_forever_/WTF/Account/FREJ/SavedVariables/TorporSim.lua"));
        assert_eq!(a, src_of(Path::new("/moved/elsewhere/WTF/Account/FREJ/SavedVariables/TorporSim.lua")), "a moved WoW folder keeps its src");
        assert_ne!(a, src_of(Path::new("/x/_forever_/WTF/Account/ALT/SavedVariables/TorporSim.lua")));
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn finished_farms_are_class_level_gold_and_top_item_only() {
        let sv = r#"TorporSimDB = { ["comms"] = { ["ver"] = { ["farms"] = 2 } }, ["farmRuns"] = {
            { ["at"] = 1000, ["secs"] = 600, ["value"] = 5000, ["kills"] = 40, ["zone"] = "Elwynn Forest", ["cls"] = "PRIEST", ["lvl"] = 12, ["top"] = 2589, ["x"] = 0.5, ["bags"] = { 1 } },
            { ["at"] = 2000, ["secs"] = 60, ["value"] = 1, ["kills"] = 1, ["zone"] = "Too Short" },
            { ["at"] = 3000, ["secs"] = 900, ["value"] = 9000, ["kills"] = 3, ["zone"] = "Westfall", ["cls"] = "pr1est", ["lvl"] = 99 } } }"#;
        let r = read_runs(sv);
        assert_eq!(r.len(), 2, "a run under 2 minutes is left out: {r:?}");
        assert_eq!(r[0], json!({ "at": 3000, "secs": 900, "value": 9000, "kills": 3, "zone": "Westfall" }), "newest first; a bad class and level are dropped, the run stays");
        assert_eq!(r[1], json!({ "at": 1000, "secs": 600, "value": 5000, "kills": 40, "zone": "Elwynn Forest", "cls": "PRIEST", "lvl": 12, "top": 2589 }), "no position, no bags");
        // the addon values loot at market price less the auction cut, so a real recap has a fraction of a copper: five of a player's six farms were dropped here
        assert_eq!(read_runs(&sv.replace("= 9000", "= 30926.95"))[0]["value"], json!(30927));
        assert!(read_runs(&sv.replace("[\"farms\"] = 2", "[\"farms\"] = 1")).is_empty(), "consent given under the old text: the finished farms stay home");
        assert!(read_runs("garbage {{").is_empty());
    }
}
