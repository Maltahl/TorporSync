//! Guild master price history.
//! Up: a member who said yes to price sharing (`TorporSimDB.comms.consent.prices == true`, Consent.lua kind "prices") has their PriceHistory
//! (`TorporSimDB.ph.ah["<realm>-<AH>"][itemId] = { r = raw, d = daily }`, base-36 strings, addon PriceHistory.lua) uploaded as deltas since the
//! last upload (`state.json price_marks`, per book: newest raw `at` and daily `day` sent) to `POST /api/sync/prices`. Points marked imported
//! (",i": the owner's Blackthornes scans) are never sent. A key without a realm ("-Alliance") goes up as the account's home realm (`realm_of`); a book the
//! site refuses as another realm's goes up again only with what is new in it.
//! Down: `GET /api/sync/prices/master` -> `AddOns/TorporSim_Guild/PriceMaster.lua` (`TorporSimPriceMaster = { v, at, realm, ah = { Alliance = { [id] = "<daily>" } } }`,
//! the same daily string format the addon parses), a copy kept in the data dir to put back after a guild-addon replace. The master's `bnet` (the
//! Blizzard AH feed: Alliance and Blackwater, "min,median,qty,m3,m14" base 36 per item) goes in as `bnet = { at, realm, ah }` (addon PriceHistory.Blizzard).
//! Its current prices also come by themselves, `GET /api/sync/prices/now` -> `PriceNow.lua` (0.7.0: every ten minutes and after every /reload, when the site has newer ones; the
//! master with the history stays at six hours). They are the site's, never the player's scan: nothing in this file sends them back up.
//! Ladders (owner 2026-12-09, same consent): the last scan's listing ladder per AH (`TorporSimDB.ah["<realm>-<AH>"].dist`, addon AH.lua: the 8 cheapest
//! distinct unit buyouts with their quantity) go to `POST /api/sync/ah-ladder` once per scan (`price_marks["...|ladder"].raw` = the scan's `at`).
//! Other addons (F192, imports.rs): the same consenting account's Auctionator / TSM (own accounting) / Blackthornes SavedVariables go up as daily
//! rows with `src`, marks `"<file>|<realm>|<AH>|<src>"`.
use crate::{api::Api, config::Dirs, fsx, inbox::lua_str, lua, up};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{collections::HashMap, path::Path};

pub const AHS: [&str; 3] = ["Alliance", "Horde", "Neutral"];
pub const FILE: &str = "PriceMaster.lua";
pub const NOW: &str = "PriceNow.lua";
/// Rows of each kind a request. The site's proxy refuses a body over 1,000,000 bytes; a raw and a daily row are at most 118 bytes together.
pub const CHUNK: usize = 6000;
const KEEP_DAYS: i64 = 14; // the server's raw window (whole days) and history window
const HISTORY_DAYS: i64 = 400;
const PRICE: i64 = 10_000_000_000;
const MAX_BYTES: usize = 32 << 20; // a master bigger than this is refused (0.6.5: 8 MiB, and the server stays under that)
pub const TIERS: usize = 8; // the server's ladder cap (the addon's DIST_N)
const LADDER_ITEMS: usize = 20000;
const LADDER_PART: usize = 5000; // items a request, at most 171 bytes each (the server adds up the parts of one scan time)
const HIST_LEN: usize = 4096; // one item's days or points: the server thins both to some 100 rows of at most 28 characters

#[derive(Debug, Default, PartialEq)]
pub struct Book {
    pub realm: String,
    pub ah: String,
    pub raw: Vec<[i64; 5]>,   // itemId, at, min, median, qty
    pub daily: Vec<[i64; 7]>, // itemId, day, min, avg, max, qty, n
}

/// The last scan of one auction house: `items` = [itemId, price1, qty1, ...] (prices strictly rising, <= TIERS pairs)
#[derive(Debug, Default, PartialEq)]
pub struct Ladder {
    pub realm: String,
    pub ah: String,
    pub at: i64,
    pub items: Vec<Vec<i64>>,
}

