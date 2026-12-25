//! Rated guild duel ladder up-sync (PVP duel ladder, consent "pvpladder", off by default). Reads each character's
//! `TorporSimCharDB.pvpLadder` (written by `addon/TorporSim/PvpLadder.lua`: `log` = finished guild duels, `starts` = duels seen starting,
//! plus the lifetime counts) and posts them to `POST /api/sync/duels` (aggro-guild `server/pvp.js`) whenever they change. The consent
//! lives in the account's `TorporSimDB.comms.consent.pvpladder`. Rows are checked like the server does (names 2-40 letters, levels 1-80,
//! at most 200 rows) because the server mutes an upload with one bad row for ten minutes. Withdrawing consent (`false`) calls
//! `DELETE /api/sync/duels` once, and only when no account folder still says yes. State rides `lfg_sent` ("duels|" keys).
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::path::Path;

const MAX_ROWS: usize = 200;

fn name_ok(s: &str) -> bool {
    let n = s.chars().count();
    (2..=40).contains(&n) && s.chars().all(|c| c.is_alphabetic() || matches!(c, '\'' | ' ' | '-'))
}
fn int(v: Option<&lua::Lv>) -> Option<i64> { v?.num().filter(|n| n.is_finite() && n.fract() == 0.0 && n.abs() < 1e12).map(|n| n as i64) }
fn rows(t: Option<&lua::Lv>) -> Vec<&lua::Lv> {
    match t { Some(lua::Lv::Table(r)) => r.iter().map(|(_, v)| v).collect(), _ => vec![] }
}
fn time(v: Option<&lua::Lv>) -> Option<i64> { int(v).filter(|t| (1_000_000_000..4_000_000_000).contains(t)) }

/// One character `TorporSim.lua` -> the `POST /api/sync/duels` body; `None` without a ladder or without a valid name.
pub fn read(text: &str, char_name: &str) -> Option<Value> {
    if !name_ok(char_name) { return None }
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimCharDB" { continue }
        let p = v.get("pvpLadder")?;
        let mut duels: Vec<Value> = rows(p.get("log")).into_iter().filter_map(|r| {
            let (w, l) = (r.get("w")?.str()?.trim(), r.get("l")?.str()?.trim());
            let (lw, ll) = (int(r.get("lw")).filter(|n| (1..=80).contains(n))?, int(r.get("ll")).filter(|n| (1..=80).contains(n))?);
            if !name_ok(w) || !name_ok(l) || w.eq_ignore_ascii_case(l) || !(w.eq_ignore_ascii_case(char_name) || l.eq_ignore_ascii_case(char_name)) { return None }
            let mut o = json!({ "t": time(r.get("t"))?, "w": w, "l": l, "lw": lw, "ll": ll });
            if r.get("d") == Some(&lua::Lv::Bool(true)) { o["d"] = true.into(); }
            if let Some(z) = r.get("z").and_then(|z| z.str()).filter(|z| !z.is_empty() && z.chars().count() <= 40 && !z.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '|'))) { o["z"] = z.into(); }
            Some(o)
        }).collect();
        let mut starts: Vec<Value> = rows(p.get("starts")).into_iter().filter_map(|r| {
            let foe = r.get("foe")?.str()?.trim();
            let t = time(r.get("t"))?; name_ok(foe).then(|| json!({ "t": t, "foe": foe }))
        }).collect();
        // newest first when over the server's cap (it drops the whole upload otherwise)
        duels.sort_by_key(|d| std::cmp::Reverse(d["t"].as_i64()));
        starts.sort_by_key(|d| std::cmp::Reverse(d["t"].as_i64()));
        duels.truncate(MAX_ROWS);
        starts.truncate(MAX_ROWS - duels.len());
        let mut body = json!({ "char": char_name, "duels": duels, "starts": starts });
        let counts = ["kills", "best", "won", "lost"].map(|k| int(p.get(k)).filter(|n| (0..=10_000_000).contains(n)));
        if counts.iter().all(|c| c.is_some()) {
            body["counts"] = json!({ "kills": counts[0], "best": counts[1], "won": counts[2], "lost": counts[3] });
        }
        return Some(body);
    }
    None
}

fn account_dir(p: &Path) -> Option<&Path> { p.ancestors().find(|a| a.parent().and_then(|x| x.file_name()).is_some_and(|n| n == "Account")) }
fn char_of(p: &Path) -> Option<String> {
    // WTF/Account/<acct>/<realm>/<char>/SavedVariables/TorporSim.lua; the account file (…/<acct>/SavedVariables/…) is no character. Forever names the
    // folder "First-Surname"; the duel log and the guild server say "First Surname" (a first name has no "-", a surname may)
    let d = p.parent()?.parent()?;
    (d.parent()?.parent()? == account_dir(p)?).then(|| d.file_name()?.to_str().map(|n| n.replacen('-', " ", 1)))?
}

