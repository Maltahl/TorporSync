//! 4.20.1 "Scan server": the addon's full item dump (`TorporSimDB.itemScan`, ItemScan.lua: `items[id] = "name\tq\t…"`, `changed`, `recipes`,
//! `rchanged`, `at` = when the last scan finished) -> `POST /api/sync/items` once per finished scan per SavedVariables file
//! (`state.json items_sent`: per file the `at` that went up). The guild server's proxy takes 1 MB a body and a scan is a few MB, so it goes
//! in parts of at most PART_BYTES (`part`, `parts`); the server assembles them. Game data only; guild-only on the server.
use crate::{api::Api, config::Dirs, farms, lua, up};
use serde_json::{Map, Value, json};
use std::path::Path;

pub const MAX_ITEMS: usize = 400_000; // the server's caps
pub const MAX_REC: usize = 6000;
pub const PART_BYTES: usize = 700_000;
pub const MAX_PARTS: usize = 64; // the server's cap (about 45 MB)
/// the server takes 30 writes a minute per IP (every POST, held parts too): 3 s apart = 20 a minute, room for the relay and other uploads
pub const PART_GAP: std::time::Duration = std::time::Duration::from_secs(3);
const MAPS: [&str; 4] = ["items", "changed", "recipes", "rchanged"];

/// one scan body -> its parts (each under PART_BYTES of map entries), numbered `part` 0.. of `parts`
pub fn split(body: &Value) -> Vec<Value> {
    let empty = || -> Map<String, Value> { MAPS.iter().map(|k| (k.to_string(), json!({}))).collect() };
    let (mut out, mut cur, mut size) = (vec![], empty(), 0usize);
    for k in MAPS {
        for (id, v) in body[k].as_object().into_iter().flatten() {
            let n = id.len() + v.to_string().len() + 4;
            if size + n > PART_BYTES && size > 0 { out.push(std::mem::replace(&mut cur, empty())); size = 0 }
            cur[k].as_object_mut().unwrap().insert(id.clone(), v.clone());
            size += n;
        }
    }
    out.push(cur);
    let parts = out.len();
    out.into_iter().enumerate().map(|(i, m)| {
        let mut p = Value::Object(m);
        for k in ["src", "at", "build"] { p[k] = body[k].clone() }
        p["part"] = json!(i); p["parts"] = json!(parts);
        p
    }).collect()
}

/// `{ [k] = "…" }` -> `{ "k": "…" }`: positive integer ids and string values only, each at most MAX_REC long
fn strings(v: Option<&lua::Lv>) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(lua::Lv::Table(t)) = v {
        for (k, x) in t {
            let (Some(id), Some(s)) = (k.num().filter(|n| n.fract() == 0.0 && *n >= 1.0 && *n <= 1e7), x.str()) else { continue };
            if s.len() <= MAX_REC && out.len() < MAX_ITEMS { out.insert((id as u64).to_string(), Value::String(s.to_string())); }
        }
    }
    out
}

/// One TorporSim.lua -> the body for POST /api/sync/items, or None: no finished scan, a scan running (its records are half new), or a
/// file WoW is still writing.
pub fn read(text: &str) -> Option<Value> {
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        let d = v.get("itemScan")?;
        let at = d.get("at")?.num().filter(|n| *n > 0.0)?;
        if d.get("run").is_some_and(|r| *r != lua::Lv::Nil) { return None }
        let items = strings(d.get("items"));
        if items.is_empty() { return None }
        return Some(json!({ "at": at as u64, "build": d.get("build").and_then(|b| b.str()).unwrap_or(""), "items": items,
            "changed": strings(d.get("changed")), "recipes": strings(d.get("recipes")), "rchanged": strings(d.get("rchanged")) }));
    }
    None
}

/// Send each file's finished scan once (keyed by its `at`). Errors are logged and tried again next pass.
pub fn post_items(api: &Api, dirs: &Dirs, wow: &Path) {
    post_items_paced(api, dirs, wow, PART_GAP, &crate::api::backoff()[..4])
}

