//! Run awards up-sync: TorporSimDB.chars["First-Surname"].runs / .trophies -> POST /api/sync/runs, only entries newer than the last uploaded `when`.
//! Names: a slot or podium entry the addon flagged `guild = false` goes up as "Non-guild <Class>", never by name (RunCard.lua Entry).
//! A guild run (`guild = true`) also carries its podium (top 3 per dmg/heal/taken/int/disp) and per-boss podiums, only under the
//! "podium" consent (`TorporSimDB.comms.consent.podium == true`, Consent.lua).
//! Under the podium consent's text 2 (`comms.ver.podium >= 2`) a guild run also carries its boss fight replays (FightReplay.lua
//! `chars[c].replays.list`, the fights that started between the run's start - 120 s and its end + 120 s): <= 12, ~500 KB a run;
//! a track of someone outside the guild goes up as "Non-guild <Class>".
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub const MAX_RUNS: usize = 200;
pub const MAX_BYTES: usize = 900 * 1024;

/// Newest uploaded `when` per character (runs) and per "char#t" (trophies), persisted in data/runs.json, + characters the server refused (up::Denied).
#[derive(Default)]
pub struct RunsState {
    pub sent: HashMap<String, i64>,
    pub denied: up::Denied,
}

impl RunsState {
    pub fn load(dirs: &Dirs) -> RunsState {
        let mut sent: HashMap<String, i64> = std::fs::read_to_string(dirs.data.join("runs.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        // up to 0.6.4 a run or trophy whose instance is a number was left out, but one of a wing ("189:Armory") went up and moved the mark past it: runs and trophies once more (the site joins what it has)
        if sent.insert("v".into(), 65).is_none() { sent.retain(|k, _| k == "v" || k.contains("#a#") || k.contains("#s#") || k.ends_with("#r")) }
        RunsState { sent, denied: up::Denied::default() }
    }
    pub(crate) fn save(&self, dirs: &Dirs) {
        let r = std::fs::create_dir_all(&dirs.data).map_err(anyhow::Error::from).and_then(|_| crate::fsx::write_atomic(&dirs.data.join("runs.json"), serde_json::to_string(&self.sent)?.as_bytes()));
        if let Err(e) = r {
            dirs.log(&format!("runs state not saved: {e}"));
        }
    }
}

/// (t, JSON) items of one kind for one character.
type Batch = Vec<(i64, Value)>;

pub(crate) fn int(v: Option<&lua::Lv>, lo: i64, hi: i64) -> Option<i64> {
    let n = v?.num()?;
    (n.fract() == 0.0 && n >= lo as f64 && n <= hi as f64).then_some(n as i64)
}

/// A string of 1..=max chars (min 0 when `empty`) without control characters.
pub(crate) fn s(v: Option<&lua::Lv>, max: usize, empty: bool) -> Option<String> {
    let t = v?.str()?;
    (t.chars().count() <= max && (empty || !t.is_empty()) && !t.chars().any(|c| c.is_control())).then(|| t.to_string())
}

/// Optional field: absent is fine, present must be valid.
fn opt<T>(v: Option<&lua::Lv>, f: impl Fn(&lua::Lv) -> Option<T>) -> Option<Option<T>> {
    match v { None | Some(lua::Lv::Nil) => Some(None), Some(x) => f(x).map(Some) }
}

pub(crate) fn items(v: Option<&lua::Lv>) -> Vec<&lua::Lv> {
    match v { Some(lua::Lv::Table(t)) => t.iter().map(|x| &x.1).collect(), _ => vec![] }
}

/// The instance of a run, as text: the addon writes its number (36), a short name in old entries ("dm").
fn inst(v: Option<&lua::Lv>) -> Option<String> {
    int(v, 0, i64::from(u32::MAX)).map(|n| n.to_string()).or_else(|| s(v, 40, false))
}

/// A stat is text or a plain number (sent as text).
fn stat(v: &lua::Lv) -> Option<String> {
    match v { lua::Lv::Num(n) if n.is_finite() => Some(if n.fract() == 0.0 { format!("{}", *n as i64) } else { n.to_string() }).filter(|t| t.len() <= 60), x => s(Some(x), 60, true) }
}

/// "WARRIOR" -> "Non-guild Warrior"
fn non_guild(class: &str) -> String {
    let mut c = class.chars();
    let pretty = c.next().map(|f| f.to_uppercase().chain(c.flat_map(|x| x.to_lowercase())).collect::<String>()).unwrap_or_default();
    format!("Non-guild {pretty}")
}

/// The name to upload: the name only when the entry is not flagged `guild = false`.
fn shown_name(x: &lua::Lv, class: &str) -> Option<String> {
    let n = s(x.get("name"), 60, false)?;
    Some(if matches!(x.get("guild"), Some(lua::Lv::Bool(false))) { non_guild(class) } else { n })
}

/// A podium list: <= 3 of { name, class, v }, best first.
fn top3(v: &lua::Lv) -> Option<Value> {
    let l = items(Some(v));
    if l.is_empty() || l.len() > 3 { return None }
    l.into_iter().map(|e| { let class = s(e.get("class"), 20, false)?; Some(json!({ "name": shown_name(e, &class)?, "class": class, "v": int(e.get("v"), 0, 1_000_000_000_000)? })) }).collect::<Option<Vec<_>>>().map(Value::from)
}

fn slot(x: &lua::Lv) -> Option<Value> {
    let class = s(x.get("class"), 20, false)?;
    let mut j = json!({ "name": shown_name(x, &class)?, "class": class });
    if let Some(v) = opt(x.get("race"), |v| s(Some(v), 30, false))? { j["race"] = json!(v) }
    if let Some(v) = opt(x.get("sex"), |v| int(Some(v), 0, 3))? { j["sex"] = json!(v) }
    if let Some(v) = opt(x.get("stat"), stat)? { j["stat"] = json!(v) }
    if let Some(v) = opt(x.get("role"), |v| s(Some(v), 6, false).filter(|v| ["tank", "healer", "dps"].contains(&v.as_str())))? { j["role"] = json!(v) }
    if let Some(a) = opt(x.get("award"), |a| {
        let mut j = json!({ "id": s(a.get("id"), 30, false)?, "name": s(a.get("name"), 40, false)?, "desc": opt(a.get("desc"), |v| s(Some(v), 120, true))?.unwrap_or_default() });
        if let Some(v) = opt(a.get("tier"), |v| s(Some(v), 6, false).filter(|v| ["gold", "silver", "bronze"].contains(&v.as_str())))? { j["tier"] = json!(v) }
        Some(j)
    })? { j["award"] = a }
    Some(j)
}

pub const MAX_REPLAYS: usize = 12;
pub const REPLAY_BYTES: usize = 500_000;

/// A track (FightReplay.lua): "" | "-" | "dx,dy[,h]" | "!h" samples between ";".
fn track(v: Option<&lua::Lv>, max: usize) -> Option<String> {
    let t = v?.str()?;
    (t.len() <= max && t.bytes().all(|b| b.is_ascii_digit() || b"-,;!".contains(&b))).then(|| t.to_string())
}

/// One fight replay, or None when anything is off. Names: mine and guildmates' (g = 1) by name, anyone else "Non-guild <Class>".
fn replay(x: &lua::Lv) -> Option<Value> {
    let hz = x.get("hz")?.num().filter(|h| *h > 0.0 && *h <= 4.0)?;
    let units = items(x.get("u"));
    if units.is_empty() || units.len() > 40 { return None }
    let mut ng: HashMap<String, usize> = HashMap::new();
    let u = units.into_iter().map(|e| {
        let class = s(e.get("c"), 20, false)?;
        let name = s(e.get("n"), 60, false)?;
        let me = matches!(e.get("me"), Some(lua::Lv::Num(n)) if *n == 1.0);
        let guild = me || matches!(e.get("g"), Some(lua::Lv::Num(n)) if *n == 1.0);
        let name = if guild { name } else {
            let n = non_guild(&class);
            let k = ng.entry(n.clone()).or_insert(0);
            *k += 1;
            if *k > 1 { format!("{n} {k}") } else { n }
        };
        let mut j = json!({ "n": name, "c": class, "d": track(e.get("d"), 6000)? });
        if me { j["me"] = json!(true) }
        if e.get("s").and_then(|v| v.str()) == Some("c") { j["s"] = json!("c") }
        Some(j)
    }).collect::<Option<Vec<_>>>()?;
    let mut j = json!({ "t": int(x.get("t"), 1, i64::MAX >> 11)?, "d": int(x.get("d"), 0, 900)?, "hz": hz, "inst": int(x.get("inst"), 0, 1 << 30)?, "u": u,
        "bh": track(x.get("bh"), 6000).unwrap_or_default() });
    if let Some(v) = opt(x.get("boss"), |v| s(Some(v), 60, false))? { j["boss"] = json!(v) }
    if let Some(v) = opt(x.get("e"), |v| int(Some(v), 0, 1 << 30))? { j["e"] = json!(v) }
    if let Some(v) = opt(x.get("ok"), |v| int(Some(v), 0, 1))? { j["ok"] = json!(v) }
    if let Some(v) = opt(x.get("av"), |v| s(Some(v), 40, false))? { j["av"] = json!(v) }
    if let Some(v) = opt(x.get("ev"), |v| track(Some(v), 2000))? { j["ev"] = json!(v) }
    Some(j)
}

/// The replays of the fights inside [start - 120, end + 120], oldest first, <= MAX_REPLAYS and ~REPLAY_BYTES.
fn replays_in(list: &[&lua::Lv], start: i64, end: i64) -> Vec<Value> {
    let (mut out, mut bytes) = (vec![], 0);
    for r in list.iter().filter_map(|x| replay(x)) {
        let t = r["t"].as_i64().unwrap_or(0);
        if t < start - 120 || t > end + 120 { continue }
        let n = r.to_string().len();
        if out.len() >= MAX_REPLAYS || bytes + n > REPLAY_BYTES { break }
        bytes += n;
        out.push(r);
    }
    out
}

/// The cooldowns the group used in the run (F212): <= 60 of { spell, name, class, n }. Only an entry flagged `guild = true` keeps its name;
/// everything else (flag false or missing) goes up as "Non-guild <Class>". A bad entry drops the whole list, never the run.
fn cds(v: &lua::Lv) -> Option<Value> {
    let l = items(Some(v));
    if l.is_empty() || l.len() > 60 { return None }
    l.into_iter().map(|e| {
        let class = s(e.get("class"), 20, false)?;
        let name = if matches!(e.get("guild"), Some(lua::Lv::Bool(true))) { s(e.get("name"), 60, false)? } else { non_guild(&class) };
        Some(json!({ "spell": int(e.get("spell"), 1, 10_000_000)?, "name": name, "class": class, "n": int(e.get("n"), 1, 999)? }))
    }).collect::<Option<Vec<_>>>().map(Value::from)
}

/// (when, run JSON) or None when anything is off. `podium`: the player said yes to sharing guild-run podiums.
fn run(x: &lua::Lv, podium: bool, fights: Option<&[&lua::Lv]>) -> Option<(i64, Value)> {
    let when = int(x.get("when"), 1, i64::MAX >> 11)?;
    let src = s(x.get("src"), 10, false).filter(|v| v == "ts" || v == "podium")?;
    let flawless = match x.get("flawless")? { lua::Lv::Bool(b) => *b, _ => return None };
    let mut slots = items(x.get("slots")).into_iter().map(slot).collect::<Option<Vec<_>>>().filter(|l| (1..=40).contains(&l.len()))?;
    // two non-guild warriors are two slots on the server (it keys slots by name): "Non-guild Warrior", "Non-guild Warrior 2"
    let mut seen: HashMap<String, usize> = HashMap::new();
    for sl in slots.iter_mut() {
        let n = sl["name"].as_str().unwrap_or_default().to_string();
        if !n.starts_with("Non-guild ") { continue }
        let k = seen.entry(n.clone()).or_insert(0);
        *k += 1;
        if *k > 1 { sl["name"] = json!(format!("{n} {k}")) }
    }
    // award numbers ("1.2M damage") are shared player data: only under the "podium" consent, and the run says so (the server keeps none without it)
    if !podium { for sl in slots.iter_mut() { if let Some(o) = sl.as_object_mut() { o.remove("stat"); } } }
    let mut j = json!({ "id": s(x.get("id"), 80, false)?, "inst": inst(x.get("inst"))?, "title": s(x.get("title"), 60, false)?, "when": when,
        "dur": int(x.get("dur"), 0, 172800)?, "bosses": int(x.get("bosses"), 0, 60)?, "deaths": int(x.get("deaths"), 0, 999)?, "flawless": flawless, "src": src, "slots": slots });
    // timing layer (all optional): start, splits [{boss, t}], wipes, tier
    if let Some(v) = opt(x.get("start"), |v| int(Some(v), 1, i64::MAX >> 11))? { j["start"] = json!(v) }
    if let Some(v) = opt(x.get("wipes"), |v| int(Some(v), 0, 999))? { j["wipes"] = json!(v) }
    if let Some(v) = opt(x.get("tier"), |v| s(Some(v), 6, false).filter(|v| ["gold", "silver", "bronze"].contains(&v.as_str())))? { j["tier"] = json!(v) }
    if let Some(c) = x.get("cds").and_then(cds) { j["cds"] = c }
    // is it a full clear, and were deaths counted (`dk`, TorporSim 4.28.4 on; every older run says 0)? The site believes neither without being told
    if let Some(n) = int(x.get("total"), 1, 60) { j["total"] = json!(n) }
    for k in ["partial", "dk"] { if matches!(x.get(k), Some(lua::Lv::Bool(true))) { j[k] = json!(true) } }
    if podium { j["stats"] = json!(true) }
    if let Some(v) = opt(x.get("raid"), |v| if let lua::Lv::Bool(b) = v { Some(*b) } else { None })? { j["raid"] = json!(v) }
    if let Some(v) = opt(x.get("size"), |v| int(Some(v), 1, 40))? { j["size"] = json!(v) }
    if matches!(x.get("guild"), Some(lua::Lv::Bool(true))) {
        j["guild"] = json!(true);
        if podium {
            // a bad podium never blocks the run: it is just left out
            let pod: serde_json::Map<String, Value> = ["dmg", "heal", "taken", "int", "disp"].iter().filter_map(|k| Some((k.to_string(), top3(x.get("podium")?.get(k)?)?))).collect();
            if !pod.is_empty() { j["podium"] = Value::Object(pod) }
            let bp: Vec<Value> = items(x.get("bossPods")).into_iter().take(40).filter_map(|p| {
                let mut o = json!({ "boss": s(p.get("boss"), 40, false)? });
                for k in ["dmg", "heal"] { if let Some(l) = p.get(k).and_then(top3) { o[k] = l } }
                (o.get("dmg").is_some() || o.get("heal").is_some()).then_some(o)
            }).collect();
            if !bp.is_empty() { j["bossPods"] = json!(bp) }
        }
        if let Some(l) = fights {
            let start = j.get("start").and_then(|v| v.as_i64()).unwrap_or(when - j["dur"].as_i64().unwrap_or(0));
            // left: when the player walked out (TorporSim 4.28.4: `when` is the last boss that fell). The wipes after it are the run's too
            let r = replays_in(l, start, when.max(int(x.get("left"), 1, i64::MAX >> 11).unwrap_or(0)));
            if !r.is_empty() { j["replays"] = json!(r) }
        }
    }
    if let Some(l) = opt(x.get("splits"), |v| items(Some(v)).into_iter().map(|p| Some(json!({ "boss": s(p.get("boss"), 40, false)?, "t": int(p.get("t"), 0, 172800)? }))).collect::<Option<Vec<_>>>().filter(|l| l.len() <= 40))? { j["splits"] = json!(l) }
    Some((when, j))
}

fn trophy(x: &lua::Lv) -> Option<(i64, Value)> {
    let when = int(x.get("when"), 1, i64::MAX >> 11)?;
    let mut j = json!({ "id": s(x.get("id"), 80, false)?, "name": s(x.get("name"), 60, false)?, "when": when });
    if let Some(v) = opt(x.get("inst"), |v| inst(Some(v)))? { j["inst"] = json!(v) }
    if let Some(v) = opt(x.get("title"), |v| s(Some(v), 60, false))? { j["title"] = json!(v) }
    if let Some(v) = opt(x.get("stat"), stat)? { j["stat"] = json!(v) }
    Some((when, j))
}

type Found = (String, Vec<(i64, Value)>, Vec<(i64, Value)>);

/// (char, runs, trophies) of every valid entry in one file, oldest first.
pub fn runs_in(text: &str) -> Vec<Found> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default().iter() {
        let Some(lua::Lv::Table(chars)) = v.get("chars") else { continue };
        let podium = matches!(v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("podium")), Some(lua::Lv::Bool(true)));
        // fight replays only under the text that names them (Consent.lua VERSION.podium = 2)
        let replays = podium && v.get("comms").and_then(|c| c.get("ver")).and_then(|c| c.get("podium")).and_then(|x| x.num()).unwrap_or(1.0) >= 2.0;
        for (k, c) in chars {
            let lua::Lv::Str(name) = k else { continue };
            let fights = items(c.get("replays").and_then(|r| r.get("list")));
            let fl = replays.then_some(&fights[..]);
            let mut r: Vec<_> = items(c.get("runs")).into_iter().filter_map(|x| run(x, podium, fl)).collect();
            let mut t: Vec<_> = items(c.get("trophies")).into_iter().filter_map(trophy).collect();
            r.sort_by_key(|x| x.0);
            t.sort_by_key(|x| x.0);
            if !r.is_empty() || !t.is_empty() {
                out.push((name.clone(), r, t));
            }
        }
    }
    out
}