/// TorporSimDB.ah -> ladders; rows hold the server's bounds (a damaged row is dropped, a long one cut to TIERS).
fn ladders(ah: &lua::Lv) -> Vec<Ladder> {
    let lua::Lv::Table(ah) = ah else { return vec![] };
    let mut out = vec![];
    for (k, st) in ah {
        let lua::Lv::Str(key) = k else { continue };
        let Some((realm, a)) = key.rsplit_once('-') else { continue };
        let (Some(at), Some(lua::Lv::Table(dist))) = (st.get("at").and_then(|x| x.num()), st.get("dist")) else { continue };
        // a browse scan (no getAll answer: one bucket per item, maybe one page) is no ladder; the addon marks full scans
        if !AHS.contains(&a) || realm.len() > 64 || at < 1.0 || st.get("full") != Some(&lua::Lv::Bool(true)) { continue }
        let mut l = Ladder { realm: realm.into(), ah: a.into(), at: at as i64, items: vec![] };
        for (id, d) in dist {
            let (Some(id), lua::Lv::Table(d)) = (id.num().filter(|n| n.fract() == 0.0 && *n >= 1.0 && *n <= 1e6), d) else { continue };
            let mut row = vec![id as i64];
            for p in d.as_chunks::<2>().0.iter().take(TIERS) {
                let (Some(u), Some(q)) = (p[0].1.num(), p[1].1.num()) else { break };
                if u.fract() != 0.0 || q.fract() != 0.0 || !(1.0..=PRICE as f64).contains(&u) || !(1.0..=1e6).contains(&q) || row.len() > 1 && u as i64 <= row[row.len() - 2] { break }
                row.extend([u as i64, q as i64]);
            }
            if row.len() > 1 { l.items.push(row) }
        }
        l.items.sort();
        l.items.truncate(LADDER_ITEMS); // the server's cap: the lowest ids, the same every pass
        out.push(l);
    }
    out
}

fn b36(s: &str) -> Option<i64> {
    if s.is_empty() { None } else { i64::from_str_radix(s, 36).ok() }
}

/// One TorporSim.lua: the books of a consenting account, imported and guildmates' points left out. No consent: nothing.
pub fn books(text: &str) -> Vec<Book> {
    read(text).map(|r| r.1).unwrap_or_default()
}

/// F192: other addons' prices of this account go up only under prices text version IMPORTS_VER (Consent.lua), which names them.
const IMPORTS_VER: f64 = 3.0;
pub fn imports_ok(text: &str) -> bool {
    let Ok(vars) = lua::parse_file(text) else { return false };
    vars.iter().any(|(name, v)| name == "TorporSimDB"
        && v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("prices")) == Some(&lua::Lv::Bool(true))
        && v.get("comms").and_then(|c| c.get("ver")).and_then(|c| c.get("prices")).and_then(|x| x.num()).unwrap_or(1.0) >= IMPORTS_VER)
}

/// The realm most characters of this WoW account play on, by the number in their GUIDs (`TorporSimDB.ahHome`, addon AH.lua from 4.28.4 on); "" when the file does not say
fn home_realm(text: &str) -> String {
    let file = lua::parse_file(text).unwrap_or_default();
    file.iter().find(|(n, _)| n == "TorporSimDB").and_then(|(_, v)| Some(v.get("ahHome")?.str()?.to_string())).filter(|h| h.len() <= 10 && h.bytes().all(|c| c.is_ascii_digit())).unwrap_or_default()
}
/// The realm to name to the site: a key without one ("-Alliance", the Forever client rarely says it) is the account's home realm, which need not be the guild's
fn realm_of<'a>(named: &'a str, home: &'a str) -> &'a str { if home.is_empty() || !named.trim_matches([' ', '?']).is_empty() { named } else { home } }

/// -> (consent "prices" given, its books, the last scans' ladders); None when the file does not parse or has no TorporSimDB (WoW half-way through writing it:
/// never read as consent withdrawn). Rows hold the server's bounds, so one odd value never blocks a whole book.
pub fn read(text: &str) -> Option<(bool, Vec<Book>, Vec<Ladder>)> {
    let (mut out, mut yes, mut db, mut lad) = (vec![], false, false, vec![]);
    for (name, v) in lua::parse_file(text).ok()?.iter() {
        if name != "TorporSimDB" { continue }
        db = true;
        let consent = v.get("comms").and_then(|c| c.get("consent")).and_then(|c| c.get("prices"));
        if consent != Some(&lua::Lv::Bool(true)) { continue }
        // uploads only under the consent text that names the guild server (Consent.lua VERSION.prices = 2; an older Yes, given for
        // guildmates' TorporSim only, is asked again in game and sends nothing here meanwhile, nor counts as a withdrawal)
        let ver = v.get("comms").and_then(|c| c.get("ver")).and_then(|c| c.get("prices")).and_then(|x| x.num()).unwrap_or(1.0);
        if ver < 2.0 { continue }
        yes = true; // a Yes under the guild-server text (an older one keeps nothing on the server, so it neither uploads nor blocks a forget)
        if let Some(ah) = v.get("ah") { lad = ladders(ah) }
        let Some(lua::Lv::Table(ah)) = v.get("ph").and_then(|p| p.get("ah")) else { continue };
        for (k, items) in ah {
            let (lua::Lv::Str(key), lua::Lv::Table(items)) = (k, items) else { continue };
            let Some((realm, a)) = key.rsplit_once('-') else { continue };
            if !AHS.contains(&a) || realm.len() > 64 { continue } // realm "" is normal: the addon keys "-Alliance" when GetRealmName was empty at record time
            let mut b = Book { realm: realm.into(), ah: a.into(), ..Default::default() };
            for (id, rec) in items {
                let Some(id) = id.num().filter(|n| n.fract() == 0.0 && *n >= 1.0 && *n <= 1e6).map(|n| n as i64) else { continue };
                for seg in rec.get("r").and_then(|x| x.str()).unwrap_or("").split(';').filter(|s| !s.is_empty()) {
                    let f: Vec<&str> = seg.split(',').collect();
                    if f.len() == 5 && let (Some(at), Some(mn), Some(md), Some(q)) = (b36(f[0]), b36(f[1]), b36(f[2]), b36(f[3])) && (1..=PRICE).contains(&mn) && (0..=PRICE).contains(&md) && q >= 0 {
                        b.raw.push([id, at, mn, md, q.min(1_000_000)]);
                    }
                }
                for seg in rec.get("d").and_then(|x| x.str()).unwrap_or("").split(';').filter(|s| !s.is_empty()) {
                    let f: Vec<&str> = seg.split(',').collect();
                    if f.len() == 7 && let (Some(day), Some(mn), Some(av), Some(mx), Some(q), Some(n)) = (b36(f[0]), b36(f[1]), b36(f[2]), b36(f[3]), b36(f[5]), b36(f[6]))
                        && mn >= 1 && mn <= av && av <= mx && mx <= PRICE && q >= 0 {
                        b.daily.push([id, day, mn, av, mx, q.min(1_000_000), n.clamp(1, 1000)]);
                    }
                }
            }
            out.push(b);
        }
    }
    db.then_some((yes, out, lad))
}

