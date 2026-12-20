//! Profession cooldown up-sync (4.26 CRF-02): TorporSimDB.profcd (written by the addon only with consent "profcd", this character's cooldowns)
//! -> POST /api/sync/profcd (aggro server/profcd.js), re-sent only when the content changed. Validated like the server.
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub const MAX_CHARS: usize = 60;
pub const MAX_CDS: usize = 12;
const MIN_TIME: i64 = 1_500_000_000;

/// Last uploaded payload (in memory: one re-upload after a restart is fine).
#[derive(Default)]
pub struct CdState {
    pub sent: Option<String>,
}

fn int(v: Option<&lua::Lv>) -> Option<i64> {
    let n = v?.num()?;
    (n.fract() == 0.0 && n.abs() < 1e12).then_some(n as i64)
}

fn text(v: Option<&lua::Lv>, max: usize) -> Option<&str> {
    v?.str().filter(|s| (1..=max).contains(&s.chars().count()) && !s.chars().any(|c| c.is_control() || c == '|'))
}

/// One character: (t, { name, t, cds }) when valid; bad cooldowns are dropped, a list over MAX_CDS is refused.
fn item(name: &str, e: &lua::Lv, now: i64) -> Option<(i64, Value)> {
    if name.is_empty() || name.chars().count() > 80 || name.chars().any(|c| c.is_control() || c == '|') { return None }
    let t = int(e.get("t")).filter(|t| (MIN_TIME..=now + 300).contains(t))?;
    let lua::Lv::Table(rows) = e.get("cds")? else { return None };
    if rows.len() > MAX_CDS { return None }
    let mut cds = Vec::new();
    for (_, c) in rows {
        let (Some(id), Some(n), Some(at)) = (int(c.get("id")), text(c.get("n"), 60), int(c.get("at"))) else { continue };
        if (1..=9_999_999).contains(&id) && (MIN_TIME..=now + 400 * 86400).contains(&at) { cds.push(json!({ "id": id, "n": n, "at": at })) }
    }
    cds.sort_by_key(|c| (c["at"].as_i64(), c["id"].as_i64()));
    Some((t, json!({ "name": name, "t": t, "cds": cds })))
}

/// Newest <= 60 valid characters (latest per name across files).
pub fn collect(texts: &[String], now: i64) -> Vec<Value> {
    let mut best: HashMap<String, (i64, Value)> = HashMap::new();
    for t in texts {
        for (name, v) in lua::parse_file(t).unwrap_or_default() {
            // consent is account-wide: a leftover entry of another character is not sent once any switch-off happened on this account
            if name != "TorporSimDB" || v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("profcd")) != Some(&lua::Lv::Bool(true)) { continue }
            if let Some(lua::Lv::Table(p)) = v.get("profcd") {
                for (k, e) in p {
                    let lua::Lv::Str(name) = k else { continue };
                    if let Some((t, j)) = item(name, e, now) && best.get(name).is_none_or(|b| b.0 < t) { best.insert(name.clone(), (t, j)); }
                }
            }
        }
    }
    let mut items: Vec<(i64, Value)> = best.into_values().collect();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str())));
    items.truncate(MAX_CHARS);
    items.into_iter().map(|x| x.1).collect()
}

/// Upload the cooldowns when they differ from the last upload. Errors are logged, never returned.
pub fn post_profcd(api: &Api, dirs: &Dirs, wow: &Path, st: &mut CdState) {
    if crate::config::vetoed(&dirs.load(), "profcd") { return; } // UI "Pause on this computer"
    let texts: Vec<String> = up::saved_variable_files(wow).iter().filter_map(|p| std::fs::read_to_string(p).ok()).collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let items = collect(&texts, now);
    if items.is_empty() { return }
    let sig = json!({ "items": items }).to_string();
    if st.sent.as_deref() == Some(&sig) { return }
    match api.profcd(&items) {
        Ok(_) => st.sent = Some(sig),
        Err(e) => dirs.log(&format!("profession cooldowns upload failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const NOW: i64 = 1_800_000_000;
    #[test]
    fn validates_like_the_server() {
        let lua = format!(r#"TorporSimDB = {{ comms = {{ consent = {{ profcd = true }} }}, profcd = {{
            ["Mem-Ber"] = {{ t = {t}, cds = {{ {{ id = 18560, n = "Mooncloth", at = {a2} }}, {{ id = 17187, n = "Transmute: Arcanite", at = {a1} }}, {{ id = 0, n = "Bad", at = {a1} }}, {{ id = 5, n = "|cffff0000x", at = {a1} }} }} }},
            ["Future"] = {{ t = {f}, cds = {{}} }}, ["Pipe|Name"] = {{ t = {t}, cds = {{}} }}, ["TooMany"] = {{ t = {t}, cds = {{ {} }} }} }} }}"#,
            (0..13).map(|i| format!(r#"{{ id = {}, n = "x", at = {} }}"#, i + 1, NOW + 5)).collect::<Vec<_>>().join(", "),
            t = NOW - 10, f = NOW + 9999, a1 = NOW + 100, a2 = NOW + 200);
        let v = collect(&[lua], NOW);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["name"], "Mem-Ber");
        assert_eq!(v[0]["cds"], json!([{ "id": 17187, "n": "Transmute: Arcanite", "at": NOW + 100 }, { "id": 18560, "n": "Mooncloth", "at": NOW + 200 }]));
    }
    #[test]
    fn a_file_without_consent_profcd_is_never_read() {
        let mk = |c: &str| format!(r#"TorporSimDB = {{ {c} profcd = {{ ["A-B"] = {{ t = {}, cds = {{ {{ id = 1, n = "x", at = {} }} }} }} }} }}"#, NOW - 5, NOW + 50);
        assert!(collect(&[mk("")], NOW).is_empty(), "never asked");
        assert!(collect(&[mk("comms = { consent = { profcd = false } },")], NOW).is_empty(), "withdrawn on another character: its leftover entry stays here");
        assert_eq!(collect(&[mk("comms = { consent = { profcd = true } },")], NOW).len(), 1);
    }
    #[test]
    fn newest_file_wins_per_character() {
        let one = |t: i64, id: i64| format!(r#"TorporSimDB = {{ comms = {{ consent = {{ profcd = true }} }}, profcd = {{ ["A-B"] = {{ t = {t}, cds = {{ {{ id = {id}, n = "x", at = {} }} }} }} }} }}"#, NOW + 50);
        let v = collect(&[one(NOW - 100, 1), one(NOW - 5, 2)], NOW);
        assert_eq!(v[0]["cds"][0]["id"], 2);
    }
}
