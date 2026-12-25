//! 17D (SITE-08): gold board + emote stats. A member who said yes to `goldboard` / `emotestats` (`TorporSimDB.comms.consent`, Consent.lua, off by
//! default) has their ledger days (`TorporSimDB.ledger.days[char][day][category]` = copper, Ledger.lua) and emote counts
//! (`TorporSimDB.emoteStats[char] = { sent = { code = n }, seen = { code = n } }`, ChatSkin.lua) sent to `POST /api/sync/boards`
//! (aggro server/boards.js): `{ gold: [{ n, d: [[day, sales, buys, lost]] }], emotes: [{ n, sent, seen }] }`, only the last 90 days, only
//! numbers (no item, no buyer, no name but the character's own). A snapshot is sent only when it changed (`state.json board_sent`: per file
//! and kind the hash of what went up); uploading a day again is harmless (the server replaces it). Consent withdrawn (an explicit No, also while
//! the kind is paused): one `DELETE /api/sync/boards?kind=` per withdrawal (`board_sent["forgot|<kind>|<src>"]`), see up::leaves.
use crate::{api::Api, config::Dirs, farms, lua, up};
use serde_json::{Value, json};
use std::path::Path;

const KEEP_DAYS: i64 = 90;
const MAX_CHARS: usize = 50;
const MAX_CODES: usize = 40;
/// ledger categories that make the board's three columns (Ledger.lua G.IN / G.OUT): sales = auction money that reached the mailbox,
/// buys = auction buys, lost = deposits and cancel fees (the deposit of an auction that sold comes back inside the sale)
const SALES: &[&str] = &["auction"];
const BUYS: &[&str] = &["ahbuy"];
const LOST: &[&str] = &["deposit", "cancel"];

pub struct Read { pub gold_yes: bool, pub emote_yes: bool, pub gold: Vec<Value>, pub emotes: Vec<Value> }

fn consent(db: &lua::Lv, key: &str) -> bool {
    db.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get(key)) == Some(&lua::Lv::Bool(true))
}
fn whole(v: &lua::Lv) -> Option<i64> { v.num().filter(|n| n.is_finite() && n.fract() == 0.0 && n.abs() < 1e15).map(|n| n as i64) }
fn name_of(k: &lua::Lv) -> Option<String> {
    let s = up::name_of_key(k.str()?).trim().to_string();
    (2..=41).contains(&s.chars().count()).then_some(s)
}
fn sum(cats: &lua::Lv, list: &[&str]) -> i64 {
    list.iter().filter_map(|c| cats.get(c).and_then(whole)).filter(|n| *n > 0).sum()
}

/// `today`: whole days since 1970 (the addon's day numbers are local-day numbers, so a day or two of slack is the server's check)
pub fn read(text: &str, today: i64) -> Option<Read> {
    let (mut gold, mut emotes, mut db_seen, mut gold_yes, mut emote_yes) = (vec![], vec![], false, false, false);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db_seen = true;
        gold_yes = consent(v, "goldboard");
        emote_yes = consent(v, "emotestats");
        if gold_yes && let Some(lua::Lv::Table(chars)) = v.get("ledger").and_then(|l| l.get("days")) {
            for (c, days) in chars.iter().take(MAX_CHARS) {
                let (Some(n), lua::Lv::Table(days)) = (name_of(c), days) else { continue };
                let mut rows: Vec<[i64; 4]> = days.iter().filter_map(|(d, cats)| {
                    let d = whole(d).filter(|d| *d > today - KEEP_DAYS && *d <= today + 1)?;
                    let r = [d, sum(cats, SALES), sum(cats, BUYS), sum(cats, LOST)];
                    (r[1] + r[2] + r[3] > 0).then_some(r)
                }).collect();
                rows.sort();
                if !rows.is_empty() { gold.push(json!({ "n": n, "d": rows })) }
            }
        }
        if emote_yes && let Some(lua::Lv::Table(chars)) = v.get("emoteStats") {
            for (c, st) in chars.iter().take(MAX_CHARS) {
                let Some(n) = name_of(c) else { continue };
                let (sent, seen) = (counts(st.get("sent")), counts(st.get("seen")));
                if !sent.is_empty() || !seen.is_empty() { emotes.push(json!({ "n": n, "sent": sent, "seen": seen })) }
            }
        }
    }
    db_seen.then_some(Read { gold_yes, emote_yes, gold, emotes })
}
fn counts(v: Option<&lua::Lv>) -> serde_json::Map<String, Value> {
    let mut out = serde_json::Map::new();
    if let Some(lua::Lv::Table(t)) = v {
        let mut l: Vec<(String, i64)> = t.iter().filter_map(|(k, n)| {
            let k = k.str().filter(|k| (2..=16).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_lowercase()))?;
            Some((k.to_string(), whole(n).filter(|n| (1..=1_000_000).contains(n))?))
        }).collect();
        l.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        for (k, n) in l.into_iter().take(MAX_CODES) { out.insert(k, json!(n)); }
    }
    out
}

