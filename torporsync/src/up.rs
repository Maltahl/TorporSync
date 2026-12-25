//! Up-sync: TorporSim.lua SavedVariables -> TSIM-CHAR1 strings -> POST /api/import; relay blobs -> POST /api/sync/relay.
use crate::{api::{self, Api}, config::Dirs, lua};
use anyhow::{Result, anyhow};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{collections::HashMap, hash::{DefaultHasher, Hash, Hasher}, path::{Path, PathBuf}, time::{Duration, Instant}};

pub const RELAY_BATCH: usize = 8;
pub const FILE: &str = "TorporSim.lua"; // the only file name TorporSync ever reads from SavedVariables

pub fn crc32(d: &[u8]) -> u32 {
    let mut c = !0u32;
    for b in d {
        c ^= *b as u32;
        for _ in 0..8 {
            c = (c >> 1) ^ (0xEDB8_8320 & (!(c & 1)).wrapping_add(1));
        }
    }
    !c
}

/// The string shape the addon writes (Import.lua PackString): PREFIX ":" base64(json) "." crc32hex(json)
pub fn pack(prefix: &str, json: &str) -> String {
    format!("{prefix}:{}.{:08x}", STANDARD.encode(json), crc32(json.as_bytes()))
}

pub fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// SavedVariables files of TorporSim only: WTF/Account/*/SavedVariables/TorporSim.lua and WTF/Account/*/*/*/SavedVariables/TorporSim.lua
pub fn saved_variable_files(wow: &Path) -> Vec<PathBuf> {
    let ls = |d: &Path| -> Vec<PathBuf> { std::fs::read_dir(d).map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default() };
    let mut out = vec![];
    for acc in ls(&wow.join("WTF/Account")) {
        out.push(acc.join("SavedVariables").join(FILE));
        for realm in ls(&acc) {
            for ch in ls(&realm) {
                out.push(ch.join("SavedVariables").join(FILE));
            }
        }
    }
    out.retain(|p| p.is_file());
    out
}