/// A raid boss try (Attempts.lua `raidTries`): boss, kill or wipe, the lowest boss health seen. The meter totals (damage, healing, interrupts,
/// dispels) go only under the "podium" consent; a name that is not a guild member's is already "Non-guild <Class>" in the addon.
fn raid_try(x: &lua::Lv, podium: bool) -> Option<(i64, Value)> {
    let start = int(x.get("start"), 1, i64::MAX >> 11)?;
    let kill = match x.get("kill") { Some(lua::Lv::Bool(b)) => *b, _ => return None };
    let mut j = json!({ "id": s(x.get("id"), 100, false)?, "inst": inst(x.get("inst"))?, "boss": s(x.get("boss"), 60, false)?, "start": start,
        "dur": int(x.get("dur"), 0, 4 * 3600)?, "kill": kill, "pct": int(x.get("pct"), 0, 100)? });
    if let Some(n) = opt(x.get("size"), |v| int(Some(v), 1, 40))? { j["size"] = json!(n) }
    if podium {
        let mut m = serde_json::Map::new();
        for cat in ["dmg", "heal", "int", "disp"] {
            let l: Vec<Value> = items(x.get("meters").and_then(|m| m.get(cat))).into_iter().take(40)
                .filter_map(|e| Some(json!({ "name": s(e.get("name"), 60, false)?, "v": int(e.get("v"), 0, 1_000_000_000_000)? }))).collect();
            if !l.is_empty() { m.insert(cat.to_string(), Value::Array(l)); }
        }
        if !m.is_empty() { j["meters"] = Value::Object(m); }
    }
    Some((start, j))
}

