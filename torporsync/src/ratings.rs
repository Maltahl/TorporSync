//! SOC-09: same-faction player ratings. The addon (Rating.lua, consent "ratings", off by default) keeps `TorporSimDB.ratings = { me, main, r = { [key] = {
//! nm, rg, f, u, tg, note, s, sn, w, e, at } } }`. Up: only the ratings with `s = true` (the member chose to share), a note only when `sn = true` too, only with
//! the consent, to `POST /api/sync/ratings` when the set changed (`state.json rating_sent["all"]`: the hash of the union of all consenting files; an explicit No that
//! no new set follows, because nobody says Yes or the kind is paused here: `DELETE /api/sync/ratings` once per withdrawal). Every field is re-checked here (bounds, tag pairing, no control characters). Down: `GET /api/ratings/aggregate` (totals only, no rater names,
//! 2+ raters) -> `AddOns/TorporSim_Guild/Ratings.lua` (`TorporSimRatings = { at, agg = { ["pvp/dax holt"] = { up, down, raters, score, tags = { [1] = 3 } } } }`)
//! when some file has the consent; without it the file goes. The JSON becomes Lua source, so keys and numbers are whitelisted.
use crate::{api::Api, config::Dirs, fsx, inbox::lua_str, lua, up};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::Path;

pub const FILE: &str = "Ratings.lua";
pub const MAX_RATINGS: usize = 200; // server LIMITS.ratings
const MAX_AGG: usize = 5000;
const MAX_BYTES: usize = 2 << 20;
const DAY: i64 = 86_400;
const POS: i64 = 0b11_1111;
const NEG: i64 = 0b111_1100_0000;

fn int(v: Option<&lua::Lv>, lo: i64, hi: i64) -> Option<i64> {
    v?.num().filter(|n| n.fract() == 0.0 && *n >= lo as f64 && *n <= hi as f64).map(|n| n as i64)
}
fn plain(s: &str) -> bool { !s.chars().any(|c| c.is_control() || matches!(c, '|' | '<' | '>')) }
/// "First Surname": exactly two words of letters, ' or -
fn full_name(s: &str) -> Option<String> {
    let w: Vec<&str> = s.split_whitespace().collect();
    let ok = |x: &str| (2..=24).contains(&x.chars().count()) && x.chars().all(|c| c.is_alphabetic() || c == '\'' || c == '-');
    (w.len() == 2 && w.iter().all(|x| ok(x))).then(|| w.join(" "))
}
/// The rated player's realm as the site knows it: a ruleset, else "Forever" (the guild's own realm there). The Forever client names no realm, and up to 4.28.3 the
/// addon saved the rater's surname here: as a realm it kept every rating apart from the others', and one with an accent was not sent at all.
fn realm(s: Option<&str>) -> &str {
    s.filter(|s| ["pvp", "pve", "rp-pvp", "rp-pve", "hardcore"].contains(&s.to_ascii_lowercase().as_str())).unwrap_or("Forever")
}

/// one stored rating -> the upload shape; None when it is not shared or out of bounds. `now` = unix seconds
fn one(x: &lua::Lv, now: i64) -> Option<Value> {
    if x.get("s") != Some(&lua::Lv::Bool(true)) { return None }
    let u = int(x.get("u"), -1, 1).filter(|u| *u != 0)?;
    let tg = int(x.get("tg"), 0, POS | NEG).filter(|t| if u > 0 { t & NEG == 0 } else { t & POS == 0 })?;
    let n = full_name(x.get("nm")?.str()?)?;
    let g = realm(x.get("rg").and_then(|g| g.str()));
    let f = x.get("f")?.str().filter(|f| *f == "alliance" || *f == "horde")?;
    let w = x.get("w")?.num().filter(|w| (0.0..=1.0).contains(w))?;
    let e = int(x.get("e"), now - 180 * DAY, now + 300)?;
    let at = int(x.get("at"), now - 180 * DAY, now + 300)?;
    let mut o = json!({ "n": n, "g": g, "f": f, "u": u, "t": tg, "w": (w * 100.0).round() / 100.0, "e": e, "at": at });
    let note = x.get("note").and_then(|n| n.str()).map(str::trim).filter(|n| !n.is_empty() && n.chars().count() <= 100 && plain(n));
    if let (Some(note), Some(lua::Lv::Bool(true))) = (note, x.get("sn")) {
        o["note"] = json!(note);
    }
    Some(o)
}