/// What one book has sent: the newest raw `at` (scans record every item at once, so one mark holds) and per item the newest day
/// (the addon rolls an item's raw into days only when the item is touched again, so a book-wide day mark would skip late days).
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Mark {
    pub raw: i64,
    pub days: HashMap<i64, i64>,
}

/// What is new in a book since its mark, within the server's windows (raw: the last 14 whole days, days: the last 400); -> (raw, daily, the new mark)
type Delta = (Vec<[i64; 5]>, Vec<[i64; 7]>, Mark);
pub fn delta(b: &Book, mark: &Mark, now: i64) -> Delta {
    let today = now.div_euclid(86400);
    let raw: Vec<[i64; 5]> = b.raw.iter().filter(|r| r[1] > mark.raw && r[1] >= (today - KEEP_DAYS) * 86400 && r[1] <= now + 300).copied().collect();
    let daily: Vec<[i64; 7]> = b.daily.iter().filter(|d| d[1] > mark.days.get(&d[0]).copied().unwrap_or(0) && d[1] >= today - HISTORY_DAYS && d[1] <= today).copied().collect();
    let mut raw = raw;
    let mut daily = daily;
    raw.sort_by_key(|r| r[1]); // in time order, so a mark can move chunk by chunk
    daily.sort_by_key(|d| (d[0], d[1]));
    let mut m = mark.clone();
    m.raw = raw.iter().map(|r| r[1]).fold(m.raw, i64::max);
    for d in &daily { let e = m.days.entry(d[0]).or_insert(0); *e = (*e).max(d[1]); }
    (raw, daily, m)
}

