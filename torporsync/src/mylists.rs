//! The member's own AH lists down to the addon (owner 2026-12-09): `GET /api/me/lists` (aggro server/my-lists.js: the Shopping list and Plan to
//! sell, deleted items as tombstones) -> `TorporSim_Guild/Sync.lua` `TorporSimSync.lists = "<json>"` (inbox.rs keeps it across rewrites). The
//! addon's MyLists.lua merges it into Shop.lua's "Added by hand" lines and Sell.lua's plan-to-sell jobs, last write wins per item.
//! Up goes the other way: the addon's lists ride in the export's personal block (consent "personal"), TorporSync's normal export upload.
//! Only checked items with whitelisted fields get through, re-encoded here: the string becomes Lua source (inbox::lua_str quotes it).
use crate::api::Api;
use anyhow::{Result, anyhow};
use serde_json::{Map, Value, json};

pub const MAX_ITEMS: usize = 600; // per list (200 live + tombstones on the server)
pub const MAX_BYTES: usize = 96 * 1024;

fn int(v: &Value, lo: i64, hi: i64) -> Option<i64> {
    v.as_i64().filter(|n| (lo..=hi).contains(n))
}
fn text(v: &Value, max: usize) -> Option<&str> {
    v.as_str().filter(|s| (1..=max).contains(&s.chars().count()) && !s.chars().any(|c| c.is_control() || c == '|'))
}

fn item(list: &str, x: &Value) -> Option<Value> {
    let mut o = Map::new();
    o.insert("id".into(), json!(int(&x["id"], 1, 9_999_999)?));
    o.insert("updated".into(), json!(int(&x["updated"], 1_500_000_000, i64::MAX)?));
    if x["del"] == json!(true) {
        o.insert("del".into(), json!(true));
        return Some(Value::Object(o));
    }
    o.insert("qty".into(), json!(int(&x["qty"], 1, 10_000)?));
    let opt = |k: &str| (!x[k].is_null()).then_some(&x[k]);
    if list == "shop" {
        if let Some(m) = opt("maxEach") { o.insert("maxEach".into(), json!(int(m, 0, 10_000_000_000)?)); }
        if let Some(n) = opt("note") { o.insert("note".into(), json!(text(n, 80)?)); }
        if let Some(s) = x["source"].as_str().filter(|s| ["site", "addon"].contains(s)) { o.insert("source".into(), json!(s)); }
    } else if let Some(c) = opt("char") {
        o.insert("char".into(), json!(text(c, 64)?));
    }
    Some(Value::Object(o))
}

/// The server's answer -> the compact JSON the addon reads; a bad item is dropped, None when it is not the lists shape or too big.
pub fn clean(v: &Value) -> Option<String> {
    let now = int(&v["now"], 0, i64::MAX)?;
    let list = |k: &str| -> Option<Vec<Value>> { Some(v[k].as_array()?.iter().take(MAX_ITEMS).filter_map(|x| item(k, x)).collect()) };
    let mut o = json!({ "now": now, "shop": list("shop")?, "sell": list("sell")? });
    if let Some(pc) = int(&v["pc"], 0, i64::MAX) { o["pc"] = json!(pc); } // this PC's clock at the fetch: the addon's skew = now - pc
    let s = o.to_string();
    (s.len() <= MAX_BYTES).then_some(s)
}

/// A `lists` string already in Sync.lua: kept only when it is exactly what `clean` writes.
pub fn ok(s: &str) -> bool {
    serde_json::from_str::<Value>(s).ok().and_then(|v| clean(&v)).as_deref() == Some(s)
}

pub fn fetch(api: &Api) -> Result<String> {
    let mut v = api.my_lists()?;
    let pc = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    if v.is_object() { v["pc"] = json!(pc); }
    clean(&v).ok_or_else(|| anyhow!("lists: unexpected answer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_keeps_checked_items_and_whitelisted_fields() {
        let v = json!({ "now": 1_800_000_000, "shop": [
            { "id": 2589, "qty": 20, "maxEach": 150, "note": "bandages", "source": "site", "updated": 1_800_000_000, "evil": "x" },
            { "id": 3, "del": true, "updated": 1_799_000_000, "qty": "junk" },
            { "id": 4, "qty": 0, "updated": 1_800_000_000 },
            { "id": 5, "qty": 1, "updated": 1_800_000_000, "note": "a\"]] os.exit() --" },
            { "id": 6, "qty": 1, "updated": 1_800_000_000, "note": "|cffff0000red" },
            { "id": 7, "qty": 1, "updated": 1_800_000_000, "source": "officer" }
        ], "sell": [{ "id": 4306, "qty": 7, "char": "Mem-Ber", "updated": 1_800_000_000 }, { "id": 1, "qty": 1, "char": "a\nb", "updated": 1_800_000_000 }] });
        let s = clean(&v).unwrap();
        let got: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(got["shop"], json!([
            { "id": 2589, "qty": 20, "maxEach": 150, "note": "bandages", "source": "site", "updated": 1_800_000_000 },
            { "id": 3, "del": true, "updated": 1_799_000_000 },
            { "id": 5, "qty": 1, "updated": 1_800_000_000, "note": "a\"]] os.exit() --" },
            { "id": 7, "qty": 1, "updated": 1_800_000_000 }
        ]));
        assert_eq!(got["sell"], json!([{ "id": 4306, "qty": 7, "char": "Mem-Ber", "updated": 1_800_000_000 }]));
        assert!(ok(&s));
        assert!(clean(&json!({ "now": 5, "pc": 3, "shop": [], "sell": [] })).is_some_and(|s| s.contains("\"pc\":3") && ok(&s)));
        assert!(!ok("{\"now\":1,\"shop\":[],\"sell\":[],\"x\":1}"));
        assert!(clean(&json!({ "shop": [] })).is_none());
        assert!(clean(&json!({ "now": 1, "shop": [], "sell": [{ "id": 1, "qty": 1, "updated": 1_800_000_000, "char": "x".repeat(70) }] })).is_some_and(|s| s.contains("\"sell\":[]")));
    }

    #[test]
    fn written_into_sync_lua_and_kept_across_rewrites() {
        let t = tempfile::tempdir().unwrap();
        let g = t.path().join("TorporSim_Guild");
        std::fs::create_dir(&g).unwrap();
        let s = clean(&json!({ "now": 1_800_000_000, "shop": [{ "id": 1, "qty": 2, "note": "quote \" and \\ end", "updated": 1_800_000_000 }], "sell": [] })).unwrap();
        crate::inbox::write_sync_lists(t.path(), &[], None, Some(&s), None).unwrap();
        crate::inbox::write_sync(t.path(), &["k1.b1".into()]).unwrap(); // a rewrite without lists keeps them
        let text = std::fs::read_to_string(g.join("Sync.lua")).unwrap();
        let v = crate::lua::parse_file(&text).unwrap();
        assert_eq!(v[0].1.get("lists").and_then(|x| x.str()), Some(s.as_str()), "{text}");
        // a hand-edited lists string that is not ours is dropped
        std::fs::write(g.join("Sync.lua"), "TorporSimSync = { syncer = true, lists = \"{\\\"now\\\":1,\\\"shop\\\":[],\\\"sell\\\":[],\\\"x\\\":1}\" }").unwrap();
        crate::inbox::write_sync(t.path(), &[]).unwrap();
        let v = crate::lua::parse_file(&std::fs::read_to_string(g.join("Sync.lua")).unwrap()).unwrap();
        assert!(v[0].1.get("lists").is_none());
    }
}
