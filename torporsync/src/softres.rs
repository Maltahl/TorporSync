//! Softres outbox: TorporSimDB.srQueue (the addon's queue of softres.it raid codes, a lua array of `{ code = "<8 alnum chars>", at = <unix seconds> }`)
//! -> `GET https://softres.it/api/raid/<code>` (plain JSON, no auth) -> `POST /api/sync/softres` `{ code, at = <now>, reserves: [{ n, i, note? }] }`.
//! At most MAX_CODES codes a run, oldest `at` first. The remaining queue is written back into the SavedVariables file (the section replaced
//! in place, or appended when the file has none). A code whose fetch fails, or whose upload gets 429/5xx/network trouble, stays queued;
//! a 4xx (the server refuses it for good) is dropped. Malformed entries (bad code, missing `at`) are skipped and the write-back drops them.
//! Reserves are validated client-side exactly like the guild server validates them, so a validation failure is logged and dropped here
//! instead of surfacing as a 400; a code with no usable reserves stays queued for a later raid.
use crate::{api::{Api, Retryable}, config::Dirs, fsx, inbox::lua_str, lua, up};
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
    if code.len() != 8 || !code.bytes().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let at = e.get("at")?.num().filter(|n| n.is_finite() && *n >= 0.0)?;
    Some(Queued { code: code.into(), at })
}