/// The text of a SavedVariables file. Every reader goes through here: the addon cuts texts by bytes, so a file can hold half a UTF-8 letter, and that must
/// cost the letter (it becomes U+FFFD), not every upload.
pub fn read_sv(p: &Path) -> std::io::Result<String> {
    std::fs::read(p).map(|b| String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Every WoW account's TorporSim.lua as (path, text); the per-character files hold no TorporSimDB. A file that cannot be read right now gets a text that does
/// not parse: the game holds it, it is empty, or the game has renamed it to TorporSim.lua.bak and not written the new one yet (or crashed there).
pub fn account_files(wow: &Path) -> Vec<(PathBuf, String)> {
    let dirs = std::fs::read_dir(wow.join("WTF/Account")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir());
    dirs.map(|d| d.join("SavedVariables").join(FILE)).filter(|p| p.is_file() || p.with_extension("lua.bak").is_file())
        .map(|p| { let t = read_sv(&p).ok().filter(|t| !t.trim().is_empty()).unwrap_or_else(|| "{".into()); (p, t) }).collect()
}

/// changed in the last 2 minutes (the folder, while the file itself is away): when it does not parse, the game may be half-way through writing it
pub fn fresh(p: &Path) -> bool {
    std::fs::metadata(p).or_else(|e| p.parent().map_or(Err(e), std::fs::metadata)).and_then(|m| m.modified()).ok().and_then(|t| std::time::SystemTime::now().duration_since(t).ok()).is_none_or(|a| a.as_secs() < 120)
}

/// The member's answer to a sharing question in this file (Consent.lua): Some(true | false); None = never answered, asked again because its text changed, or
/// no TorporSimDB in here. None is no withdrawal: nobody was asked on this computer, and another one may share.
pub fn consent(text: &str, kind: &str) -> Option<bool> {
    lua::parse_file(text).ok()?.iter().find(|(n, _)| n == "TorporSimDB").and_then(|(_, v)| match v.get("comms")?.get("consent")?.get(kind)? { lua::Lv::Bool(b) => Some(*b), _ => None })
}

/// May the guild server be told to forget `kind` for the whole account? After an explicit No, while no other WoW account here says Yes and none may: a file the
/// game is half-way through writing can be that Yes.
pub fn withdrawn(files: &[(PathBuf, String)], kind: &str) -> bool {
    let said = |b| files.iter().any(|(_, t)| consent(t, kind) == Some(b));
    said(false) && !said(true) && !files.iter().any(|(p, t)| fresh(p) && lua::parse_file(t).is_err())
}

/// Must the server forget what THIS file (`text`) shared under `kind`? After its explicit No, when no other WoW account here shares it (`withdrawn`), or when its
/// own data went up from this computer (`sent`). The delete covers the whole login, so the caller then drops its marks and the accounts that say Yes send again.
pub fn leaves(files: &[(PathBuf, String)], text: &str, kind: &str, sent: bool) -> bool {
    consent(text, kind) == Some(false) && (sent || withdrawn(files, kind))
}

/// Ratings, PvP lists and error reports go up as ONE set for all WoW accounts here, and the next set leaves out an account that says No by then. Does one say No whose part is in the
/// set that went up (`sent` has its file's mark, "<prefix><path>")? While no next set goes up (the kind is paused here) the server has to forget.
pub fn left_in_set(files: &[(PathBuf, String)], kind: &str, sent: &HashMap<String, u64>, prefix: &str) -> bool {
    files.iter().any(|(p, t)| sent.contains_key(&format!("{prefix}{}", p.display())) && consent(t, kind) == Some(false))
}
/// The set is the one that went up, but not every file in it (`parts`) has its mark: up to 0.6.4 nobody noted that, and the game's folder can move. They are noted then.
pub fn unmarked(parts: &[(String, u64)], sent: &HashMap<String, u64>) -> bool {
    parts.iter().any(|(k, _)| !sent.contains_key(k))
}

/// "Ann Smith-Jones-PvP" -> "Ann Smith-Jones": the character's name in an addon key "<First Surname>-<realm>" (Export.lua CharKey). A surname may hold a "-".
/// The realm is a ruleset ("PvP", "RP-PvP"), "?", or the surname once more on a client that names no realm.
pub fn name_of_key(k: &str) -> &str {
    if let Some((_, rest)) = k.split_once(' ') {
        let n = rest.len() / 2;
        if rest.len() % 2 == 1 && rest.as_bytes()[n] == b'-' && rest.as_bytes()[..n] == rest.as_bytes()[n + 1..] { return &k[..k.len() - n - 1] }
    }
    own_name(k).or_else(|| k.rsplit_once('-').map(|x| x.0)).unwrap_or(k)
}
/// The name without a ruleset behind it ("Ann Stone-PvP" -> "Ann Stone"); None when nothing of the kind follows
fn own_name(s: &str) -> Option<&str> {
    let low = s.to_ascii_lowercase();
    ["-rp-pvp", "-rp-pve", "-pvp", "-pve", "-hardcore", "-?"].iter().find(|t| low.ends_with(*t)).map(|t| &s[..s.len() - t.len()])
}
/// The same for a text that is mostly the bare name already (PvpLists.lua `by`): only a ruleset goes
pub fn short_name(s: &str) -> &str { own_name(s).unwrap_or(s) }

pub fn is_ours(p: &Path) -> bool {
    p.file_name().map(|n| n == FILE).unwrap_or(false) && p.parent().and_then(|d| d.file_name()).map(|n| n == "SavedVariables").unwrap_or(false)
}

#[derive(Default, Debug)]
pub struct Found {
    pub chars: Vec<String>,                          // TSIM-CHAR1 JSON texts
    pub relay: Vec<(String, String, String)>,        // kid, bid, sealed blob held for guildmates
}

pub fn extract(text: &str) -> Result<Found> {
    let mut f = Found::default();
    for (_, v) in lua::parse_file(text)?.iter() {
        let mut js = vec![];
        v.find_all("charJson", &mut js);
        f.chars.extend(js.into_iter().filter(|j| j.starts_with('{')).map(String::from));
        if let Some(lua::Lv::Table(inbox)) = v.get("relay").and_then(|r| r.get("inbox")) {
            for (k, e) in inbox {
                if let (lua::Lv::Str(bid), Some(kid), Some(b)) = (k, e.get("kid").and_then(|x| x.str()), e.get("b").and_then(|x| x.str())) {
                    f.relay.push((kid.into(), bid.clone(), b.into()));
                }
            }
        }
    }
    Ok(f)
}

/// `TorporSimDB.chars["Name-Realm"].charJson` -> (that JSON text, "Name-Realm"): who an export belongs to (UI Characters screen, skip switch)
pub fn char_keys(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (name, v) in lua::parse_file(text).unwrap_or_default().iter() {
        if let (true, Some(lua::Lv::Table(chars))) = (name == "TorporSimDB", v.get("chars")) {
            for (k, e) in chars {
                if let (Some(k), Some(j)) = (k.str(), e.get("charJson").and_then(|j| j.str())) {
                    out.insert(j.to_string(), k.to_string());
                }
            }
        }
    }
    out
}

/// Characters the site refused (HTTP 403, a route it does not have): not asked for three hours, then once more. The player may have joined the guild since, or
/// the site was updated while TorporSync ran: it runs for weeks
#[derive(Default)]
pub struct Denied(std::collections::HashMap<String, std::time::Instant>);
impl Denied {
    pub const FOR: std::time::Duration = std::time::Duration::from_secs(3 * 3600);
    pub fn insert(&mut self, c: String) { self.0.insert(c, std::time::Instant::now()); }
    pub fn contains(&self, c: &str) -> bool { self.at(c, std::time::Instant::now()) }
    fn at(&self, c: &str, now: std::time::Instant) -> bool { self.0.get(c).is_some_and(|t| now.duration_since(*t) < Self::FOR) }
}
#[test]
fn a_refused_character_is_asked_again_after_three_hours() {
    let mut d = Denied::default();
    d.insert("Ann".into());
    let now = std::time::Instant::now();
    assert!(d.contains("Ann") && !d.contains("Bo") && d.at("Ann", now + Denied::FOR / 2) && !d.at("Ann", now + Denied::FOR));
}

/// An export without its top-level "personal" block (UI pause of the "personal" kind)
fn without_personal(j: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(j) {
        Ok(mut v) if v.get("personal").is_some_and(|p| p.get("off").is_none()) => { // { off = when }: a No, that counts
            v.as_object_mut().map(|o| o.remove("personal"));
            serde_json::to_string(&v).unwrap_or_else(|_| j.to_string())
        }
        _ => j.to_string(),
    }
}

/// Upload what is new in one SavedVariables file. Returns (characters sent, relay blob ids the site stored: the addon may drop them, see inbox::write_sync).
/// Characters in `cfg.skip_chars` are not sent; with the "personal" kind paused the personal block is left out of each export.
pub fn upload_file(api: &Api, dirs: &Dirs, path: &Path, delays: &[Duration]) -> Result<(usize, Vec<String>)> {
    let text = read_sv(path)?;
    let found = extract(&text).map_err(|e| anyhow!("the game's TorporSim.lua is not whole, the next /reload or logout writes it again ({e})"))?;
    let keys = char_keys(&text);
    let cfg = dirs.load();
    let known = dirs.load_state().uploaded;
    let mut new = vec![];
    let mut results: Vec<(String, Result<(), String>)> = vec![];
    for j in &found.chars {
        let key = keys.get(j.as_str()).cloned();
        if key.as_ref().is_some_and(|k| cfg.skip_chars.contains(k)) {
            continue;
        }
        let body = if crate::config::vetoed(&cfg, "personal") { without_personal(j) } else { j.clone() };
        let h = hash(&body);
        if known.contains(&h) {
            continue;
        }
        let s = pack("TSIM-CHAR1", &body);
        match api::retry(delays, || api.import(&s)) {
            Ok(_) => {
                new.push(h);
                results.extend(key.map(|k| (k, Ok(()))));
            }
            Err(e) => {
                dirs.log(&format!("upload failed for {}: {e}", path.file_name().unwrap().to_string_lossy()));
                results.extend(key.map(|k| (k, Err(e.to_string()))));
            }
        }
    }
    let sent = new.len();
    dirs.update_state(|st| {
        st.uploaded.extend(new);
        st.uploaded.drain(..st.uploaded.len().saturating_sub(500));
        let at = crate::status::now();
        for (k, r) in results {
            st.char_ups.insert(k, crate::config::LastRun { at, ok: r.is_ok(), n: 1, err: r.err().map(|e| e.chars().take(200).collect()), ..Default::default() });
        }
    })?;
    let mut acked = vec![];
    // RELAY_BATCH blobs a request: the server takes 20 but its body cap (1.5 MB) is below 20 full 64 KB blobs, and one oversized batch would never go through
    for batch in found.relay.chunks(RELAY_BATCH) {
        match api::retry(delays, || api.relay(batch)) {
            Ok(a) => acked.extend(a),
            Err(e) => dirs.log(&format!("relay upload failed: {e}")),
        }
    }
    Ok((sent, acked))
}

pub type Activity = (String, String, u64, String); // who, type, ts, text

/// Valid TorporSimDB.activityOut entries of one file: who 1-24 letters, known type, ts within 7 days (<= now+300), text <= 80 chars without control chars.
pub fn activity_in(text: &str, now: u64) -> Vec<Activity> {
    let mut out = vec![];
    for (_, v) in lua::parse_file(text).unwrap_or_default().iter() {
        let Some(lua::Lv::Table(items)) = v.get("activityOut") else { continue };
        for (_, e) in items {
            let (Some(who), Some(ty), Some(ts), Some(tx)) = (e.get("who").and_then(|x| x.str()), e.get("type").and_then(|x| x.str()), e.get("ts").and_then(|x| x.num()), e.get("text").and_then(|x| x.str())) else { continue };
            let ok = (1..=24).contains(&who.chars().count()) && who.chars().all(char::is_alphabetic) && ["lvl", "clear", "prof", "lfg", "loot", "chal", "cheer"].contains(&ty) && ts.fract() == 0.0 && ts >= now.saturating_sub(7 * 86400) as f64 && ts <= (now + 300) as f64 && tx.chars().count() <= 80 && !tx.chars().any(char::is_control);
            if ok {
                out.push((who.into(), ty.into(), ts as u64, tx.into()));
            }
        }
    }
    out
}

/// Dedupe on who+type+ts, newest 40.
pub fn activity_merge(mut all: Vec<Activity>) -> Vec<Activity> {
    all.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| (&a.0, &a.1).cmp(&(&b.0, &b.1))));
    all.dedup_by(|a, b| (&a.0, &a.1, a.2) == (&b.0, &b.1, b.2));
    all.truncate(40);
    all
}

