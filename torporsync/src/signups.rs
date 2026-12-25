//! Raid sign-ups made in game (RAID-02): TorporSimDB.signups = { { char, event, start, status = yes|maybe|no, role, comment, at } } -> POST /api/sync/signups.
//! Only entries newer than the last upload of that raid go up (state kept in the runs state file under "char#s#event#start"). The server maps them to
//! the raid's sign-up list (where the Raid-Helper sign-ups live). A sign-up carries only the character's own name; nothing else leaves the machine.
use crate::{api::Api, config::Dirs, lua, runs::{RunsState, int, items, s}, up};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub const MAX_SIGNUPS: usize = 60;

fn signup(x: &lua::Lv) -> Option<(String, i64, Value)> {
    let status = s(x.get("status"), 5, false).filter(|v| ["yes", "maybe", "no"].contains(&v.as_str()))?;
    let role = s(x.get("role"), 6, false).filter(|v| ["tank", "healer", "melee", "ranged"].contains(&v.as_str()))?;
    let (event, start, at) = (s(x.get("event"), 80, false)?, int(x.get("start"), 1, i64::MAX >> 11)?, int(x.get("at"), 1, i64::MAX >> 11)?);
    let comment = s(x.get("comment"), 80, true).unwrap_or_default();
    let char = s(x.get("char"), 80, false)?;
    let key = format!("{char}#s#{event}#{start}");
    Some((char, at, json!({ "key": key, "event": event, "start": start, "status": status, "role": role, "comment": comment, "at": at })))
}

/// (char, signup JSON) of every valid entry in one file, oldest first.
pub fn signups_in(text: &str) -> Vec<(String, Value)> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default().iter() {
        for x in items(v.get("signups")) { if let Some((c, _, j)) = signup(x) { out.push((c, j)) } }
    }
    out.sort_by_key(|x| x.1["at"].as_i64().unwrap_or(0));
    out
}

pub fn post_signups(api: &Api, dirs: &Dirs, wow: &Path, st: &mut RunsState) {
    if crate::config::vetoed(&dirs.load(), "signups") { return; } // UI "Pause on this computer"
    let mut by_char: HashMap<String, Vec<Value>> = HashMap::new();
    for t in up::saved_variable_files(wow).iter().filter_map(|p| up::read_sv(p).ok()) {
        for (c, j) in signups_in(&t) {
            let key = j["key"].as_str().unwrap_or_default().to_string();
            if st.denied.contains(&c) || st.sent.get(&key).copied().unwrap_or(0) >= j["at"].as_i64().unwrap_or(0) { continue }
            by_char.entry(c).or_default().push(j);
        }
    }
    let (mut dirty, now) = (false, crate::ratings::now_secs());
    for (c, mut l) in by_char {
        l.truncate(MAX_SIGNUPS);
        let body: Vec<Value> = l.iter().map(|j| { let mut o = j.clone(); o.as_object_mut().map(|m| m.remove("key")); o }).collect();
        let refs: Vec<&Value> = body.iter().collect();
        match api.signups(&c, &refs) {
            // `unmatched`: a raid the site does not have under that title and time (moved, renamed, not there yet). The answer does not say which, so what has
            // not begun is asked again with the next change of the file (the site keeps one sign-up per character)
            Ok(v) => for j in &l {
                if v["unmatched"].as_i64().unwrap_or(0) > 0 && j["start"].as_i64().unwrap_or(0) > now { continue }
                st.sent.insert(j["key"].as_str().unwrap_or_default().to_string(), j["at"].as_i64().unwrap_or(0));
                dirty = true;
            },
            Err(e) => {
                if e.to_string().contains("HTTP 403") { st.denied.insert(c.clone()); }
                dirs.log(&format!("sign-up upload for {c} failed: {e}"));
            }
        }
    }
    if dirty { st.save(dirs); }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn file(entries: &str) -> String { format!(r#"TorporSimDB = {{ ["signups"] = {{ {entries} }} }}"#) }
    const GOOD: &str = r#"{ ["char"] = "Ann-Bo", ["event"] = "Onyxia 10", ["start"] = 1800000000, ["status"] = "yes", ["role"] = "tank", ["comment"] = "late 5", ["at"] = 1799990000 }"#;

    #[test]
    fn forwards_valid_signups_and_drops_bad_ones() {
        let l = signups_in(&file(GOOD));
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].0, "Ann-Bo");
        assert_eq!(l[0].1, json!({"key":"Ann-Bo#s#Onyxia 10#1800000000","event":"Onyxia 10","start":1800000000,"status":"yes","role":"tank","comment":"late 5","at":1799990000}));
        for (from, to) in [("\"yes\"", "\"sure\""), ("\"tank\"", "\"bard\""), ("\"Onyxia 10\"", "\"\""), ("1800000000", "-4"), ("\"late 5\"", "\"a\\nb\"")] {
            let bad = signups_in(&file(&GOOD.replace(from, to)));
            assert!(bad.iter().all(|x| x.1["comment"] != "a\nb") && (bad.is_empty() || from == "\"late 5\""), "{to}");
        }
    }

    #[test]
    fn newest_first_ordering_is_oldest_first_for_upload() {
        let two = format!("{GOOD}, {}", GOOD.replace("1799990000", "1799980000").replace("Onyxia 10", "Other"));
        let l = signups_in(&file(&two));
        assert_eq!(l[0].1["event"], json!("Other"), "oldest first");
    }
}
