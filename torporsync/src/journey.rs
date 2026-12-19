//! Journey up-sync: TorporSimDB.chars["Name-Realm"].journey.events -> POST /api/sync/journey, only events newer than the last uploaded `t`.
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::{collections::{HashMap, HashSet}, path::Path};

pub const MAX_EVENTS: usize = 500;
pub const MAX_BYTES: usize = 900 * 1024;
const KINDS: [&str; 8] = ["zone", "level", "death", "boss", "dungeon", "rep", "profession", "mount"];

/// Newest uploaded `t` per character (persisted in data/journey.json) + characters the server refused this session.
#[derive(Default)]
pub struct JourneyState {
    pub sent: HashMap<String, i64>,
    pub denied: HashSet<String>,
}

impl JourneyState {
    pub fn load(dirs: &Dirs) -> JourneyState {
        let sent = std::fs::read_to_string(dirs.data.join("journey.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        JourneyState { sent, denied: HashSet::new() }
    }
    fn save(&self, dirs: &Dirs) {
        let r = std::fs::create_dir_all(&dirs.data).map_err(anyhow::Error::from).and_then(|_| crate::fsx::write_atomic(&dirs.data.join("journey.json"), serde_json::to_string(&self.sent)?.as_bytes()));
        if let Err(e) = r {
            dirs.log(&format!("journey state not saved: {e}"));
        }
    }
}

fn int(v: Option<&lua::Lv>, lo: i64, hi: i64) -> Option<i64> {
    let n = v?.num()?;
    (n.fract() == 0.0 && n >= lo as f64 && n <= hi as f64).then_some(n as i64)
}

fn text(s: &str, max: usize) -> bool {
    s.chars().count() <= max && !s.chars().any(|c| c.is_control())
}

/// One validated event as (t, JSON), or None when anything is off.
fn event(e: &lua::Lv) -> Option<(i64, Value)> {
    let k = e.get("k")?.str().filter(|k| KINDS.contains(k))?;
    let t = int(e.get("t"), 1, i64::MAX >> 11)?;
    let lv = int(e.get("lv"), 1, 60)?;
    let z = e.get("z")?.str().filter(|s| text(s, 60))?;
    let src = e.get("src")?.str().filter(|s| matches!(*s, "fj" | "ts"))?;
    let mut j = json!({ "k": k, "t": t, "lv": lv, "z": z, "src": src });
    for (key, max) in [("sz", 60), ("tx", 120), ("i", 60), ("b", 60), ("kl", 60), ("fa", 60), ("st", 60)] {
        if let Some(v) = e.get(key) {
            j[key] = json!(v.str().filter(|s| text(s, max))?);
        }
    }
    match e.get("f") {
        None | Some(lua::Lv::Nil) => {}
        Some(lua::Lv::Bool(b)) => if *b { j["f"] = json!(1) },
        Some(lua::Lv::Num(n)) => if *n != 0.0 { j["f"] = json!(1) },
        _ => return None,
    }
    Some((t, j))
}

/// (char, t, event JSON) of every valid event in one file, oldest first per file.
pub fn events_in(text: &str) -> Vec<(String, i64, Value)> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default() {
        let Some(lua::Lv::Table(chars)) = v.get("chars") else { continue };
        for (k, c) in chars {
            let (lua::Lv::Str(name), Some(lua::Lv::Table(es))) = (k, c.get("journey").and_then(|t| t.get("events"))) else { continue };
            out.extend(es.iter().filter_map(|(_, e)| event(e)).map(|(t, j)| (name.clone(), t, j)));
        }
    }
    out.sort_by_key(|x| x.1);
    out
}

/// Upload new events of all SavedVariables files. Errors are logged, never returned.
pub fn post_journey(api: &Api, dirs: &Dirs, wow: &Path, st: &mut JourneyState) {
    if crate::config::vetoed(&dirs.load(), "journey") { return; } // UI "Pause on this computer"
    let mut by_char: Vec<(String, Vec<(i64, Value)>)> = vec![];
    for t in up::saved_variable_files(wow).iter().filter_map(|p| std::fs::read_to_string(p).ok()) {
        for (c, t, j) in events_in(&t) {
            if st.denied.contains(&c) || st.sent.get(&c).is_some_and(|&n| t <= n) { continue }
            match by_char.iter_mut().find(|x| x.0 == c) {
                Some(x) => x.1.push((t, j)),
                None => by_char.push((c, vec![(t, j)])),
            }
        }
    }
    let mut dirty = false;
    for (c, mut items) in by_char {
        items.sort_by_key(|x| x.0);
        let mut i = 0;
        while i < items.len() {
            let (mut n, mut bytes) = (0, 0);
            while i + n < items.len() && n < MAX_EVENTS && (n == 0 || bytes + items[i + n].1.to_string().len() < MAX_BYTES) {
                bytes += items[i + n].1.to_string().len() + 1;
                n += 1;
            }
            let batch = &items[i..i + n];
            let evs: Vec<&Value> = batch.iter().map(|b| &b.1).collect();
            match api.journey(&c, &evs) {
                Ok(_) => {
                    st.sent.insert(c.clone(), batch[n - 1].0);
                    dirty = true;
                }
                Err(e) => {
                    // 403: not this account's character; 404: a guild server without the journey route yet
                    let m = e.to_string();
                    if m.contains("HTTP 403") || m.contains("HTTP 404") {
                        st.denied.insert(c.clone());
                    }
                    dirs.log(&format!("journey upload for {c} failed: {e}"));
                    break;
                }
            }
            i += n;
        }
    }
    if dirty {
        st.save(dirs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sv(ev: &str) -> String {
        format!(r#"TorporSimDB = {{ ["chars"] = {{ ["A-B"] = {{ ["journey"] = {{ ["v"] = 1, ["events"] = {{ {ev} }} }} }} }} }}"#)
    }
    #[test]
    fn parses_and_validates() {
        let good = r#"{ ["k"] = "boss", ["t"] = 5, ["lv"] = 20, ["z"] = "Deadmines", ["b"] = "VanCleef", ["f"] = true, ["src"] = "ts" }"#;
        let c = events_in(&sv(&format!(r#"{good}, {{ ["k"] = "zone", ["t"] = 2, ["lv"] = 1, ["z"] = "Elwynn", ["src"] = "fj" }}"#)));
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].1, 2); // sorted
        assert_eq!(c[1].2, json!({"k":"boss","t":5,"lv":20,"z":"Deadmines","b":"VanCleef","f":1,"src":"ts"}));
        for bad in [
            r#"["k"] = "nope", ["t"] = 5, ["lv"] = 1, ["z"] = "Z", ["src"] = "fj""#,
            r#"["k"] = "zone", ["t"] = 5, ["lv"] = 61, ["z"] = "Z", ["src"] = "fj""#,
            r#"["k"] = "zone", ["t"] = 5.5, ["lv"] = 1, ["z"] = "Z", ["src"] = "fj""#,
            r#"["k"] = "zone", ["t"] = 5, ["lv"] = 1, ["z"] = "Z", ["src"] = "xx""#,
            r#"["k"] = "zone", ["t"] = 5, ["lv"] = 1, ["z"] = "Z\tx", ["src"] = "fj""#,
            r#"["k"] = "zone", ["t"] = 5, ["lv"] = 1, ["z"] = "Z", ["src"] = "fj", ["tx"] = "long""#,
        ] {
            let bad = if bad.contains("long") { bad.replace("long", &"x".repeat(121)) } else { bad.to_string() };
            assert!(events_in(&sv(&format!("{{ {bad} }}"))).is_empty(), "{bad}");
        }
        assert!(events_in(&sv(r#"{ ["k"] = "zone", ["t"] = 5, ["lv"] = 1, ["z"] = "Z", ["src"] = "fj", ["tx"] = "ok" }"#)).len() == 1);
    }
}