/// Valid queue entries of one SavedVariables text, in file order. Malformed entries (bad code, missing `at`, not a table) are
/// skipped: they can never go up, and the write-back drops them. A nil or absent `srQueue` gives an empty list.
pub fn queued(text: &str) -> Vec<Queued> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default() {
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

/// The raid code's JSON. Anything but HTTP 200 with parseable JSON is an error: the caller keeps the entry queued.
fn fetch_raid(http: &reqwest::blocking::Client, code: &str) -> Result<Value> {
    let resp = http.get(format!("{SOFTRES}/api/raid/{code}")).send().map_err(|e| anyhow::anyhow!("network: {e}"))?;
    let s = resp.status().as_u16();
    if s != 200 {
        bail!("HTTP {s}");
    }
    resp.json().map_err(|e| anyhow::anyhow!("bad json: {e}"))
}

fn num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 9.0e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// The queue as Lua source: `{ { ["code"] = "abcd1234", ["at"] = 1700000000 }, … }` (empty: `{}`).
fn queue_lua(entries: &[Queued]) -> String {
    let rows: Vec<String> = entries.iter().map(|q| format!("{{ [\"code\"] = {}, [\"at\"] = {} }}", lua_str(&q.code), num(q.at))).collect();
    format!("{{ {} }}", rows.join(", "))
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.len() > hay.len().saturating_sub(from) {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| hay[i..i + needle.len()] == *needle)
}

/// The end (exclusive) of the Lua value that starts at `j`: a brace-matched table (strings respected), or a scalar up to the
/// next `,`, `;` or `}`.
fn value_end(b: &[u8], mut j: usize) -> Option<usize> {
    match *b.get(j)? {
        b'{' => {
            let mut depth = 0;
            while j < b.len() {
                match b[j] {
                    b'"' | b'\'' => {
                        let q = b[j];
                        j += 1;
                        while j < b.len() {
                            if b[j] == b'\\' {
                                j += 2;
                                continue;
                            }
                            if b[j] == q {
                                break;
                            }
                            j += 1;
                        }
                    }
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            while j < b.len() && !matches!(b[j], b',' | b';' | b'}') {
                j += 1;
            }
            Some(j)
        }
    }
}

/// The first `srQueue` assignment's value replaced by the queue as Lua source; the rest of the file is kept byte for byte.
/// No `srQueue` in the text: `["srQueue"] = …` goes into the file's TorporSimDB table (after its opening brace); no TorporSimDB
/// either: a `TorporSimDB = { … }` assignment is appended (the file's other globals stay).
///
/// Single-table assumption (accepted, review r1 nits 7/8): the byte scan can match `srQueue` inside a string value, and queued()
/// reads every table's `srQueue` while this rewrites only the first assignment found. The addon writes exactly one TorporSimDB
/// table per SavedVariables file, so in practice there is one queue and one assignment; no restructuring for this release.
pub fn write_queue(text: &str, entries: &[Queued]) -> String {
    let lua = queue_lua(entries);
    let b = text.as_bytes();
    let ws = |j: &mut usize| while *j < b.len() && (b[*j] as char).is_ascii_whitespace() { *j += 1 };
    // The assignment `name = …` or `["name"] = …` at `p` -> the byte where the value starts (None: not an assignment, or part of
    // a longer name).
    let assign = |p: usize, name: &[u8]| -> Option<usize> {
        if p.checked_sub(1).is_some_and(|k| { let c = b[k]; (c as char).is_ascii_alphanumeric() || c == b'_' || c == b'$' }) {
            return None;
        }
        let mut j = p + name.len();
        ws(&mut j);
        if b.get(j) == Some(&b'"') { // the quoted key form WoW writes: ["srQueue"] = …
            j += 1;
            ws(&mut j);
        }
        if b.get(j) == Some(&b']') {
            j += 1;
            ws(&mut j);
        }
        if b.get(j) != Some(&b'=') || b.get(j + 1) == Some(&b'=') {
            return None;
        }
        j += 1;
        ws(&mut j);
        Some(j)
    };
    let mut i = 0;
    while let Some(p) = find(b, b"srQueue", i) {
        i = p + b"srQueue".len();
        let Some(j) = assign(p, b"srQueue") else { continue };
        let Some(end) = value_end(b, j) else { continue };
        return format!("{}{lua}{}", &text[..j], &text[end..]);
    }
    i = 0;
    while let Some(p) = find(b, b"TorporSimDB", i) {
        i = p + b"TorporSimDB".len();
        let Some(j) = assign(p, b"TorporSimDB") else { continue };
        if b.get(j) == Some(&b'{') {
            return format!("{} [\"srQueue\"] = {lua},{}", &text[..=j], &text[j + 1..]);
        }
        // `TorporSimDB = nil` or a scalar: fall through and append a fresh table (the last assignment wins)
    }
    let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    format!("{text}{sep}TorporSimDB = {{ [\"srQueue\"] = {lua} }}\n")
}

/// One SavedVariables file: upload up to MAX_CODES queued softres codes and write the remaining queue back. Errors are logged,
/// never returned (entries that stay queued go up with the next sync round).
pub fn post_file(api: &Api, dirs: &Dirs, path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let all = queued(&text);
    if all.is_empty() {
        return; // nothing to do and nothing to write back: the file is not touched
    }
    let mut done = vec![false; all.len()];
    let mut upped = 0;
    for idx in select(&all) {
        let q = &all[idx];
        let (reserves, _) = match fetch_raid(http(), &q.code) {
            Ok(v) => {
                let (r, d) = reserves_of(&v);
                if d > 0 {
                    dirs.log(&format!("softres {}: {} reserve row(s) failed validation", q.code, d));
                }
                (r, d)
            }
            Err(e) => {
                dirs.log(&format!("softres {}: {e}", q.code));
                continue; // stays queued
            }
        };
        if reserves.is_empty() {
            dirs.log(&format!("softres {}: nothing to upload, kept for the next run", q.code));
            continue; // the raid has no usable reserves yet: do not POST an empty batch the server would 400
        }
        match api.softres(&q.code, now(), &reserves) {
            Ok(v) => {
                let stored = upload_stored(&v);
                if stored == 0 {
                    dirs.log(&format!("softres {}: server stored nothing, kept for the next run", q.code));
                    continue; // a 2xx that stored nothing is not a completion: retry next round
                }
                done[idx] = true;
                upped += 1;
                if let Some(rej) = v.get("rejected").and_then(Value::as_i64).filter(|n| *n > 0) {
                    dirs.log(&format!("softres {}: stored {stored}, rejected {rej} (the rest of the code is done)", q.code));
                }
            }
            // 429/5xx/network: keep for the next run. Any other 4xx: the server refuses it for good, drop it.
            Err(e) if e.downcast_ref::<Retryable>().is_some() => dirs.log(&format!("softres {}: kept for the next run: {e}", q.code)),
            Err(e) => {
                done[idx] = true;
                dirs.log(&format!("softres {}: dropped: {e}", q.code));
            }
        }
    }
    if !done.iter().any(|d| *d) {
        return; // every entry stays queued: no write-back, no wake for the file watcher
    }
    let remain: Vec<Queued> = all.iter().enumerate().filter(|(i, _)| !done[*i]).map(|(_, q)| q.clone()).collect();
    match fsx::write_atomic(path, write_queue(&text, &remain).as_bytes()) {
        Ok(()) => dirs.log(&format!("softres: {upped} code(s) uploaded, {} still queued", remain.len())),
        Err(e) => dirs.log(&format!("softres queue write-back: {e}")),
    }
}

/// Every SavedVariables file's softres queue, in one sync round. Errors are logged per file, never returned.
pub fn post(api: &Api, dirs: &Dirs, wow: &Path) {
    for p in up::saved_variable_files(wow) {
        post_file(api, dirs, &p);
    }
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
        rows.push("{ [\"code\"] = \"short1\", [\"at\"] = 5 }".into()); // too short
        rows.push("{ [\"code\"] = \"abcd-123\", [\"at\"] = 5 }".into()); // not alnum
        rows.push("{ [\"code\"] = \"noat1234\" }".into()); // no at
        rows.push("5".into()); // not a table
        let sv = format!("TorporSimDB = {{ [\"srQueue\"] = {{ {} }} }}", rows.join(", "));
        let all = queued(&sv);
        assert_eq!(all.len(), 13, "malformed entries are skipped");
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
    fn write_queue_replaces_in_place_or_appends() {
        let sv = "TorporSimDB = {\n\t[\"chars\"] = { [\"A-B\"] = { [\"lvl\"] = 80 } },\n\t[\"srQueue\"] = {\n\t\t{ [\"code\"] = \"oldcod1\", [\"at\"] = 5 },\n\t}, -- [1]\n}\n";
        let entries = vec![Queued { code: "abcd1234".into(), at: 1700000000.0 }, Queued { code: "zzzz9999".into(), at: 1700000001.0 }];
        let out = write_queue(sv, &entries);
        assert!(!out.contains("oldcod1"), "the old queue is gone");
        assert!(out.contains("[\"chars\"]") && out.contains("[\"lvl\"] = 80"), "the rest of the file is kept");
        let p = lua::parse_file(&out).unwrap();
        let lua::Lv::Table(t) = p[0].1.get("srQueue").unwrap() else { panic!() };
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].1.get("code").unwrap().str(), Some("abcd1234"));
        assert_eq!(t[0].1.get("at").unwrap().num(), Some(1700000000.0));
        assert_eq!(t[1].1.get("code").unwrap().str(), Some("zzzz9999"));
        // an emptied queue: an empty array in place
        let out = write_queue(sv, &[]);
        let p = lua::parse_file(&out).unwrap();
        let lua::Lv::Table(t) = p[0].1.get("srQueue").unwrap() else { panic!() };
        assert!(t.is_empty() && out.contains("[\"chars\"]"));
        // no srQueue in the file's TorporSimDB: the key goes in, the file's other data stays
        let base = "TorporSimDB = { [\"x\"] = 1 }\n";
        let out = write_queue(base, &entries);
        let p = lua::parse_file(&out).unwrap();
        assert_eq!(p[0].1.get("x").unwrap().num(), Some(1.0));
        let lua::Lv::Table(t) = p[0].1.get("srQueue").unwrap() else { panic!() };
        assert_eq!(t[0].1.get("code").unwrap().str(), Some("abcd1234"));
        // no TorporSimDB at all: one is appended
        let out = write_queue("Other = { [\"y\"] = 2 }\n", &entries);
        let p = lua::parse_file(&out).unwrap();
        assert_eq!(p[0].1.get("y").unwrap().num(), Some(2.0), "the other global is kept");
        let lua::Lv::Table(t) = p[1].1.get("srQueue").unwrap() else { panic!() };
        assert_eq!(t[0].1.get("code").unwrap().str(), Some("abcd1234"));
        // a longer name containing srQueue is not an assignment
        let out = write_queue("TorporSimDB = { [\"mysrQueueX\"] = 1, [\"srQueue\"] = nil }\n", &entries);
        let p = lua::parse_file(&out).unwrap();
        let lua::Lv::Table(t) = p[0].1.get("srQueue").unwrap() else { panic!() };
        assert_eq!(t.len(), 2);
    }
}
