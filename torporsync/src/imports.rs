//! F192: auction house prices the guildie's other addons already recorded, read from the same WoW account's SavedVariables
//! (data only; their code and shipped data are never opened):
//! - Auctionator: `AUCTIONATOR_PRICE_DATABASE["<realm> <faction>"][itemKey].h[day] = price` (its daily low; `a[day]` = available)
//! - Blackthornes_TS: `BlackthornesTSDB.prices` / `.neutralPrices["<realm>-<faction>"][id]` scalar snapshot (min, quantity, seen) only
//!   (blackthornes-ts spec section 11: its history trees mix in realm-channel and linked-account prices)
//! - TradeSkillMaster: only the player's own accounting, `TradeSkillMasterDB["r@<realm>@internalData@csvSales" | "...@csvBuys"]` rows with
//!   source Auction (what they really sold / bought for). Never TSM's AuctionDB / AppHelper market data (TSM's own): those keys and
//!   TradeSkillMaster_AppHelper.lua are not read.
//!
//! Every source becomes daily Books ([id, day, min, avg, max, qty, n]); prices.rs uploads them under the "prices" consent tagged with
//! their source, minus the days the player's own TorporSim scans hold (the server keeps own scans first too).
use crate::{lua::{self, Lv}, prices::{AHS, Book}};
use std::collections::BTreeMap;

/// (source tag the server knows, SavedVariables file name)
pub const SOURCES: [(&str, &str); 3] = [("auctionator", "Auctionator.lua"), ("tsm", "TradeSkillMaster.lua"), ("blackthornes", "Blackthornes_TS.lua")];
const DAY: i64 = 86400;
const PRICE: f64 = 1e10;
const T_MIN: f64 = 1_704_067_200.0; // 2024-01-01: older is no Forever AH record
// Auctionator numbers its days from 2020-01-01 (UTC day 18262). ponytail: it counts from local midnight; a day can land one off.
const AUCTIONATOR_DAY0: i64 = 18262;

type Acc = BTreeMap<(String, String, i64, i64), [i64; 5]>; // (realm, ah, item, day) -> min, sum, max, qty (most seen), n

fn add(acc: &mut Acc, realm: &str, ah: &str, id: i64, day: i64, price: f64, qty: f64) {
    if !(1.0..=PRICE).contains(&price) || !(1..=1_000_000).contains(&id) || day < 1 { return }
    let (p, q) = (price.round() as i64, qty.clamp(0.0, 1e6) as i64);
    let e = acc.entry((realm.into(), ah.into(), id, day)).or_insert([p, 0, p, 0, 0]);
    *e = [e[0].min(p), e[1] + p, e[2].max(p), e[3].max(q), e[4] + 1];
}
fn books(acc: Acc) -> Vec<Book> {
    let mut out: Vec<Book> = vec![];
    for ((realm, ah, id, day), [mn, sum, mx, q, n]) in acc {
        if out.last().is_none_or(|b| b.realm != realm || b.ah != ah) { out.push(Book { realm, ah, ..Default::default() }) }
        let avg = (sum as f64 / n as f64).round() as i64;
        out.last_mut().unwrap().daily.push([id, day, mn, avg.clamp(mn, mx), mx, q, n.min(1000)]);
    }
    out
}
/// "<realm><sep><Alliance|Horde|Neutral>" -> (realm, AH); the realm "UnknownRealm" (not read yet) is the addon's "" realm
fn house(key: &str) -> Option<(String, &'static str)> {
    let ah = AHS.iter().find(|a| key.ends_with(*a))?;
    let realm = key[..key.len() - ah.len()].trim_end_matches([' ', '-', '_']);
    Some((if realm == "UnknownRealm" { String::new() } else { realm.into() }, ah))
}
fn num(k: &Lv) -> Option<f64> {
    match k { Lv::Num(n) => Some(*n), Lv::Str(s) => s.parse().ok(), _ => None }
}
/// an item key: 12345, "12345", "i:12345", "g:12345:..." -> 12345
fn item_id(k: &Lv) -> Option<i64> {
    let n = match k { Lv::Num(n) => *n, Lv::Str(s) => s.split(':').find(|x| !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit()))?.parse().ok()?, _ => return None };
    (n.fract() == 0.0 && (1.0..=1e6).contains(&n)).then_some(n as i64)
}
fn globals(text: &str, name: &str) -> Vec<Lv> {
    lua::parse_file(text).map(|f| f.into_iter().filter(|(n, _)| n == name).map(|x| x.1).collect()).unwrap_or_default()
}

