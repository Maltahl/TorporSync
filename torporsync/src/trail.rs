//! Trail up-sync: TorporSimDB.chars["Name-Realm"].trail.chunks -> POST /api/sync/trail, only chunks that are new or whose `d` grew.
//! Only with consent "trail" (TorporSimDB.comms.consent.trail == true, "Upload my trail", off by default); without it nothing goes up. An explicit
//! No (also while the kind is paused) deletes the character's trail on the server (POST /api/sync/trail/forget). Never asked is no No: that is the
//! member's second computer, and up to 0.6.4 it deleted what the first one had uploaded.
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::{collections::{HashMap, HashSet}, path::Path};

type Item = (String, usize, Value);
pub const MAX_CHUNKS: usize = 50;
pub const MAX_BYTES: usize = 900 * 1024;
pub const MAX_EVENTS: usize = 500;
const MAX_D: usize = 61440;

/// Uploaded `d` length per "char|s|m" (persisted in data/trail.json) + characters the server refused (up::Denied) (a 404 on the forget
/// route included) + whether a 429 on a forget was logged this session.
#[derive(Default)]
pub struct TrailState {
    pub sent: HashMap<String, usize>,
    pub denied: up::Denied,
    pub busy_logged: bool,
}

impl TrailState {
    pub fn load(dirs: &Dirs) -> TrailState {
        let sent = std::fs::read_to_string(dirs.data.join("trail.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        TrailState { sent, denied: up::Denied::default(), busy_logged: false }
    }
    fn save(&self, dirs: &Dirs) {
        let r = std::fs::create_dir_all(&dirs.data).map_err(anyhow::Error::from).and_then(|_| crate::fsx::write_atomic(&dirs.data.join("trail.json"), serde_json::to_string(&self.sent)?.as_bytes()));
        if let Err(e) = r {
            dirs.log(&format!("trail state not saved: {e}"));
        }
    }
}

/// Server's ^(\d+,-?\d+,-?\d+(,[dkli])?)(;...)*$
pub fn valid_d(d: &str) -> bool {
    let num = |s: &str, neg: bool| { let s = if neg { s.strip_prefix('-').unwrap_or(s) } else { s }; !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) };
    !d.is_empty() && d.len() <= MAX_D && d.split(';').all(|p| {
        let f: Vec<&str> = p.split(',').collect();
        matches!(f.len(), 3 | 4) && num(f[0], false) && num(f[1], true) && num(f[2], true) && f.get(3).is_none_or(|x| matches!(*x, "d" | "k" | "l" | "i"))
    })
}

/// (char, s, m, d length, chunk JSON) of every valid chunk in one file.
pub fn chunks_in(text: &str) -> Vec<(String, u64, u64, usize, Value)> {
    chunks_checked(text).unwrap_or_default()
}

/// (char, start, n, bytes, JSON) per valid chunk.
type Chunk = (String, u64, u64, usize, Value);

/// Like chunks_in, but None when the file does not parse (e.g. read while the game is writing it).
fn chunks_checked(text: &str) -> Option<Vec<Chunk>> {
    scan(&lua::parse_file(text).ok()?)
}

/// Trail events (TrailEvents.lua) per character: `{t, k, m?, x?, y?, w?, i?, n?, lv?, c?, p?}`, only well-formed ones (the server re-checks).
pub fn events_in(text: &str) -> Vec<(String, Vec<Value>)> {
    lua::parse_file(text).map(|f| events_of(&f)).unwrap_or_default()
}
fn events_of(file: &[(String, lua::Lv)]) -> Vec<(String, Vec<Value>)> {
    let mut out = vec![];
    for (_, v) in file {
        let Some(lua::Lv::Table(chars)) = v.get("chars") else { continue };
        for (k, c) in chars {
            let (lua::Lv::Str(name), Some(lua::Lv::Table(es))) = (k, c.get("trail").and_then(|t| t.get("events"))) else { continue };
            let mut list = vec![];
            for (_, e) in es {
                let (Some(t), Some(kind)) = (e.get("t").and_then(|x| x.num()), e.get("k").and_then(|x| x.str())) else { continue };
                if t < 0.0 || t.fract() != 0.0 || !["pvp", "death", "level", "boss", "rare", "bg"].contains(&kind) { continue }
                let mut j = json!({ "t": t as u64, "k": kind });
                // the server's limits: a field out of range is left out (one bad event would fail its whole batch on every sync)
                for (f, lo, hi) in [("m", 0.0, 1e7), ("x", -1e6, 1e6), ("y", -1e6, 1e6), ("lv", 1.0, 100.0), ("w", 1.0, 1.0), ("p", 1.0, 1.0)] {
                    if let Some(n) = e.get(f).and_then(|x| x.num()).filter(|n| n.fract() == 0.0 && *n >= lo && *n <= hi) { j[f] = json!(n as i64) }
                }
                for f in ["i", "n", "c", "r"] {
                    if let Some(x) = e.get(f).and_then(|x| x.str()).filter(|x| x.encode_utf16().count() <= 60 && !x.chars().any(|c| c.is_control())) { j[f] = json!(x) }
                }
                list.push(j);
            }
            if !list.is_empty() { out.push((name.clone(), list)) }
        }
    }
    out
}

/// The answer to "Upload my trail" in this file (Consent.lua: TorporSimDB.comms.consent.trail); None = never asked
fn answer(file: &[(String, lua::Lv)]) -> Option<bool> {
    file.iter().find_map(|(_, v)| match v.get("comms")?.get("consent")?.get("trail")? { lua::Lv::Bool(b) => Some(*b), _ => None })
}
/// the characters of this file's TorporSimDB.chars
fn chars_of(file: &[(String, lua::Lv)]) -> Vec<String> {
    file.iter().filter_map(|(_, v)| match v.get("chars") { Some(lua::Lv::Table(t)) => Some(t), _ => None })
        .flat_map(|t| t.iter().filter_map(|(k, _)| match k { lua::Lv::Str(s) => Some(s.clone()), _ => None })).collect()
}

fn scan(file: &[(String, lua::Lv)]) -> Option<Vec<Chunk>> {
    let mut out = vec![];
    for (_, v) in file {
        let Some(lua::Lv::Table(chars)) = v.get("chars") else { continue };
        for (k, c) in chars {
            let (lua::Lv::Str(name), Some(lua::Lv::Table(cs))) = (k, c.get("trail").and_then(|t| t.get("chunks"))) else { continue };
            for (_, e) in cs {
                let (Some(m), Some(s), Some(d)) = (e.get("m").and_then(|x| x.num()), e.get("s").and_then(|x| x.num()), e.get("d").and_then(|x| x.str())) else { continue };
                if m < 0.0 || s < 0.0 || m.fract() != 0.0 || s.fract() != 0.0 || !valid_d(d) { continue }
                let mut j = json!({ "m": m as u64, "s": s as u64, "d": d });
                let flag = |k: &str| matches!(e.get(k), Some(lua::Lv::Num(n)) if *n != 0.0) || matches!(e.get(k), Some(lua::Lv::Bool(true)));
                for k in ["w", "f"] {
                    if flag(k) { j[k] = json!(1) }
                }
                let mut long = false;
                for k in ["i", "n"] { // instance and map name
                    if let Some(i) = e.get(k).and_then(|x| x.str()) {
                        long |= i.chars().count() > 60;
                        j[k] = json!(i);
                    }
                }
                if long { continue }
                out.push((name.clone(), s as u64, m as u64, d.len(), j));
            }
        }
    }
    Some(out)
}

/// Upload new/grown chunks of all SavedVariables files. Errors are logged, never returned.
pub fn post_trail(api: &Api, dirs: &Dirs, wow: &Path, st: &mut TrailState) {
    let mut by_char: Vec<(String, Vec<Item>)> = vec![];
    let mut events: Vec<(String, String, Vec<Value>)> = vec![];
    let mut alive = HashSet::new();
    let mut complete = true; // every file read and parsed: only then may chunks missing from them be forgotten
    let mut forgot = false;
    // consent is per SavedVariables file, upload and delete per character: the newest file listing a character decides (a stale old
    // WTF/Account folder never flips it back and forth)
    let mut files = vec![];
    for p in up::saved_variable_files(wow) {
        let Some(file) = up::read_sv(&p).ok().and_then(|t| lua::parse_file(&t).ok()) else { complete = false; continue };
        let Some(found) = scan(&file) else { complete = false; continue };
        let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
        files.push((mtime, answer(&file), file, found));
    }
    // a file not read (the game mid-write) may be the newest one for a character: no upload, no delete, no state change until all read
    if !complete { dirs.log("trail: a SavedVariables file could not be read (game still writing?), trail sync waits for the next run"); return }
    let mut yes: HashMap<String, (Option<std::time::SystemTime>, Option<bool>)> = HashMap::new();
    for (mtime, ok, file, _) in &files {
        for c in chars_of(file) {
            let e = yes.entry(c).or_insert((*mtime, *ok));
            let rank = |a: Option<bool>| match a { Some(false) => 2, None => 1, _ => 0 };
            if *mtime > e.0 || (*mtime == e.0 && rank(*ok) > rank(e.1)) { *e = (*mtime, *ok) } // a tie: "no" wins
        }
    }
    // "Upload my trail" unticked (an explicit No): the server deletes the character's trail once per withdrawal ("char|forgot" marks it done;
    // ticking again clears it), whether or not this install remembers uploading it
    let mut names: Vec<&String> = yes.keys().collect();
    names.sort();
    for c in names {
        let (pre, mark) = (format!("{c}|"), format!("{c}|forgot"));
        if yes[c].1 == Some(true) { if st.sent.remove(&mark).is_some() { forgot = true } continue } // ticked again: a later untick deletes again
        if st.sent.contains_key(&mark) { alive.insert(mark); continue }
        let keep = |st: &TrailState, alive: &mut HashSet<String>| alive.extend(st.sent.keys().filter(|k| k.starts_with(&pre)).cloned().collect::<Vec<_>>());
        if yes[c].1.is_none() || st.denied.contains(c) { keep(st, &mut alive); continue } // kept: nobody said No here / asked again after a restart
        match api.trail_forget(c) {
            Ok(_) => { st.sent.retain(|k, _| !k.starts_with(&pre)); st.sent.insert(mark.clone(), 1); alive.insert(mark); forgot = true; dirs.log(&format!("trail: upload is off, the server deleted {c}'s trail")) }
            Err(e) => {
                // not ours (unlinked or another account's): nothing of ours to delete; marked so restarts don't ask again
                if e.to_string().contains("HTTP 403") { st.denied.insert(c.clone()); st.sent.insert(mark.clone(), 1); alive.insert(mark); forgot = true; dirs.log(&format!("trail forget for {c}: not your character, not asked again")); continue }
                keep(st, &mut alive); // kept: tried again next sync
                let m = e.to_string();
                // a server without the route (404): not asked again this session (like journey.rs); a 429: asked next pass, logged once
                if m.contains("HTTP 404") { st.denied.insert(c.clone()); }
                if m.contains("HTTP 429") { if st.busy_logged { continue } st.busy_logged = true }
                dirs.log(&format!("trail forget for {c} failed: {e}"));
            }
        }
    }
    if crate::config::vetoed(&dirs.load(), "trail") { if forgot { st.save(dirs) } return } // UI "Pause on this computer": nothing goes up
    for (_, _, file, found) in files {
        for (c, evs) in events_of(&file) {
            if !yes.get(&c).is_some_and(|y| y.1 == Some(true)) { continue }
            let key = format!("{c}|events");
            alive.insert(key.clone());
            if !st.denied.contains(&c) { events.push((c, key, evs)) }
        }
        for (c, s, m, len, j) in found {
            if !yes.get(&c).is_some_and(|y| y.1 == Some(true)) { continue }
            let key = format!("{c}|{s}|{m}");
            alive.insert(key.clone());
            if st.denied.contains(&c) || st.sent.get(&key).is_some_and(|&n| n >= len) { continue }
            match by_char.iter_mut().find(|x| x.0 == c) {
                Some(x) => x.1.push((key, len, j)),
                None => by_char.push((c, vec![(key, len, j)])),
            }
        }
    }
    let before = st.sent.len();
    if complete { st.sent.retain(|k, _| alive.contains(k)) }
    let mut dirty = st.sent.len() != before || forgot;
    for (c, items) in by_char {
        let mut batch: Vec<&Item> = vec![];
        let mut bytes = 0;
        for (n, it) in items.iter().enumerate() {
            let sz = it.2.to_string().len() + 1;
            if !batch.is_empty() && (batch.len() >= MAX_CHUNKS || bytes + sz > MAX_BYTES) {
                if !send(api, dirs, st, &c, &batch, &mut dirty) { break }
                batch.clear();
                bytes = 0;
            }
            batch.push(it);
            bytes += sz;
            if n + 1 == items.len() { send(api, dirs, st, &c, &batch, &mut dirty); }
        }
    }
    // events: only those newer than the last one sent (stored as its time under "char|events"), 500 per post, oldest first
    for (c, key, mut evs) in events {
        // >= : events of the watermark's own second may come later or sit in a failed next batch; the server upserts (t, k, n)
        let since = st.sent.get(&key).copied().unwrap_or(0) as u64;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        evs.retain(|e| { let t = e["t"].as_u64().unwrap_or(0); t >= since && t + 365 * 86400 - 86400 >= now && t <= now + 300 });
        if since > 0 && evs.iter().all(|e| e["t"].as_u64() == Some(since)) { continue } // nothing newer: no resend
        evs.sort_by_key(|e| e["t"].as_u64().unwrap_or(0));
        for part in evs.chunks(MAX_EVENTS) {
            let refs: Vec<&Value> = part.iter().collect();
            match api.trail_events(&c, &refs) {
                Ok(_) => { st.sent.insert(key.clone(), part.last().and_then(|e| e["t"].as_u64()).unwrap_or(0) as usize); dirty = true; }
                Err(e) => {
                    if e.to_string().contains("HTTP 403") { st.denied.insert(c.clone()); }
                    dirs.log(&format!("trail events upload for {c} failed: {e}"));
                    break
                }
            }
        }
    }
    if dirty {
        st.save(dirs);
    }
}

/// false = stop this character (error or denied)
fn send(api: &Api, dirs: &Dirs, st: &mut TrailState, c: &str, batch: &[&Item], dirty: &mut bool) -> bool {
    let chunks: Vec<&Value> = batch.iter().map(|b| &b.2).collect();
    match api.trail(c, &chunks) {
        Ok(_) => {
            for b in batch { st.sent.insert(b.0.clone(), b.1); }
            *dirty = true;
            true
        }
        Err(e) => {
            if e.to_string().contains("HTTP 403") {
                st.denied.insert(c.into());
            }
            dirs.log(&format!("trail upload for {c} failed: {e}"));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_like_the_server() {
        assert!(valid_d("0,1,2;5,-3,4,k"));
        assert!(!valid_d("0,1"));
        assert!(!valid_d("0,1,2;"));
        assert!(!valid_d("0,1,2,x"));
        assert!(!valid_d("-1,1,2"));
        assert!(!valid_d(&"0,1,2;".repeat(10000)));
    }
    #[test]
    fn reads_trail_events() {
        let lua = r#"TorporSimDB = { chars = { ["A-B"] = { trail = { v = 1, chunks = {}, events = { { t = 10, k = "pvp", m = 1420, x = 8461, y = 3131, n = "Ma Younaise", lv = 33, c = "DRUID" }, { t = 11, k = "death", m = 90, w = 1, i = "Gnomeregan" }, { t = 12, k = "nope" }, { k = "pvp" }, { t = 13, k = "level", lv = 0, m = -1, n = "NAME" } } } } } }"#.replace("NAME", &format!("\u{1F600}{}", "x".repeat(59)));
        let e = events_in(&lua); // lv 0, m -1 and a 61-UTF-16-unit name (60 chars) are left out, like the server would refuse them
        assert_eq!(e.len(), 1);
        assert_eq!(e[0].1, vec![json!({"t":10,"k":"pvp","m":1420,"x":8461,"y":3131,"lv":33,"n":"Ma Younaise","c":"DRUID"}), json!({"t":11,"k":"death","m":90,"w":1,"i":"Gnomeregan"}), json!({"t":13,"k":"level"})]);
    }
    #[test]
    fn keeps_map_name() {
        let lua = "TorporSimDB = { chars = { [\"A-B\"] = { trail = { v = 1, chunks = { { m = 5, s = 9, n = \"Elwynn Forest\", d = \"0,1,2\" }, { m = 5, s = 9, n = \"".to_string() + &"x".repeat(61) + "\", d = \"0,1,2\" } } } } } }";
        let c = chunks_in(&lua);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].4["n"], "Elwynn Forest");
    }
}
