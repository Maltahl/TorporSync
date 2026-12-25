//! Softres outbox: TorporSimDB.srQueue (the addon's queue of softres.it raid codes, a lua array of `{ code = "<6-12 alnum chars>", at = <unix seconds> }`)
//! -> `GET https://softres.it/api/raid/<code>` (plain JSON, no auth) -> `POST /api/sync/softres` `{ code, at = <now>, raid?, reserves: [{ n, i, note? }] }`.
//! At most MAX_CODES codes a run, oldest `at` first. The SavedVariables files are only ever READ: WoW holds _G.TorporSimDB.srQueue in RAM
//! and overwrites the file on every /reload or logout, so writing the queue back raced the game (an entry WoW restored was uploaded again
//! forever, and a save landing mid-request lost data). What went up is remembered in TorporSync's state.json instead (`sr_done`: code -> the
//! `at` completed or permanently dropped) and the ack ("sr.<code>") rides Sync.lua's `acked` list like the orders outbox (orders.rs):
//! the addon prunes the queue from it in memory on PLAYER_LOGIN (Rolls.lua R.SRAckPrune). A code whose fetch fails, or whose upload gets
//! 429/5xx/network trouble, stays queued; a 4xx (the server refuses it for good) is dropped. Malformed entries (bad code, missing `at`) are
//! skipped. Reserves are validated client-side exactly like the guild server validates them, so a validation failure is logged and dropped
//! here instead of surfacing as a 400; a code with no usable reserves stays queued for a later raid.
//! `/tsroll clear` sets TorporSimDB.srForget (`{ code?, at }` entries): each one is a `DELETE /api/sync/softres[?code=]` forgetting the
//! member's own server uploads, processed once per entry (state.json `sr_forgotten`).
use crate::{api::{Api, Retryable}, config::{Dirs, State}, lua, up};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{path::Path, time::{Duration, SystemTime, UNIX_EPOCH}};

pub const SOFTRES: &str = "https://softres.it";
pub const MAX_CODES: usize = 10; // a run takes at most this many queued codes, oldest first
const MAX_RESERVES: usize = 60; // the upload's total cap
const MAX_ITEMS: usize = 8; // items per reserve
const MAX_NAME: usize = 64;
const MAX_NOTE: usize = 80;
const MAX_ITEM: i64 = 10_000_000; // the server's item id bound: 1..=MAX_ITEM
const MAX_BODY: usize = 14_000; // the serialized reserves stay within this (the server's body limit is 16 KB and a 413 is not retryable)

/// One valid `srQueue` entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Queued {
    pub code: String,
    pub at: f64,
}

fn entry(e: &lua::Lv) -> Option<Queued> {
    let code = e.get("code")?.str()?;
    if !(6..=12).contains(&code.len()) || !code.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let at = e.get("at")?.num().filter(|n| n.is_finite() && *n >= 0.0)?;
    Some(Queued { code: code.into(), at })
}

/// Valid queue entries of one SavedVariables text, in file order. Malformed entries (bad code, missing `at`, not a table) are
/// skipped: they can never go up. A nil or absent `srQueue` gives an empty list.
pub fn queued(text: &str) -> Vec<Queued> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default().iter() {
        let Some(lua::Lv::Table(q)) = v.get("srQueue") else { continue };
        for (_, e) in q {
            if let Some(x) = entry(e) {
                out.push(x);
            }
        }
    }
    out
}

/// The run's `todo`: indices into `queued`'s output, oldest `at` first, at most MAX_CODES.
pub fn select(all: &[Queued]) -> Vec<usize> {
    let mut v: Vec<(f64, usize)> = all.iter().enumerate().map(|(i, q)| (q.at, i)).collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v.into_iter().map(|(_, i)| i).take(MAX_CODES).collect()
}

