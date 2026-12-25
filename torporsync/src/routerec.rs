//! SYNC-01: the dungeon route recorder's upload. The addon (RouteRec.lua, consent "routes", off by default) stages its finished runs
//! in `TorporSimDB.routerec.upload = { v = 1, runs = { { n, i, s, e, f, l, b, c, r } } }` at logout, only with that consent and a guild,
//! and removes it otherwise. A file whose consent `TorporSimDB.comms.consent.routes == true` and whose upload has runs is sent to
//! `POST /api/sync/routes` as `{ src, consent: true, v: 1, runs }` when it changed (`state.json route_sent`: per file the hash of what
//! went up; src = farms::src_of, the account folder). Consent off or never given: `DELETE /api/sync/routes?src=` once per withdrawal
//! (`route_sent["forgot|<src>"]`). Every field is re-checked here (bounds, no control characters); a click on something named like a
//! player (a "-" realm tail, "Corpse of ...") is dropped, as the addon does. No player names, no GUIDs: npc ids and object names only.
use crate::{api::Api, config::Dirs, farms, lua, up};
use serde_json::{Map, Value, json};
use std::path::Path;

pub const MAX_RUNS: usize = 30; // RouteRec.lua MAX_RUNS
const MAX_FLOORS: usize = 40;
const MAX_LINKS: usize = 40;
const MAX_BOSSES: usize = 30;
const MAX_CLICKS: usize = 100;
const MAX_RARES: usize = 40;
pub const MAX_BYTES: usize = 480 * 1024; // under the server's 512 KiB body cap
const XY: (i64, i64) = (0, 10_000); // map position * 10000
const DAY: i64 = 86_400;

fn int(v: Option<&lua::Lv>, lo: i64, hi: i64) -> Option<i64> {
    v?.num().filter(|n| n.fract() == 0.0 && *n >= lo as f64 && *n <= hi as f64).map(|n| n as i64)
}
fn text(v: Option<&lua::Lv>, min: usize) -> Option<String> {
    let s = v?.str()?.trim();
    let n = s.chars().count();
    ((min..=60).contains(&n) && !s.chars().any(|c| c.is_control() || matches!(c, '|' | '<' | '>'))).then(|| s.to_string())
}
/// the values of a Lua array, in order, at most `cap`
fn list(v: Option<&lua::Lv>, cap: usize) -> Vec<&lua::Lv> {
    let Some(lua::Lv::Table(t)) = v else { return vec![] };
    let mut l: Vec<(i64, &lua::Lv)> = t.iter().filter_map(|(k, v)| int(Some(k), 1, 100_000).map(|i| (i, v))).collect();
    l.sort_by_key(|x| x.0);
    l.into_iter().map(|x| x.1).take(cap).collect()
}
/// optional fields: present and valid -> set, absent -> left out, present and invalid -> the entry is refused (None)
fn put(o: &mut Map<String, Value>, k: &str, v: Option<&lua::Lv>, lo: i64, hi: i64) -> Option<()> {
    match v {
        None | Some(lua::Lv::Nil) => Some(()),
        Some(_) => { o.insert(k.into(), json!(int(v, lo, hi)?)); Some(()) }
    }
}
/// a clicked name that could be a player (a "-Realm" tail, a corpse) never leaves the machine. Not for bosses: "Ghamoo-ra", "Crowd Pummeler 9-60"
fn playerish(n: &str) -> bool {
    n.contains('-') || n.starts_with("Corpse of")
}