/// Upload the deltas of every consenting book, in chunks; the mark moves after each stored chunk, so a big first upload spreads over the
/// server's hourly limit instead of starting over. A 429, 5xx or network error ends the pass. Errors are logged.
pub fn post_prices(api: &Api, dirs: &Dirs, wow: &Path) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let files = up::account_files(wow);
    let mut reads: Vec<_> = files.iter().filter_map(|(p, t)| read(t).map(|r| (p, t, r))).collect();
    reads.sort_by_key(|r| r.2.0); // a No first: what another account shares then goes up again in this same pass
    // the server's forget is user-wide: while any account here still says yes, a No elsewhere (an alt account) forgets nothing, unless that account's own
    // prices went up from here; a file WoW is half-way through writing (unparsed, changed in the last 2 minutes) may be that yes: no forget this pass
    let any_yes = reads.iter().any(|r| r.2.0) || files.iter().any(|(p, t)| up::fresh(p) && lua::parse_file(t).is_err());
    for (p, text, (yes, books, lads)) in reads {
        let file = format!("{}|", p.display());
        if !yes && (up::consent(text, "prices") != Some(false) || any_yes && !dirs.load_state().price_marks.keys().any(|k| k.starts_with(&file))) { continue }
        // consent withdrawn (or never given): the server forgets this account's prices and ladders once per withdrawal, whether or not
        // this install kept marks (lost state.json, reinstall, moved folder, another install); "forgot|<src>" (the WoW account folder,
        // farms::src_of) marks it done and survives, a new Yes clears it. Every other mark goes, so other consenting books send again.
        let mark = format!("forgot|{}", crate::farms::src_of(p));
        if !yes {
            if dirs.load_state().price_marks.contains_key(&mark) { continue }
            // both asked until both are done (a 403 counts as done); an error asks both again next pass
            let ok = |r: &Result<Value>, what: &str| match r {
                Ok(_) => true,
                Err(e) => { dirs.log(&format!("{what} forget: {e}")); e.to_string().contains("HTTP 403") }
            };
            let (l, pr) = (api.ladder_forget(), api.prices_forget());
            if ok(&l, "ladder") & ok(&pr, "prices") {
                dirs.log("prices: sharing is off, the guild server forgot them");
                let _ = dirs.update_state(|st| { st.price_marks.retain(|k, _| k.starts_with("forgot|")); st.price_marks.insert(mark.clone(), Mark::default()); });
            }
            continue;
        }
        if crate::config::vetoed(&dirs.load(), "prices") { continue } // UI "Pause on this computer"
        if dirs.load_state().price_marks.contains_key(&mark) { let _ = dirs.update_state(|st| st.price_marks.remove(&mark)); }
        // F192: the other AH addons' prices of this WoW account (Auctionator, TSM's own accounting, Blackthornes), under the same consent at text 3,
        // tagged with their source; the days our own scans hold stay out (imports.rs), the server keeps own scans first as well
        let others = if imports_ok(text) { p.parent().map(|d| crate::imports::for_account(d, &books)).unwrap_or_default() } else { vec![] };
        let home = home_realm(text); // (the marks keep the realm of the key: a new name would send everything once more)
        for (b, src) in books.iter().map(|b| (b, "scan")).chain(others.iter().map(|(s, b)| (b, *s))) {
            let key = if src == "scan" { format!("{file}{}|{}", b.realm, b.ah) } else { format!("{file}{}|{}|{src}", b.realm, b.ah) };
            if !send_book(api, dirs, &key, b, realm_of(&b.realm, &home), src, now) { return }
        }
        // the last scan's ladders: once per scan, within the server's 14 days
        for l in lads {
            let key = format!("{file}{}|{}|ladder", l.realm, l.ah);
            let sent = dirs.load_state().price_marks.get(&key).map_or(0, |m| m.raw);
            if l.at <= sent || l.at < now - KEEP_DAYS * 86400 || l.items.is_empty() { continue }
            match l.items.chunks(LADDER_PART).try_for_each(|part| api.ladder(&json!({ "realm": realm_of(&l.realm, &home), "ah": l.ah, "at": l.at, "items": part })).map(|_| ())) {
                Ok(_) => {
                    let _ = dirs.update_state(|st| { st.price_marks.insert(key.clone(), Mark { raw: l.at, ..Default::default() }); });
                    dirs.log(&format!("prices: the ladders of {} items of {key} shared with the guild", l.items.len()));
                }
                Err(e) => {
                    dirs.log(&format!("ladder upload ({key}): {e}"));
                    if e.downcast_ref::<crate::api::Retryable>().is_some() || crate::api::unlinked(&e) { return }
                    // refused (wrong realm, clock, size): this scan is never sent again; the next scan tries
                    let _ = dirs.update_state(|st| { st.price_marks.insert(key.clone(), Mark { raw: l.at.min(now), ..Default::default() }); }); // a clock ahead: no future mark
                }
            }
        }
    }
}

/// One book's delta, in chunks, to POST /api/sync/prices (src "scan" = our own scans, else the addon it came from; those send daily rows only).
/// The mark moves after each stored chunk. -> false when the pass must end (429 / 5xx / network); a refused book just stops.
fn send_book(api: &Api, dirs: &Dirs, key: &str, b: &Book, realm: &str, src: &str, now: i64) -> bool {
    let mut mark = dirs.load_state().price_marks.get(key).cloned().unwrap_or_default();
    let (raw, daily, all) = delta(b, &mark, now);
    for i in 0..raw.len().max(daily.len()).div_ceil(CHUNK) {
        let part = |v: usize| (i * CHUNK).min(v)..((i + 1) * CHUNK).min(v);
        let (r, d) = (&raw[part(raw.len())], &daily[part(daily.len())]);
        let mut body = json!({ "realm": realm, "ah": b.ah, "raw": r, "daily": d });
        if src != "scan" { body["src"] = json!(src) }
        let sent = api.prices(&body);
        if let Err(e) = &sent {
            dirs.log(&format!("prices upload ({key}): {e}"));
            // 429 / 5xx / network: the pass ends (next pass resumes); a refusal of this book (e.g. an alt's other realm type): the next book;
            // too big for the site: only this part is given up
            if !crate::api::too_big(e) {
                // another realm's prices are never the guild's: the mark moves all the same (as the ladders' does), so only what is new in the book is tried again
                if e.downcast_ref::<crate::api::Refused>().is_some_and(|r| r.code == "wrong_realm") { let _ = dirs.update_state(|st| st.price_marks.insert(key.to_string(), all)); }
                return e.downcast_ref::<crate::api::Retryable>().is_none()
            }
        }
        // raw: up to just before the next chunk's first point (a scan's points share one `at`: after an error half-way through a scan
        // of > CHUNK items its first chunks go again, the server keeps one row per item and time); days: per item
        if let Some(last) = r.last() { mark.raw = raw.get((i + 1) * CHUNK).map_or(last[1], |n| n[1] - 1).max(mark.raw) }
        for x in d { let e = mark.days.entry(x[0]).or_insert(0); *e = (*e).max(x[1]) }
        let _ = dirs.update_state(|st| { st.price_marks.insert(key.to_string(), mark.clone()); });
        if sent.is_ok() { dirs.log(&format!("prices: {} raw + {} daily points of {key} shared with the guild", r.len(), d.len())); }
    }
    true
}

