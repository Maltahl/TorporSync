//! Guild PvP lists up-sync (4.26 wave 14D, PVP-06). Only when `TorporSimDB.comms.consent.pvplists == true` (Consent.lua, off by default):
//! reads `TorporSimDB.pvplists` (written by `addon/TorporSim/PvpLists.lua`) and posts the member's OWN entries (`own = true`, plus the
//! hunter tally) to `POST /api/sync/pvplists` (aggro-guild `server/pvplists.js`) whenever the snapshot changes. Nothing else of the lists
//! is sent: no sightings (the addon keeps them in memory only), no positions, no rivals or nemesis lists, no entries guildmates posted.
//! Withdrawing consent (`pvplists == false`) calls `DELETE /api/sync/pvplists` once per withdrawal, guarded across account folders: while a
//! main account says yes, its next set leaves the alt's entries out instead (paused on this computer there is none, so the delete comes and
//! the main's go up again after the pause). State rides `lfg_sent` ("pvp|all": the hash of what went up).
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::path::Path;

const MAX_LIST: usize = 200;
const MAX_BOUNTIES: usize = 100;
const SENT: &str = "pvp|all"; // beside it "pvp|<path>" for every file with entries in the set (up to 0.6.4 only those, with the hash of what went up)
const FORGOT: &str = "pvp-forgot";

fn ok_name(s: &str) -> bool {
    let n = s.chars().count();
    (2..=48).contains(&n) && !s.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '|' | ';'))
}
fn text(v: Option<&lua::Lv>, max: usize) -> Option<String> {
    let s = v?.str()?.trim();
    (!s.is_empty() && s.chars().count() <= max && !s.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '|'))).then(|| s.to_string())
}
fn int(v: Option<&lua::Lv>) -> Option<i64> { v?.num().filter(|n| n.is_finite() && n.fract() == 0.0).map(|n| n as i64) }

fn entries(t: Option<&lua::Lv>, max: usize) -> Vec<&lua::Lv> {
    match t {
        Some(lua::Lv::Table(rows)) => rows.iter().map(|(_, v)| v).filter(|v| v.get("own") == Some(&lua::Lv::Bool(true))).take(max).collect(),
        _ => vec![],
    }
}

fn list_rows(t: Option<&lua::Lv>) -> Vec<Value> {
    entries(t, MAX_LIST)
        .into_iter()
        .filter_map(|e| {
            let n = e.get("n")?.str().filter(|s| ok_name(s))?;
            let by = e.get("by")?.str().map(up::short_name).filter(|s| ok_name(s))?;
            let at = int(e.get("t")).filter(|t| *t > 1_000_000_000)?;
            let mut o = json!({ "n": n, "t": at, "by": by });
            if let Some(c) = e.get("c").and_then(|c| c.str()).filter(|c| !c.is_empty() && c.len() <= 12 && c.bytes().all(|b| b.is_ascii_lowercase())) { o["c"] = c.into(); }
            if let Some(r) = text(e.get("r"), 40) { o["r"] = r.into(); }
            Some(o)
        })
        .collect()
}

fn bounty_rows(t: Option<&lua::Lv>) -> Vec<Value> {
    entries(t, MAX_BOUNTIES)
        .into_iter()
        .filter_map(|e| {
            let id = e.get("id")?.str().filter(|s| (4..=8).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric()))?;
            let n = e.get("k")?.str().filter(|s| ok_name(s))?;
            let by = e.get("by")?.str().map(up::short_name).filter(|s| ok_name(s))?;
            let g = int(e.get("g")).filter(|g| (1..=999_999).contains(g))?;
            let (at, exp) = (int(e.get("at"))?, int(e.get("exp"))?);
            let proof = match e.get("w") { Some(lua::Lv::Table(w)) => w.len().min(40), _ => 0 };
            let mut o = json!({ "id": id, "n": n, "g": g, "at": at, "exp": exp, "by": by, "proof": proof });
            if let Some(c) = text(e.get("claim"), 48) { o["claim"] = c.into(); }
            if e.get("paid") == Some(&lua::Lv::Bool(true)) { o["paid"] = true.into(); }
            Some(o)
        })
        .collect()
}