fn run(r: &lua::Lv) -> Option<Value> {
    let n = text(r.get("n"), 2)?;
    let s = int(r.get("s"), 1, 1 << 40)?;
    let e = int(r.get("e"), s + 1, s + DAY)?;
    let mut o = Map::new();
    o.insert("n".into(), json!(n));
    put(&mut o, "i", r.get("i"), 1, 100_000)?;
    o.insert("s".into(), json!(s));
    o.insert("e".into(), json!(e));
    let span = e - s;
    let mut f = vec![];
    for x in list(r.get("f"), MAX_FLOORS) {
        let (Some(m), Some(t)) = (int(x.get("m"), 1, 100_000), int(x.get("t"), 0, span)) else { continue };
        f.push(json!({ "m": m, "z": text(x.get("z"), 0).unwrap_or_default(), "t": t }));
    }
    let mut l = vec![];
    for x in list(r.get("l"), MAX_LINKS) {
        let (Some(a), Some(b), Some(t)) = (int(x.get("a"), 1, 100_000), int(x.get("b"), 1, 100_000), int(x.get("t"), 0, span)) else { continue };
        let mut p = Map::from_iter([("a".into(), json!(a)), ("b".into(), json!(b)), ("t".into(), json!(t))]);
        if put(&mut p, "x", x.get("x"), XY.0, XY.1).and(put(&mut p, "y", x.get("y"), XY.0, XY.1)).is_some() { l.push(Value::Object(p)) }
    }
    let mut b = vec![];
    for x in list(r.get("b"), MAX_BOSSES) {
        let (Some(bn), Some(k), Some(t)) = (text(x.get("n"), 2).filter(|n| crate::up::short_name(n) == n), int(x.get("k"), 1, MAX_BOSSES as i64), int(x.get("t"), 0, span)) else { continue };
        let mut p = Map::from_iter([("n".into(), json!(bn)), ("k".into(), json!(k)), ("t".into(), json!(t))]);
        if put(&mut p, "m", x.get("m"), 1, 100_000).and(put(&mut p, "x", x.get("x"), XY.0, XY.1)).and(put(&mut p, "y", x.get("y"), XY.0, XY.1)).is_some() { b.push(Value::Object(p)) }
    }
    let mut c = vec![];
    for x in list(r.get("c"), MAX_CLICKS) {
        let Some(cn) = text(x.get("n"), 2).filter(|n| !playerish(n)) else { continue };
        let mut p = Map::from_iter([("n".into(), json!(cn))]);
        if put(&mut p, "m", x.get("m"), 1, 100_000).and(put(&mut p, "x", x.get("x"), XY.0, XY.1)).and(put(&mut p, "y", x.get("y"), XY.0, XY.1)).is_some() { c.push(Value::Object(p)) }
    }
    let mut rr = vec![];
    for x in list(r.get("r"), MAX_RARES) {
        let (Some(id), Some(v)) = (int(x.get("id"), 1, 10_000_000), x.get("v").and_then(|v| v.str()).filter(|v| *v == "seen" || *v == "unseen")) else { continue };
        rr.push(json!({ "id": id, "v": v }));
    }
    o.insert("f".into(), json!(f));
    o.insert("l".into(), json!(l));
    o.insert("b".into(), json!(b));
    o.insert("c".into(), json!(c));
    o.insert("r".into(), json!(rr));
    Some(Value::Object(o))
}

/// One TorporSim.lua -> (consent "routes" given, the staged runs as the server takes them, newest last, the whole under MAX_BYTES);
/// None when the file does not parse or has no TorporSimDB (WoW half-way through writing it: never read as consent withdrawn).
/// Without consent the staged runs are ignored, whatever the file holds.
pub fn read(text: &str) -> Option<(bool, Vec<Value>)> {
    let (mut out, mut yes, mut db) = (vec![], false, false);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        if v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("routes")) != Some(&lua::Lv::Bool(true)) { continue }
        yes = true;
        let Some(u) = v.get("routerec").and_then(|r| r.get("upload")) else { continue };
        if int(u.get("v"), 1, 1).is_none() { continue }
        out.extend(list(u.get("runs"), MAX_RUNS).into_iter().filter_map(run));
    }
    out.sort_by_key(|r| r["s"].as_i64());
    while !out.is_empty() && json!(out).to_string().len() > MAX_BYTES { out.remove(0); } // the oldest go first
    db.then_some((yes, out))
}