/// The server's master -> the Lua file. Only whitelisted keys and base-36 strings get in (this text becomes Lua source).
pub fn master_lua(v: &Value) -> Result<String> {
    let realm = v["realm"].as_str().filter(|r| r.len() <= 32 && r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')).unwrap_or("");
    let at = v["at"].as_u64().unwrap_or(0);
    let mut s = format!("TorporSimPriceMaster = {{ v = 1, at = {at}, realm = {}, ah = {{\n", lua_str(realm));
    for ah in AHS {
        let Some(items) = v["ah"][ah].as_object() else { continue };
        s.push_str(&format!("[\"{ah}\"] = {{\n"));
        for (id, d) in items {
            let Some(d) = d.as_str() else { continue };
            if id.is_empty() || id.len() > 8 || !id.bytes().all(|c| c.is_ascii_digit()) { continue }
            if !d.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c == b',' || c == b';') { continue }
            s.push_str(&format!("[{id}]=\"{d}\",\n"));
        }
        s.push_str("},\n");
    }
    s.push('}');
    // the Blizzard feed (aggro-guild bnet-ah.js addonFeed): current min, median, qty and the 3- / 14-day medians per item, Alliance and Blackwater only
    let b = &v["bnet"];
    if b["ah"].is_object() {
        let realm = b["realm"].as_str().filter(|r| r.len() <= 32 && r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')).unwrap_or("");
        s.push_str(&format!(", bnet = {{ at = {}, realm = {}, ah = {{\n", b["at"].as_u64().unwrap_or(0), lua_str(realm)));
        for ah in ["Alliance", "Neutral"] {
            let Some(items) = b["ah"][ah].as_object() else { continue };
            s.push_str(&format!("[\"{ah}\"] = {{\n"));
            for (id, d) in items {
                let Some(d) = d.as_str() else { continue };
                if id.is_empty() || id.len() > 8 || !id.bytes().all(|c| c.is_ascii_digit()) { continue }
                if d.len() > 64 || d.split(',').count() != 5 || d.split(',').any(|f| f.is_empty()) || !d.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c == b',') { continue }
                s.push_str(&format!("[{id}]=\"{d}\",\n"));
            }
            s.push_str("},\n");
        }
        // the thinned daily series + the last 14 days of points with qty (bnet-ah.js bnetHistory, owner 4.21 P2B.2c): the same base-36
        // rows, days "day,min,med,qty;" and points "at,min,med,qty;", Alliance and Blackwater (Neutral) only
        if let Some(hist) = b["hist"]["ah"].as_object() {
            s.push_str("}, hist = {");
            for ah in ["Alliance", "Neutral"] {
                let Some(h) = hist.get(ah).and_then(|v| v.as_object()) else { continue };
                s.push_str(&format!(" [\"{ah}\"] = {{"));
                for part in ["days", "points"] {
                    if let Some(map) = h.get(part).and_then(|v| v.as_object()) {
                        s.push_str(&format!(" {part} = {{\n"));
                        for (id, d) in map {
                            let Some(d) = d.as_str() else { continue };
                            if id.is_empty() || id.len() > 8 || !id.bytes().all(|c| c.is_ascii_digit()) { continue }
                            if d.len() > HIST_LEN || !d.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase() || c == b',' || c == b';') { continue }
                            s.push_str(&format!("[{id}]=\"{d}\",\n"));
                        }
                        s.push_str("},\n");
                    }
                }
                s.push_str("},\n");
            }
            s.push_str("} }");
        } else {
            s.push_str("} }");
        }
    }
    s.push_str(" }\n");
    if s.len() > MAX_BYTES { bail!("price master is {} bytes, over the {} cap", s.len(), MAX_BYTES) }
    Ok(s)
}