/// One TorporSim.lua -> (consent "ratings" given, the rating character, the main, the shared ratings newest first, at most MAX_RATINGS);
/// None when the file does not parse or has no TorporSimDB (half-way written: never read as consent withdrawn).
pub fn read(text: &str, now: i64) -> Option<(bool, String, String, Vec<Value>)> {
    let (mut yes, mut db, mut me, mut main, mut out) = (false, false, String::new(), String::new(), vec![]);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        if v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("ratings")) != Some(&lua::Lv::Bool(true)) { continue }
        yes = true;
        let Some(r) = v.get("ratings") else { continue };
        me = r.get("me").and_then(|m| m.str()).and_then(full_name).unwrap_or_default();
        main = r.get("main").and_then(|m| m.str()).and_then(full_name).unwrap_or_else(|| me.clone());
        if let Some(lua::Lv::Table(t)) = r.get("r") { out.extend(t.iter().filter_map(|(_, x)| one(x, now))); }
    }
    out.sort_by_key(|r| -r["at"].as_i64().unwrap_or(0));
    out.truncate(MAX_RATINGS);
    db.then_some((yes, me, main, out))
}

pub(crate) fn now_secs() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0) }

/// Send the shared ratings of every consenting SavedVariables file as ONE set (the server keeps one set per computer, so two WoW accounts must not replace
/// each other's), when it changed; forget on the server once after an explicit No (up::withdrawn). Errors are logged, tried again next pass.
pub fn post_ratings(api: &Api, dirs: &Dirs, wow: &Path) {
    let files = up::account_files(wow);
    let (mut any_yes, mut me, mut main, mut all, mut parts) = (false, String::new(), String::new(), Vec::<Value>::new(), vec![]);
    for (p, (yes, m, mn, list)) in files.iter().filter_map(|(p, t)| Some((p, read(t, now_secs())?))) {
        if !yes { continue }
        any_yes = true;
        if me.is_empty() { (me, main) = (m, mn) }
        if !list.is_empty() { parts.push((p.display().to_string(), 1)) }
        all.extend(list);
    }
    let mark = "forgot|all".to_string();
    let sent = dirs.load_state().rating_sent;
    let paused = crate::config::vetoed(&dirs.load(), "ratings"); // UI "Pause on this computer": nothing goes up, a No still counts
    // an account says No after its ratings went up, and no new set will replace them: the one that says Yes has no rating character yet, or the kind is paused
    let left = any_yes && (me.is_empty() && sent.contains_key("all") && files.iter().any(|(_, t)| up::consent(t, "ratings") == Some(false)) || paused && up::left_in_set(&files, "ratings", &sent, ""));
    if !any_yes || left {
        if !left && (sent.contains_key(&mark) || !up::withdrawn(&files, "ratings")) { return }
        let done = |m: &str| { dirs.log(m); let _ = dirs.update_state(|st| { st.rating_sent.retain(|_, _| false); st.rating_sent.insert(mark.clone(), 1); }); };
        match api.ratings_forget() {
            Ok(_) => done("ratings: sharing is off, the guild server forgot them"),
            Err(e) if e.to_string().contains("HTTP 403") => done(&format!("ratings forget: {e} (not asked again)")),
            Err(e) => dirs.log(&format!("ratings forget: {e}")),
        }
        return;
    }
    if paused { return }
    if sent.contains_key(&mark) { let _ = dirs.update_state(|st| st.rating_sent.remove(&mark)); }
    if me.is_empty() { return } // no rating character named yet: nothing to attribute the set to
    // one rating per (player, realm): the newest edit wins across files
    all.sort_by_key(|r| -r["at"].as_i64().unwrap_or(0));
    let mut seen = std::collections::HashSet::new();
    all.retain(|r| seen.insert(format!("{}|{}", r["n"], r["g"])));
    all.truncate(MAX_RATINGS);
    let body = json!({ "consent": true, "v": 1, "char": me, "main": main, "ratings": all });
    let h = up::hash(&body.to_string());
    let state = dirs.load_state();
    let note = |parts: Vec<(String, u64)>| { let _ = dirs.update_state(|st| st.rating_sent = parts.into_iter().chain([("all".into(), h)]).collect()); };
    if state.rating_sent.get("all") == Some(&h) { return if up::unmarked(&parts, &state.rating_sent) { note(parts) } }
    if all.is_empty() && !state.rating_sent.contains_key("all") { return } // never shared anything: nothing to replace
    // the set replaces the last one: without this file's ratings the server would forget them
    if let Some((p, _)) = files.iter().find(|(_, t)| lua::parse_file(t).is_err()) { return dirs.log(&format!("ratings: {} cannot be read now, nothing is sent until it can", p.display())) }
    match api.ratings(&body) {
        Ok(_) => {
            note(parts);
            dirs.log(&format!("ratings: {} shared with the guild", all.len()));
        }
        Err(e) => dirs.log(&format!("ratings upload: {e}")),
    }
}