/// (char, raid tries) of every valid entry in one file, oldest first.
pub fn tries_in(text: &str) -> Vec<(String, Vec<(i64, Value)>)> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default().iter() {
        let Some(lua::Lv::Table(chars)) = v.get("chars") else { continue };
        let podium = matches!(v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("podium")), Some(lua::Lv::Bool(true)));
        for (k, c) in chars {
            let lua::Lv::Str(name) = k else { continue };
            let mut t: Vec<_> = items(c.get("raidTries")).into_iter().filter_map(|x| raid_try(x, podium)).collect();
            t.sort_by_key(|x| x.0);
            if !t.is_empty() { out.push((name.clone(), t)); }
        }
    }
    out
}

/// Upload the raid tries newer than the last uploaded `start` per character (state key "char#r"), <= 100 a request.
fn post_tries(api: &Api, dirs: &Dirs, wow: &Path, st: &mut RunsState) -> bool {
    let mut by_char: HashMap<String, Batch> = HashMap::new();
    for t in up::saved_variable_files(wow).iter().filter_map(|p| up::read_sv(p).ok()) {
        for (c, tries) in tries_in(&t) {
            if st.denied.contains(&c) { continue }
            let after = st.sent.get(&format!("{c}#r")).copied().unwrap_or(0);
            by_char.entry(c).or_default().extend(tries.into_iter().filter(|x| x.0 > after));
        }
    }
    let mut dirty = false;
    for (c, mut tries) in by_char {
        tries.sort_by_key(|x| x.0);
        tries.dedup_by(|a, b| a.1["id"] == b.1["id"]);
        for batch in tries.chunks(100) {
            let vs: Vec<&Value> = batch.iter().map(|b| &b.1).collect();
            match api.raid_tries(&c, &vs) {
                Ok(_) => { if let Some(l) = batch.last() { st.sent.insert(format!("{c}#r"), l.0); dirty = true; } }
                Err(e) => {
                    if e.to_string().contains("HTTP 403") { st.denied.insert(c.clone()); }
                    dirs.log(&format!("raid tries upload for {c} failed: {e}"));
                    break;
                }
            }
        }
    }
    dirty
}

