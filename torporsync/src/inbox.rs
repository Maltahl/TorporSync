//! The 60 LoadOnDemand "inbox" addons: answers are written into TorporSim_Inbox01..52, the site's news into 53..60 (live.rs); and TorporSim_Guild/Sync.lua (the syncer flag).
//! Each inbox can be loaded once per game session. The addon reads on a fixed schedule from the strip's `ts` (READS, sync-protocol
//! section 6), starting at the strip's `ib`; an answer goes into the slot of the first read that is still to come. All slots start over
//! when the addon's session id (`sid` of the strip) changes.
//! Schedules: the old addon always reads at READS and its strip has no `rs`. TorporSync advertises FAST in every inbox toc
//! (`## X-TorporSync-Reads`); an addon that finds it uses it and sends it back as `rs` in the strip, and `pick` then follows the strip's
//! `rs` (valid: `parse_reads`) instead of READS. So the strip alone decides, whatever mix of old and new addon and TorporSync is running.
use crate::{api::Answer, config::{Ask, State}, fsx};
use anyhow::Result;
use std::{fs, path::{Path, PathBuf}};

pub const SLOTS: u8 = 60;
/// The last slot for answers (addon/TorporSim/John.lua J.SLOTS)
pub const ANSWERS: u8 = 52;
/// Seconds after the strip's `ts` at which the addon reads slot ib, ib+1, ib+2, ib+3 (addon/TorporSim/John.lua J.SCHEDULE).
pub const READS: [u64; 4] = [3, 12, 30, 75];
/// The denser schedule advertised in the tocs (a newer addon uses it and says so with `rs` in its strip).
pub const FAST: [u64; 9] = [2, 4, 7, 11, 16, 23, 33, 50, 75];
/// `"2,4,7"` -> the schedule when it is strictly increasing, at most 12 numbers within 1..=120 (same rules as John.lua J.ParseReads).
pub fn parse_reads(s: &str) -> Option<Vec<u64>> {
    let v = s.split(',').map(|x| x.trim().bytes().all(|b| b.is_ascii_digit()).then(|| x.trim().parse::<u64>().ok()).flatten()).collect::<Option<Vec<_>>>()?;
    (!v.is_empty() && v.len() <= 12 && v[0] >= 1 && v[v.len() - 1] <= 120 && v.windows(2).all(|w| w[0] < w[1])).then_some(v)
}
/// An answer must be on disk this long before the read that is to find it.
const SAFETY: f64 = 1.5;
const INTERFACE: &str = "16001";
/// TorporSim.toc's IconTexture: the addon list shows it instead of a red ? (`## Group: TorporSim` and `## Dependencies: TorporSim` nest the inboxes under TorporSim;
/// only TorporSim's John.lua ever loads an inbox, so the dependency is always met when one loads).
const ICON: &str = r"Interface\AddOns\TorporSim\Media\torporsim_icon";

pub fn slot_name(n: u8) -> String {
    format!("TorporSim_Inbox{n:02}")
}
pub(crate) fn slot_file(addons: &Path, n: u8) -> PathBuf {
    addons.join(slot_name(n)).join("Inbox.lua")
}
fn empty(n: u8) -> String {
    format!("-- TorporSync inbox {n:02}: empty\n")
}