/// Post the activity of all SavedVariables files unless it is what `last` says was posted already. Errors are logged, never returned.
pub fn post_activity(api: &Api, dirs: &Dirs, wow: &Path, last: &mut Option<u64>) {
    if crate::config::vetoed(&dirs.load(), "activity") { return; } // UI "Pause on this computer"
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let all = saved_variable_files(wow).iter().filter_map(|p| read_sv(p).ok()).flat_map(|t| activity_in(&t, now)).collect();
    let items = activity_merge(all);
    if items.is_empty() {
        return;
    }
    let h = hash(&format!("{items:?}"));
    if *last == Some(h) {
        return;
    }
    match api.activity(&items) {
        Ok(_) => *last = Some(h),
        Err(e) => dirs.log(&format!("activity upload failed: {e}")),
    }
}

/// Collects file-change events; a path is due once it has been quiet for `quiet` (the game writes the file in bursts).
pub struct Debounce {
    quiet: Duration,
    seen: HashMap<PathBuf, Instant>,
}

impl Debounce {
    pub fn new(quiet: Duration) -> Debounce {
        Debounce { quiet, seen: HashMap::new() }
    }
    pub fn note(&mut self, p: PathBuf, now: Instant) {
        self.seen.insert(p, now);
    }
    pub fn due(&mut self, now: Instant) -> Vec<PathBuf> {
        let ready: Vec<PathBuf> = self.seen.iter().filter(|(_, t)| now.duration_since(**t) >= self.quiet).map(|(p, _)| p.clone()).collect();
        for p in &ready {
            self.seen.remove(p);
        }
        ready
    }
    pub fn pending(&self) -> bool {
        !self.seen.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_surname_with_a_hyphen_survives_the_realm_tail() {
        for (key, name) in [("Maltahl Furyvein-PvP", "Maltahl Furyvein"), ("Ann Smith-Jones-PvP", "Ann Smith-Jones"), ("Ann Smith-Jones-RP-PvP", "Ann Smith-Jones"), ("Ann Smith-Jones-Smith-Jones", "Ann Smith-Jones"),
            ("Ann Smith-Jones-?", "Ann Smith-Jones"), ("Maltahl Furyvein-Furyvein", "Maltahl Furyvein"), ("Alt-PvP", "Alt"), ("Alt", "Alt"), ("Østen Ås-Ås", "Østen Ås"), ("Østen Åse-Hardcore", "Østen Åse")] {
            assert_eq!(name_of_key(key), name, "{key}");
        }
        for (by, name) in [("Ann Smith-Jones", "Ann Smith-Jones"), ("Ann Stone-PvE", "Ann Stone"), ("Ann Smith-Jones-RP-PvE", "Ann Smith-Jones"), ("Bo", "Bo")] { assert_eq!(short_name(by), name) }
    }

    #[test]
    fn crc_and_pack_match_the_addon() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(pack("TSIM-CHAR1", "{}"), "TSIM-CHAR1:e30=.".to_string() + &format!("{:08x}", crc32(b"{}")));
    }