pub fn auctionator(text: &str) -> Vec<Book> {
    let mut acc = Acc::new();
    for db in globals(text, "AUCTIONATOR_PRICE_DATABASE") {
        let Lv::Table(realms) = db else { continue };
        for (k, items) in &realms {
            let (Lv::Str(key), Lv::Table(items)) = (k, items) else { continue }; // "__dbversion" = 6 is no realm
            let Some((realm, ah)) = house(key) else { continue };
            for (ik, e) in items {
                let (Some(id), Some(Lv::Table(h))) = (item_id(ik), e.get("h")) else { continue };
                for (dk, p) in h {
                    let (Some(d), Some(p)) = (num(dk), num(p)) else { continue };
                    let q = e.get("a").and_then(|a| if let Lv::Table(a) = a { a.iter().find(|(k, _)| num(k) == Some(d)).and_then(|x| num(&x.1)) } else { None });
                    add(&mut acc, &realm, ah, id, AUCTIONATOR_DAY0 + d as i64, p, q.unwrap_or(0.0));
                }
            }
        }
    }
    books(acc)
}

/// Blackthornes_TS: the scalar snapshot only (blackthornes-ts spec section 11): per item `min`, `quantity`, `seen` -> one point on `seen`'s day;
/// `prices` by the key's house, `neutralPrices` = the goblin house. Never `history` / `priceHistory` / `daily` / `trend`: TS merges prices
/// heard on its realm channel and from a linked account into those, so they are not this player's own scans.
pub fn blackthornes(text: &str) -> Vec<Book> {
    let mut acc = Acc::new();
    for db in globals(text, "BlackthornesTSDB") {
        for (tree, neutral) in [("prices", false), ("neutralPrices", true)] {
            let Some(Lv::Table(realms)) = db.get(tree) else { continue };
            for (k, items) in realms {
                let (Lv::Str(key), Lv::Table(items)) = (k, items) else { continue };
                let Some((realm, ah)) = house(key) else { continue };
                let ah = if neutral { "Neutral" } else { ah };
                for (ik, e) in items {
                    let (Some(id), Some(p), Some(at)) = (item_id(ik), e.get("min").and_then(num), e.get("seen").and_then(num)) else { continue };
                    if at >= T_MIN { add(&mut acc, &realm, ah, id, (at as i64).div_euclid(DAY), p, e.get("quantity").and_then(num).unwrap_or(0.0)) }
                }
            }
        }
    }
    books(acc)
}

pub fn tsm(text: &str) -> Vec<Book> {
    let mut acc = Acc::new();
    for db in globals(text, "TradeSkillMasterDB") {
        let Lv::Table(t) = &db else { continue };
        // the player's faction per realm, from TSM's own "f@<Faction> - <realm>@..." keys; a realm with both factions is skipped
        // ponytail: sales on the Blackwater (neutral) AH count as the faction's; TSM's CSV does not say which house
        let mut fac: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for (k, _) in t {
            let Lv::Str(k) = k else { continue };
            if let Some(rest) = k.strip_prefix("f@") && let Some((who, _)) = rest.split_once('@') && let Some((f, realm)) = who.split_once(" - ")
                && let Some(a) = AHS.iter().find(|a| **a == f) { let v = fac.entry(realm.to_string()).or_default(); if !v.contains(a) { v.push(a) } }
        }
        for (k, v) in t {
            let (Lv::Str(k), Lv::Str(csv)) = (k, v) else { continue };
            let Some(realm) = k.strip_prefix("r@").and_then(|r| r.strip_suffix("@internalData@csvSales").or_else(|| r.strip_suffix("@internalData@csvBuys"))) else { continue };
            let Some(&[ah]) = fac.get(realm).map(|v| v.as_slice()) else { continue };
            let mut lines = csv.lines();
            let head: Vec<&str> = lines.next().unwrap_or("").split(',').collect();
            let col = |n: &str| head.iter().position(|h| *h == n);
            let (Some(ci), Some(cq), Some(cp), Some(ct), Some(cs)) = (col("itemString"), col("quantity"), col("price"), col("time"), col("source")) else { continue };
            for l in lines {
                let f: Vec<&str> = l.split(',').collect();
                if f.len() != head.len() || f[cs] != "Auction" { continue } // vendor / trade / COD rows are no AH price
                let (Some(id), Ok(q), Ok(p), Ok(at)) = (item_id(&Lv::Str(f[ci].into())), f[cq].parse::<f64>(), f[cp].parse::<f64>(), f[ct].parse::<f64>()) else { continue };
                if at >= T_MIN { add(&mut acc, realm, ah, id, (at as i64).div_euclid(DAY), p, q) }
            }
        }
    }
    books(acc)
}