pub fn lua_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            c if (c as u32) < 32 => o.push_str(&format!("\\{:03}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn toc(n: u8) -> String {
    let fast: Vec<String> = FAST.iter().map(u64::to_string).collect();
    format!("## Interface: {INTERFACE}\n## Title: TorporSim Inbox {n:02}\n## Group: TorporSim\n## IconTexture: {ICON}\n## Notes: Written by TorporSync; brings John's answers and the guild site's news into the game.\n## Dependencies: TorporSim\n## LoadOnDemand: 1\n## X-License: GPL-3.0-or-later\n## X-TorporSync-Reads: {}\n\nInbox.lua\n", fast.join(","))
}

/// toc + empty Inbox.lua for every slot. A toc is rewritten (atomically) when it differs; existing Inbox.lua files are left alone.
pub fn install(addons: &Path) -> Result<()> {
    for n in 1..=SLOTS {
        let d = addons.join(slot_name(n));
        fs::create_dir_all(&d)?;
        let tp = d.join(format!("{}.toc", slot_name(n)));
        if fs::read_to_string(&tp).ok().as_deref() != Some(&toc(n)) {
            fsx::write_atomic(&tp, toc(n).as_bytes())?;
        }
        if !d.join("Inbox.lua").exists() {
            fsx::write_atomic(&d.join("Inbox.lua"), empty(n).as_bytes())?;
        }
    }
    Ok(())
}

/// TorporSim_Guild/Sync.lua (sync-protocol section 1): `TorporSimSync = { syncer = true, ts = <now>, acked = { "<kid>.<bid>", ... } }`.
/// Skipped when TorporSim_Guild is not installed yet (down-sync writes it after laying the folder down).
pub fn write_sync(addons: &Path, new_acked: &[String]) -> Result<()> {
    write_sync_with(addons, new_acked, None)
}
/// `updates`: Some = the freshly fetched signed payloads (already `api::update_ok`; re-checked here), None = keep what the file has.
pub fn write_sync_with(addons: &Path, new_acked: &[String], updates: Option<&[String]>) -> Result<()> {
    write_sync_lists(addons, new_acked, updates, None, None)
}
/// ... and `lists`: Some = the member's own lists just fetched (mylists::clean), None = keep the file's (when mylists::ok).
/// ... and `me`: Some = the member's playstyle + mount goal ticks just fetched (me::clean), None = keep the file's (when me::ok).
pub fn write_sync_lists(addons: &Path, new_acked: &[String], updates: Option<&[String]>, lists: Option<&str>, me: Option<&str>) -> Result<()> {
    let d = addons.join(crate::down::ADDON);
    if !d.is_dir() {
        return Ok(());
    }
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(()); // the file is read, changed and written: two threads at once would lose an `acked`
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut acked: Vec<String> = vec![];
    let mut kept: Vec<String> = vec![];
    let mut kept_lists: Option<String> = None;
    let mut kept_me: Option<String> = None;
    if let Ok(t) = fs::read_to_string(d.join("Sync.lua"))
        && let Ok(v) = crate::lua::parse_file(&t)
    {
        let strs = |k: &str| match v.first().and_then(|(_, v)| v.get(k)) {
            Some(crate::lua::Lv::Table(a)) => a.iter().filter_map(|(_, x)| x.str().map(String::from)).collect(),
            _ => vec![],
        };
        acked = strs("acked");
        kept = strs("updates");
        kept_lists = v.first().and_then(|(_, v)| v.get("lists")).and_then(|x| x.str()).filter(|s| crate::mylists::ok(s)).map(String::from);
        kept_me = v.first().and_then(|(_, v)| v.get("me")).and_then(|x| x.str()).filter(|s| crate::me::ok(s)).map(String::from);
    }
    let lists = lists.filter(|s| crate::mylists::ok(s)).map(String::from).or(kept_lists);
    let me = me.filter(|s| crate::me::ok(s)).map(String::from).or(kept_me);
    let ups: Vec<String> = match updates {
        Some(u) => u.iter().filter(|p| crate::api::update_ok(p)).take(crate::api::MAX_UPDATES).cloned().collect(),
        None => kept.into_iter().filter(|p| crate::api::update_ok(p)).collect(),
    };
    // relay `<kid>.<bid>`, order outbox `o.<oid>` / `x.<oid>.<reason>` (orders.rs)
    for a in new_acked.iter().filter(|a| a.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')) {
        if !acked.contains(a) {
            acked.push(a.clone());
        }
    }
    acked.drain(..acked.len().saturating_sub(100));
    let list: Vec<String> = acked.iter().map(|a| lua_str(a)).collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let lists = lists.map(|l| format!(", lists = {}", lua_str(&l))).unwrap_or_default();
    let me = me.map(|m| format!(", me = {}", lua_str(&m))).unwrap_or_default();
    fsx::write_atomic(&d.join("Sync.lua"), format!("TorporSimSync = {{ syncer = true, ts = {now}, acked = {{ {} }}, updates = {{ {} }}{lists}{me} }}\n", list.join(", "), ups.iter().map(|u| lua_str(u)).collect::<Vec<_>>().join(", ")).as_bytes())
}

/// A new game session: forget used inbox slots and blank their files, so a stale answer can never be loaded.
pub fn observe_session(addons: &Path, st: &mut State, sid: &str) -> Result<bool> {
    if st.session.as_deref() == Some(sid) {
        return Ok(false);
    }
    st.asks.clear();
    for n in std::mem::take(&mut st.used_slots).into_iter().filter(|n| *n <= ANSWERS) { // 0.6 used all 60
        if addons.join(slot_name(n)).is_dir() {
            fsx::write_atomic(&slot_file(addons, n), empty(n).as_bytes())?;
        }
    }
    // voice_used is kept: the client caches a sound after its first play, so a /reload (new session) must not reuse a slot
    st.session = Some(sid.into());
    Ok(true)
}

/// Remember a question's read schedule (from its strip) until its answer comes. `ib` outside 1..=ANSWERS is ignored.
/// `reads`: the strip's `rs` schedule (empty: the old READS).
pub fn note_ask(st: &mut State, id: &str, ib: u8, ts: u64, reads: Vec<u64>) {
    if (1..=ANSWERS).contains(&ib) {
        st.asks.retain(|k| k.id != id);
        st.asks.push(Ask { id: id.into(), ib, ts, reads });
        st.asks.drain(..st.asks.len().saturating_sub(20));
    }
}

/// The slot of the first read at ts + reads[k] that is at least SAFETY seconds after `a` (when the answer is on disk, unix seconds).
/// `reads` empty: the old READS.
pub fn pick(ib: u8, ts: u64, reads: &[u64], a: f64) -> Option<u8> {
    let k = (if reads.is_empty() { &READS[..] } else { reads }).iter().position(|r| ts.saturating_add(*r) as f64 >= a + SAFETY)?;
    ib.checked_add(k as u8).filter(|n| *n <= ANSWERS)
}

use crate::api::{Pin, ToolCall};
pub const MAX_PINS: usize = 30;
/// tool calls per answer (addon Tools.lua T.CALLS_MAX)
pub const MAX_TOOLS: usize = 5;

/// `{ name = "x.y", args = { k = v } }`: only `module.verb` names, identifier keys and scalar values (the addon validates the rest)
fn tool_lua(c: &ToolCall) -> Option<String> {
    let (m, v) = c.name.split_once('.')?;
    let ok_name = !m.is_empty() && m.bytes().all(|b| b.is_ascii_lowercase()) && !v.is_empty() && v.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if !ok_name || c.name.len() > 40 {
        return None;
    }
    // keys are written as ["k"]: a Lua keyword (`end`, `and`, ...) as a bare key would break the whole inbox file
    let args: Vec<String> = c.args.iter().filter(|(k, _)| k.len() <= 24 && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && k.bytes().next().is_some_and(|b| !b.is_ascii_digit()))
        .filter_map(|(k, v)| match v {
            serde_json::Value::String(s) => Some(lua_str(&s.chars().take(200).collect::<String>())),
            serde_json::Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|_| n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }.map(|v| format!("[{}] = {v}", lua_str(k)))).take(8).collect();
    Some(format!("{{ name = {}, args = {{ {} }} }}", lua_str(&c.name), args.join(", ")))
}
const KINDS: [&str; 8] = ["pickup", "objective", "turnin", "travel", "hearth", "train", "entrance", "boss"];

/// a pin needs a place (zone name or map id) and finite coordinates inside the map
fn pin_ok(p: &Pin) -> bool {
    (!p.zone.is_empty() || p.map.is_some_and(|m| m > 0)) && (0.0..=100.0).contains(&p.x) && (0.0..=100.0).contains(&p.y)
}

/// n (1-30) and kind (known list) are written only when valid, so a bad value degrades to a plain point
fn pin_lua(p: &Pin) -> String {
    let mut s = format!("{{ zone = {}, x = {}, y = {}, label = {}", lua_str(&p.zone), p.x, p.y, lua_str(&p.label));
    if let Some(n) = p.n.filter(|n| (1..=MAX_PINS as i64).contains(n)) {
        s.push_str(&format!(", n = {n}"));
    }
    if let Some(k) = p.kind.as_deref().filter(|k| KINDS.contains(k)) {
        s.push_str(&format!(", kind = {}", lua_str(k)));
    }
    if let Some(m) = p.map.filter(|m| *m > 0) {
        s.push_str(&format!(", map = {m}"));
    }
    s.push_str(" }");
    s
}

/// Write the answer into the inbox the addon will read next after `now` (see `pick`). `voice = "slotNN"` goes in the entry when the
/// answer was spoken into that voice slot. None: unknown question, or every read has passed or is out of slots (the answer is dropped).
pub fn deliver_with(addons: &Path, st: &mut State, a: &Answer, voice: Option<u8>, now: f64) -> Result<Option<u8>> {
    let Some(n) = st.asks.iter().find(|k| k.id == a.id).and_then(|k| pick(k.ib, k.ts, &k.reads, now)) else { return Ok(None) };
    if !addons.join(slot_name(n)).is_dir() {
        install(addons)?;
    }
    let mut t = format!("{} = {{ id = {}, ts = {}, text = {}", slot_name(n).replace("TorporSim_Inbox", "TorporSimInbox"), lua_str(&a.id), a.ts, lua_str(&a.text));
    if let Some(g) = &a.guide {
        t.push_str(&format!(", guide = {}", lua_str(g)));
    }
    if let Some(c) = &a.copy {
        t.push_str(&format!(", copy = {}", lua_str(c)));
    }
    let pins: Vec<String> = a.pins.iter().filter(|p| pin_ok(p)).take(MAX_PINS).map(pin_lua).collect();
    if !pins.is_empty() {
        t.push_str(&format!(", pins = {{ {} }}", pins.join(", ")));
    }
    let tools: Vec<String> = a.tools.iter().filter_map(tool_lua).take(MAX_TOOLS).collect();
    if !tools.is_empty() {
        t.push_str(&format!(", tools = {{ {} }}", tools.join(", ")));
    }
    if let Some(v) = voice {
        t.push_str(&format!(", voice = \"slot{v:02}\""));
    }
    t.push_str(" }\n");
    fsx::write_atomic(&slot_file(addons, n), t.as_bytes())?;
    if !st.used_slots.contains(&n) {
        st.used_slots.push(n);
    }
    st.asks.retain(|k| k.id != a.id);
    Ok(Some(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Pin;
    fn ans(id: &str) -> Answer {
        Answer { id: id.into(), ts: 1700000000, text: "Go to \"Booty Bay\"\nline2 \\ ü".into(), guide: Some("TSIM-GUIDE1:abc.00".into()), ..Default::default() }
    }
    #[test]
    fn answers_go_to_the_slot_of_the_first_read_still_to_come() {
        let (ib, ts) = (4u8, 1_700_000_000u64);
        let at = |d: f64| pick(ib, ts, &[], ts as f64 + d);
        assert_eq!([at(1.0), at(7.0), at(20.0), at(40.0), at(80.0)], [Some(4), Some(5), Some(6), Some(7), None]);
        // safety: the read at ts+3 needs the answer on disk by ts+1.5; a hair later goes to the next read; a read that has passed never gets one
        assert_eq!(at(1.5), Some(4));
        assert_eq!(at(1.51), Some(5));
        assert_eq!(at(3.0), Some(5));
        assert_eq!(at(10.5), Some(5));
        assert_eq!(at(10.51), Some(6));
        assert_eq!(at(73.5), Some(7));
        assert_eq!(at(73.51), None);
        assert_eq!(pick(51, ts, &[], ts as f64 + 7.0), Some(52));
        assert_eq!(pick(52, ts, &[], ts as f64 + 7.0), None, "slot 53 is not for answers");
    }
    #[test]
    fn answers_stay_out_of_the_live_slots() {
        // an addon before 4.29.0 counts to 60; 53..60 carry the site's news now (live.rs)
        let ts = 1_700_000_000u64;
        assert_eq!(pick(ANSWERS, ts, &[], ts as f64), Some(52));
        assert_eq!(pick(ANSWERS, ts, &[], ts as f64 + 5.0), None);
        let mut st = State::default();
        note_ask(&mut st, "late", ANSWERS + 1, ts, vec![]);
        assert!(st.asks.is_empty());
    }
    #[test]
    fn schedule_matrix_old_and_new_addon_and_torporsync() {
        let (ib, ts) = (4u8, 1_700_000_000u64);
        let a = ts as f64 + 4.2;
        // old addon (strip without rs) + new TorporSync: old schedule; ready at ts+4.2 waits for the ts+12 read
        let t = tempfile::tempdir().unwrap();
        let mut st = State::default();
        let sched = |j: &str| crate::strip::parse_schedule(j).unwrap();
        let (i, s, r) = sched(&format!(r#"{{"q":"x","ib":{ib},"ts":{ts}}}"#));
        note_ask(&mut st, "old", i, s, r);
        assert_eq!(deliver_with(t.path(), &mut st, &ans("old"), None, a).unwrap(), Some(5));
        // new addon + new TorporSync: FAST; ts+4.2 lands in the ts+7 read (third: slot ib+2)
        let (i, s, r) = sched(&format!(r#"{{"q":"x","ib":{ib},"ts":{ts},"rs":"2,4,7,11,16,23,33,50,75"}}"#));
        assert_eq!(r, FAST);
        note_ask(&mut st, "new", i, s, r);
        assert_eq!(deliver_with(t.path(), &mut st, &ans("new"), None, a).unwrap(), Some(6));
        // invalid rs: the old schedule
        for bad in ["+5", "-1", "1 2", "", "0,5", "5,5", "9,3", "1,2,3,4,5,6,7,8,9,10,11,12,13", "1,121", "a,b", "2,"] {
            assert_eq!(parse_reads(bad), None, "{bad}");
            let (i, s, r) = sched(&format!(r#"{{"ib":{ib},"ts":{ts},"rs":"{bad}"}}"#));
            note_ask(&mut st, "bad", i, s, r);
            assert_eq!(deliver_with(t.path(), &mut st, &ans("bad"), None, a).unwrap(), Some(5), "{bad}");
        }
        assert_eq!(parse_reads(" 1 , 20 "), Some(vec![1, 20]));
        assert_eq!(pick(1, u64::MAX, &[], 5.0), Some(1), "no overflow panic");
        assert_eq!(parse_reads("1,120"), Some(vec![1, 120]));
        // an old state file (asks without reads) still loads and means the old schedule
        let old: State = serde_json::from_str(r#"{"uploaded":[],"session":null,"used_slots":[],"asks":[{"id":"z","ib":2,"ts":5}]}"#).unwrap();
        assert!(old.asks[0].reads.is_empty());
    }
    #[test]
    fn install_advertises_the_fast_schedule_and_rewrites_an_old_toc() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("TorporSim_Inbox01/TorporSim_Inbox01.toc");
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, "## Interface: 16001\n## Title: TorporSim Inbox 01\n## LoadOnDemand: 1\n\nInbox.lua\n").unwrap();
        install(t.path()).unwrap();
        let toc1 = fs::read_to_string(&f).unwrap();
        assert!(toc1.contains("## X-TorporSync-Reads: 2,4,7,11,16,23,33,50,75\n"), "{toc1}");
        assert!(!f.with_extension("toc.tmp").exists());
        install(t.path()).unwrap();
        assert_eq!(fs::read_to_string(&f).unwrap(), toc1);
    }
    #[test]
    fn install_groups_existing_inboxes_under_torporsim_with_its_icon() {
        // a 4.20.1 user's inboxes: top-level lines with a red ? in the addon list; the next run's install fixes every toc, keeps answers
        let t = tempfile::tempdir().unwrap();
        let d = t.path().join("TorporSim_Inbox07");
        fs::create_dir_all(&d).unwrap();
        let old = "## Interface: 16001\n## Title: TorporSim Inbox 07\n## Notes: Written by TorporSync; carries one John answer into the game.\n## LoadOnDemand: 1\n## X-License: GPL-3.0-or-later\n## X-TorporSync-Reads: 2,4,7,11,16,23,33,50,75\n\nInbox.lua\n";
        fs::write(d.join("TorporSim_Inbox07.toc"), old).unwrap();
        fs::write(d.join("Inbox.lua"), "TorporSimInbox07 = { id = \"q\" }\n").unwrap();
        install(t.path()).unwrap();
        let main = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../addon/TorporSim/TorporSim.toc")).unwrap();
        let icon = main.lines().find_map(|l| l.strip_prefix("## IconTexture: ")).unwrap();
        for n in 1..=SLOTS {
            let toc = fs::read_to_string(t.path().join(slot_name(n)).join(format!("{}.toc", slot_name(n)))).unwrap();
            assert!(toc.contains("\n## Group: TorporSim\n"), "{toc}");
            assert!(toc.contains("\n## Dependencies: TorporSim\n"), "the nesting Forever's list is known to honour (like TorporSim_Data): {toc}");
            assert!(toc.contains(&format!("\n## IconTexture: {icon}\n")), "{toc}");
        }
        assert_eq!(fs::read_to_string(d.join("Inbox.lua")).unwrap(), "TorporSimInbox07 = { id = \"q\" }\n", "a pending answer is left alone");
    }
    #[test]
    fn deliver_uses_the_strips_schedule_and_resets_on_new_session() {
        let t = tempfile::tempdir().unwrap();
        let ad = t.path();
        let mut st = State::default();
        let ts = 1_700_000_000u64;
        assert!(observe_session(ad, &mut st, "s1").unwrap());
        assert!(!observe_session(ad, &mut st, "s1").unwrap());
        note_ask(&mut st, "a", 3, ts, vec![]);
        note_ask(&mut st, "b", 61, ts, vec![]); // not a slot: ignored
        assert_eq!(st.asks.len(), 1);
        assert_eq!(deliver_with(ad, &mut st, &ans("b"), None, ts as f64).unwrap(), None, "unknown question");
        assert_eq!(deliver_with(ad, &mut st, &ans("a"), None, ts as f64 + 1.0).unwrap(), Some(3));
        assert!(st.asks.is_empty());
        note_ask(&mut st, "a", 4, ts, vec![]);
        assert_eq!(deliver_with(ad, &mut st, &ans("a"), None, ts as f64 + 90.0).unwrap(), None, "every read has passed");
        assert_eq!(st.used_slots, vec![3]);
        note_ask(&mut st, "c", 5, ts, vec![]);
        assert_eq!(deliver_with(ad, &mut st, &ans("c"), None, ts as f64 + 7.0).unwrap(), Some(6));
        let f = fs::read_to_string(ad.join("TorporSim_Inbox06/Inbox.lua")).unwrap();
        assert!(f.starts_with("TorporSimInbox06 = { id = \"c\", ts = 1700000000, text = \"Go to \\\"Booty Bay\\\"\\nline2 \\\\ ü\", guide = \"TSIM-GUIDE1:abc.00\" }"), "{f}");
        // the file parses back with our own reader
        let v = crate::lua::parse_file(&f).unwrap();
        assert_eq!(v[0].1.get("text").unwrap().str(), Some("Go to \"Booty Bay\"\nline2 \\ ü"));
        // /way line and map points pass through to the entry (the addon marks them)
        note_ask(&mut st, "p", 9, ts, vec![]);
        let rich = Answer { copy: Some("/way Stranglethorn Vale 27.0 77.1".into()), pins: vec![Pin { zone: "Stranglethorn Vale".into(), x: 27.0, y: 77.1, label: "Bloodscalp \"Troll\"".into(), ..Default::default() }], ..ans("p") };
        assert_eq!(deliver_with(ad, &mut st, &rich, None, ts as f64).unwrap(), Some(9));
        let f = fs::read_to_string(ad.join("TorporSim_Inbox09/Inbox.lua")).unwrap();
        let v = crate::lua::parse_file(&f).unwrap();
        assert_eq!(v[0].1.get("copy").unwrap().str(), Some("/way Stranglethorn Vale 27.0 77.1"));
        assert!(f.contains("pins = { { zone = \"Stranglethorn Vale\", x = 27, y = 77.1, label = \"Bloodscalp \\\"Troll\\\"\" } }"), "{f}");
        // route pins: n/kind/map validated, up to 30, bad values dropped, unplaceable pins skipped
        note_ask(&mut st, "r", 9, ts, vec![]);
        let mk = |i: i64| Pin { zone: "Elwynn Forest".into(), x: 1.5, y: 2.0, label: format!("{i}. x"), n: Some(i), kind: Some("pickup".into()), map: None };
        let mut pins: Vec<Pin> = (1..=35).map(mk).collect();
        pins[1].n = Some(31);
        pins[2].kind = Some("bogus".into());
        pins[3].zone = String::new();
        pins[4].zone = String::new();
        pins[4].map = Some(1429);
        let route = Answer { pins, ..ans("r") };
        assert_eq!(deliver_with(ad, &mut st, &route, None, ts as f64).unwrap(), Some(9));
        let f = fs::read_to_string(ad.join("TorporSim_Inbox09/Inbox.lua")).unwrap();
        let v = crate::lua::parse_file(&f).unwrap();
        assert_eq!(f.matches("label =").count(), 30, "30 of 34 placeable pins");
        assert!(f.contains("label = \"2. x\", kind = \"pickup\" }"), "n=31 dropped: {f}");
        assert!(f.contains("label = \"3. x\", n = 3 }"), "bad kind dropped: {f}");
        assert!(f.contains("x = 1.5, y = 2, label = \"5. x\", n = 5, kind = \"pickup\", map = 1429 }"), "{f}");
        assert!(!f.contains("\"4. x\""), "no zone and no map: skipped");
        assert!(v[0].1.get("pins").is_some());
        note_ask(&mut st, "d", 1, ts, vec![]);
        assert!(observe_session(ad, &mut st, "s2").unwrap());
        assert_eq!((st.used_slots.clone(), st.asks.len()), (vec![], 0));
        assert!(fs::read_to_string(ad.join("TorporSim_Inbox06/Inbox.lua")).unwrap().contains("empty"));
        // voice slots are NOT given back with a new session (client caches played sounds); an entry names its slot
        st.voice_used = vec![1, 2];
        assert!(observe_session(ad, &mut st, "s3").unwrap());
        assert_eq!(st.voice_used, vec![1, 2]);
        note_ask(&mut st, "e", 1, ts, vec![]);
        deliver_with(ad, &mut st, &ans("e"), Some(7), ts as f64).unwrap();
        let f = fs::read_to_string(ad.join("TorporSim_Inbox01/Inbox.lua")).unwrap();
        assert!(f.contains("guide = \"TSIM-GUIDE1:abc.00\", voice = \"slot07\" }"), "{f}");
        assert_eq!(crate::lua::parse_file(&f).unwrap()[0].1.get("voice").unwrap().str(), Some("slot07"));
    }
    #[test]
    fn tool_args_with_lua_keyword_or_empty_keys_keep_the_file_loadable() {
        // `{ end = 1 }` is a Lua syntax error that loses the whole answer; an empty key must not panic
        let mut args = serde_json::Map::new();
        args.insert("end".into(), serde_json::json!(1));
        args.insert("".into(), serde_json::json!(2));
        let s = tool_lua(&ToolCall { name: "x.y".into(), args }).unwrap();
        assert!(!s.contains(" end = ") && s.contains("[\"end\"] = 1") && !s.contains("[\"\"]"), "{s}");
    }
    #[test]
    fn tool_calls_pass_through_as_lua_tables() {
        // F300: John's tool calls reach the addon (Tools.lua validates them); only well-named calls with scalar args, at most MAX_TOOLS
        let t = tempfile::tempdir().unwrap();
        let ad = t.path();
        let mut st = State::default();
        let ts = 1700000000;
        note_ask(&mut st, "t", 1, ts, vec![]);
        let call = |v: serde_json::Value| serde_json::from_value::<ToolCall>(v).unwrap();
        let mut tools = vec![
            call(serde_json::json!({ "name": "market.price", "args": { "item": 2589 } })),
            call(serde_json::json!({ "name": "way.set", "args": { "zone": "Elwynn \"Forest\"", "x": 41.5, "y": 65, "on": true, "deep": { "a": 1 }, "bad key": 1 } })),
            call(serde_json::json!({ "name": "Bad Name; os.exit()" })),
            call(serde_json::json!({ "name": "guide.open" })),
        ];
        for _ in 0..10 { tools.push(call(serde_json::json!({ "name": "tools.list" }))); }
        let a = Answer { tools, ..ans("t") };
        deliver_with(ad, &mut st, &a, None, ts as f64).unwrap();
        let f = fs::read_to_string(ad.join("TorporSim_Inbox01/Inbox.lua")).unwrap();
        assert!(f.contains("tools = { { name = \"market.price\", args = { [\"item\"] = 2589 } }, { name = \"way.set\", args = { "), "{f}");
        assert!(f.contains("[\"zone\"] = \"Elwynn \\\"Forest\\\"\"") && f.contains("[\"x\"] = 41.5") && f.contains("[\"on\"] = true"), "{f}");
        assert!(!f.contains("deep") && !f.contains("bad key") && !f.contains("Bad Name"), "nested args, bad keys and bad names dropped: {f}");
        assert_eq!(f.matches("name = ").count(), MAX_TOOLS, "{f}");
        let v = crate::lua::parse_file(&f).unwrap();
        assert!(v[0].1.get("tools").is_some());
        // an answer without tools writes no tools field (old addons read the same entry)
        note_ask(&mut st, "u", 2, ts, vec![]);
        deliver_with(ad, &mut st, &ans("u"), None, ts as f64).unwrap();
        assert!(!fs::read_to_string(ad.join("TorporSim_Inbox02/Inbox.lua")).unwrap().contains("tools"));
    }
    #[test]
    fn install_lays_down_60_and_sync_flag() {
        let t = tempfile::tempdir().unwrap();
        install(t.path()).unwrap();
        let toc = fs::read_to_string(t.path().join("TorporSim_Inbox60/TorporSim_Inbox60.toc")).unwrap();
        assert!(toc.contains("## LoadOnDemand: 1") && toc.contains("Inbox.lua"));
        assert!(t.path().join("TorporSim_Inbox01/Inbox.lua").is_file());
        write_sync(t.path(), &["abcd1234".into()]).unwrap(); // no guild addon yet: nothing written
        assert!(!t.path().join("TorporSim_Guild").exists());
        fs::create_dir(t.path().join("TorporSim_Guild")).unwrap();
        write_sync(t.path(), &["abcd1234".into()]).unwrap();
        write_sync(t.path(), &["abcd1234".into(), "zz99".into(), "bad id\"".into()]).unwrap();
        let s = fs::read_to_string(t.path().join("TorporSim_Guild/Sync.lua")).unwrap();
        let v = crate::lua::parse_file(&s).unwrap();
        assert_eq!(v[0].0, "TorporSimSync");
        assert_eq!(v[0].1.get("syncer"), Some(&crate::lua::Lv::Bool(true)));
        assert!(v[0].1.get("ts").unwrap().num().unwrap() > 1.7e9);
        assert!(s.contains("acked = { \"abcd1234\", \"zz99\" }"));
    }
    #[test]
    fn sync_me_written_kept_and_dropped_when_hand_edited() {
        let t = tempfile::tempdir().unwrap();
        let g = t.path().join("TorporSim_Guild");
        fs::create_dir(&g).unwrap();
        let m = crate::me::clean(&serde_json::json!({ "at": 1_800_000_000, "style": "hardcore", "reason": "x", "level": 60,
            "goals": { "mount": { "have": true }, "epic": { "have": false } } })).unwrap();
        write_sync_lists(t.path(), &[], None, None, Some(&m)).unwrap();
        write_sync(t.path(), &[]).unwrap(); // a rewrite without a fresh me keeps the file's
        let s = fs::read_to_string(g.join("Sync.lua")).unwrap();
        let v = crate::lua::parse_file(&s).unwrap();
        assert_eq!(v[0].1.get("me").and_then(|x| x.str()), Some(m.as_str()), "{s}");
        // a hand-edited me string that is not ours is dropped on the next rewrite
        let evil = m.replace("\"style\"", "\"evil\":true,\"style\"").replace('"', "\\\"");
        fs::write(g.join("Sync.lua"), format!("TorporSimSync = {{ syncer = true, ts = 1, acked = {{}}, updates = {{}}, me = \"{evil}\" }}")).unwrap();
        write_sync(t.path(), &[]).unwrap();
        let v2 = crate::lua::parse_file(&fs::read_to_string(g.join("Sync.lua")).unwrap()).unwrap();
        assert!(v2[0].1.get("me").is_none(), "a hand-edited me string is dropped");
    }
    #[test]
    fn sync_updates_written_kept_and_filtered() {
        let t = tempfile::tempdir().unwrap();
        let g = t.path().join("TorporSim_Guild");
        fs::create_dir(&g).unwrap();
        let (a, b) = ("0123456789abcdef.aaa.bbb".to_string(), "fedcba9876543210.c-_.d-_".to_string());
        let read = || {
            let s = fs::read_to_string(g.join("Sync.lua")).unwrap();
            let v = crate::lua::parse_file(&s).unwrap();
            let u = match v[0].1.get("updates") {
                Some(crate::lua::Lv::Table(x)) => x.iter().filter_map(|(_, x)| x.str().map(String::from)).collect::<Vec<_>>(),
                _ => panic!("no updates: {s}"),
            };
            (s, u)
        };
        let evil = "0123456789abcdef.a\"]].b".to_string();
        write_sync_with(t.path(), &["k1.b1".into()], Some(&[a.clone(), evil, b.clone()])).unwrap();
        let (s, u) = read();
        assert_eq!(u, vec![a.clone(), b.clone()]);
        assert!(s.contains("acked = { \"k1.b1\" }"), "{s}");
        // fetch failed / not due: None keeps the old updates and the acked list
        write_sync_with(t.path(), &["k2.b2".into()], None).unwrap();
        write_sync(t.path(), &[]).unwrap();
        let (s, u) = read();
        assert_eq!(u, vec![a, b]);
        assert!(s.contains("\"k1.b1\", \"k2.b2\""), "{s}");
        // an empty fresh list does clear them
        write_sync_with(t.path(), &[], Some(&[])).unwrap();
        assert!(read().1.is_empty());
    }
}