/// One account `TorporSim.lua` -> `Some((consent_yes, body))`; `None` when unparsed or without `TorporSimDB`.
pub fn read(text_: &str) -> Option<(bool, Value)> {
    let (mut yes, mut db, mut body) = (false, false, json!({}));
    for (name, v) in lua::parse_file(text_).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        if v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("pvplists")) != Some(&lua::Lv::Bool(true)) { continue }
        yes = true;
        let p = v.get("pvplists");
        body = json!({ "kos": list_rows(p.and_then(|p| p.get("kos"))), "black": list_rows(p.and_then(|p| p.get("black"))), "bounties": bounty_rows(p.and_then(|p| p.get("bounty"))) });
        let tally = |h: &lua::Lv, k: &str| h.get(k).map_or(Some(0), |v| int(Some(v))).filter(|n| (0..=1_000_000).contains(n)); // each counter is written with its first count
        if let Some(h) = p.and_then(|p| p.get("hunt"))
            && let (Some(by), Some(kills), Some(seen)) = (h.get("by").and_then(|b| b.str()).map(up::short_name).filter(|s| ok_name(s)), tally(h, "kills"), tally(h, "seen"))
            && kills + seen > 0
        {
            body["hunt"] = json!({ "by": by, "kills": kills, "seen": seen });
        }
    }
    db.then_some((yes, body))
}

/// The lists of every consenting WoW account as one body: the server keeps one set per computer, so one account's upload would replace the other's.
/// The newest entries up to the server's caps, and the tally of the character with the most kills.
fn union(bodies: Vec<Value>) -> Value {
    let mut out = json!({});
    for (k, at, max) in [("kos", "t", MAX_LIST), ("black", "t", MAX_LIST), ("bounties", "at", MAX_BOUNTIES)] {
        let mut l: Vec<Value> = bodies.iter().filter_map(|b| b[k].as_array()).flatten().cloned().collect();
        l.sort_by_key(|e| std::cmp::Reverse(e[at].as_i64()));
        l.truncate(max);
        out[k] = json!(l);
    }
    if let Some(h) = bodies.iter().filter_map(|b| b.get("hunt")).max_by_key(|h| h["kills"].as_i64()) { out["hunt"] = h.clone(); }
    out
}

fn nothing(body: &Value) -> bool { ["kos", "black", "bounties"].iter().all(|k| body[k].as_array().is_none_or(|a| a.is_empty())) && body.get("hunt").is_none() }

