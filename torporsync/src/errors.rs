//! GLD-04: the addon's own Lua errors, for the officers' inbox. The addon (Diagnostics.lua, consent "errors", off by default) stages
//! them scrubbed in `TorporSimDB.errorUpload = { v = 1, errors = { { msg, stack, ver, count, last } } }` at logout. A file with the
//! consent is sent to `POST /api/sync/errors` when the errors changed; an explicit No that no new list follows, because nobody says Yes or
//! the kind is paused here: `DELETE /api/sync/errors` once per withdrawal. Only those five fields leave the machine; the server keeps one
//! list per account, so the files are merged.
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::path::Path;

pub const MAX_ERRORS: usize = 20; // Diagnostics.lua UPLOAD_MAX
const MAX_TEXT: usize = 800;
const SENT: &str = "errors|all"; // state.route_sent keys: the hash of what went up ("errors|<path>": this file has reports in it) / the withdrawal was passed on
const FORGOT: &str = "errors|forgot";

fn text(v: Option<&lua::Lv>, max: usize) -> Option<String> {
    Some(v?.str()?.chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect())
}
fn int(v: Option<&lua::Lv>, hi: f64) -> Option<i64> {
    v?.num().filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= hi).map(|n| n as i64)
}
fn entry(e: &lua::Lv) -> Option<Value> {
    let msg = text(e.get("msg"), MAX_TEXT).filter(|m| !m.is_empty())?;
    Some(json!({ "msg": msg, "stack": text(e.get("stack"), MAX_TEXT).unwrap_or_default(), "ver": text(e.get("ver"), 20)?,
        "count": int(e.get("count"), 1e9)?, "last": int(e.get("last"), 1e11)? }))
}

/// One TorporSim.lua -> (consent "errors" given, its staged errors); None when it does not parse or has no TorporSimDB.
pub fn read(text: &str) -> Option<(bool, Vec<Value>)> {
    let (mut out, mut yes, mut db) = (vec![], false, false);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        if v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("errors")) != Some(&lua::Lv::Bool(true)) { continue }
        yes = true;
        let Some(u) = v.get("errorUpload") else { continue };
        if u.get("v").and_then(|v| v.num()) != Some(1.0) { continue }
        let Some(lua::Lv::Table(t)) = u.get("errors") else { continue };
        out.extend(t.iter().filter_map(|(_, e)| entry(e)));
    }
    db.then_some((yes, out))
}

pub fn post_errors(api: &Api, dirs: &Dirs, wow: &Path) {
    let files = up::account_files(wow);
    let (mut yes, mut all, mut parts) = (false, vec![], vec![]);
    for (p, (y, errs)) in files.iter().filter_map(|(p, t)| Some((p, read(t)?))) {
        yes |= y;
        if !errs.is_empty() { parts.push((format!("errors|{}", p.display()), 1)) }
        all.extend(errs);
    }
    let done = |key: &str, val: u64, parts: Vec<(String, u64)>| { let _ = dirs.update_state(|st| { st.route_sent.retain(|k, _| !k.starts_with("errors|")); st.route_sent.extend(parts); st.route_sent.insert(key.into(), val); }); };
    let sent = dirs.load_state().route_sent;
    let paused = crate::config::vetoed(&dirs.load(), "errors"); // UI "Pause on this computer": nothing goes up, a No still counts
    // an account says No after its reports went up, and no new ones will replace them: the one that says Yes has none, or the kind is paused
    let left = yes && (all.is_empty() && sent.contains_key(SENT) && files.iter().any(|(_, t)| up::consent(t, "errors") == Some(false)) || paused && up::left_in_set(&files, "errors", &sent, "errors|"));
    if !yes || left {
        if !left && (sent.contains_key(FORGOT) || !up::withdrawn(&files, "errors")) { return }
        match api.errors_forget() {
            Ok(_) => done(FORGOT, 1, vec![]),
            Err(e) if e.to_string().contains("HTTP 403") => done(FORGOT, 1, vec![]),
            Err(e) => dirs.log(&format!("error reports forget: {e}")),
        }
        return;
    }
    if paused { return }
    all.sort_by_key(|e| std::cmp::Reverse(e["last"].as_i64()));
    all.truncate(MAX_ERRORS);
    if all.is_empty() { return } // nothing staged: what the server has stays until its TTL
    let body = json!({ "consent": true, "v": 1, "errors": all });
    let h = up::hash(&body.to_string());
    if sent.get(SENT) == Some(&h) { return if up::unmarked(&parts, &sent) { done(SENT, h, parts) } }
    match api.errors(&body) {
        Ok(_) => done(SENT, h, parts),
        Err(e) => dirs.log(&format!("error reports: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["errors"] = true } }, ["errors"] = { { ["msg"] = "raw, never sent", ["ver"] = "1", ["count"] = 1, ["last"] = 1 } },
        ["errorUpload"] = { ["v"] = 1, ["errors"] = { { ["msg"] = "boom TorporSim", ["stack"] = "TorporSim/UI.lua:1", ["ver"] = "4.26.0", ["count"] = 2, ["last"] = 9, ["who"] = "Bob" },
        { ["msg"] = "", ["ver"] = "1", ["count"] = 1, ["last"] = 1 } } } }"#;

    #[test]
    fn w7_7e_only_the_staged_five_fields_and_only_with_consent() {
        let (yes, errs) = read(SV).unwrap();
        assert!(yes);
        assert_eq!(errs, vec![json!({ "msg": "boom TorporSim", "stack": "TorporSim/UI.lua:1", "ver": "4.26.0", "count": 2, "last": 9 })]);
        assert_eq!(read(&SV.replace("[\"errors\"] = true", "[\"errors\"] = false")), Some((false, vec![])));
        assert_eq!(read("Other = {}"), None, "no TorporSimDB: not a withdrawal");
    }
}