/// Upload new runs and trophies of all SavedVariables files. Errors are logged, never returned.
pub fn post_runs(api: &Api, dirs: &Dirs, wow: &Path, st: &mut RunsState) {
    if crate::config::vetoed(&dirs.load(), "podium") { return; } // UI "Pause on this computer"
    let mut by_char: HashMap<String, (Batch, Batch)> = HashMap::new();
    for t in up::saved_variable_files(wow).iter().filter_map(|p| up::read_sv(p).ok()) {
        for (c, r, t) in runs_in(&t) {
            if st.denied.contains(&c) { continue }
            let (rs, ts) = (st.sent.get(&c).copied().unwrap_or(0), st.sent.get(&format!("{c}#t")).copied().unwrap_or(0));
            let e = by_char.entry(c).or_default();
            e.0.extend(r.into_iter().filter(|x| x.0 > rs));
            e.1.extend(t.into_iter().filter(|x| x.0 > ts));
        }
    }
    let mut dirty = false;
    for (c, (mut runs, mut trophies)) in by_char {
        runs.sort_by_key(|x| x.0);
        runs.dedup_by(|a, b| a.1["id"] == b.1["id"]);
        trophies.sort_by_key(|x| x.0);
        trophies.dedup_by(|a, b| a.0 == b.0 && a.1["id"] == b.1["id"]); // the same award won again is another trophy
        trophies.truncate(MAX_RUNS);
        let (mut i, mut first) = (0, true);
        while i < runs.len() || first {
            let (mut n, mut bytes) = (0, 0);
            while i + n < runs.len() && n < MAX_RUNS && (n == 0 || bytes + runs[i + n].1.to_string().len() < MAX_BYTES) {
                bytes += runs[i + n].1.to_string().len() + 1;
                n += 1;
            }
            let batch = &runs[i..i + n];
            let tr: Vec<&Value> = if first { trophies.iter().map(|x| &x.1).collect() } else { vec![] };
            let rs: Vec<&Value> = batch.iter().map(|b| &b.1).collect();
            if rs.is_empty() && tr.is_empty() { break }
            match api.runs(&c, &rs, &tr) {
                Ok(_) => {
                    if let Some(l) = batch.last() { st.sent.insert(c.clone(), l.0); }
                    if let Some(l) = trophies.last().filter(|_| first && !tr.is_empty()) { st.sent.insert(format!("{c}#t"), l.0); }
                    dirty = true;
                }
                Err(e) => {
                    if e.to_string().contains("HTTP 403") {
                        st.denied.insert(c.clone());
                    }
                    dirs.log(&format!("runs upload for {c} failed: {e}"));
                    break;
                }
            }
            first = false;
            i += n;
        }
    }
    if post_tries(api, dirs, wow, st) { dirty = true; }
    if dirty {
        st.save(dirs);
    }
    post_awards(api, dirs, wow, st);
}