/// Up-sync (or forget on withdrawal) across account `TorporSim.lua` files.
pub fn post_pvplists(api: &Api, dirs: &Dirs, wow: &Path) {
    let files = up::account_files(wow);
    let (mut parts, mut bodies) = (vec![], vec![]);
    for (p, (yes, body)) in files.iter().filter_map(|(p, t)| Some((p, read(t)?))) {
        if !yes { continue }
        if !nothing(&body) { parts.push((format!("pvp|{}", p.display()), 1)) }
        bodies.push(body);
    }
    let sent = dirs.load_state().lfg_sent;
    let forgot = sent.keys().any(|k| k.starts_with(FORGOT)); // up to 0.6.4 "pvp-forgot|<account>"
    let save = |key: &str, h: u64, parts: Vec<(String, u64)>| { let _ = dirs.update_state(|st| { st.lfg_sent.retain(|k, _| !k.starts_with("pvp|") && !k.starts_with(FORGOT)); st.lfg_sent.extend(parts); st.lfg_sent.insert(key.into(), h); }); };
    let paused = crate::config::vetoed(&dirs.load(), "pvplists"); // UI "Pause on this computer": nothing goes up, a No still counts
    let left = paused && up::left_in_set(&files, "pvplists", &sent, "pvp|"); // an account says No after its entries went up, and no new set will replace them
    if bodies.is_empty() || left {
        if !left && (forgot || !up::withdrawn(&files, "pvplists")) { return }
        match api.pvplists_forget() {
            Ok(_) => { save(FORGOT, 1, vec![]); dirs.log("pvplists: sharing is off, the guild server removed your PvP list entries") }
            Err(e) if e.to_string().contains("HTTP 403") => { save(FORGOT, 1, vec![]); dirs.log(&format!("pvplists forget: {e} (not asked again)")) }
            Err(e) => dirs.log(&format!("pvplists forget: {e}")),
        }
        return;
    }
    if paused { return }
    if forgot { let _ = dirs.update_state(|st| st.lfg_sent.retain(|k, _| !k.starts_with(FORGOT))); } // a new Yes: the next No counts again
    let body = union(bodies);
    let h = up::hash(&body.to_string());
    if sent.get(SENT) == Some(&h) { return if up::unmarked(&parts, &sent) { save(SENT, h, parts) } } // unchanged
    if nothing(&body) && !sent.keys().any(|k| k.starts_with("pvp|")) { return } // nothing yet and never sent anything
    // the set replaces the last one: without this file's entries the server would forget them
    if let Some((p, _)) = files.iter().find(|(_, t)| lua::parse_file(t).is_err()) { return dirs.log(&format!("pvplists: {} cannot be read now, nothing is sent until it can", p.display())) }
    match api.pvplists_post(&body) {
        Ok(_) => { save(SENT, h, parts); dirs.log("pvplists: your PvP list entries synced with the guild site") }
        Err(e) => dirs.log(&format!("pvplists upload: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = { comms = { consent = { pvplists = true } }, pvplists = {
      kos = { ["Evil Orc"] = { n = "Evil Orc", c = "warrior", r = "ganker", t = 1796990000, by = "Ann Stone-PvP", own = true },
              ["Dark Elf"] = { n = "Dark Elf", c = "mage", r = "x", t = 1796990000, by = "Bob Bolt" },
              ["Bad|Name"] = { n = "Bad|Name", t = 1796990000, by = "Ann Stone", own = true } },
      black = { ["Bad Guy"] = { n = "Bad Guy", t = 1796990000, by = "Ann Stone", own = true } },
      bounty = { ["Ann:abcd12"] = { id = "abcd12", k = "Evil Orc", g = 50, by = "Ann Stone", at = 1796990000, exp = 1798990000, own = true, claim = "Bob Bolt", paid = true, w = { Cy = true, Dee = true } },
                 ["Bob:zzzz99"] = { id = "zzzz99", k = "Evil Orc", g = 5, by = "Bob Bolt", at = 1796990000, exp = 1798990000 } },
      sights = { ["Evil Orc"] = { zone = "Westfall" } }, rivals = { ["Evil Orc"] = { k = 3, d = 1 } }, nem = { n = { ["Evil Orc"] = 2 } },
      hunt = { kills = 4, seen = 9, by = "Ann Stone" } } }"#;

    #[test]
    fn reads_only_own_entries_and_never_sightings_rivals_or_positions() {
        let (yes, b) = read(SV).unwrap();
        assert!(yes);
        assert_eq!(b["kos"].as_array().unwrap().len(), 1, "guildmates' and bad names are not uploaded: {b}");
        assert_eq!(b["kos"][0]["by"], "Ann Stone", "realm tail dropped");
        assert_eq!(b["black"].as_array().unwrap().len(), 1);
        assert_eq!(b["bounties"].as_array().unwrap().len(), 1);
        assert_eq!(b["bounties"][0]["proof"], 2);
        assert_eq!(b["bounties"][0]["paid"], true);
        assert_eq!(b["hunt"]["kills"], 4);
        let s = b.to_string();
        assert!(!s.contains("Westfall") && !s.contains("rivals") && !s.contains("nem"), "{s}");
    }

    #[test]
    fn a_hunter_without_a_kill_is_on_the_list() {
        let (_, b) = read(&SV.replace("kills = 4, ", "")).unwrap();
        assert_eq!(b["hunt"], json!({ "by": "Ann Stone", "kills": 0, "seen": 9 }), "the addon writes `kills` with the first kill");
        assert!(read(&SV.replace("kills = 4, seen = 9, ", "")).unwrap().1.get("hunt").is_none());
    }

    #[test]
    fn uploads_with_consent_only() {
        let off = SV.replace("pvplists = true } }, pvplists", "pvplists = false } }, pvplists");
        let (yes, _) = read(&off).unwrap();
        assert!(!yes && up::consent(&off, "pvplists") == Some(false), "a No is a withdrawal");
        let none = SV.replace("consent = { pvplists = true }", "consent = { }");
        let (yes, b) = read(&none).unwrap();
        assert!(!yes && b == json!({}), "never asked: nothing read, nothing forgotten");
        assert_eq!(up::consent(&none, "pvplists"), None);
    }

    #[test]
    fn hostile_values_are_dropped() {
        let sv = r#"TorporSimDB = { comms = { consent = { pvplists = true } }, pvplists = { kos = {
          a = { n = "Ok Name", t = 1796990000, by = "Ann Stone", own = true, c = "WAR\"]]os", r = "line\nbreak" },
          b = { n = "Ok Two", t = 5, by = "Ann Stone", own = true } }, bounty = { x = { id = "ab", k = "A B", g = 1, by = "Ann Stone", at = 1, exp = 2, own = true } } } }"#;
        let (_, b) = read(sv).unwrap();
        assert_eq!(b["kos"].as_array().unwrap().len(), 1);
        assert!(b["kos"][0].get("c").is_none() && b["kos"][0].get("r").is_none(), "bad class and multi-line reason are dropped");
        assert!(b["bounties"].as_array().unwrap().is_empty(), "short id refused");
    }
}