/// The run's `todo`: the entries state.json says are still to go (an entry whose `at` is <= the `sr_done` one for its code is
/// completed or was dropped for good already), oldest `at` first, at most MAX_CODES.
fn todo(st: &State, all: &[Queued]) -> Vec<usize> {
    let mut v: Vec<(f64, usize)> = all.iter().enumerate()
        .filter(|(_, q)| st.sr_done.get(&q.code).copied().unwrap_or(f64::NEG_INFINITY) < q.at)
        .map(|(i, q)| (q.at, i)).collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    v.into_iter().map(|(_, i)| i).take(MAX_CODES).collect()
}

/// The name the server accepts: trimmed, 2..=MAX_NAME code points, letters, numbers and the literal set `' ,.:()-`
/// (the server's `/^[\p{L}\p{N}' ,.:()-]{2,64}$/u`; is_alphabetic/is_numeric are the std stand-ins for \p{L}/\p{N}).
fn name_ok(s: &str) -> bool {
    let t = s.trim();
    (2..=MAX_NAME).contains(&t.chars().count())
        && t.chars().all(|c| c.is_alphabetic() || c.is_numeric() || matches!(c, '\'' | ' ' | ',' | '.' | ':' | '(' | ')' | '-'))
}

/// The softres.it JSON -> the upload's `reserves`, plus how many visible rows failed the server's validation (hidden rows are
/// skipped, not counted). Validated client-side exactly like the guild server so nothing is dropped silently there: names are
/// trimmed and must pass name_ok; item ids must be distinct integers within 1..=MAX_ITEM, at most MAX_ITEMS; notes are capped at
/// MAX_NOTE; at most MAX_RESERVES rows and at most MAX_BODY serialized bytes in total (the server's 16 KB body limit minus
/// headroom: rows that would exceed it are left out of this upload). An empty result means the code has nothing to upload yet.
pub fn reserves_of(v: &Value) -> (Vec<Value>, usize) {
    let mut out = vec![];
    let mut dropped = 0;
    let mut bytes = 0;
    for r in v["reserves"].as_array().into_iter().flatten() {
        if out.len() == MAX_RESERVES {
            break; // the server's cap: the rest is simply not in this upload
        }
        if r["hidden"].as_bool().unwrap_or(false) {
            continue;
        }
        let mut seen = std::collections::HashSet::new();
        let items: Vec<i64> = r["items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|x| x.as_i64().filter(|n| (1..=MAX_ITEM).contains(n)))
            .filter(|n| seen.insert(*n))
            .take(MAX_ITEMS)
            .collect();
        let name = r["name"].as_str().unwrap_or_default();
        if !name_ok(name) || items.is_empty() {
            dropped += 1;
            continue;
        }
        let mut j = json!({ "n": name.trim(), "i": items });
        if let Some(note) = r["note"].as_str() {
            j["note"] = json!(note.chars().take(MAX_NOTE).collect::<String>());
        }
        let len = serde_json::to_string(&j).map(|s| s.len()).unwrap_or(0);
        if !out.is_empty() && bytes + len > MAX_BODY {
            break; // the body limit: one more row and the server answers 413, which is not retryable
        }
        bytes += len + 1; // +1: the comma between rows
        out.push(j);
    }
    (out, dropped)
}

/// How many reserves the guild server stored from an Ok() upload response (`{"stored":N,"rejected":M}`). 0, negative or missing:
/// the server kept nothing, so the entry stays queued for the next run.
fn upload_stored(v: &Value) -> i64 {
    v.get("stored").and_then(Value::as_i64).filter(|n| *n > 0).unwrap_or(0)
}

/// The raids softres.it publishes for a code (the names in its `instances`; a `raid` or `instance` field if it ever has one), cleaned exactly like the guild
/// server's parseRaid (server/softres.js): at most 40 chars, control chars and | stripped, trimmed. None when the JSON carries no
/// usable name. The addon scopes the shared list to the raid it is in with it (Rolls.lua R.SRShared).
pub fn raid_of(v: &Value) -> Option<String> {
    let s = match v["instances"].as_array().filter(|l| !l.is_empty()) {
        Some(l) => l.iter().filter_map(|x| x["name"].as_str()).collect::<Vec<_>>().join(", "),
        None => v.get("raid").or_else(|| v.get("instance"))?.as_str()?.to_string(),
    };
    let t: String = s.chars().take(40).filter(|c| *c != '|' && !c.is_control()).collect();
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn http() -> &'static reqwest::blocking::Client {
    static C: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("torporsync/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("http client")
    })
}

