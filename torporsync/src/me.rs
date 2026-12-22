//! The member's own playstyle and mount goal ticks (site: server/playstyle.js + server/mount-goal.js) down to the addon:
//! GET /api/me (the strongest character first) + /api/mount-goal/<realm>/<name>/<surname> + /api/playstyle ->
//! `TorporSim_Guild/Sync.lua` `TorporSimSync.me = "<json>"` (inbox.rs keeps it across rewrites, like the lists).
//! Pure rules tested in the tests below; the fetch merges the three answers into one object.
use serde_json::{json, Value};

use super::api::Api;

const MAX_BYTES: usize = 8 * 1024;

/// The server's answer -> the compact JSON the addon reads: { at, style, reason, owned, level?, money? }.
/// None when the style is missing or absurd, or the string is too big.
pub fn clean(v: &Value) -> Option<String> {
    let style = v["style"].as_str().filter(|s| !s.is_empty() && s.len() <= 40)?;
    let reason: String = v["reason"].as_str().unwrap_or("").chars().take(200).collect();
    let g = &v["goals"];
    let owned: Vec<String> = match g.as_object() {
        Some(o) => ["mount", "epic"].iter().copied().filter(|k| o.get(*k).and_then(|x| x.get("have")) == Some(&Value::Bool(true))).map(String::from).collect(),
        // our own output (which has no `goals`, only `owned`): keep it as it is, so ok() round-trips
        None => v["owned"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).filter(|s| matches!(*s, "mount" | "epic")).map(String::from).collect()).unwrap_or_default(),
    };
    let mut o = json!({ "at": v["at"].as_i64().unwrap_or(0), "style": style, "reason": reason, "owned": owned });
    if let Some(l) = v["level"].as_i64().filter(|l| (1..=80).contains(l)) {
        o["level"] = json!(l);
    }
    if let Some(m) = v["money"].as_i64().filter(|m| *m >= 0) {
        o["money"] = json!(m);
    }
    let s = o.to_string();
    (s.len() <= MAX_BYTES).then_some(s)
}

/// A `me` string already in Sync.lua: kept only when it is exactly what `clean` writes.
pub fn ok(s: &str) -> bool {
    serde_json::from_str::<Value>(s).ok().and_then(|v| clean(&v)).as_deref() == Some(s)
}

/// GET /api/me (the strongest character first) + that character's mount goal ticks + the account's playstyle,
/// merged into one answer with this PC's clock, then `clean`.
pub fn fetch(api: &Api) -> anyhow::Result<String> {
    let me = api.me()?;
    let c = me["characters"].as_array().and_then(|a| a.first()).ok_or_else(|| anyhow::anyhow!("me: no characters on the account"))?;
    let realm = c["realm"].as_str().ok_or_else(|| anyhow::anyhow!("me: character without a realm"))?;
    let name = c["name"].as_str().ok_or_else(|| anyhow::anyhow!("me: character without a name"))?;
    // the surname when there is one: a first name alone names nobody once two members share it
    let mut v = api.mount_goal(realm, &c["surname"].as_str().filter(|s| !s.is_empty()).map_or(name.into(), |s| format!("{name}/{s}")))?;
    let ps = api.playstyle()?;
    v["style"] = ps["style"].clone();
    v["reason"] = ps["reason"].clone();
    v["at"] = json!(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64));
    clean(&v).ok_or_else(|| anyhow::anyhow!("me: unexpected answer"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = r#"{
        "style": "hardcore", "reason": "28d: +12 levels, 41 sessions", "override": null, "signals": [],
        "level": 60, "money": 123456, "moneyAt": "2026-12-13T09:00:00.000Z",
        "goals": { "mount": { "have": true, "by": "synced", "from": "x" }, "epic": { "have": false, "by": null } }
    }"#;

    #[test]
    fn clean_keeps_the_style_reason_and_owned_goals() {
        let s = clean(&serde_json::from_str::<Value>(ANSWER).unwrap()).unwrap();
        let v: Value = serde_json::from_str(&s).unwrap();
        assert_eq!(v["style"], "hardcore");
        assert_eq!(v["reason"], "28d: +12 levels, 41 sessions");
        assert_eq!(v["owned"], json!(["mount"]), "only the owned goal ticks travel");
        assert_eq!(v["level"], 60);
        assert_eq!(v["money"], 123456);
        assert_eq!(v["at"], 0, "no clock in the answer means zero, never a panic");
        assert!(serde_json::from_str::<Value>(&s).unwrap()["signals"].is_null(), "the raw signals never travel");
    }

    #[test]
    fn clean_drops_a_missing_or_absurd_style_and_caps_the_reason() {
        let mut v: Value = serde_json::from_str(ANSWER).unwrap();
        v["style"] = json!(null);
        assert!(clean(&v).is_none(), "no style, nothing travels");
        v["style"] = json!("");
        assert!(clean(&v).is_none(), "an empty style is not a style");
        v["style"] = json!("hardcore");
        v["reason"] = json!("x".repeat(500));
        let s = clean(&v).unwrap();
        assert!(serde_json::from_str::<Value>(&s).unwrap()["reason"].as_str().unwrap().len() <= 200, "the reason is capped");
    }

    #[test]
    fn clean_survives_a_missing_goals_object() {
        let v = json!({ "style": "casual", "reason": "" });
        let s = clean(&v).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&s).unwrap()["owned"], json!([]));
    }

    #[test]
    fn ok_only_accepts_what_clean_writes() {
        let s = clean(&serde_json::from_str::<Value>(ANSWER).unwrap()).unwrap();
        assert!(ok(&s), "our own string round-trips");
        assert!(!ok(&s.replace("\"style\"", "\"evil\":true,\"style\"")), "a hand-edited string is dropped");
        assert!(!ok("not json"), "garbage is dropped");
    }
}