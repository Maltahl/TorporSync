//! Position up-sync: TorporSimDB.guildPos + TorporSimDB.mapBounds -> POST /api/sync/positions, re-sent only when their content changed.
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub const MAX_ITEMS: usize = 500;
pub const MAX_BOUNDS: usize = 200;
const DAY: i64 = 86400;

/// Last uploaded payload (in memory: one re-upload after a restart is fine).
#[derive(Default)]
pub struct PosState {
    pub sent: Option<String>,
}

fn int(v: Option<&lua::Lv>) -> Option<i64> {
    let n = v?.num()?;
    (n.fract() == 0.0 && n.abs() < 1e12).then_some(n as i64)
}

fn text(v: Option<&lua::Lv>, max: usize) -> Option<&str> {
    v?.str().filter(|s| s.chars().count() <= max && !s.chars().any(|c| c.is_control()))
}

/// (t, item) when valid like the server (`now` = unix seconds): t within 24 h, <= now+300.
fn item(name: &str, e: &lua::Lv, now: i64) -> Option<(i64, Value)> {
    if name.is_empty() || name.chars().count() > 80 { return None }
    let t = int(e.get("t")).filter(|t| *t >= now - DAY && *t <= now + 300)?;
    let src = text(e.get("src"), 6).filter(|s| matches!(*s, "addon" | "group" | "roster"))?;
    let mut j = json!({ "name": name, "t": t, "src": src, "zone": text(e.get("zone"), 40)? });
    if let Some(v) = e.get("mode") { j["mode"] = json!(text(Some(v), 1).filter(|s| matches!(*s, "m" | "w"))?) }
    if let Some(v) = e.get("class") { j["class"] = json!(text(Some(v), 20)?) }
    for k in ["m", "lv"] {
        if let Some(v) = e.get(k) { j[k] = json!(int(Some(v))?) }
    }
    for k in ["x", "y"] {
        if let Some(v) = e.get(k) { j[k] = json!(v.num().filter(|n| n.is_finite())?) }
    }
    Some((t, j))
}

/// Newest <= 500 valid items (latest per name across files) and <= 200 valid map bounds.
pub fn collect(texts: &[String], now: i64) -> (Vec<Value>, Value) {
    let mut best: HashMap<String, (i64, Value)> = HashMap::new();
    let mut bounds = serde_json::Map::new();
    for t in texts {
        for (_, v) in lua::parse_file(t).unwrap_or_default() {
            if let Some(lua::Lv::Table(p)) = v.get("guildPos") {
                for (k, e) in p {
                    let lua::Lv::Str(name) = k else { continue };
                    if let Some((t, j)) = item(name, e, now) && best.get(name).is_none_or(|b| b.0 < t) { best.insert(name.clone(), (t, j)); }
                }
            }
            if let Some(lua::Lv::Table(b)) = v.get("mapBounds") {
                for (k, e) in b {
                    let id = match k { lua::Lv::Num(n) if n.fract() == 0.0 && *n >= 0.0 && *n < 1e9 => *n as u64, _ => continue };
                    let lua::Lv::Table(a) = e else { continue };
                    let nums: Vec<f64> = if a.len() == 4 { a.iter().filter_map(|(_, x)| x.num()).filter(|n| n.is_finite()).collect() } else { vec![] };
                    let nums = if nums.len() == 4 { nums } else {
                        let g: Vec<f64> = ["xMin", "xMax", "yMin", "yMax"].iter().filter_map(|k| e.get(k)?.num()).filter(|n| n.is_finite()).collect();
                        if g.len() != 4 { continue }
                        g
                    };
                    bounds.insert(id.to_string(), json!(nums));
                }
            }
        }
    }
    let mut items: Vec<(i64, Value)> = best.into_values().collect();
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str())));
    items.truncate(MAX_ITEMS);
    let mut keys: Vec<String> = bounds.keys().cloned().collect();
    keys.sort_by_key(|k| k.parse::<u64>().unwrap_or(0));
    let bounds = keys.into_iter().take(MAX_BOUNDS).map(|k| { let v = bounds[&k].clone(); (k, v) }).collect();
    (items.into_iter().map(|x| x.1).collect(), Value::Object(bounds))
}

/// Upload guild positions + map bounds when they differ from the last upload. Errors are logged, never returned.
pub fn post_positions(api: &Api, dirs: &Dirs, wow: &Path, st: &mut PosState) {
    if crate::config::vetoed(&dirs.load(), "position") { return; } // UI "Pause on this computer"
    let texts: Vec<String> = up::saved_variable_files(wow).iter().filter_map(|p| std::fs::read_to_string(p).ok()).collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let (items, bounds) = collect(&texts, now);
    if items.is_empty() && bounds.as_object().is_none_or(|b| b.is_empty()) { return }
    // the age of an item moves with the clock; the hash is of the content, so only real changes re-send
    let sig = json!({ "items": items, "mapBounds": bounds }).to_string();
    if st.sent.as_deref() == Some(&sig) { return }
    match api.positions(&items, &bounds) {
        Ok(_) => st.sent = Some(sig),
        Err(e) => dirs.log(&format!("positions upload failed: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_like_the_server() {
        let lua = r#"TorporSimDB = { guildPos = { ["A-B"] = { t = 99900, src = "addon", zone = "Z", x = 0.5, y = 0.2, m = 3, mode = "m" }, ["Old"] = { t = 1, src = "addon", zone = "Z" }, ["Bad"] = { t = 99900, src = "x", zone = "Z" } }, mapBounds = { [5] = { xMin = 1, xMax = 2, yMin = 3, yMax = 4 }, [6] = { 1, 2 } } }"#;
        let (i, b) = collect(&[lua.into()], 100000);
        assert_eq!(i.len(), 1);
        assert_eq!(i[0]["name"], "A-B");
        assert_eq!(b, json!({ "5": [1.0, 2.0, 3.0, 4.0] }));
    }
}