/// The raid code's JSON from the softres.it API. Anything but HTTP 200 with parseable JSON is an error: the caller keeps the entry queued.
fn fetch_raid(http: &reqwest::blocking::Client, base: &str, code: &str) -> Result<Value> {
    let resp = http.get(format!("{base}/api/raid/{code}")).send().map_err(|e| anyhow::anyhow!("network: {e}"))?;
    let s = resp.status().as_u16();
    if s != 200 {
        bail!("softres.it answered HTTP {s}");
    }
    resp.json().map_err(|e| anyhow::anyhow!("bad json: {e}"))
}

/// One srForget entry (`/tsroll clear`): the code whose server uploads to forget (None: all own uploads) and the `at` it was
/// requested. Malformed entries are skipped like queue entries.
fn forget_entry(e: &lua::Lv) -> Option<(Option<String>, f64)> {
    let code = match e.get("code") {
        None | Some(lua::Lv::Nil) => None,
        Some(c) => {
            let s = c.str()?;
            if !(6..=12).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            Some(s.into())
        }
    };
    let at = e.get("at")?.num().filter(|n| n.is_finite() && *n >= 0.0)?;
    Some((code, at))
}

/// One sync round over every SavedVariables file: upload the softres queue (read-only; what went up goes into state.json, the ack
/// into Sync.lua) and process the `/tsroll clear` forget lists. Returns the Sync.lua ack ids ("sr.<code>") of the codes completed
/// or permanently dropped this round. Errors are logged, never returned (entries that stay queued go up with the next round).
pub fn post(api: &Api, dirs: &Dirs, wow: &Path) -> Vec<String> {
    post_with(api, dirs, wow, SOFTRES)
}