/// post_items with its pacing: `gap` between parts, `delays` to wait out a 429/5xx on one part (tests pass zero/short ones).
pub fn post_items_paced(api: &Api, dirs: &Dirs, wow: &Path, gap: std::time::Duration, delays: &[std::time::Duration]) {
    if crate::config::vetoed(&dirs.load(), "items") { return; } // UI "Pause on this computer"
    for p in up::saved_variable_files(wow) {
        let Ok(text) = up::read_sv(&p) else { continue };
        let Some(mut body) = read(&text) else { continue };
        let (file, at) = (p.display().to_string(), body["at"].as_u64().unwrap_or(0));
        if dirs.load_state().items_sent.get(&file) == Some(&at) { continue }
        body["src"] = json!(farms::src_of(&p));
        let n = body["items"].as_object().map_or(0, |m| m.len());
        let parts = split(&body);
        if parts.len() > MAX_PARTS {
            dirs.log(&format!("items: the scan needs {} parts, the guild server takes {MAX_PARTS}: not sent (said once per scan)", parts.len()));
            let _ = dirs.update_state(|st| { st.items_sent.insert(file.clone(), at); });
            continue
        }
        // every part again after an error (next pass): the server keeps what it has and assembles once all are in
        let send = |(i, p): (usize, &Value)| { if i > 0 { std::thread::sleep(gap) } crate::api::retry(delays, || api.items(p)).err() };
        if let Some(e) = parts.iter().enumerate().find_map(send) {
            let refused = e.to_string().contains("HTTP 400") || crate::api::too_big(&e); // the server will never take this scan (bad clock, bad data): say it once
            dirs.log(&format!("items upload: {e}{}", if refused { " (not tried again for this scan)" } else { "" }));
            if refused { let _ = dirs.update_state(|st| { st.items_sent.insert(file.clone(), at); }); }
            continue
        }
        let _ = dirs.update_state(|st| { st.items_sent.insert(file.clone(), at); });
        dirs.log(&format!("items: server scan of {n} items uploaded for the guild site ({} parts)", parts.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = "TorporSimDB = { [\"itemScan\"] = { [\"at\"] = 1765000000, [\"build\"] = \"1.60.1.71309\", [\"n\"] = 2,
        [\"items\"] = { [5] = \"Worn Mail\\t2\\t20\", [2] = \"Linen Cloth\\t1\", [-3] = \"bad\", [\"x\"] = \"bad\", [9] = 4 },
        [\"changed\"] = { [5] = \"Worn Mail\\t2\\t19\", [2] = \"\" }, [\"recipes\"] = { [3275] = \"1251*1:2589*1:Linen Bandage\" }, [\"rchanged\"] = {} } }";

    #[test]
    fn reads_a_finished_scan_and_drops_bad_rows() {
        let b = read(SV).expect("a finished scan");
        assert_eq!(b["at"], 1765000000);
        assert_eq!(b["build"], "1.60.1.71309");
        assert_eq!(b["items"], json!({ "2": "Linen Cloth\t1", "5": "Worn Mail\t2\t20" }), "only positive ids with a string record");
        assert_eq!(b["changed"], json!({ "2": "", "5": "Worn Mail\t2\t19" }));
        assert_eq!(b["recipes"], json!({ "3275": "1251*1:2589*1:Linen Bandage" }));
    }

    #[test]
    fn a_big_scan_goes_in_parts_under_the_proxy_cap() {
        let mut items = Map::new();
        for i in 1..=20_000u32 { items.insert(i.to_string(), json!(format!("Item {i}\t2\t20\t15\t4\t3\tCHEST\t104\tSTAMINA=4\tEquip: something long enough to matter"))); }
        let body = json!({ "src": "ab", "at": 5, "build": "b", "items": items, "changed": { "1": "" }, "recipes": { "3275": "x" }, "rchanged": {} });
        let parts = split(&body);
        assert!(parts.len() >= 2, "{} parts", parts.len());
        let mut seen = 0;
        for (i, p) in parts.iter().enumerate() {
            assert!(p.to_string().len() < 1_000_000, "part {i} under 1 MB");
            assert_eq!((p["part"].as_u64(), p["parts"].as_u64(), p["at"].as_u64()), (Some(i as u64), Some(parts.len() as u64), Some(5)));
            seen += p["items"].as_object().unwrap().len();
        }
        assert_eq!(seen, 20_000, "every item once");
        assert_eq!(parts.last().unwrap()["recipes"]["3275"], "x");
        assert_eq!(split(&json!({ "src": "ab", "at": 5, "build": "b", "items": { "1": "x" } })).len(), 1);
    }

    #[test]
    fn an_unfinished_or_running_scan_waits() {
        assert_eq!(read(&SV.replace("[\"at\"] = 1765000000,", "")), None, "never finished");
        assert_eq!(read(&SV.replace("[\"n\"] = 2,", "[\"run\"] = { [\"next\"] = 9 },")), None, "a scan running: its records are half new, wait");
        assert_eq!(read("TorporSimDB = { }"), None);
        assert_eq!(read("garbage {{"), None);
    }
}