/// Award history (LOOT-05): `chars[c].awards` entries the player confirmed ("Send awards to site", `up = true`), only under the "podium"
/// consent. Guildmates (and you) go up by name; anyone else only as "Non-guild <Class>" (never the name). One entry per run/item/winner.
pub const MAX_AWARDS: usize = 200;

fn award(x: &lua::Lv) -> Option<Value> {
    if !matches!(x.get("up"), Some(lua::Lv::Bool(true))) { return None }
    let to = s(x.get("to"), 60, false)?;
    let guild = matches!(x.get("guild"), Some(lua::Lv::Bool(true)));
    let cls = opt(x.get("cls"), |v| s(Some(v), 20, false))?;
    let who = if guild { to } else { non_guild(cls.as_deref().unwrap_or("player")) };
    let mut j = json!({ "run": s(x.get("run"), 80, false)?, "item": int(x.get("item"), 1, 10_000_000)?, "to": who, "at": int(x.get("at"), 1, i64::MAX >> 11)? });
    if let Some(v) = opt(x.get("how"), |v| s(Some(v), 12, false).filter(|v| ["roll", "de", "council", "masterloot", "softres", "session"].contains(&v.as_str())))? { j["how"] = json!(v) }
    if let Some(v) = opt(x.get("inst"), |v| inst(Some(v)))? { j["inst"] = json!(v) }
    Some(j)
}

/// (char, awards oldest first) of every confirmed award in one file; none without the podium consent.
pub fn awards_in(text: &str) -> Vec<(String, Vec<Value>)> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default().iter() {
        if !matches!(v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("podium")), Some(lua::Lv::Bool(true))) { continue }
        let Some(lua::Lv::Table(chars)) = v.get("chars") else { continue };
        for (k, c) in chars {
            let lua::Lv::Str(name) = k else { continue };
            let mut l: Vec<Value> = items(c.get("awards")).into_iter().filter_map(award).collect();
            l.sort_by_key(|a| a["at"].as_i64().unwrap_or(0));
            if !l.is_empty() { out.push((name.clone(), l)) }
        }
    }
    out
}

fn award_key(c: &str, a: &Value) -> String { format!("{c}#a#{}#{}#{}", a["run"].as_str().unwrap_or(""), a["item"], a["to"].as_str().unwrap_or("")) }