/// `post` against an explicit softres.it base URL (the tests point it at a mock).
pub fn post_with(api: &Api, dirs: &Dirs, wow: &Path, base: &str) -> Vec<String> {
    let paused = crate::config::vetoed(&dirs.load(), "softres"); // UI "Pause on this computer": nothing goes up, /tsroll clear still counts
    let mut st = dirs.load_state();
    let mut changed = false;
    let (mut d_done, mut d_forg) = (vec![], vec![]); // what this round changed: merged under the state lock at the end (the shot/answer threads write state.json meanwhile)
    let mut ids = vec![];
    for p in up::saved_variable_files(wow) {
        let Ok(text) = up::read_sv(&p) else { continue };
        let all = queued(&text);
        for idx in if paused { vec![] } else { todo(&st, &all) } {
            let q = &all[idx];
            let v = match fetch_raid(http(), base, &q.code) {
                Ok(v) => v,
                Err(e) => {
                    dirs.log(&format!("softres {}: {e}", q.code));
                    continue; // stays queued
                }
            };
            let (reserves, dropped) = reserves_of(&v);
            if dropped > 0 {
                dirs.log(&format!("softres {}: {} reserve row(s) failed validation", q.code, dropped));
            }
            if reserves.is_empty() {
                dirs.log(&format!("softres {}: nothing to upload, kept for the next run", q.code));
                continue; // the raid has no usable reserves yet: do not POST an empty batch the server would 400
            }
            let raid = raid_of(&v);
            match api.softres(&q.code, now(), &reserves, raid.as_deref()) {
                Ok(v) => {
                    let stored = upload_stored(&v);
                    if stored == 0 {
                        dirs.log(&format!("softres {}: server stored nothing, kept for the next run", q.code));
                        continue; // a 2xx that stored nothing is not a completion: retry next round
                    }
                    st.sr_done.insert(q.code.clone(), q.at);
                    d_done.push((q.code.clone(), q.at));
                    changed = true;
                    ids.push(format!("sr.{}", q.code));
                    if let Some(rej) = v.get("rejected").and_then(Value::as_i64).filter(|n| *n > 0) {
                        dirs.log(&format!("softres {}: stored {stored}, rejected {rej} (the rest of the code is done)", q.code));
                    }
                }
                // 429/5xx/network, a revoked link: keep for the next run. Any other 4xx: the server refuses it for good, drop it.
                Err(e) if e.downcast_ref::<Retryable>().is_some() || crate::api::unlinked(&e) => dirs.log(&format!("softres {}: kept for the next run: {e}", q.code)),
                Err(e) => {
                    st.sr_done.insert(q.code.clone(), q.at);
                    d_done.push((q.code.clone(), q.at));
                    changed = true;
                    ids.push(format!("sr.{}", q.code));
                    dirs.log(&format!("softres {}: dropped: {e}", q.code));
                }
            }
        }
        // /tsroll clear: forget own server uploads, one code or all, each entry once
        let Ok(parsed) = lua::parse_file(&text) else { continue };
        for (_, v) in parsed.iter() {
            let Some(lua::Lv::Table(q)) = v.get("srForget") else { continue };
            for (_, e) in q {
                let Some((code, at)) = forget_entry(e) else { continue };
                let key = code.clone().unwrap_or_else(|| "*".into());
                if st.sr_forgotten.get(&key).copied().unwrap_or(f64::NEG_INFINITY) >= at {
                    continue; // forgotten in an earlier run: the file may still hold the entry after a /reload
                }
                let what = code.as_deref().map(|c| format!(" {c}")).unwrap_or_default();
                match api.softres_forget(code.as_deref()) {
                    Ok(v) => {
                        st.sr_forgotten.insert(key.clone(), at);
                        d_forg.push((key, at));
                        changed = true;
                        if let Some(n) = v.get("forgotten").and_then(Value::as_i64).filter(|n| *n > 0) {
                            dirs.log(&format!("softres: forgot {n} own upload(s){what}"));
                        }
                    }
                    Err(e) => dirs.log(&format!("softres forget{what}: kept for the next run: {e}")),
                }
            }
        }
    }
    if changed && let Err(e) = dirs.update_state(|s| {
        for (k, v) in d_done { s.sr_done.insert(k, v); }
        for (k, v) in d_forg { s.sr_forgotten.insert(k, v); }
    }) {
        dirs.log(&format!("softres state: {e}"));
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserves_validate_like_the_server_and_map() {
        let long_name = "n".repeat(100); // over 64 code points -> fails the server's name rule, dropped
        let long_note = "x".repeat(100);
        let v = json!({ "reserves": [
            { "name": "  Bo Smith  ", "items": [1, 2], "note": "off spec", "hidden": false },
            { "name": "Ærø Bjerg-Nielsen", "items": [10_000_000], "note": null }, // unicode letters, apostrophes-free charset ok
            { "name": "Hidden Bo", "items": [3], "hidden": true }, // skipped, not counted as dropped
            { "name": "Bad$Name!", "items": [1] },                 // charset -> dropped
            { "name": "B", "items": [1] },                         // one code point -> dropped
            { "name": "No Valid Items", "items": [0, -3, 2.5, "5"] }, // no integer in 1..=MAX_ITEM -> dropped
            { "name": "Bounds", "items": [0, 10_000_000, 10_000_001, 100_000_000] }, // bounds: only 10000000 stays
            { "name": "Dupes", "items": [4, 4, 5, 5] },            // dedupe inside the reserve
            { "name": "Item Cap", "items": [1, 2, 3, 4, 6, 7, 8, 9, 10, 11] }, // at most MAX_ITEMS
            { "name": long_name, "items": [1], "note": long_note },
        ] });
        let (got, dropped) = reserves_of(&v);
        assert_eq!(dropped, 4, "charset, too short, no valid ids and over-long name are dropped");
        assert_eq!(got.len(), 5);
        assert_eq!(got[0], json!({ "n": "Bo Smith", "i": [1, 2], "note": "off spec" }), "trimmed, note kept");
        assert_eq!(got[1], json!({ "n": "Ærø Bjerg-Nielsen", "i": [10000000] }), "unicode letters pass, null note left out");
        assert_eq!(got[2], json!({ "n": "Bounds", "i": [10000000] }), "ids outside 1..=10000000 are out");
        assert_eq!(got[3], json!({ "n": "Dupes", "i": [4, 5] }), "duplicate ids collapse");
        assert_eq!(got[4], json!({ "n": "Item Cap", "i": [1, 2, 3, 4, 6, 7, 8, 9] }), "at most 8 items");
        assert_eq!(reserves_of(&json!({})), (vec![], 0), "no reserves key");
    }

    #[test]
    fn reserves_empty_and_body_byte_cap() {
        // everything fails validation: the batch is empty and the caller keeps the code queued
        let v = json!({ "reserves": [
            { "name": "Bad$!", "items": [1] },
            { "name": "Nope", "items": [] },
            { "name": "X", "items": [1] },
        ] });
        let (got, dropped) = reserves_of(&v);
        assert!(got.is_empty());
        assert_eq!(dropped, 3);
        // the 16 KB body limit: CJK-heavy rows would pass 60 rows and 14 KB, so the payload stops at the cap
        let cjk = "字".repeat(MAX_NOTE); // 240 bytes of note per row
        let many = json!({ "reserves": (0..60).map(|i| json!({ "name": format!("Reserve {i:02}"), "items": [i + 1], "note": cjk })).collect::<Vec<_>>() });
        let (got, dropped) = reserves_of(&many);
        assert_eq!(dropped, 0);
        assert!(got.len() < MAX_RESERVES, "the byte cap stops adding rows: {}", got.len());
        let bytes: usize = got.iter().map(|r| serde_json::to_string(r).unwrap().len()).sum::<usize>() + got.len().saturating_sub(1);
        assert!(bytes <= MAX_BODY, "serialized reserves are {bytes} bytes, cap {MAX_BODY}");
        // the row cap with small rows
        let many = json!({ "reserves": (0..70).map(|i| json!({ "name": format!("P{i:02}"), "items": [i + 1] })).collect::<Vec<_>>() });
        let (got, dropped) = reserves_of(&many);
        assert_eq!(got.len(), MAX_RESERVES);
        assert_eq!(dropped, 0);
        assert_eq!(got[0]["n"], "P00");
    }

    #[test]
    fn upload_stored_decides_clear_or_keep() {
        assert_eq!(upload_stored(&json!({ "stored": 3, "rejected": 1 })), 3);
        assert_eq!(upload_stored(&json!({ "stored": 0 })), 0, "nothing stored: the entry stays queued");
        assert_eq!(upload_stored(&json!({})), 0, "a response without stored is kept too");
    }

    #[test]
    fn queue_selection_orders_by_at_caps_and_skips_malformed() {
        let mut rows = vec![];
        for (i, at) in (0..13).map(|i| [90, 40, 70, 10, 60, 30, 80, 20, 120, 50, 110, 0, 100][i]).enumerate() {
            rows.push(format!("{{ [\"code\"] = \"cod{i:05}\", [\"at\"] = {at} }}"));
        }
        rows.push("{ [\"code\"] = \"shrt1\", [\"at\"] = 5 }".into()); // 5 chars: too short
        rows.push("{ [\"code\"] = \"cod0000000001\", [\"at\"] = 7 }".into()); // 13 chars: too long
        rows.push("{ [\"code\"] = \"abcd-123\", [\"at\"] = 5 }".into()); // not alnum
        rows.push("{ [\"code\"] = \"noat1234\" }".into()); // no at
        rows.push("5".into()); // not a table
        rows.push("{ [\"code\"] = \"cod000000012\", [\"at\"] = 130 }".into()); // 12 chars: valid, the newest
        let sv = format!("TorporSimDB = {{ [\"srQueue\"] = {{ {} }} }}", rows.join(", "));
        let all = queued(&sv);
        assert_eq!(all.len(), 14, "malformed entries are skipped; 6-12 alnum codes are all valid");
        assert!(all.iter().any(|q| q.code == "cod000000012"), "a 12-char code is valid");
        let sel = select(&all);
        assert_eq!(sel.len(), MAX_CODES, "a run takes at most 10");
        let codes: Vec<&str> = sel.iter().map(|&i| all[i].code.as_str()).collect();
        let ats: Vec<f64> = sel.iter().map(|&i| all[i].at).collect();
        assert!(ats.windows(2).all(|w| w[0] <= w[1]), "oldest first");
        assert_eq!(codes[0], "cod00011", "at = 0 goes first");
        assert!(!codes.contains(&"cod00008"), "at = 120 is the newest, over the cap");
        // nil, empty and unparseable sections
        assert!(queued("TorporSimDB = { }").is_empty());
        assert!(queued("TorporSimDB = { [\"srQueue\"] = nil }").is_empty());
        assert!(queued("garbage {{").is_empty());
    }

    #[test]
    fn codes_are_6_to_12_alnum_chars() {
        let sv = |code: &str| format!("TorporSimDB = {{ [\"srQueue\"] = {{ {{ [\"code\"] = \"{code}\", [\"at\"] = 1 }} }} }}");
        assert_eq!(queued(&sv("Ab12Cd")).len(), 1, "6 chars");
        assert_eq!(queued(&sv("QbY6DPKd")).len(), 1, "8 chars");
        assert_eq!(queued(&sv("Ab12Cd34Ef56")).len(), 1, "12 chars");
        assert!(queued(&sv("Ab12C")).is_empty(), "5 chars is no softres.it code");
        assert!(queued(&sv("Ab12Cd34Ef567")).is_empty(), "13 chars is no softres.it code");
        assert!(queued(&sv("Ab12Cd34Ef-")).is_empty(), "a dash is no code char");
    }

    #[test]
    fn the_raid_name_is_taken_from_the_raid_json_like_the_server_cleans_it() {
        assert_eq!(raid_of(&json!({ "raid": "Molten Core" })).as_deref(), Some("Molten Core"));
        assert_eq!(raid_of(&json!({ "instance": "Zul'Gurub" })).as_deref(), Some("Zul'Gurub"), "the instance field is the fallback");
        assert_eq!(raid_of(&json!({ "raid": "Mol\u{0000}ten\t Core" })).as_deref(), Some("Molten Core"), "control chars go");
        assert_eq!(raid_of(&json!({ "raid": "  Pinned  " })).as_deref(), Some("Pinned"), "trimmed");
        assert_eq!(raid_of(&json!({ "raid": "X".repeat(60) })).map(|s| s.len()), Some(40), "capped at 40 like the server");
        assert_eq!(raid_of(&json!({ "raid": 42 })), None, "a non-string is no raid");
        assert_eq!(raid_of(&json!({ "raid": "   " })), None, "blank is no raid");
        assert_eq!(raid_of(&json!({})), None);
        // raid wins over instance when both are present
        assert_eq!(raid_of(&json!({ "raid": "MC", "instance": "ZG" })).as_deref(), Some("MC"));
        // what softres.it really answers (22 Dec 2026): neither, but the raids of the list. Every list came up without its raid, and the newest one counted in all of them
        let real = json!({ "id": "Ab12Cd34", "edition": "forever", "faction": "alliance", "raid_date": null, "reserves": [],
            "instances": [{ "id": 1, "slug": "onyxia", "name": "Onyxia's Lair", "slots": 40, "boss_order": ["onyxia"], "public": true }, { "id": 2, "slug": "hyjal", "name": "Hyjal Summit" }] });
        assert_eq!(raid_of(&real).as_deref(), Some("Onyxia's Lair, Hyjal Summit"));
    }
}
