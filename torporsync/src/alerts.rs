//! F166 phone alerts. The addon (PhoneAlerts.lua, off by default) leaves `TorporSimDB.phone = { on, q = { { id, t, k } } }` in its
//! SavedVariables; each time that file changes this pushes new entries to the player's OWN ntfy topic and/or Discord webhook.
//! Local only: the topic / webhook live in `config.json` (never in the repo, never sent to aggro.torpor.dk), nothing is sent unless
//! the addon switch is on AND a target is configured. The text is written here from the entry's `k` (a fixed list), so an alert can
//! never carry a character name, gold or mail. Entries older than an hour are dropped (a queue found after a long offline stretch).
use crate::{config::{Config, Dirs}, lua::{self, Lv}};
use anyhow::{Result, bail};
use std::path::Path;

pub const MAX_AGE: u64 = 3600;
const DISCORD: [&str; 2] = ["https://discord.com/api/webhooks/", "https://discordapp.com/api/webhooks/"];

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub t: u64,
    pub k: String,
}

/// The sentence for a kind; None for a kind this version does not know (dropped, never forwarded).
pub fn message(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "ready" => "Ready check in your group.",
        "invite" => "You have a group invite.",
        "queue" => "Your queue popped.",
        "test" => "TorporSim test alert: your phone is set up.",
        _ => return None,
    })
}

/// One TorporSim.lua -> (switch on, entries). None when it does not parse or has no TorporSimDB (half-written file).
pub fn read(text: &str) -> Option<(bool, Vec<Entry>)> {
    let mut out = None;
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        let ph = v.get("phone");
        let on = ph.and_then(|p| p.get("on")) == Some(&Lv::Bool(true));
        let mut es = vec![];
        if on && let Some(Lv::Table(q)) = ph.and_then(|p| p.get("q")) {
            for (_, e) in q {
                let (Some(id), Some(t), Some(k)) = (e.get("id").and_then(Lv::num), e.get("t").and_then(Lv::num), e.get("k").and_then(Lv::str)) else { continue };
                if id >= 1.0 && t >= 0.0 && id < 1e12 && t < 1e12 && message(k).is_some() { es.push(Entry { id: id as u64, t: t as u64, k: k.to_string() }) }
            }
        }
        es.sort_by_key(|e| e.id);
        out = Some((on, es));
    }
    out
}

/// A bare topic name -> https://ntfy.sh/<topic>; a full https URL (own server) stays. Anything else: None.
pub fn ntfy_url(s: &str) -> Option<String> {
    let s = s.trim();
    if !s.is_empty() && s.len() <= 64 && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-') { return Some(format!("https://ntfy.sh/{s}")) }
    (s.starts_with("https://") && s.len() > 12 && s.len() <= 300 && !s.contains(char::is_whitespace)).then(|| s.to_string())
}
pub fn discord_url(s: &str) -> Option<String> {
    let s = s.trim();
    (DISCORD.iter().any(|p| s.starts_with(p)) && s.len() <= 300 && !s.contains(char::is_whitespace)).then(|| s.to_string())
}

/// What is posted where: (url, json body or None for ntfy's plain text body)
#[derive(Debug, PartialEq)]
pub struct Post {
    pub url: String,
    pub json: bool,
    pub body: String,
}
pub fn posts(cfg: &Config, kind: &str) -> Vec<Post> {
    let Some(m) = message(kind) else { return vec![] };
    let mut v = vec![];
    if let Some(u) = cfg.ntfy_topic.as_deref().and_then(ntfy_url) { v.push(Post { url: u, json: false, body: m.into() }) }
    if let Some(u) = cfg.discord_webhook.as_deref().and_then(discord_url) { v.push(Post { url: u, json: true, body: serde_json::json!({ "content": m }).to_string() }) }
    v
}

/// Send the entries newer than `last` and not stale at `now`. -> the highest id handled (sent, or too old to send).
/// A failing send stops here, so the next pass retries from that entry.
pub fn deliver(cfg: &Config, es: &[Entry], last: u64, now: u64, send: &mut dyn FnMut(&Post) -> Result<()>) -> u64 {
    let mut done = last;
    for e in es.iter().filter(|e| e.id > last) {
        if now.saturating_sub(e.t) <= MAX_AGE {
            for p in posts(cfg, &e.k) {
                if send(&p).is_err() { return done }
            }
        }
        done = e.id;
    }
    done
}

pub fn http_send(p: &Post) -> Result<()> {
    let c = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).user_agent(concat!("torporsync/", env!("CARGO_PKG_VERSION"))).build()?;
    let r = if p.json { c.post(&p.url).header("Content-Type", "application/json").body(p.body.clone()).send().map_err(|e| anyhow::anyhow!("send failed: {}", e.without_url()))? } else { c.post(&p.url).header("Title", "TorporSim").body(p.body.clone()).send().map_err(|e| anyhow::anyhow!("send failed: {}", e.without_url()))? };
    if !r.status().is_success() { bail!("HTTP {}", r.status().as_u16()) } // never the URL: it holds the secret
    Ok(())
}