/// true when some SavedVariables file says yes to consent "ratings"
pub fn consent_given(wow: &Path) -> bool {
    up::saved_variable_files(wow).iter().any(|p| up::read_sv(p).ok().and_then(|t| read(&t, now_secs())).is_some_and(|r| r.0))
}

pub fn ratings_lua(v: &Value) -> Result<String> {
    let at = v["at"].as_u64().unwrap_or(0);
    let mut s = format!("TorporSimRatings = {{ at = {at}, agg = {{\n");
    let Some(m) = v["ratings"].as_object() else { bail!("no ratings in the answer") };
    for (k, a) in m.iter().take(MAX_AGG) {
        let Some((r, n)) = k.split_once('/') else { continue };
        if r.is_empty() || r.len() > 30 || !r.bytes().all(|c| c.is_ascii_lowercase() || c == b'-') || full_name(n).map(|f| f.to_lowercase()).as_deref() != Some(n) { continue }
        let c = |f: &str| a[f].as_u64().filter(|n| *n <= 100_000);
        let (Some(up), Some(down), Some(raters)) = (c("up"), c("down"), c("raters")) else { continue };
        let score = a["score"].as_f64().filter(|s| (-1.0..=1.0).contains(s)).unwrap_or(0.0);
        let mut tags = vec![];
        if let Some(t) = a["tags"].as_object() {
            for (id, n) in t { if let (Ok(i @ 1..=11), Some(n @ 0..=100_000)) = (id.parse::<u32>(), n.as_u64()) { tags.push(format!("[{i}] = {n}")) } }
        }
        s.push_str(&format!("[{}] = {{ up = {up}, down = {down}, raters = {raters}, score = {score:.2}, tags = {{ {} }} }},\n", lua_str(k), tags.join(", ")));
    }
    s.push_str("} }\n");
    if s.len() > MAX_BYTES { bail!("ratings are {} bytes, over the {} cap", s.len(), MAX_BYTES) }
    Ok(s)
}

