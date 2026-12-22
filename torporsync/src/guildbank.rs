//! GLD-03 shared guild bank, up only: when `TorporSimDB.comms.consent.bankchar == true` ("This is the guild bank character", off by
//! default), the parts this client read itself (`mine = true`, addon Guild.lua) in `TorporSimDB.bankshare[<guild-realm>]` are posted to
//! `POST /api/sync/guildbank` (aggro server/guildbank.js) whenever they change. An explicit No calls `DELETE /api/sync/guildbank` once
//! per change to No (up::leaves; `state.json board_sent["bankchar|<file>"]` = this file's bank went up, "forgot|bankchar|<src>" = its No was carried out, until the next
//! Yes; "bank|<file>" there is the treasurer's log of dues.rs). Only account-wide SavedVariables files are read.
use crate::{api::Api, config::Dirs, farms, lua, up};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn int(v: Option<&lua::Lv>) -> Option<i64> {
    v?.num().filter(|x| x.fract() == 0.0 && (0.0..=1e12).contains(x)).map(|x| x as i64)
}
fn mine(v: &lua::Lv, key: &str) -> bool {
    v.get(key) == Some(&lua::Lv::Bool(true))
}
fn entries(v: Option<&lua::Lv>) -> &[(lua::Lv, lua::Lv)] {
    match v {
        Some(lua::Lv::Table(t)) => t,
        _ => &[],
    }
}

/// One guild's entry -> the POST body; None when nothing in it was read by this client.
fn body(e: &lua::Lv) -> Option<Value> {
    let guild = e.get("guild")?.str()?;
    let by = e.get("me")?.str()?;
    let mut tabs = vec![];
    for (k, tab) in entries(e.get("tabs")) {
        let Some(i) = int(Some(k)).filter(|i| *i <= 8) else { continue };
        if !mine(tab, "mine") {
            continue;
        }
        let mut slots: Vec<(i64, i64, i64)> = entries(tab.get("s"))
            .iter()
            .filter_map(|(slot, it)| {
                let it = entries(Some(it));
                let n = |i: i64| it.iter().find(|(k, _)| int(Some(k)) == Some(i)).map(|(_, v)| v);
                Some((int(Some(slot))?, int(n(1))?, int(n(2))?))
            })
            .collect();
        slots.sort_unstable();
        tabs.push((i, json!({ "i": i, "t": int(tab.get("t"))?, "name": tab.get("name")?.str()?, "s": slots })));
    }
    tabs.sort_by_key(|t| t.0);
    let mut b = json!({ "guild": guild, "by": by, "tabs": tabs.into_iter().map(|t| t.1).collect::<Vec<_>>() });
    if mine(e, "moneyMine") {
        b["money"] = json!(int(e.get("money"))?);
        b["moneyT"] = json!(int(e.get("moneyT"))?);
        if let Some(t) = int(e.get("logT")) {
            // a Lua list: file order is the order
            let log: Vec<Value> = entries(e.get("log"))
                .iter()
                .filter_map(|(_, l)| Some(json!([int(l.get("t"))?, l.get("k")?.str()?, l.get("who")?.str()?, int(l.get("id")).unwrap_or(0), int(l.get("a"))?])))
                .collect();
            b["log"] = json!(log);
            b["logT"] = json!(t);
        }
    }
    if mine(e, "wantsMine") {
        let mut w: Vec<(i64, i64)> = entries(e.get("wants")).iter().filter_map(|(id, n)| Some((int(Some(id))?, int(Some(n))?))).collect();
        w.sort_unstable();
        b["wants"] = json!(w);
        b["wantsT"] = json!(int(e.get("wantsT"))?);
    }
    let has = b["tabs"].as_array().is_some_and(|t| !t.is_empty()) || b.get("money").is_some() || b.get("wants").is_some();
    has.then_some(b)
}

/// One account `TorporSim.lua` -> (the consent answer, None when never asked; the bodies to post). None: unreadable or no `TorporSimDB`.
pub fn read(text: &str) -> Option<(Option<bool>, Vec<Value>)> {
    let file = lua::parse_file(text).ok()?;
    let db = &file.iter().find(|(n, _)| n == "TorporSimDB")?.1;
    let yes = match db.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("bankchar")) {
        Some(lua::Lv::Bool(b)) => Some(*b),
        _ => None,
    };
    let posts = if yes == Some(true) { entries(db.get("bankshare")).iter().filter_map(|(_, e)| body(e)).collect() } else { vec![] };
    Some((yes, posts))
}

/// What was last sent per file (in memory: a restart sends the newest read once more; the server keeps the newest per part anyway).
pub type Sent = HashMap<PathBuf, u64>;

const NOTED: &str = "forgot|bankchar"; // board_sent: this state.json notes a No that was carried out
fn forgot(p: &Path) -> String { format!("{NOTED}|{}", farms::src_of(p)) }