/// Upload the awards not sent yet (the server stores each run/item/winner once). Errors are logged, never returned.
pub fn post_awards(api: &Api, dirs: &Dirs, wow: &Path, st: &mut RunsState) {
    if crate::config::vetoed(&dirs.load(), "podium") { return; } // UI "Pause on this computer"
    let mut by_char: HashMap<String, Vec<Value>> = HashMap::new();
    for t in up::saved_variable_files(wow).iter().filter_map(|p| up::read_sv(p).ok()) {
        for (c, l) in awards_in(&t) {
            if st.denied.contains(&c) { continue }
            let e = by_char.entry(c.clone()).or_default();
            e.extend(l.into_iter().filter(|a| !st.sent.contains_key(&award_key(&c, a))));
        }
    }
    let mut dirty = false;
    for (c, mut l) in by_char {
        l.dedup_by(|a, b| a == b);
        l.truncate(MAX_AWARDS);
        if l.is_empty() { continue }
        let refs: Vec<&Value> = l.iter().collect();
        match api.awards(&c, &refs) {
            Ok(_) => { for a in &l { st.sent.insert(award_key(&c, a), 1); } dirty = true }
            Err(e) => {
                if e.to_string().contains("HTTP 403") { st.denied.insert(c.clone()); }
                dirs.log(&format!("award upload for {c} failed: {e}"));
            }
        }
    }
    if dirty { st.save(dirs); }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sv(run: &str) -> String {
        format!(r#"TorporSimDB = {{ ["chars"] = {{ ["A-B"] = {{ ["runs"] = {{ {run} }} }} }} }}"#)
    }
    const GOOD: &str = r#"{ ["id"] = "dm-5", ["inst"] = "dm", ["title"] = "Deadmines", ["when"] = 5, ["dur"] = 900, ["bosses"] = 6, ["deaths"] = 0, ["flawless"] = true, ["src"] = "ts",
        ["slots"] = { { ["name"] = "Ann Bo", ["class"] = "SHAMAN", ["me"] = true, ["award"] = { ["id"] = "mvp", ["name"] = "MVP", ["desc"] = "Best", ["tier"] = "gold" }, ["stat"] = 12 } } }"#;
    #[test]
    fn parses_and_validates() {
        let c = runs_in(&sv(GOOD));
        assert_eq!(c[0].1[0].1["slots"][0], json!({"name":"Ann Bo","class":"SHAMAN","award":{"id":"mvp","name":"MVP","desc":"Best","tier":"gold"}}), "no podium consent: no award numbers");
        assert!(c[0].1[0].1.get("stats").is_none());
        let yes = sv(GOOD).replacen("TorporSimDB = {", r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["podium"] = true } },"#, 1);
        let y = runs_in(&yes);
        assert_eq!((y[0].1[0].1["slots"][0]["stat"].clone(), y[0].1[0].1["stats"].clone()), (json!("12"), json!(true)));
        let timed = runs_in(&sv(&GOOD.replace("[\"src\"] = \"ts\",", "[\"src\"] = \"ts\", [\"start\"] = 3, [\"wipes\"] = 2, [\"tier\"] = \"gold\", [\"par\"] = 1000, [\"splits\"] = { { [\"boss\"] = \"VanCleef\", [\"t\"] = 800 } },")));
        assert_eq!((timed[0].1[0].1["start"].clone(), timed[0].1[0].1["wipes"].clone(), timed[0].1[0].1["tier"].clone(), timed[0].1[0].1["splits"].clone()), (json!(3), json!(2), json!("gold"), json!([{"boss":"VanCleef","t":800}])));
        for bad in ["[\"tier\"] = \"platinum\"", "[\"wipes\"] = -1", "[\"splits\"] = { { [\"boss\"] = \"x\", [\"t\"] = -5 } }"] {
            assert!(runs_in(&sv(&GOOD.replace("[\"src\"] = \"ts\",", &format!("[\"src\"] = \"ts\", {bad},")))).is_empty(), "{bad}");
        }
        for (from, to) in [("\"dur\"] = 900", "\"dur\"] = -1"), ("\"ts\"", "\"xx\""), ("\"Ann Bo\"", "\"A\\tb\""), ("\"flawless\"] = true", "\"flawless\"] = 1"), ("\"SHAMAN\"", "\"\""), ("\"gold\"", "\"platinum\"")] {
            assert!(runs_in(&sv(&GOOD.replace(from, to))).is_empty(), "{to}");
        }
    }


    #[test]
    fn a_run_as_the_addon_writes_it_goes_up() {
        // `inst` is the number of the instance (Tracker.lua, GetInstanceInfo), never a short name: every run and trophy was dropped here without a word
        let run = GOOD.replace("[\"inst\"] = \"dm\"", "[\"inst\"] = 36").replace(", [\"desc\"] = \"Best\"", "");
        let t = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["podium"] = true }} }}, ["chars"] = {{ ["Ann Stone-Stone"] = {{ ["runs"] = {{ {run} }},
            ["trophies"] = {{ {{ ["id"] = "mvp", ["name"] = "MVP", ["when"] = 5, ["inst"] = 36, ["title"] = "Deadmines", ["stat"] = 3.5, ["key"] = "mvp-5" }} }},
            ["awards"] = {{ {{ ["up"] = true, ["run"] = "36-5", ["inst"] = 36, ["item"] = 5191, ["to"] = "Ann Stone", ["guild"] = true, ["cls"] = "ROGUE", ["at"] = 6, ["how"] = "roll" }} }} }} }} }}"#);
        let (c, r, tr) = runs_in(&t).remove(0);
        assert_eq!((c.as_str(), r[0].1["inst"].clone(), r[0].1["slots"][0]["award"]["desc"].clone()), ("Ann Stone-Stone", json!("36"), json!("")));
        assert_eq!((tr[0].1["inst"].clone(), tr[0].1["stat"].clone()), (json!("36"), json!("3.5")));
        assert_eq!([&r[0].1["total"], &r[0].1["partial"], &r[0].1["dk"], &r[0].1["slots"][0]["role"]], [&json!(null), &json!(null), &json!(null), &json!(null)], "an older run does not say");
        let new = runs_in(&t.replace("[\"bosses\"] = 6", "[\"bosses\"] = 6, [\"total\"] = 7, [\"partial\"] = true, [\"dk\"] = true").replace("[\"me\"] = true", "[\"me\"] = true, [\"role\"] = \"healer\""));
        let n = &new[0].1[0].1;
        assert_eq!([&n["total"], &n["partial"], &n["dk"], &n["slots"][0]["role"]], [&json!(7), &json!(true), &json!(true), &json!("healer")], "one boss of a dungeon is no record for it");
        assert_eq!(awards_in(&t)[0].1[0]["inst"], json!("36"));
        assert!(runs_in(&sv(&GOOD.replace("[\"inst\"] = \"dm\"", "[\"inst\"] = 36.5"))).is_empty(), "not an instance");
    }

    #[test]
    fn raid_tries_go_up_with_meters_only_under_the_podium_consent() {
        let tries = r#"{ { ["id"] = "ony|Onyxia|9", ["inst"] = "Onyxia's Lair", ["boss"] = "Onyxia", ["start"] = 9, ["dur"] = 180, ["kill"] = false, ["pct"] = 12, ["size"] = 40,
            ["meters"] = { ["dmg"] = { { ["name"] = "Ann", ["v"] = 900 }, { ["name"] = "Non-guild Mage", ["v"] = 500 } }, ["heal"] = { { ["name"] = "Bo", ["v"] = 70 } } } } }"#;
        let sv = |podium: bool| format!(r#"TorporSimDB = {{ {} ["chars"] = {{ ["A-B"] = {{ ["raidTries"] = {tries} }} }} }}"#,
            if podium { r#"["comms"] = { ["consent"] = { ["podium"] = true } },"# } else { "" });
        let no = tries_in(&sv(false));
        assert_eq!(no[0].0, "A-B");
        assert_eq!(no[0].1[0].1, json!({"id":"ony|Onyxia|9","inst":"Onyxia's Lair","boss":"Onyxia","start":9,"dur":180,"kill":false,"pct":12,"size":40}), "no consent: no meters");
        let yes = tries_in(&sv(true));
        assert_eq!(yes[0].1[0].1["meters"]["dmg"][1], json!({"name":"Non-guild Mage","v":500}));
        assert_eq!(yes[0].1[0].1["meters"]["heal"][0]["v"], json!(70));
        assert!(yes[0].1[0].1["meters"].get("int").is_none(), "empty lists are left out");
    }

    #[test]
    fn invalid_raid_tries_are_skipped_not_fatal() {
        let one = |x: &str| format!(r#"TorporSimDB = {{ ["chars"] = {{ ["A-B"] = {{ ["raidTries"] = {{ {x} }} }} }} }}"#);
        let good = r#"{ ["id"] = "a", ["inst"] = "I", ["boss"] = "B", ["start"] = 5, ["dur"] = 1, ["kill"] = true, ["pct"] = 0 }"#;
        assert_eq!(tries_in(&one(good)).len(), 1);
        for (from, to) in [("[\"pct\"] = 0", "[\"pct\"] = 101"), ("[\"kill\"] = true", "[\"kill\"] = 1"), ("\"B\"", "\"x\\ty\""), ("[\"dur\"] = 1", "[\"dur\"] = -1")] {
            assert!(tries_in(&one(&good.replace(from, to))).is_empty(), "{to}");
        }
    }

    #[test]
    fn cooldown_uses_go_up_with_guild_names_only_and_never_block_the_run() {
        let cds = r#"["cds"] = { { ["spell"] = 871, ["name"] = "Ann Bo", ["class"] = "WARRIOR", ["guild"] = true, ["n"] = 2 }, { ["spell"] = 6346, ["name"] = "Glyn Vale", ["class"] = "PRIEST", ["guild"] = false, ["n"] = 1 },
            { ["spell"] = 1161, ["name"] = "Unflagged", ["class"] = "WARRIOR", ["n"] = 1 } },"#;
        let run = GOOD.replace("[\"src\"] = \"ts\",", &format!("[\"src\"] = \"ts\", {cds}"));
        let j = &runs_in(&sv(&run))[0].1[0].1;
        assert_eq!(j["cds"], json!([{"spell":871,"name":"Ann Bo","class":"WARRIOR","n":2},{"spell":6346,"name":"Non-guild Priest","class":"PRIEST","n":1},{"spell":1161,"name":"Non-guild Warrior","class":"WARRIOR","n":1}]), "unflagged counts as non-guild");
        let text = j.to_string();
        assert!(!text.contains("Glyn") && !text.contains("Unflagged"), "{text}");
        let bad = GOOD.replace("[\"src\"] = \"ts\",", "[\"src\"] = \"ts\", [\"cds\"] = { { [\"spell\"] = -3, [\"name\"] = \"A\", [\"class\"] = \"MAGE\", [\"n\"] = 1 } },");
        let b = runs_in(&sv(&bad));
        assert_eq!(b.len(), 1, "a bad cds list never blocks the run");
        assert!(b[0].1[0].1.get("cds").is_none());
        assert!(runs_in(&sv(GOOD))[0].1[0].1.get("cds").is_none());
    }

    #[test]
    fn guild_run_podium_needs_consent_and_never_names_outsiders() {
        let pod = r#"["guild"] = true, ["raid"] = true, ["size"] = 20, ["podium"] = { ["dmg"] = { { ["name"] = "Ann Bo", ["class"] = "MAGE", ["v"] = 900, ["guild"] = true }, { ["name"] = "Pug", ["class"] = "WARRIOR", ["v"] = 800, ["guild"] = false } } },
            ["bossPods"] = { { ["boss"] = "Rag", ["heal"] = { { ["name"] = "Pug2", ["class"] = "PRIEST", ["v"] = 5, ["guild"] = false } } } },"#;
        let slots = r#"["slots"] = { { ["name"] = "Ann Bo", ["class"] = "MAGE", ["guild"] = true }, { ["name"] = "Pug", ["class"] = "WARRIOR", ["guild"] = false }, { ["name"] = "Pug3", ["class"] = "WARRIOR", ["guild"] = false }, { ["name"] = "Old", ["class"] = "MAGE" } }"#;
        let run = GOOD.replace("[\"src\"] = \"ts\",", &format!("[\"src\"] = \"ts\", {pod}")).replace(&GOOD[GOOD.find("[\"slots\"]").unwrap()..GOOD.len() - 2], slots);
        let yes = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["podium"] = true }} }}, ["chars"] = {{ ["A-B"] = {{ ["runs"] = {{ {run} }} }} }} }}"#);
        let j = &runs_in(&yes)[0].1[0].1;
        assert_eq!((j["guild"].clone(), j["raid"].clone(), j["size"].clone()), (json!(true), json!(true), json!(20)));
        assert_eq!(j["podium"]["dmg"], json!([{"name":"Ann Bo","class":"MAGE","v":900},{"name":"Non-guild Warrior","class":"WARRIOR","v":800}]));
        assert_eq!(j["bossPods"], json!([{"boss":"Rag","heal":[{"name":"Non-guild Priest","class":"PRIEST","v":5}]}]));
        let names: Vec<&str> = j["slots"].as_array().unwrap().iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["Ann Bo", "Non-guild Warrior", "Non-guild Warrior 2", "Old"], "old runs without a flag keep their names (the server shows them as Guest)");
        let text = j.to_string();
        assert!(!text.contains("Pug"), "{text}");
        let no = runs_in(&sv(&run));
        assert!(no[0].1[0].1.get("podium").is_none() && no[0].1[0].1.get("bossPods").is_none(), "no consent: no podium");
        assert_eq!(no[0].1[0].1["guild"], json!(true));
    }

    #[test]
    fn fight_replays_go_with_a_guild_run_under_consent_2_without_outsider_names() {
        let fights = r#"["replays"] = { ["v"] = 1, ["list"] = {
            { ["t"] = 100, ["d"] = 2, ["hz"] = 2, ["inst"] = 36, ["boss"] = "Smite", ["e"] = 7, ["ok"] = 1, ["av"] = "p=ok g=secret b=nil", ["bh"] = "20;;19;", ["ev"] = "2,2",
              ["u"] = { { ["n"] = "Ann Bo", ["c"] = "MAGE", ["me"] = 1, ["d"] = "1,2,20;;0,1;" }, { ["n"] = "Pug", ["c"] = "WARRIOR", ["d"] = "!20;-;;" },
                        { ["n"] = "Pug2", ["c"] = "WARRIOR", ["d"] = "" }, { ["n"] = "Cy Do", ["c"] = "PRIEST", ["g"] = 1, ["s"] = "c", ["d"] = "5,5" } } },
            { ["t"] = 99999, ["d"] = 2, ["hz"] = 2, ["inst"] = 36, ["u"] = { { ["n"] = "Ann Bo", ["c"] = "MAGE", ["me"] = 1, ["d"] = "1,1" } } },
            { ["t"] = 101, ["d"] = 2, ["hz"] = 2, ["inst"] = 36, ["u"] = { { ["n"] = "Ann Bo", ["c"] = "MAGE", ["me"] = 1, ["d"] = "x=1" } } } } },"#;
        let run = GOOD.replace("[\"src\"] = \"ts\",", "[\"src\"] = \"ts\", [\"guild\"] = true, [\"start\"] = 50,").replace("[\"when\"] = 5", "[\"when\"] = 900");
        let file = |consent: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ {consent} }}, ["chars"] = {{ ["A-B"] = {{ {fights} ["runs"] = {{ {run} }} }} }} }}"#);
        let yes = runs_in(&file(r#"["consent"] = { ["podium"] = true }, ["ver"] = { ["podium"] = 2 }"#));
        let r = &yes[0].1[0].1["replays"];
        assert_eq!(r.as_array().unwrap().len(), 1, "one fight in the window; the damaged one is dropped");
        assert_eq!(r[0]["u"], json!([{"n":"Ann Bo","c":"MAGE","d":"1,2,20;;0,1;","me":true},{"n":"Non-guild Warrior","c":"WARRIOR","d":"!20;-;;"},
            {"n":"Non-guild Warrior 2","c":"WARRIOR","d":""},{"n":"Cy Do","c":"PRIEST","d":"5,5","s":"c"}]));
        assert_eq!((r[0]["boss"].clone(), r[0]["ok"].clone(), r[0]["ev"].clone(), r[0]["bh"].clone()), (json!("Smite"), json!(1), json!("2,2"), json!("20;;19;")));
        assert!(!yes[0].1[0].1.to_string().contains("Pug"));
        let old = runs_in(&file(r#"["consent"] = { ["podium"] = true }"#));
        assert!(old[0].1[0].1.get("replays").is_none(), "a Yes under text 1 sends no replays");
        assert!(runs_in(&file(r#"["consent"] = { ["podium"] = false }, ["ver"] = { ["podium"] = 2 }"#))[0].1[0].1.get("replays").is_none());
        let solo = runs_in(&file(r#"["consent"] = { ["podium"] = true }, ["ver"] = { ["podium"] = 2 }"#).replace("[\"guild\"] = true,", ""));
        assert!(solo[0].1[0].1.get("replays").is_none(), "only guild runs");
        // the last boss fell at 900, the player left at 100000: the wipes in between are the run's
        let late = runs_in(&file(r#"["consent"] = { ["podium"] = true }, ["ver"] = { ["podium"] = 2 }"#).replace("[\"when\"] = 900", "[\"when\"] = 900, [\"left\"] = 100000"));
        assert_eq!(late[0].1[0].1["replays"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn awards_go_up_only_confirmed_under_consent_and_outsiders_never_by_name() {
        let aw = r#"["awards"] = { { ["run"] = "ony-5", ["item"] = 19019, ["to"] = "Ann Bo", ["guild"] = true, ["at"] = 7, ["how"] = "council", ["up"] = true },
            { ["run"] = "ony-5", ["item"] = 19020, ["to"] = "Pug Gy", ["guild"] = false, ["cls"] = "ROGUE", ["at"] = 6, ["how"] = "roll", ["up"] = true },
            { ["run"] = "ony-5", ["item"] = 19021, ["to"] = "Pug Gy", ["at"] = 8, ["up"] = true },
            { ["run"] = "ony-5", ["item"] = 19022, ["to"] = "Ann Bo", ["guild"] = true, ["at"] = 9 },
            { ["run"] = "ony-5", ["item"] = -4, ["to"] = "Ann Bo", ["guild"] = true, ["at"] = 9, ["up"] = true } }"#;
        let file = |consent: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["podium"] = {consent} }} }}, ["chars"] = {{ ["A-B"] = {{ {aw} }} }} }}"#);
        let y = awards_in(&file("true"));
        let l = &y[0].1;
        assert_eq!(l.len(), 3, "unconfirmed and invalid rows are dropped");
        assert_eq!(l[0], json!({"run":"ony-5","item":19020,"to":"Non-guild Rogue","at":6,"how":"roll"}));
        assert_eq!(l[2]["to"], json!("Non-guild Player"), "no class: still no name");
        assert_eq!(l[1]["to"], json!("Ann Bo"));
        assert!(!y[0].1.iter().any(|a| a.to_string().contains("Pug")));
        assert!(awards_in(&file("false")).is_empty(), "no podium consent: nothing");
        assert_eq!(award_key("A-B", &l[1]), "A-B#a#ony-5#19019#Ann Bo");
    }
}
