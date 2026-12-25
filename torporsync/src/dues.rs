//! 17E guild dues. Two jobs: (1) every member's own dues state `GET /api/treasury/me` -> `AddOns/TorporSim_Guild/Dues.lua`
//! (`TorporSimDues = { at, amount, period, owed, paid, balance, exempt }`, read by the addon's Guild > Bank "Dues" line); a copy in the
//! data dir is put back after a guild-addon replace; no guild / no rule: the file goes. (2) a treasurer's own bank money log
//! (`TorporSimDB.guildbank[guild].log`, Guild.lua F109) -> `POST /api/sync/treasury`, only the deposits of named guild members, only with
//! consent `duesbank` (TorporSim Consent.lua, off) and only when the log changed (`state.json board_sent`, key "bank|<path>").
use crate::{api::Api, config::Dirs, fsx, lua, up};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::Path;

pub const FILE: &str = "Dues.lua";
const MAX_LINES: usize = 200;

pub fn dues_lua(v: &Value) -> Result<String> {
    let n = |k: &str| v[k].as_i64().filter(|x| x.abs() < 1_000_000_000_000).unwrap_or(0);
    let Some(rule) = v["rule"].as_object() else { bail!("no dues rule") };
    let period = match rule.get("period").and_then(|p| p.as_str()) { Some("week") => "week", Some("month") => "month", _ => bail!("bad period") };
    let amount = rule.get("amount").and_then(|a| a.as_i64()).filter(|a| (0..1_000_000_000_000).contains(a)).unwrap_or(0);
    let exempt = if v["exempt"].is_string() { "true" } else { "false" };
    Ok(format!("TorporSimDues = {{ at = {}, amount = {amount}, period = \"{period}\", owed = {}, paid = {}, balance = {}, exempt = {exempt} }}\n",
        v["at"].as_i64().unwrap_or(0), n("owed"), n("paid"), n("balance")))
}

pub fn sync(api: &Api, dirs: &Dirs, addons: &Path) -> Result<usize> {
    let v = match api.treasury_me() { Ok(v) => v, Err(e) => { if denied(&e) { forget(dirs, addons) } return Err(e) } };
    let s = match dues_lua(&v) { Ok(s) => s, Err(e) => { forget(dirs, addons); return Err(e) } };
    fsx::write_atomic(&dirs.data.join(FILE), s.as_bytes())?;
    restore(dirs, addons)?;
    Ok(s.len())
}
fn denied(e: &anyhow::Error) -> bool { let m = e.to_string(); m.starts_with("HTTP 401") || m.starts_with("HTTP 403") }
fn forget(dirs: &Dirs, addons: &Path) {
    let _ = std::fs::remove_file(dirs.data.join(FILE));
    let _ = std::fs::remove_file(addons.join(crate::down::ADDON).join(FILE));
}
pub fn restore(dirs: &Dirs, addons: &Path) -> Result<()> {
    let d = addons.join(crate::down::ADDON);
    match std::fs::read(dirs.data.join(FILE)) { Ok(b) if d.is_dir() => fsx::write_atomic(&d.join(FILE), &b), _ => Ok(()) }
}