/// Per SavedVariables file, push what is new. Nothing happens without a configured target. Errors are logged without the URL.
pub fn send_alerts(dirs: &Dirs, wow: &Path, now: u64) {
    let cfg = dirs.load();
    if cfg.ntfy_topic.is_none() && cfg.discord_webhook.is_none() { return }
    for p in crate::up::saved_variable_files(wow) {
        let Ok(text) = crate::up::read_sv(&p) else { continue };
        let Some((_on, es)) = read(&text) else { continue };
        let key = p.display().to_string();
        let last = dirs.load_state().phone_sent.get(&key).copied().unwrap_or(0);
        // the addon's counter restarts when its data is reset: a queue whose newest id is below what was sent starts over
        let last = if es.last().is_some_and(|e| e.id < last) { 0 } else { last };
        let done = deliver(&cfg, &es, last, now, &mut |post| http_send(post).inspect_err(|e| dirs.log(&format!("phone alert: {e}"))));
        if done != last { let _ = dirs.update_state(|s| { s.phone_sent.insert(key, done); }); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = { ["phone"] = { ["on"] = true, ["seq"] = 3, ["q"] = { { ["id"] = 2, ["t"] = 1000, ["k"] = "invite" }, { ["id"] = 1, ["t"] = 990, ["k"] = "ready" }, { ["id"] = 3, ["t"] = 1001, ["k"] = "Bob sold X for 5g" } } }, ["chars"] = { ["Alt-Realm"] = { gold = 123456 } } }"#;

    fn cfg() -> Config { Config { ntfy_topic: Some("my-topic_1".into()), discord_webhook: Some("https://discord.com/api/webhooks/1/abc".into()), ..Default::default() } }

    #[test]
    fn reads_known_kinds_in_id_order_and_drops_free_text() {
        let (on, es) = read(SV).unwrap();
        assert!(on);
        assert_eq!(es.iter().map(|e| (e.id, e.k.as_str())).collect::<Vec<_>>(), vec![(1, "ready"), (2, "invite")]);
    }

    #[test]
    fn off_or_absent_is_nothing_and_half_written_is_none() {
        assert_eq!(read(r#"TorporSimDB = { ["phone"] = { ["on"] = false, ["q"] = { { ["id"] = 1, ["t"] = 1, ["k"] = "ready" } } } }"#), Some((false, vec![])));
        assert_eq!(read("TorporSimDB = { }"), Some((false, vec![])));
        assert_eq!(read("TorporSimDB = { [\"phone\"] = {"), None);
        assert_eq!(read("Other = 1"), None);
    }

    #[test]
    fn urls_are_validated() {
        assert_eq!(ntfy_url("my-topic_1").as_deref(), Some("https://ntfy.sh/my-topic_1"));
        assert_eq!(ntfy_url("https://ntfy.example.org/t").as_deref(), Some("https://ntfy.example.org/t"));
        assert_eq!(ntfy_url("http://ntfy.sh/t"), None);
        assert_eq!(ntfy_url("a b"), None);
        assert_eq!(ntfy_url(""), None);
        assert!(discord_url("https://discord.com/api/webhooks/1/abc").is_some());
        assert!(discord_url("https://evil.example/api/webhooks/1/abc").is_none());
    }

    #[test]
    fn messages_are_fixed_text_to_each_configured_target() {
        let p = posts(&cfg(), "ready");
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], Post { url: "https://ntfy.sh/my-topic_1".into(), json: false, body: "Ready check in your group.".into() });
        assert_eq!(p[1].body, r#"{"content":"Ready check in your group."}"#);
        assert!(posts(&cfg(), "Bob sold X").is_empty());
        assert!(posts(&Config::default(), "ready").is_empty(), "no target: nothing");
        for k in ["ready", "invite", "queue", "test"] {
            let m = message(k).unwrap();
            assert!(m.is_ascii(), "plain text only");
        }
    }

    #[test]
    fn deliver_sends_new_fresh_entries_once_and_stops_at_a_failure() {
        let es: Vec<Entry> = [(1, 900, "ready"), (2, 5000, "invite"), (3, 5010, "queue")].iter().map(|(i, t, k)| Entry { id: *i, t: *t, k: k.to_string() }).collect();
        let mut sent = vec![];
        let c = Config { ntfy_topic: Some("t".into()), ..Default::default() };
        let done = deliver(&c, &es, 0, 5020, &mut |p| { sent.push(p.body.clone()); Ok(()) });
        assert_eq!(done, 3);
        assert_eq!(sent, vec!["You have a group invite.", "Your queue popped."], "entry 1 is over an hour old: skipped, not sent");
        let mut n = 0;
        let done = deliver(&c, &es, 1, 5020, &mut |_| { n += 1; if n == 2 { bail!("down") } Ok(()) });
        assert_eq!(done, 2, "entry 3 failed: retried next pass");
        assert_eq!(deliver(&c, &es, 3, 5020, &mut |_| panic!("nothing new")), 3);
    }
}