/// The empty `Sent` of a start, taken before the first pass. Up to 0.6.4 a No was carried out at every start and noted nowhere: what the last pass of that version saw (the file
/// is older) is done, or the update would once more delete the bank that the member's other computer shares.
pub fn start(dirs: &Dirs, wow: &Path) -> Sent {
    let st = dirs.load_state();
    if !st.board_sent.contains_key(NOTED) {
        let last = st.last_up.filter(|r| r.ok && !crate::config::vetoed(&dirs.load(), "bankchar")).map_or(0, |r| r.at); // (paused, it did nothing)
        let seen = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t < std::time::UNIX_EPOCH + std::time::Duration::from_secs(last));
        let done: Vec<_> = up::account_files(wow).iter().filter(|(p, t)| seen(p) && up::consent(t, "bankchar") == Some(false)).map(|(p, _)| (forgot(p), 1)).collect();
        let _ = dirs.update_state(|st| st.board_sent.extend(done.into_iter().chain([(NOTED.into(), 1)])));
    }
    Sent::new()
}

pub fn post_guildbank(api: &Api, dirs: &Dirs, wow: &Path, sent: &mut Sent) {
    let files = up::account_files(wow);
    let mut reads: Vec<_> = files.iter().filter_map(|(p, t)| read(t).map(|r| (p.clone(), t, r))).collect();
    reads.sort_by_key(|r| r.2.0 == Some(true)); // a No first: the forget covers the whole login, what another account shares then goes up again in this same pass
    for (p, text, (yes, posts)) in reads {
        let h = up::hash(&format!("{yes:?}{posts:?}"));
        if sent.get(&p) == Some(&h) {
            continue;
        }
        let (mark, gone, marks) = (format!("bankchar|{}", p.display()), forgot(&p), dirs.load_state().board_sent);
        let done = match yes {
            Some(false) if !marks.contains_key(&gone) && up::leaves(&files, text, "bankchar", marks.contains_key(&mark)) => api.guildbank_forget().map(|_| {
                sent.clear();
                let _ = dirs.update_state(|st| { st.board_sent.retain(|k, _| !k.starts_with("bankchar|")); st.board_sent.insert(gone.clone(), 1); });
            }),
            Some(true) if !crate::config::vetoed(&dirs.load(), "bankchar") => posts.iter().try_for_each(|b| api.guildbank_post(b).map(|_| ())), // UI "Pause on this computer"
            _ => continue,
        };
        match done {
            Ok(()) => {
                if yes == Some(true) { let _ = dirs.update_state(|st| { st.board_sent.remove(&gone); if !posts.is_empty() { st.board_sent.insert(mark, 1); } }); }
                sent.insert(p, h);
            }
            Err(e) => {
                // another guild's bank or no longer a member: said once, not retried until the data changes
                if e.to_string().starts_with("HTTP 403") {
                    if yes == Some(false) { let _ = dirs.update_state(|st| st.board_sent.insert(gone, 1)); }
                    sent.insert(p, h);
                }
                dirs.log(&format!("guild bank upload: {e}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = {
["comms"] = { ["consent"] = { ["bankchar"] = true } },
["bankshare"] = { ["Aggro Guild-EUPvP"] = {
  ["guild"] = "Aggro Guild", ["me"] = "Ann Stone", ["money"] = 500, ["moneyT"] = 20, ["moneyMine"] = true, ["logT"] = 20,
  ["log"] = { { ["t"] = 5, ["k"] = "deposit", ["who"] = "Bo", ["id"] = 0, ["a"] = 100 } },
  ["wants"] = { [2589] = 40 }, ["wantsT"] = 21, ["wantsMine"] = true,
  ["tabs"] = { [1] = { ["t"] = 20, ["name"] = "Cloth", ["mine"] = true, ["s"] = { [2] = { 2592, 7 }, [1] = { 2589, 40 } } },
               [2] = { ["t"] = 19, ["name"] = "From Bo", ["s"] = { { 1, 1 } } } },
} },
}"#;

    #[test]
    fn only_what_this_client_read_goes_up() {
        let (yes, posts) = read(SV).unwrap();
        assert_eq!(yes, Some(true));
        assert_eq!(
            posts,
            vec![json!({ "guild": "Aggro Guild", "by": "Ann Stone", "money": 500, "moneyT": 20, "log": [[5, "deposit", "Bo", 0, 100]], "logT": 20,
                "wants": [[2589, 40]], "wantsT": 21, "tabs": [{ "i": 1, "t": 20, "name": "Cloth", "s": [[1, 2589, 40], [2, 2592, 7]] }] })]
        );
    }

    #[test]
    fn consent_gate() {
        let off = SV.replace(r#"["bankchar"] = true"#, r#"["bankchar"] = false"#);
        assert_eq!(read(&off).unwrap(), (Some(false), vec![]));
        let never = SV.replace(r#"["bankchar"] = true"#, "");
        assert_eq!(read(&never).unwrap(), (None, vec![]));
        assert!(read("Other = 1").is_none());
    }
}