fn today() -> i64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64 / 86400).unwrap_or(0) }

pub fn post_boards(api: &Api, dirs: &Dirs, wow: &Path) {
    let files = up::account_files(wow);
    let reads: Vec<_> = files.iter().filter_map(|(p, t)| Some((p, t, read(t, today())?))).collect();
    // those who do not share first: a forget covers the whole login, and what the others share then goes up again in this same pass
    for (kind, key, share) in [("gold", "goldboard", false), ("gold", "goldboard", true), ("emotes", "emotestats", false), ("emotes", "emotestats", true)] {
        for (p, text, r) in &reads {
            let (yes, rows) = if kind == "gold" { (r.gold_yes, &r.gold) } else { (r.emote_yes, &r.emotes) };
            if yes != share { continue }
            let (sent_key, mark) = (format!("{kind}|{}", p.display()), format!("forgot|{kind}|{}", farms::src_of(p)));
            if !yes {
                let st = dirs.load_state().board_sent;
                if st.contains_key(&mark) || !up::leaves(&files, text, key, st.contains_key(&sent_key)) { continue }
                match api.boards_forget(kind) {
                    Ok(_) => {
                        let _ = dirs.update_state(|st| { st.board_sent.retain(|k, _| k.split('|').next() != Some(kind)); st.board_sent.insert(mark.clone(), 1); });
                        dirs.log(&format!("boards: {kind} sharing is off, the guild server forgot it"))
                    }
                    Err(e) if e.to_string().contains("HTTP 403") => { let _ = dirs.update_state(|st| { st.board_sent.insert(mark.clone(), 1); }); }
                    Err(e) => dirs.log(&format!("boards forget: {e}")),
                }
                continue;
            }
            if crate::config::vetoed(&dirs.load(), key) { continue } // UI "Pause on this computer"
            if dirs.load_state().board_sent.contains_key(&mark) { let _ = dirs.update_state(|st| { st.board_sent.remove(&mark); }); }
            let body = json!({ kind: rows });
            let h = up::hash(&body.to_string());
            if rows.is_empty() || dirs.load_state().board_sent.get(&sent_key) == Some(&h) { continue }
            match api.boards(&body) {
                Ok(_) => { let _ = dirs.update_state(|st| { st.board_sent.insert(sent_key.clone(), h); }); dirs.log(&format!("boards: {} {kind} rows shared with the guild", rows.len())) }
                Err(e) => dirs.log(&format!("boards upload: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["goldboard"] = true, ["emotestats"] = true } },
      ["ledger"] = { ["days"] = {
        ["Maltahl Furyvein-PvP"] = { [20000] = { ["auction"] = 5000, ["ahbuy"] = 1200, ["deposit"] = 100, ["cancel"] = 50, ["loot"] = 99999 }, [19000] = { ["auction"] = 1 }, [20001] = { ["quest"] = 7 }, [20002] = { ["auction"] = 9 } },
        ["Alt-PvP"] = { [19990] = { ["vendor"] = 5 } } } },
      ["emoteStats"] = { ["Maltahl Furyvein-PvP"] = { ["sent"] = { ["smile"] = 4, ["Bad"] = 9, ["wink"] = 7, ["x"] = 1 }, ["seen"] = { ["skull"] = 2 } } } }"#;

    #[test]
    fn read_needs_consent_keeps_90_days_and_only_numbers() {
        let r = read(SV, 20001).unwrap();
        assert!(r.gold_yes && r.emote_yes);
        assert_eq!(r.gold, vec![json!({ "n": "Maltahl Furyvein", "d": [[20000, 5000, 1200, 150], [20002, 9, 0, 0]] })], "loot and quest money, the 1000-day-old day and an empty character stay out: {:?}", r.gold);
        assert_eq!(r.emotes, vec![json!({ "n": "Maltahl Furyvein", "sent": { "smile": 4, "wink": 7 }, "seen": { "skull": 2 } })], "{:?}", r.emotes);
        let off = read(&SV.replace("[\"goldboard\"] = true", "[\"goldboard\"] = false"), 20001).unwrap();
        assert!(!off.gold_yes && off.gold.is_empty() && off.emote_yes && !off.emotes.is_empty(), "each consent is its own");
        assert!(read("garbage {{", 1).is_none(), "a half-written file is not consent withdrawn");
        let none = read("TorporSimDB = { }", 1).unwrap();
        assert!(!none.gold_yes && !none.emote_yes && none.gold.is_empty());
    }
}