/// one source's file text -> its books
pub fn read(src: &str, text: &str) -> Vec<Book> {
    match src { "auctionator" => auctionator(text), "tsm" => tsm(text), "blackthornes" => blackthornes(text), _ => vec![] }
}

/// Forever names its realms by ruleset ("PvP", "Normal", "Roleplay", ...); "" = not read yet. Anything else is another server's data.
fn forever_realm(r: &str) -> bool {
    let n: String = r.to_ascii_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    matches!(n.as_str(), "" | "pvp" | "pve" | "normal" | "rp" | "roleplay" | "rp-pvp" | "roleplay-pvp" | "rp-pve" | "hardcore")
}

/// The other addons' books in one WoW account's SavedVariables folder, minus the days the player's own TorporSim books hold (raw or daily)
/// -> (source, book) with only new-to-the-guild days; a missing or unreadable file adds nothing.
pub fn for_account(dir: &std::path::Path, own: &[Book]) -> Vec<(&'static str, Book)> {
    let mut have = std::collections::HashSet::new();
    for b in own {
        for r in &b.raw { have.insert((b.realm.clone(), b.ah.clone(), r[0], r[1].div_euclid(DAY))); }
        for d in &b.daily { have.insert((b.realm.clone(), b.ah.clone(), d[0], d[1])); }
    }
    let mut out = vec![];
    for (src, name) in SOURCES {
        let Ok(text) = std::fs::read_to_string(dir.join(name)) else { continue };
        for mut b in read(src, &text) {
            if !forever_realm(&b.realm) { continue } // a beta / other server's realm in the same addon's file: never the guild's prices
            let (realm, ah) = (b.realm.clone(), b.ah.clone());
            b.daily.retain(|d| !have.contains(&(realm.clone(), ah.clone(), d[0], d[1])));
            if !b.daily.is_empty() { out.push((src, b)) }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_account_reads_each_source_and_leaves_own_days_out() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("Auctionator.lua"), r#"AUCTIONATOR_PRICE_DATABASE = { ["PvP Alliance"] = { ["6889"] = { ["h"] = { ["2170"] = 40, ["2171"] = 50 } } },
            ["CAMWOW EU5 Realm 4 PvP Alliance"] = { ["6889"] = { ["h"] = { ["2170"] = 1 } } } }"#).unwrap();
        std::fs::write(t.path().join("TradeSkillMaster_AppHelper.lua"), "TSM_APPHELPER_LOAD_DATA = { }").unwrap();
        let own = vec![Book { realm: "PvP".into(), ah: "Alliance".into(), raw: vec![[6889, (18262 + 2171) * DAY + 60, 1, 1, 1]], daily: vec![] }];
        let got = for_account(t.path(), &own);
        assert_eq!(got.len(), 1, "another server's realm (a beta) is left out");
        assert_eq!((got[0].0, got[0].1.daily.clone()), ("auctionator", vec![[6889, 18262 + 2170, 40, 40, 40, 0, 1]]), "the day our own scan holds is left out");
        assert!(for_account(&t.path().join("nope"), &own).is_empty());
    }
    const D: i64 = 20432; // 2025-12-10
    const AT: i64 = D * DAY + 3600;

    #[test]
    fn auctionator_daily_prices_per_house() {
        let sv = r#"AUCTIONATOR_PRICE_DATABASE = { ["__dbversion"] = 6, ["PvP Alliance"] = {
            ["6889"] = { ["m"] = 45, ["h"] = { ["2170"] = 40, ["2171"] = 50 }, ["a"] = { ["2170"] = 20 } },
            ["g:2589:0:0"] = { ["h"] = { ["2171"] = 100 } }, ["bad"] = { ["h"] = { ["2171"] = 1 } }, ["7"] = { ["h"] = { ["2171"] = 0 } } },
            ["Somewhere"] = { ["6889"] = { ["h"] = { ["2170"] = 1 } } } }"#;
        let b = auctionator(sv);
        assert_eq!(b.len(), 1, "a realm key without a house is skipped");
        assert_eq!((b[0].realm.as_str(), b[0].ah.as_str()), ("PvP", "Alliance"));
        assert_eq!(b[0].daily, vec![[2589, 18262 + 2171, 100, 100, 100, 0, 1], [6889, 18262 + 2170, 40, 40, 40, 20, 1], [6889, 18262 + 2171, 50, 50, 50, 0, 1]]);
        assert!(auctionator("garbage {{").is_empty());
    }

    #[test]
    fn blackthornes_scalar_snapshot_only() {
        // blackthornes-ts spec section 11: min / quantity / seen per item (prices + neutralPrices); never history, priceHistory, daily
        // or trend (TS merges realm-channel and linked-account prices there: not this player's scans)
        let sv = format!(r#"BlackthornesTSDB = {{ ["prices"] = {{ ["UnknownRealm-Alliance"] = {{ [2589] = {{ ["min"] = 100, ["market"] = 120, ["quantity"] = 5, ["seen"] = {AT}, ["scans"] = 3,
                ["history"] = "{AT},999,5;60,999,4", ["daily"] = {{ ["days"] = {{ 1, 2 }} }}, ["trend"] = {{ 9, 9 }} }}, [7] = {{ ["min"] = 50, ["seen"] = 1 }} }},
              ["X-Goblin"] = {{ [1] = {{ ["min"] = 1, ["seen"] = {AT} }} }} }},
            ["neutralPrices"] = {{ ["UnknownRealm-Alliance"] = {{ [6889] = {{ ["min"] = 55, ["quantity"] = 7, ["seen"] = {AT} }} }} }},
            ["priceHistory"] = {{ ["UnknownRealm-Neutral"] = {{ [6889] = {{ {h}, 999 }} }} }} }}"#, h = AT / 3600);
        let b = blackthornes(&sv);
        assert_eq!(b.len(), 2, "{b:?}");
        assert_eq!((b[0].realm.as_str(), b[0].ah.as_str(), b[0].daily.clone()), ("", "Alliance", vec![[2589, D, 100, 100, 100, 5, 1]]), "UnknownRealm is the addon's empty realm; an old seen is dropped");
        assert_eq!((b[1].ah.as_str(), b[1].daily.clone()), ("Neutral", vec![[6889, D, 55, 55, 55, 7, 1]]), "neutralPrices is the goblin house");
    }

    #[test]
    fn tsm_only_own_auction_trades_never_auctiondb() {
        let csv = format!("itemString,stackSize,quantity,price,otherPlayer,player,time,source\\ni:2589,1,4,90,Buyer,Me,{AT},Auction\\ni:2589,1,1,70,Buyer,Me,{AT},Auction\\ni:1813,1,1,522,Merchant,Me,{AT},Vendor\\ni:6889,1,5,30,Multiple Sellers,Me,{AT},Auction");
        let sv = format!(r#"TradeSkillMasterDB = {{ ["f@Alliance - PvP@internalData@crafts"] = {{}}, ["r@PvP@internalData@csvSales"] = "{csv}",
            ["r@PvP@internalData@csvBuys"] = "itemString,stackSize,quantity,price,otherPlayer,player,time,source",
            ["r@Other@internalData@csvSales"] = "{csv}",
            ["AuctionDB"] = {{ ["r@PvP@internalData@csvSales"] = "{csv}" }}, ["g@ @internalData@auctionDBScan"] = "i:2589,1,1,1,x,y,{AT},Auction" }}
            TSMItemInfoDB = {{}}"#);
        let b = tsm(&sv);
        assert_eq!(b.len(), 1, "a realm without a known faction is skipped; AuctionDB is never read");
        assert_eq!((b[0].realm.as_str(), b[0].ah.as_str()), ("PvP", "Alliance"));
        assert_eq!(b[0].daily, vec![[2589, D, 70, 80, 90, 4, 2], [6889, D, 30, 30, 30, 5, 1]], "vendor rows left out");
    }

    /// Counts only (no prices printed) from a real SavedVariables folder: IMPORTS_SV_DIR=<WTF/Account/X/SavedVariables> cargo test real_account -- --ignored --nocapture
    #[test]
    #[ignore]
    fn real_account_counts() {
        let dir = std::path::PathBuf::from(std::env::var("IMPORTS_SV_DIR").unwrap());
        for (src, b) in for_account(&dir, &[]) {
            let items: std::collections::HashSet<i64> = b.daily.iter().map(|d| d[0]).collect();
            println!("{src}: {}-{} {} items, {} days", b.realm, b.ah, items.len(), b.daily.len());
        }
    }
}