/// Fetch the guild aggregate and write it (and the data-dir copy), only when this machine said yes to consent "ratings"; else both copies go.
/// Not a member (HTTP 401/403) also removes both. -> bytes written (0 = removed)
pub fn sync(api: &Api, dirs: &Dirs, addons: &Path, wow: &Path) -> Result<usize> {
    if !consent_given(wow) { forget(dirs, addons); return Ok(0) }
    let v = match api.ratings_aggregate() {
        Ok(v) => v,
        Err(e) => {
            let m = e.to_string();
            if m.starts_with("HTTP 401") || m.starts_with("HTTP 403") { forget(dirs, addons) }
            return Err(e);
        }
    };
    let s = ratings_lua(&v)?;
    fsx::write_atomic(&dirs.data.join(FILE), s.as_bytes())?;
    restore(dirs, addons)?;
    Ok(s.len())
}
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
    const NOW: i64 = 1_800_000_000;

    fn sv(extra: &str, yes: bool) -> String {
        format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = {yes} }} }}, ["ratings"] = {{ ["me"] = "Ann Stone", ["main"] = "Ann Stone", ["r"] = {{
        ["pvp/dax holt"] = {{ ["nm"] = "Dax Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["note"] = "calm tank", ["s"] = true, ["sn"] = false, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }},
        ["pvp/fay holt"] = {{ ["nm"] = "Fay Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = -1, ["tg"] = 64, ["note"] = "left mid run", ["s"] = true, ["sn"] = true, ["w"] = 0.5, ["e"] = {e}, ["at"] = {a} }},
        ["pvp/gus holt"] = {{ ["nm"] = "Gus Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["note"] = "private", ["s"] = false, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }},
        ["pvp/bad tags"] = {{ ["nm"] = "Bad Tags", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 64, ["s"] = true, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }},
        ["pvp/ctl note"] = {{ ["nm"] = "Ctl Note", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 0, ["note"] = "a|b", ["s"] = true, ["sn"] = true, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }},
        ["x"] = {{ ["nm"] = "Alone", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 0, ["s"] = true, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }} {extra} }} }} }}"#,
            e = NOW - 3600, a = NOW - 60)
    }

    #[test]
    fn upload_keeps_only_shared_valid_ratings_and_notes_only_when_ticked() {
        let (yes, me, main, list) = read(&sv("", true), NOW).unwrap();
        assert!(yes);
        assert_eq!((me.as_str(), main.as_str()), ("Ann Stone", "Ann Stone"));
        let names: Vec<_> = list.iter().map(|r| r["n"].as_str().unwrap()).collect();
        assert_eq!(names.len(), 3, "{names:?}: unshared, wrong tag pairing and a first name alone stay home");
        let dax = list.iter().find(|r| r["n"] == "Dax Holt").unwrap();
        assert!(dax.get("note").is_none(), "a note without 'share note' never goes: {dax}");
        let fay = list.iter().find(|r| r["n"] == "Fay Holt").unwrap();
        assert_eq!(fay["note"], "left mid run");
        assert_eq!(fay["t"], 64);
        let ctl = list.iter().find(|r| r["n"] == "Ctl Note").unwrap();
        assert!(ctl.get("note").is_none(), "a note with control characters is dropped, the rating stays");
        assert!(!json!(list).to_string().contains("private"), "a private note never goes up");
    }

    #[test]
    fn a_surname_is_no_realm() {
        // 4.28.3 on the live client: the rater's own surname stands where the realm belongs
        for (saved, sent) in [("Furyvein", "Forever"), ("Østerby", "Forever"), ("?", "Forever"), ("Forever", "Forever"), ("RP-PvP", "RP-PvP"), ("PvP", "PvP")] {
            let (_, _, _, list) = read(&sv("", true).replace("[\"rg\"] = \"PvP\"", &format!("[\"rg\"] = \"{saved}\"")), NOW).unwrap();
            assert!(list.len() == 3 && list.iter().all(|r| r["g"] == sent), "{saved}: {list:?}");
        }
        assert_eq!(read(&sv("", true).replace("[\"rg\"] = \"PvP\", ", ""), NOW).unwrap().3.len(), 3, "none saved");
    }

    #[test]
    fn no_consent_no_ratings_and_half_written_is_not_withdrawal() {
        let (yes, _, _, list) = read(&sv("", false), NOW).unwrap();
        assert!(!yes && list.is_empty(), "staged ratings without consent are ignored");
        assert!(read("garbage {{", NOW).is_none());
        assert!(read("Other = {}", NOW).is_none(), "no TorporSimDB: not a withdrawal");
        assert!(!read(&sv("", true).replace("[\"ratings\"] = true", "[\"farms\"] = true"), NOW).unwrap().0, "farm consent is not rating consent");
    }

    #[test]
    fn download_lua_whitelists_keys_and_numbers_and_parses() {
        let v = json!({ "at": 5, "ratings": { "pvp/dax holt": { "up": 3, "down": 1, "raters": 4, "score": 0.5, "tags": { "1": 2, "99": 3 } },
            "pvp/x\"]]os.exit()": { "up": 1, "down": 1, "raters": 2, "score": 0 }, "pvp/dax": { "up": 1, "down": 1, "raters": 2, "score": 0 },
            "PvP/Dax Holt": { "up": 1, "down": 1, "raters": 2, "score": 0 }, "pvp/fay holt": { "up": 1, "down": 0, "raters": 2, "score": 9.0 } } });
        let s = ratings_lua(&v).unwrap();
        let p = lua::parse_file(&s).unwrap();
        assert_eq!(p[0].0, "TorporSimRatings");
        let lua::Lv::Table(t) = p[0].1.get("agg").unwrap() else { panic!() };
        assert_eq!(t.len(), 2, "bad keys dropped: {s}");
        assert!(s.contains("[1] = 2") && !s.contains("[99]") && !s.contains("os.exit") && s.contains("score = 0.00"), "{s}");
        assert!(ratings_lua(&json!({ "at": 1 })).is_err(), "no ratings: nothing written");
    }
}