/// Send each consenting file's staged runs when they changed; forget on the server when consent was withdrawn (an explicit No),
/// once per withdrawal. Errors are logged and tried again on the next pass.
pub fn post_routes(api: &Api, dirs: &Dirs, wow: &Path) {
    for p in up::saved_variable_files(wow) {
        let Ok(text) = up::read_sv(&p) else { continue };
        let Some((yes, runs)) = read(&text) else { continue };
        let (file, src) = (p.display().to_string(), farms::src_of(&p));
        let mark = format!("forgot|{src}");
        if !yes {
            if dirs.load_state().route_sent.contains_key(&mark) || up::consent(&text, "routes") != Some(false) { continue }
            let done = |m: &str| { dirs.log(m); let _ = dirs.update_state(|st| { st.route_sent.remove(&file); st.route_sent.insert(mark.clone(), 1); }); };
            match api.routes_forget(&src) {
                Ok(_) => done("routes: sharing is off, the guild server forgot them"),
                Err(e) if e.to_string().contains("HTTP 403") => done(&format!("routes forget: {e} (not asked again)")),
                Err(e) => dirs.log(&format!("routes forget: {e}")),
            }
            continue;
        }
        if crate::config::vetoed(&dirs.load(), "routes") { continue } // UI "Pause on this computer": a No above still counts
        if dirs.load_state().route_sent.contains_key(&mark) { let _ = dirs.update_state(|st| st.route_sent.remove(&mark)); }
        if runs.is_empty() { continue } // consent on, nothing finished (or no guild): nothing to send, nothing to forget
        let body = json!({ "src": src, "consent": true, "v": 1, "runs": runs });
        let h = up::hash(&body.to_string());
        if dirs.load_state().route_sent.get(&file) == Some(&h) { continue }
        match api.routes(&body) {
            Ok(_) => {
                let _ = dirs.update_state(|st| { st.route_sent.insert(file.clone(), h); });
                dirs.log(&format!("routes: {} dungeon runs shared with the guild", runs.len()));
            }
            Err(e) => dirs.log(&format!("routes upload: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const SV: &str = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["routes"] = true } }, ["routerec"] = { ["runs"] = {}, ["upload"] = { ["v"] = 1, ["runs"] = {
        { ["n"] = "The Deadmines", ["i"] = 36, ["s"] = 1000, ["e"] = 2800,
          ["f"] = { { ["m"] = 291, ["z"] = "Mast Room", ["t"] = 0 }, { ["m"] = 292, ["z"] = "", ["t"] = 600 }, { ["m"] = 1, ["t"] = 99999 } },
          ["l"] = { { ["a"] = 291, ["b"] = 292, ["x"] = 5000, ["y"] = 4000, ["t"] = 600 }, { ["a"] = 291, ["b"] = 292, ["x"] = 99999, ["t"] = 601 } },
          ["b"] = { { ["n"] = "Rhahk'Zor", ["k"] = 1, ["t"] = 120, ["m"] = 291, ["x"] = 4100, ["y"] = 2200 }, { ["n"] = "Sneed", ["k"] = 2, ["t"] = 700 }, { ["n"] = "Bob Stone-PvP", ["k"] = 3, ["t"] = 800 } },
          ["c"] = { { ["n"] = "Defias Gunpowder", ["m"] = 291, ["x"] = 10, ["y"] = 20 }, { ["n"] = "Bob Stone-PvP", ["m"] = 291 }, { ["n"] = "Corpse of Ann" }, { ["n"] = "bad\1" } },
          ["r"] = { { ["id"] = 596, ["v"] = "seen" }, { ["id"] = 599, ["v"] = "maybe" } } },
        { ["n"] = "Wailing Caverns", ["s"] = 500, ["e"] = 400 } } } } }"#;

    #[test]
    fn parse_keeps_sane_fields_and_drops_player_like_clicks() {
        let (yes, runs) = read(SV).unwrap();
        assert!(yes);
        assert_eq!(runs.len(), 1, "a run that ends before it starts is refused");
        let r = &runs[0];
        assert_eq!(r["n"], "The Deadmines");
        assert_eq!(r["i"], 36);
        assert_eq!(r["f"], json!([{ "m": 291, "z": "Mast Room", "t": 0 }, { "m": 292, "z": "", "t": 600 }]), "a floor time past the run is dropped");
        assert_eq!(r["l"], json!([{ "a": 291, "b": 292, "t": 600, "x": 5000, "y": 4000 }]), "an off-map link is dropped");
        assert_eq!(r["b"][1], json!({ "n": "Sneed", "k": 2, "t": 700 }));
        assert_eq!(r["b"].as_array().unwrap().len(), 2, "a player-like boss name stays home");
        let hyphen = read(&SV.replace("Sneed", "Crowd Pummeler 9-60").replace("Rhahk'Zor", "Ghamoo-ra")).unwrap().1;
        assert_eq!((hyphen[0]["b"][0]["n"].clone(), hyphen[0]["b"][1]["n"].clone()), (json!("Ghamoo-ra"), json!("Crowd Pummeler 9-60")), "two bosses have a hyphen; no player is one");
        assert_eq!(r["c"], json!([{ "n": "Defias Gunpowder", "m": 291, "x": 10, "y": 20 }]), "player-like and broken names stay home");
        assert_eq!(r["r"], json!([{ "id": 596, "v": "seen" }]));
    }

    #[test]
    fn no_consent_no_runs_and_half_written_is_not_withdrawal() {
        assert_eq!(read(&SV.replace("[\"routes\"] = true", "[\"routes\"] = false")), Some((false, vec![])));
        assert_eq!(read(&SV.replace("[\"routes\"]", "[\"farms\"]")), Some((false, vec![])), "farm consent is not route consent");
        assert_eq!(read("garbage {{"), None);
        assert_eq!(read("Other = {}"), None, "no TorporSimDB: not a withdrawal");
        let (yes, runs) = read(&SV.replace("[\"upload\"]", "[\"later\"]")).unwrap();
        assert!(yes && runs.is_empty(), "consent on, nothing staged (no guild): nothing to send");
    }

    #[test]
    fn the_body_stays_under_the_cap_oldest_first_out() {
        let name = |i: usize| format!("{}{i:03}", "Chest ".repeat(9)); // 57 characters
        let many = |n: usize, f: &dyn Fn(usize) -> String| (0..n).map(f).collect::<Vec<_>>().join(", ");
        let one = |s: usize| format!(r#"{{ ["n"] = "Dungeon {s}", ["s"] = {s}, ["e"] = {}, ["f"] = {{ {} }}, ["l"] = {{ {} }}, ["b"] = {{ {} }}, ["c"] = {{ {} }} }}"#, s + 60,
            many(40, &|i| format!(r#"{{ ["m"] = {}, ["z"] = "{}", ["t"] = 1 }}"#, 10_000 + i, name(i))),
            many(40, &|i| format!(r#"{{ ["a"] = {}, ["b"] = {}, ["x"] = 9999, ["y"] = 9999, ["t"] = 1 }}"#, 10_000 + i, 20_000 + i)),
            many(30, &|i| format!(r#"{{ ["n"] = "{}", ["k"] = {}, ["t"] = 1, ["m"] = 10000, ["x"] = 9999, ["y"] = 9999 }}"#, name(i), i + 1)),
            many(100, &|i| format!(r#"{{ ["n"] = "{}", ["x"] = 9999, ["y"] = 9999, ["m"] = 10000 }}"#, name(i))));
        let runs: Vec<String> = (0..30).map(|i| one(1000 + i * 100)).collect();
        assert!(runs.join("").len() > MAX_BYTES, "fixture: the raw runs are over the cap");
        let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["routes"] = true }} }}, ["routerec"] = {{ ["upload"] = {{ ["v"] = 1, ["runs"] = {{ {} }} }} }} }}"#, runs.join(", "));
        let (_, out) = read(&sv).unwrap();
        assert!(json!(out).to_string().len() <= MAX_BYTES && out.len() < 30, "{} runs", out.len());
        assert_eq!(out.last().unwrap()["n"], "Dungeon 3900", "the newest run is kept");
    }
}