/// Up-sync (or forget on withdrawal) across the WoW account folders.
pub fn post_duels(api: &Api, dirs: &Dirs, wow: &Path) {
    let files: Vec<(std::path::PathBuf, String)> = up::saved_variable_files(wow).into_iter().filter_map(|p| { let t = up::read_sv(&p).ok()?; Some((p, t)) }).collect();
    let verdict = |acct: &Path| files.iter().filter(|(p, _)| account_dir(p) == Some(acct)).filter_map(|(_, t)| up::consent(t, "pvpladder")).next_back();
    let accts: Vec<&Path> = { let mut a: Vec<&Path> = files.iter().filter_map(|(p, _)| account_dir(p)).collect(); a.sort(); a.dedup(); a };
    let any_yes = accts.iter().any(|a| verdict(a) == Some(true));
    let mark = "duels-forgot".to_string();
    let sent = dirs.load_state().lfg_sent;
    // an account that says No after its duels went up from here: the forget covers the whole login, the accounts that say Yes send theirs again below
    let left = accts.iter().any(|a| verdict(a) == Some(false) && sent.keys().any(|k| k.strip_prefix("duels|").is_some_and(|f| Path::new(f).starts_with(a))));
    if left || !any_yes && !sent.contains_key(&mark) && up::withdrawn(&up::account_files(wow), "pvpladder") {
        let done = |why: &str| { dirs.log(why); let _ = dirs.update_state(|st| { st.lfg_sent.retain(|k, _| !k.starts_with("duels|")); st.lfg_sent.insert(mark.clone(), 1); }); };
        match api.duels_forget() {
            Ok(_) => done("duels: sharing is off, the guild server removed your duel lines"),
            Err(e) if e.to_string().contains("HTTP 403") => done(&format!("duels forget: {e} (not asked again)")),
            Err(e) => dirs.log(&format!("duels forget: {e}")),
        }
    }
    if !any_yes || crate::config::vetoed(&dirs.load(), "pvpladder") { return } // UI "Pause on this computer"
    if dirs.load_state().lfg_sent.contains_key(&mark) { let _ = dirs.update_state(|st| st.lfg_sent.remove(&mark)); }
    for (p, text) in &files {
        let (Some(acct), Some(ch)) = (account_dir(p), char_of(p)) else { continue };
        if verdict(acct) != Some(true) { continue }
        let Some(body) = read(text, &ch) else { continue };
        let empty = body["duels"].as_array().is_none_or(|a| a.is_empty()) && body["starts"].as_array().is_none_or(|a| a.is_empty());
        let key = format!("duels|{}", p.display());
        let (prev, h) = (dirs.load_state().lfg_sent.get(&key).copied(), up::hash(&body.to_string()));
        if prev == Some(h) || (prev.is_none() && empty) { continue }
        match api.duels_post(&body) {
            Ok(_) => { let _ = dirs.update_state(|st| { st.lfg_sent.insert(key.clone(), h); }); dirs.log("duels: your guild duels synced with the ladder"); }
            Err(e) => dirs.log(&format!("duels upload: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAR: &str = r#"TorporSimCharDB = { pvpLadder = { kills = 5, best = 3, won = 2, lost = 1,
      log = { { t = 1796990000, w = "Ann", l = "Bob", lw = 60, ll = 59, z = "Goldshire" },
              { t = 1796990100, w = "Cy", l = "Dee", lw = 60, ll = 60 },
              { t = 1796990200, w = "Ann", l = "Ann", lw = 60, ll = 60 },
              { t = 5, w = "Ann", l = "Eve", lw = 60, ll = 60 },
              { t = 1796990300, w = "Eve|x", l = "Ann", lw = 60, ll = 60 },
              { t = 1796990400, w = "Bob", l = "Ann", lw = 99, ll = 60 } },
      starts = { { t = 1796989900, foe = "Bob" }, { t = 1796989950, foe = "<b>" } } } }"#;

    #[test]
    fn keeps_only_valid_own_lines_and_the_counts() {
        let b = read(CHAR, "Ann").unwrap();
        assert_eq!(b["char"], "Ann");
        assert_eq!(b["duels"].as_array().unwrap().len(), 1, "others' duels, self-duels, bad times, names and levels are dropped: {b}");
        assert_eq!(b["duels"][0]["z"], "Goldshire");
        assert_eq!(b["starts"].as_array().unwrap().len(), 1);
        assert_eq!(b["counts"], json!({ "kills": 5, "best": 3, "won": 2, "lost": 1 }));
    }

    #[test]
    fn row_cap_keeps_the_newest() {
        let log: String = (0..300).map(|i| format!("{{ t = {}, w = \"Ann\", l = \"Bob\", lw = 60, ll = 60 }},", 1_796_000_000 + i)).collect();
        let b = read(&format!("TorporSimCharDB = {{ pvpLadder = {{ log = {{ {log} }}, starts = {{ }} }} }}"), "Ann").unwrap();
        assert_eq!(b["duels"].as_array().unwrap().len(), 200);
        assert_eq!(b["duels"][0]["t"], 1_796_000_299);
        assert!(b.get("counts").is_none(), "no counts without all four numbers");
    }

    #[test]
    fn consent_is_yes_no_or_never_asked() {
        assert_eq!(up::consent("TorporSimDB = { comms = { consent = { pvpladder = true } } }", "pvpladder"), Some(true));
        assert_eq!(up::consent("TorporSimDB = { comms = { consent = { pvpladder = false } } }", "pvpladder"), Some(false));
        assert_eq!(up::consent("TorporSimDB = { comms = { consent = { } } }", "pvpladder"), None);
    }

    #[test]
    fn character_name_comes_from_the_folder() {
        let p = Path::new("/w/WTF/Account/ACCT/EU PvP/Ann/SavedVariables/TorporSim.lua");
        assert_eq!(char_of(p).as_deref(), Some("Ann"));
        let p = Path::new("/w/WTF/Account/ACCT/93/Ann-Smith-Jones/SavedVariables/TorporSim.lua");
        assert_eq!(char_of(p).as_deref(), Some("Ann Smith-Jones"), "as the duel log writes the name");
        let log = r#"TorporSimCharDB = { pvpLadder = { log = { { t = 1796990000, w = "Ann Smith-Jones", l = "Bob Vale", lw = 60, ll = 59 } }, starts = { } } }"#;
        assert_eq!(read(log, &char_of(p).unwrap()).unwrap()["duels"].as_array().unwrap().len(), 1, "her own duel goes up");
        assert_eq!(char_of(Path::new("/w/WTF/Account/ACCT/SavedVariables/TorporSim.lua")), None, "the account file is no character");
    }
}