/// The site's current prices -> `TorporSimPriceNow = { v, at, realm, rid, ats = { [house] = at }, ah = { [house] = { [id] = "min,median,qty,m3,m14,mv,lq" } } }` (addon PriceHistory.lua
/// P.Feed). Only whitelisted keys, digits and base-36 numbers get in, as in `master_lua`.
pub fn now_lua(v: &Value) -> Result<String> {
    let word = |k: &str| lua_str(v[k].as_str().filter(|r| r.len() <= 32 && r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')).unwrap_or(""));
    let mut s = format!("TorporSimPriceNow = {{ v = 1, at = {}, realm = {}, rid = {}, ats = {{", v["at"].as_u64().unwrap_or(0), word("realm"), word("rid"));
    for ah in ["Alliance", "Neutral"] { if let Some(at) = v["ats"][ah].as_u64() { s.push_str(&format!(" {ah} = {at},")) } }
    s.push_str(" }, ah = {\n");
    for ah in ["Alliance", "Neutral"] {
        let Some(items) = v["ah"][ah].as_object() else { continue };
        s.push_str(&format!("{ah} = {{\n"));
        for (id, d) in items {
            let Some(d) = d.as_str() else { continue };
            if id.is_empty() || id.len() > 8 || !id.bytes().all(|c| c.is_ascii_digit()) || d.len() > 80 || d.split(',').count() != 7 { continue }
            if d.split(',').any(|f| f.is_empty() || !f.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_lowercase())) { continue }
            s.push_str(&format!("[{id}]=\"{d}\",\n"));
        }
        s.push_str("},\n");
    }
    s.push_str("} }\n");
    if s.len() > MAX_BYTES { bail!("the current prices are {} bytes, over the {} cap", s.len(), MAX_BYTES) }
    Ok(s)
}

/// not a member (any more): the guild's prices go from this computer
fn gone(dirs: &Dirs, addons: &Path, e: &anyhow::Error) {
    if !crate::wants::denied(e) { return }
    for d in [dirs.data.clone(), addons.join(crate::down::ADDON)] { for f in [FILE, NOW] { let _ = std::fs::remove_file(d.join(f)); } }
}

/// Fetch the master and write it (and the data-dir copy). -> bytes written
pub fn sync_master(api: &Api, dirs: &Dirs, addons: &Path) -> Result<usize> {
    let s = master_lua(&api.prices_master().inspect_err(|e| gone(dirs, addons, e))?)?;
    fsx::write_atomic(&dirs.data.join(FILE), s.as_bytes())?;
    put_back(dirs, addons, FILE)?;
    Ok(s.len())
}

/// The current prices, when the site has newer ones than the data-dir copy (its `at` is the first number after "at = "). -> bytes written, 0 = nothing newer
pub fn sync_now(api: &Api, dirs: &Dirs, addons: &Path) -> Result<usize> {
    let copy = std::fs::read_to_string(dirs.data.join(NOW)).unwrap_or_default();
    let have = copy.split_once(" at = ").and_then(|(_, r)| r.split(',').next()?.parse().ok()).unwrap_or(0);
    let v = api.prices_now(have).inspect_err(|e| gone(dirs, addons, e))?;
    let new = v["same"] != true && v["at"].as_u64().is_some_and(|at| at > 0); // 0: the site has no feed now, the last prices stay and show their age
    let s = if new { now_lua(&v)? } else { copy };
    if new { fsx::write_atomic(&dirs.data.join(NOW), s.as_bytes())? }
    if new || !addons.join(crate::down::ADDON).join(NOW).exists() { put_back(dirs, addons, NOW)? }
    Ok(if new { s.len() } else { 0 })
}

fn put_back(dirs: &Dirs, addons: &Path, file: &str) -> Result<()> {
    let d = addons.join(crate::down::ADDON);
    match std::fs::read(dirs.data.join(file)) {
        Ok(b) if d.is_dir() => fsx::write_atomic(&d.join(file), &b),
        _ => Ok(()),
    }
}
/// Put the kept files into TorporSim_Guild (after a guild-addon replace dropped them); nothing when there is none or no guild addon.
pub fn restore(dirs: &Dirs, addons: &Path) -> Result<()> {
    put_back(dirs, addons, FILE).and(put_back(dirs, addons, NOW))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SV: &str = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["prices"] = true }, ["ver"] = { ["prices"] = 2 } }, ["ph"] = { ["ah"] = {
        ["PvP-Alliance"] = { [13446] = { ["r"] = "z0,2s,32,5,0;z1,2t,32,5,0,i;", ["d"] = "fg,2o,2p,2q,2p,4,3;fh,1,1,1,1,1,1,i;fi,5,3,4,4,1,1;" } },
        ["PvP-Goblin"] = { [1] = { ["r"] = "z0,2s,32,5,0;" } }, ["-Horde"] = { [2] = { ["r"] = "z0,2s,32,5,0;" } } } } }"#;

    #[test]
    fn other_addons_prices_need_the_text_that_names_them() {
        // F192: Auctionator / TSM own sales / Blackthornes go up only under prices text version 3 (Consent.lua), which names them;
        // a Yes under version 2 still shares our own scans
        assert!(!imports_ok(SV), "a Yes under text 2: own scans only");
        assert!(imports_ok(&SV.replace("[\"prices\"] = 2", "[\"prices\"] = 3")));
        assert!(!imports_ok(&SV.replace("[\"prices\"] = 2", "[\"prices\"] = 3").replace("= true }", "= false }")), "no consent: nothing");
        assert!(!imports_ok("garbage {{"));
    }

    #[test]
    fn books_need_consent_and_leave_imported_points_out() {
        let b = books(SV);
        assert_eq!(b.len(), 2, "only known auction houses");
        let h = b.iter().position(|x| x.ah == "Horde").unwrap();
        assert_eq!((b[h].realm.as_str(), b[h].raw.len()), ("", 1), "an empty realm in the key is kept");
        let b: Vec<_> = b.into_iter().filter(|x| x.ah == "Alliance").collect();
        assert_eq!((b[0].realm.as_str(), b[0].ah.as_str()), ("PvP", "Alliance"));
        assert_eq!(b[0].raw, vec![[13446, 1260, 100, 110, 5]], "the imported raw point is left out");
        assert_eq!(b[0].daily, vec![[13446, 556, 96, 97, 98, 4, 3]], "imported day and a day with avg < min are left out");
        assert!(books(&SV.replace("= true }", "= false }")).is_empty(), "no consent: nothing");
        assert!(books(&SV.replace("[\"comms\"] = { [\"consent\"] = { [\"prices\"] = true }, [\"ver\"] = { [\"prices\"] = 2 } }, ", "")).is_empty());
        assert!(books("garbage {{").is_empty());
        assert_eq!(read("garbage {{"), None, "a half-written file is not consent withdrawn");
        assert_eq!(read("Other = {}"), None);
        assert_eq!(read(&SV.replace("= true }", "= false }")), Some((false, vec![], vec![])));
        // review round 2: a Yes under the old text (guildmates only, no server) uploads nothing and is no withdrawal either
        // (not a yes for the user-wide forget either; up::consent keeps it from forgetting)
        let old = SV.replace("[\"prices\"] = 2", "[\"prices\"] = 1");
        assert_eq!(read(&old), Some((false, vec![], vec![])));
        assert_eq!((up::consent(&old, "prices"), up::consent(&SV.replace("= true }", "= false }"), "prices")), (Some(true), Some(false)));
    }

    #[test]
    fn ladders_need_consent_keep_8_rising_tiers_and_drop_bad_rows() {
        let sv = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["prices"] = true }, ["ver"] = { ["prices"] = 2 } }, ["ah"] = {
            ["-Neutral"] = { ["at"] = 1700000000, ["dist"] = { [1] = { 1, 1 } } },
            ["-Alliance"] = { ["full"] = true, ["at"] = 1700000000, ["dist"] = { [2589] = { 10, 5, 12, 20 }, [13446] = { 1, 1, 2, 1, 3, 1, 4, 1, 5, 1, 6, 1, 7, 1, 8, 1, 9, 1 },
              [7] = { 5, 1, 5, 2 }, [8] = { 0, 1 }, [9] = { 3, 1.5 }, [0] = { 1, 1 } } },
            ["-Goblin"] = { ["at"] = 1, ["dist"] = { [1] = { 1, 1 } } }, ["-Horde"] = { ["dist"] = { [1] = { 1, 1 } } } } }"#;
        let (yes, _, l) = read(sv).unwrap();
        assert!(yes);
        assert_eq!(l.len(), 1, "known AH, full (getAll) scan with a time only: the browse-mode Neutral scan stays home");
        assert_eq!((l[0].realm.as_str(), l[0].ah.as_str(), l[0].at), ("", "Alliance", 1700000000));
        assert_eq!(l[0].items, vec![vec![7, 5, 1], vec![2589, 10, 5, 12, 20], vec![13446, 1, 1, 2, 1, 3, 1, 4, 1, 5, 1, 6, 1, 7, 1, 8, 1]],
            "cut to 8 tiers; a repeated price ends the row; zero price, fractional qty, id 0 dropped");
        assert!(read(&sv.replace("[\"prices\"] = true }", "[\"prices\"] = false }")).unwrap().2.is_empty(), "no consent: no ladders");
        assert!(read(&sv.replace("[\"prices\"] = 2", "[\"prices\"] = 1")).unwrap().2.is_empty(), "a Yes under the old text: no ladders");
        assert!(read(&sv.replace(", [\"ver\"] = { [\"prices\"] = 2 }", "")).unwrap().2.is_empty(), "no text version: the old text");
    }

    /// Payload size of the owner's real scan: LADDER_SV=<TorporSim.lua> cargo test ladder_payload -- --ignored --nocapture
    #[test]
    #[ignore]
    fn ladder_payload_of_a_real_scan() {
        let text = std::fs::read_to_string(std::env::var("LADDER_SV").unwrap()).unwrap();
        let db = lua::parse_file(&text).unwrap().iter().find(|(n, _)| n == "TorporSimDB").unwrap().1.clone();
        for l in ladders(db.get("ah").unwrap()) { // consent not checked here: a size measurement only, nothing is sent
            let body = serde_json::to_vec(&json!({ "realm": l.realm, "ah": l.ah, "at": l.at, "items": l.items })).unwrap();
            let tiers: usize = l.items.iter().map(|r| r.len() / 2).sum();
            println!("{}: {} items, {} tiers, {} bytes JSON", l.ah, l.items.len(), tiers, body.len());
        }
    }

    #[test]
    fn delta_sends_only_what_is_new_and_fresh() {
        let now = 30 * 86400;
        let b = Book { realm: "PvP".into(), ah: "Alliance".into(), raw: vec![[1, now - 15 * 86400, 5, 5, 1], [1, now - 100, 5, 5, 1], [1, now - 50, 6, 6, 1]], daily: vec![[1, 10, 5, 5, 5, 1, 1], [1, 12, 5, 5, 5, 1, 1]] };
        let (r, d, m) = delta(&b, &Mark::default(), now);
        assert_eq!(r.len(), 2, "older than 14 days: the server would refuse it");
        assert_eq!(d.len(), 2);
        assert_eq!((m.raw, m.days[&1]), (now - 50, 12));
        let (r, d, m2) = delta(&b, &m, now);
        assert!(r.is_empty() && d.is_empty() && m2 == m, "nothing new");
        // another item rolled up later, with days below item 1's mark: still sent
        let mut b2 = b;
        b2.daily.push([2, 11, 5, 5, 5, 1, 1]);
        let (_, d, _) = delta(&b2, &m, now);
        assert_eq!(d, vec![[2, 11, 5, 5, 5, 1, 1]]);
    }

    #[test]
    fn master_lua_carries_the_blizzard_feed_alliance_and_neutral_only() {
        // parity: the addon test (addon/tests/blizzprices_test.lua) reads this very Lua file
        let v: Value = serde_json::from_str(include_str!("../fixtures/price-master-bnet.json")).unwrap();
        let s = master_lua(&v).unwrap();
        assert_eq!(s, include_str!("../../addon/tests/fixtures/pricemaster_bnet.lua"));
        assert!(!s.contains("Horde") && !s.contains("os.exit"));
        let p = lua::parse_file(&s).unwrap();
        assert_eq!(p[0].1.get("bnet").unwrap().get("realm").unwrap().str(), Some("pvp"));
        // owner 4.21 P2B.2c: the thinned history streams for both houses, bad keys and values dropped
        let hist = p[0].1.get("bnet").unwrap().get("hist").unwrap();
        let lua::Lv::Table(t) = hist else { panic!("hist") };
        assert_eq!(t.len(), 2, "Alliance and Neutral only: {s}");
        let lua::Lv::Table(d) = hist.get("Alliance").unwrap().get("days").unwrap() else { panic!() };
        assert_eq!(d.len(), 1, "the x\"]] key and the os.exit value are dropped: {s}");
        let mut none = v.clone();
        none["bnet"] = Value::Null;
        assert!(master_lua(&none).unwrap().ends_with("},\n} }\n"), "no feed: the file as before");
    }

    #[test]
    fn master_lua_whitelists_and_parses() {
        let v = json!({ "at": 5, "realm": "pvp", "ah": { "Alliance": { "13446": "fg,2o,2p,2q,2p,4,3;", "x\"]]": "1,1;", "7": "evil\"..os.exit()" }, "Goblin": { "1": "1,1;" } } });
        let s = master_lua(&v).unwrap();
        let p = lua::parse_file(&s).unwrap();
        assert_eq!(p[0].0, "TorporSimPriceMaster");
        let a = p[0].1.get("ah").unwrap().get("Alliance").unwrap();
        let lua::Lv::Table(t) = a else { panic!() };
        assert_eq!(t.len(), 1, "bad keys and values dropped: {s}");
        assert!(!s.contains("Goblin") && !s.contains("os.exit"));
        assert_eq!(p[0].1.get("realm").unwrap().str(), Some("pvp"));
    }
}