/// One SavedVariables text -> (consent `duesbank` given, the deposit lines `{ t, who, a }`); None when it does not parse
pub fn read_bank(text: &str) -> Option<(bool, Vec<Value>)> {
    let (mut yes, mut db, mut out) = (false, false, vec![]);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        yes = v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("duesbank")) == Some(&lua::Lv::Bool(true));
        let Some(lua::Lv::Table(guilds)) = v.get("guildbank").filter(|_| yes) else { continue };
        for (_, g) in guilds {
            let Some(lua::Lv::Table(log)) = g.get("log") else { continue };
            for (_, l) in log {
                let (Some(k), Some(who), Some(a), Some(t)) = (l.get("k").and_then(|x| x.str()), l.get("who").and_then(|x| x.str()), l.get("a").and_then(|x| x.num()), l.get("t").and_then(|x| x.num())) else { continue };
                if k != "deposit" || who == "Non-guild Player" || !a.is_finite() || a.fract() != 0.0 || !(1.0..1e12).contains(&a) || !t.is_finite() || t < 1e9 { continue }
                out.push(json!({ "t": t as i64, "who": who, "a": a as i64 }));
            }
        }
    }
    out.sort_by_key(|l| std::cmp::Reverse(l["t"].as_i64()));
    out.truncate(MAX_LINES);
    db.then_some((yes, out))
}
pub fn post_bank(api: &Api, dirs: &Dirs, wow: &Path) {
    if crate::config::vetoed(&dirs.load(), "duesbank") { return } // UI "Pause on this computer"
    for p in up::saved_variable_files(wow) {
        let Ok(text) = up::read_sv(&p) else { continue };
        let Some((yes, lines)) = read_bank(&text) else { continue };
        if !yes || lines.is_empty() { continue }
        let (key, body) = (format!("bank|{}", p.display()), json!({ "lines": lines }));
        let h = up::hash(&body.to_string());
        if dirs.load_state().board_sent.get(&key) == Some(&h) { continue }
        match api.treasury_bank(&body) {
            Ok(_) => { let _ = dirs.update_state(|st| { st.board_sent.insert(key.clone(), h); }); dirs.log(&format!("dues: {} bank lines sent to the treasury", lines.len())) }
            Err(e) if denied(&e) && !crate::api::unlinked(&e) => { let _ = dirs.update_state(|st| { st.board_sent.insert(key.clone(), h); }); dirs.log("dues: only a treasurer's TorporSync uploads the bank log (not asked again until it changes)") }
            Err(e) => dirs.log(&format!("dues bank upload: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dues_lua_is_numbers_and_two_words_only() {
        let s = dues_lua(&json!({ "at": 5, "rule": { "amount": 500000, "period": "week" }, "owed": 1000000, "paid": 300000, "balance": 700000, "exempt": null })).unwrap();
        let p = lua::parse_file(&s).unwrap();
        assert_eq!(p[0].0, "TorporSimDues");
        assert_eq!(p[0].1.get("balance").and_then(|b| b.num()), Some(700000.0));
        assert!(s.contains("period = \"week\"") && s.contains("exempt = false"), "{s}");
        assert!(dues_lua(&json!({ "rule": { "amount": 1, "period": "x\"]] os.exit()" } })).is_err(), "a period outside week/month is refused");
        assert!(dues_lua(&json!({ "rule": null })).is_err(), "no rule: nothing written");
        assert!(dues_lua(&json!({ "rule": { "amount": 1, "period": "month" }, "exempt": "founder" })).unwrap().contains("exempt = true"));
    }

    #[test]
    fn bank_lines_need_consent_and_only_named_deposits_leave() {
        let sv = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["duesbank"] = true } }, ["guildbank"] = { ["G-R"] = { ["log"] = {
            { ["t"] = 1765000000, ["k"] = "deposit", ["who"] = "Bo", ["a"] = 300000 }, { ["t"] = 1765000100, ["k"] = "withdraw", ["who"] = "Bo", ["a"] = 5 },
            { ["t"] = 1765000200, ["k"] = "deposit", ["who"] = "Non-guild Player", ["a"] = 9 }, { ["t"] = 1765000300, ["k"] = "deposit", ["who"] = "Cy", ["a"] = 1.5 } } } } }"#;
        let (yes, l) = read_bank(sv).unwrap();
        assert!(yes);
        assert_eq!(l, vec![json!({ "t": 1765000000, "who": "Bo", "a": 300000 })], "{l:?}");
        assert_eq!(read_bank(&sv.replace("[\"duesbank\"] = true", "[\"duesbank\"] = false")), Some((false, vec![])), "off: nothing leaves");
        assert_eq!(read_bank(&sv.replace("duesbank", "guildbank")), Some((false, vec![])), "the local-ledger consent is not this one");
        assert!(read_bank("garbage {{").is_none());
    }
}