    #[test]
    fn debounce_collapses_bursts() {
        let t0 = Instant::now();
        let mut d = Debounce::new(Duration::from_secs(3));
        let p = PathBuf::from("a/SavedVariables/TorporSim.lua");
        d.note(p.clone(), t0);
        d.note(p.clone(), t0 + Duration::from_secs(2)); // second write restarts the window
        assert!(d.due(t0 + Duration::from_secs(4)).is_empty());
        assert_eq!(d.due(t0 + Duration::from_secs(5)), vec![p.clone()]);
        assert!(d.due(t0 + Duration::from_secs(60)).is_empty() && !d.pending());
    }

    #[test]
    fn only_our_files() {
        let t = tempfile::tempdir().unwrap();
        let sv = t.path().join("WTF/Account/ACC/SavedVariables");
        let csv = t.path().join("WTF/Account/ACC/Realm/Char/SavedVariables");
        std::fs::create_dir_all(&sv).unwrap();
        std::fs::create_dir_all(&csv).unwrap();
        for f in [&sv, &csv] {
            std::fs::write(f.join("TorporSim.lua"), "x = 1").unwrap();
            std::fs::write(f.join("Details.lua"), "x = 1").unwrap();
        }
        let got = saved_variable_files(t.path());
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|p| is_ours(p)));
        assert!(!is_ours(&sv.join("Details.lua")) && !is_ours(&t.path().join("TorporSim.lua")));
    }

    #[test]
    fn extracts_chars_and_relay() {
        let t = r#"TorporSimDB = { ["chars"] = { ["A-R"] = { ["charJson"] = "{\"name\":\"A\"}", }, ["B-R"] = { ["charJson"] = "nope" } },
          ["relay"] = { ["inbox"] = { ["abcd1234"] = { ["t"] = 5, ["from"] = "X", ["kid"] = "kid1", ["b"] = "AAAA", }, }, }, }"#;
        let f = extract(t).unwrap();
        assert_eq!(f.chars, vec![r#"{"name":"A"}"#]);
        assert_eq!(f.relay, vec![("kid1".into(), "abcd1234".into(), "AAAA".into())]);
    }

    #[test]
    fn activity_validates_dedupes_and_caps() {
        let now = 1_000_000u64;
        let it = |w: &str, ty: &str, ts: u64, tx: &str| format!(r#"{{ ["who"] = "{w}", ["type"] = "{ty}", ["ts"] = {ts}, ["text"] = "{tx}" }}"#);
        let long = "x".repeat(81);
        let items = [
            it("Ann", "lvl", now - 10, "ok"),
            it("Ann", "lvl", now - 10, "dupe"),
            it("Åse", "clear", now - 20, "ok"),
            it("", "lvl", now - 10, "ok"),
            it(&"a".repeat(25), "lvl", now - 10, "ok"),
            it("O'Neil", "lvl", now - 10, "ok"),
            it("Bo", "pvp", now - 10, "ok"),
            it("Bo", "lvl", now - 8 * 86400, "old"),
            it("Bo", "lvl", now + 301, "future"),
            it("Bo", "lvl", now - 10, &long),
            it("Bo", "lvl", now - 10, "a\\nb"),
        ];
        let t = format!("TorporSimDB = {{ [\"activityOut\"] = {{ {} }} }}", items.join(", "));
        let got = activity_in(&t, now);
        assert_eq!(got.iter().map(|g| g.0.as_str()).collect::<Vec<_>>(), vec!["Ann", "Ann", "Åse"]);
        assert_eq!(activity_merge(got).len(), 2);
        let many: Vec<Activity> = (0..50).map(|i| ("A".into(), "lvl".into(), i, String::new())).collect();
        let m = activity_merge(many);
        assert!(m.len() == 40 && m[0].2 == 49);
    }

    #[test]
    fn guild_news_activity_types_pass() {
        let now = 1_000_000u64;
        let items: Vec<String> = ["loot", "chal", "cheer", "del"].iter().map(|ty| format!(r#"{{ ["who"] = "Ann", ["type"] = "{ty}", ["ts"] = {now}, ["text"] = "x" }}"#)).collect();
        let t = format!("TorporSimDB = {{ [\"activityOut\"] = {{ {} }} }}", items.join(", "));
        assert_eq!(activity_in(&t, now).iter().map(|g| g.1.as_str()).collect::<Vec<_>>(), vec!["loot", "chal", "cheer"]);
    }
}
