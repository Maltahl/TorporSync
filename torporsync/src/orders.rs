//! Order outbox up-sync: TorporSimDB.ordersOut (the addon's Orders.lua: new guild orders with a price, and "I'll make it" claims) -> POST /api/sync/orders.
//! Entry shapes (keyed by the outbox id, 6-24 alnum; an entry with `refused` set is never sent again):
//!   `[oid] = { kind = "order", char = "First Surname", t = <unix>, lines = { { itemId = n, qty = n, price = <copper each> }, ... } }`
//!   `[oid] = { kind = "claim", char = "First Surname", t = <unix>, orderId = n, itemId = n, qty = n? }`
//!   `[oid] = { kind = "status", char, t, orderId = n, claimId = n, status = "sent" | "paid" | "cancelled" }` (Mark sent, Mark done, Unclaim)
//!   `[oid] = { kind = "cancel", char, t, orderId = n }` (the requester cancels the order)
//!   `[oid] = { kind = "selfbuy", char, t, orderId = n, itemId = n, on = false? }` (Buy on AH myself; on = false gives the line back)
//!   an order may carry `kit` + `tier` (a consumable kit): its lines may then leave `price` out (the server takes the market cap)
//!   4.21 P1.4 Crafting Commission Orders and Materials Barter Deals:
//!   `[oid] = { kind = "craft", char, t, sub? = "craft" | "enchant" | "gather", itemId? = n, enchant? = { name, spellId? = n }, qty? = n, note?, tip? = n }`
//!   `[oid] = { kind = "craftstatus", char, t, orderId = n, status = "taken" | "crafted" | "delivered" | "open" }`
//!   `[oid] = { kind = "mat", char, t, itemId = n, qty = n, copperEach? = n, give? = { { itemId = n, qty = n }, ... }, preferred?, note? }`
//!   `[oid] = { kind = "mataccept" | "matdone" | "matcancel", char, t, orderId = n }`
//!   `[oid] = { kind = "matcounter", char, t, orderId = n, copperEach? = n, give? = {...}, preferred?, note? }` (a counter needs gold or items)
//! The server answers `{acked: [oid], rejected: [{id, reason}]}`; both go into Sync.lua `acked` as `o.<oid>` and `x.<oid>.<reason>`, so the addon
//! can show "uploaded" or "refused: <reason>" (Relay ignores ids that are not `<kid>.<bid>` of its inbox). An item in neither list (the hourly limit)
//! is sent again with the next upload.
use crate::{api::Api, config::Dirs, lua, up};
use serde_json::{Value, json};
use std::{collections::HashSet, path::Path};

pub const MAX_ITEMS: usize = 20; // the server takes 1-20 a request
const MAX_LINES: usize = 20;

fn oid_ok(s: &str) -> bool {
    (6..=24).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric())
}
fn int(v: Option<&lua::Lv>, lo: f64, hi: f64) -> Option<i64> {
    v?.num().filter(|n| n.fract() == 0.0 && *n >= lo && *n <= hi).map(|n| n as i64)
}
fn name(v: Option<&lua::Lv>) -> Option<&str> {
    v?.str().filter(|s| (1..=48).contains(&s.chars().count()) && !s.chars().any(|c| c.is_control() || c == '|'))
}
fn note(v: Option<&lua::Lv>) -> Option<String> {
    let s = v?.str()?;
    (!s.is_empty() && s.chars().count() <= 200 && !s.chars().any(|c| c.is_control() || c == '|')).then(|| s.to_string())
}
fn gives(v: Option<&lua::Lv>) -> Option<Vec<Value>> {
    let lua::Lv::Table(ls) = v? else { return None };
    let mut out = vec![];
    for (_, l) in ls.iter().take(6) {
        out.push(json!({ "itemId": int(l.get("itemId"), 1.0, 1e7)?, "qty": int(l.get("qty"), 1.0, 1000.0)? }));
    }
    (out.len() <= 5).then_some(out)
}

/// One outbox entry -> the JSON item the server takes, or None when it is malformed (the server checks everything again).
fn item(oid: &str, e: &lua::Lv) -> Option<Value> {
    if e.get("refused").is_some() {
        return None; // the server refused it for good (Orders.lua keeps it on show until the player removes it)
    }
    let ch = name(e.get("char"))?;
    match e.get("kind")?.str()? {
        "order" => {
            // a kit order (the site's consumable kits) may leave prices out: the server takes the market cap
            let kit = match e.get("kit") {
                None => None,
                Some(k) => Some(k.str().filter(|s| (1..=24).contains(&s.len()) && s.starts_with(|c: char| c.is_ascii_lowercase()) && s.bytes().all(|c| c.is_ascii_lowercase() || c == b'-'))?),
            };
            let tier = e.get("tier").and_then(|t| t.str()).filter(|t| ["bis", "budget", "custom"].contains(t));
            let lua::Lv::Table(ls) = e.get("lines")? else { return None };
            let lines: Vec<Value> = ls.iter().take(MAX_LINES + 1).map(|(_, l)| {
                let mut j = json!({ "itemId": int(l.get("itemId"), 1.0, 1e7)?, "qty": int(l.get("qty"), 1.0, 200.0)? });
                match (l.get("price"), kit) {
                    (Some(p), _) => j["price"] = json!(int(Some(p), 0.0, 1e9)?),
                    (None, Some(_)) => {}
                    (None, None) => return None,
                }
                Some(j)
            }).collect::<Option<_>>()?;
            let n = lines.len();
            let mut j = json!({ "oid": oid, "kind": "order", "character": ch, "lines": lines });
            if let Some(k) = kit {
                j["kit"] = json!(k);
                if let Some(t) = tier { j["tier"] = json!(t); }
            }
            (1..=MAX_LINES).contains(&n).then_some(j)
        }
        // "Buy on AH myself" (on) and back to the guild (on = false): the requester only, checked by the server
        "selfbuy" => {
            let on = !matches!(e.get("on"), Some(lua::Lv::Bool(false)));
            Some(json!({ "oid": oid, "kind": "selfbuy", "orderId": int(e.get("orderId"), 1.0, 1e12)?, "itemId": int(e.get("itemId"), 1.0, 1e7)?, "on": on }))
        }
        "claim" => {
            let mut j = json!({ "oid": oid, "kind": "claim", "character": ch, "orderId": int(e.get("orderId"), 1.0, 1e12)?, "itemId": int(e.get("itemId"), 1.0, 1e7)? });
            if let Some(q) = e.get("qty") {
                j["qty"] = json!(int(Some(q), 1.0, 200.0)?);
            }
            Some(j)
        }
        // Mark sent / done / unclaim, and a requester's cancel (the server lets only the claimer or the requester do them)
        "status" => {
            let st = e.get("status")?.str().filter(|s| ["sent", "paid", "cancelled"].contains(s))?;
            Some(json!({ "oid": oid, "kind": "status", "orderId": int(e.get("orderId"), 1.0, 1e12)?, "claimId": int(e.get("claimId"), 1.0, 1e12)?, "status": st }))
        }
        "cancel" => Some(json!({ "oid": oid, "kind": "cancel", "orderId": int(e.get("orderId"), 1.0, 1e12)? })),
        // 4.21 P1.4 Crafting Commission Orders and Materials Barter Deals: a craft (sub craft | enchant | gather, qty defaults to 1),
        // its status changes (taken | crafted | delivered | open), material offers (mat) and the partner's accept / done / cancel / counter
        "craft" => {
            let sub = match e.get("sub") {
                None => "craft",
                Some(s) => s.str().filter(|s| ["craft", "enchant", "gather"].contains(s))?,
            };
            let qty = int(e.get("qty"), 1.0, 1000.0).unwrap_or(1);
            let mut j = json!({ "oid": oid, "kind": "craft", "character": ch, "sub": sub, "qty": qty });
            if sub == "enchant" {
                let en = e.get("enchant")?;
                if !matches!(en, lua::Lv::Table(_)) { return None; }
                let ename = en.get("name")?.str().filter(|s| (2..=80).contains(&s.chars().count())
                    && s.chars().all(|c| c.is_ascii_alphanumeric() || " '+:,.()-".contains(c)))?;
                let mut e2 = json!({ "name": ename });
                if let Some(sp) = en.get("spellId") { e2["spellId"] = json!(int(Some(sp), 1.0, 1e7)?); }
                j["enchant"] = e2;
            } else {
                j["itemId"] = json!(int(e.get("itemId"), 1.0, 1e7)?);
            }
            if let Some(n) = note(e.get("note")) { j["note"] = json!(n); }
            if let Some(t) = e.get("tip") { j["tip"] = json!(int(Some(t), 0.0, 1e8)?); }
            Some(j)
        }
        "craftstatus" => {
            let st = e.get("status")?.str().filter(|s| ["taken", "crafted", "delivered", "open"].contains(s))?;
            Some(json!({ "oid": oid, "kind": "craftstatus", "orderId": int(e.get("orderId"), 1.0, 1e12)?, "status": st }))
        }
        "mat" => {
            let mut j = json!({ "oid": oid, "kind": "mat", "character": ch, "itemId": int(e.get("itemId"), 1.0, 1e7)?, "qty": int(e.get("qty"), 1.0, 1000.0)? });
            if let Some(p) = e.get("copperEach") { j["copperEach"] = json!(int(Some(p), 0.0, 1e9)?); }
            if let Some(g) = gives(e.get("give").or_else(|| e.get("gives"))) { j["give"] = json!(g); }
            if let Some(p) = e.get("preferred") { j["preferred"] = json!(name(Some(p))?); }
            if let Some(n) = note(e.get("note")) { j["note"] = json!(n); }
            Some(j)
        }
        "mataccept" | "matdone" | "matcancel" => {
            Some(json!({ "oid": oid, "kind": e.get("kind")?.str()?, "orderId": int(e.get("orderId"), 1.0, 1e12)? }))
        }
        // a counter-offer needs gold or items (the server checks too); preferred/note ride along
        "matcounter" => {
            let mut j = json!({ "oid": oid, "kind": "matcounter", "orderId": int(e.get("orderId"), 1.0, 1e12)? });
            let mut offer = false;
            if let Some(p) = e.get("copperEach") { j["copperEach"] = json!(int(Some(p), 0.0, 1e9)?); offer = true; }
            if let Some(g) = gives(e.get("give").or_else(|| e.get("gives"))) && !g.is_empty() { j["give"] = json!(g); offer = true; }
            if let Some(p) = e.get("preferred") { j["preferred"] = json!(name(Some(p))?); }
            if let Some(n) = note(e.get("note")) { j["note"] = json!(n); }
            offer.then_some(j)
        }
        _ => None,
    }
}

/// Valid outbox items of SavedVariables texts, oldest first (by `t`), one per oid.
pub fn outbox(texts: &[String]) -> Vec<Value> {
    let mut seen = HashSet::new();
    let mut out: Vec<(f64, Value)> = vec![];
    for t in texts {
        for (_, v) in lua::parse_file(t).unwrap_or_default().iter() {
            let Some(lua::Lv::Table(ob)) = v.get("ordersOut") else { continue };
            for (k, e) in ob {
                let lua::Lv::Str(oid) = k else { continue };
                if !oid_ok(oid) || seen.contains(oid) {
                    continue;
                }
                if let Some(j) = item(oid, e) {
                    seen.insert(oid.clone());
                    out.push((e.get("t").and_then(|x| x.num()).unwrap_or(0.0), j));
                }
            }
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.into_iter().map(|x| x.1).collect()
}

/// The server's answer -> Sync.lua ids: `o.<oid>` (stored or duplicate), `x.<oid>.<reason>` (refused for good; reason [a-z_], <= 24).
pub fn ack_ids(v: &Value) -> Vec<String> {
    let ok = |s: &str| oid_ok(s);
    let mut out: Vec<String> = v["acked"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter(|s| ok(s)).map(|s| format!("o.{s}")).collect();
    for r in v["rejected"].as_array().into_iter().flatten() {
        let (Some(id), reason) = (r["id"].as_str(), r["reason"].as_str().unwrap_or("refused")) else { continue };
        let reason: String = reason.chars().filter(|c| c.is_ascii_lowercase() || *c == '_').take(24).collect();
        if ok(id) {
            out.push(format!("x.{id}.{}", if reason.is_empty() { "refused" } else { &reason }));
        }
    }
    out
}

/// Upload the outbox items not answered yet this run (`done` = oids acked or rejected). Returns the Sync.lua ids of this upload; errors are
/// logged, never returned (the items stay for the next upload).
pub fn post_orders(api: &Api, dirs: &Dirs, wow: &Path, done: &mut HashSet<String>) -> Vec<String> {
    if crate::config::vetoed(&dirs.load(), "orders") { return vec![]; } // UI "Pause on this computer"
    let texts: Vec<String> = up::saved_variable_files(wow).iter().filter_map(|p| up::read_sv(p).ok()).collect();
    let todo: Vec<Value> = outbox(&texts).into_iter().filter(|j| !done.contains(j["oid"].as_str().unwrap_or(""))).collect();
    let mut ids = vec![];
    for batch in todo.chunks(MAX_ITEMS) {
        match api.orders(batch) {
            Ok(v) => {
                let got = ack_ids(&v);
                for id in &got {
                    done.insert(id.split('.').nth(1).unwrap_or("").to_string());
                }
                ids.extend(got);
            }
            Err(e) => dirs.log(&format!("orders upload failed: {e}")),
        }
    }
    if !ids.is_empty() {
        dirs.log(&format!("orders: {} outbox item(s) answered", ids.len()));
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_offered_for_materials_arrive_under_the_name_the_addon_writes() {
        let sv = r#"TorporSimDB = { ["ordersOut"] = {
            ["mat00001"] = { ["kind"] = "mat", ["char"] = "Ann Stone", ["t"] = 1, ["itemId"] = 2589, ["qty"] = 100, ["gives"] = { { ["itemId"] = 2592, ["qty"] = 10 } } },
            ["matr0001"] = { ["kind"] = "matcounter", ["char"] = "Bo Vale", ["t"] = 2, ["orderId"] = 7, ["gives"] = { { ["itemId"] = 2592, ["qty"] = 7 } } } } }"#;
        let l = outbox(&[sv.into()]);
        assert_eq!(l.iter().map(|x| x["give"].clone()).collect::<Vec<_>>(), vec![json!([{ "itemId": 2592, "qty": 10 }]), json!([{ "itemId": 2592, "qty": 7 }])], "Orders.lua writes `gives`: {l:?}");
    }

    #[test]
    fn outbox_parses_valid_entries_oldest_first_and_drops_bad_ones() {
        let sv = r#"TorporSimDB = { ["ordersOut"] = {
            ["ord00002"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["t"] = 20, ["lines"] = { { ["itemId"] = 13446, ["qty"] = 5, ["price"] = 12000 } } },
            ["clm00001"] = { ["kind"] = "claim", ["char"] = "Offy", ["t"] = 10, ["orderId"] = 42, ["itemId"] = 13446 },
            ["clm00003"] = { ["kind"] = "claim", ["char"] = "Offy", ["t"] = 30, ["orderId"] = 42, ["itemId"] = 13446, ["qty"] = 2 },
            ["bad!id"] = { ["kind"] = "claim", ["char"] = "Offy", ["orderId"] = 42, ["itemId"] = 1 },
            ["nolines1"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["lines"] = { } },
            ["badqty01"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["lines"] = { { ["itemId"] = 1, ["qty"] = 0, ["price"] = 1 } } },
            ["noprice1"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["lines"] = { { ["itemId"] = 1, ["qty"] = 1 } } },
            ["fracprc1"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["lines"] = { { ["itemId"] = 1, ["qty"] = 1, ["price"] = 1.5 } } },
            ["pipechr1"] = { ["kind"] = "claim", ["char"] = "A|cffB", ["orderId"] = 42, ["itemId"] = 1 },
            ["kind0001"] = { ["kind"] = "delete", ["char"] = "Offy" },
            ["refused1"] = { ["kind"] = "claim", ["char"] = "Offy", ["t"] = 5, ["orderId"] = 42, ["itemId"] = 1, ["refused"] = "over_remaining" },
        } }"#;
        let got = outbox(&[sv.into(), sv.into()]); // the same entry in two files is sent once
        let oids: Vec<&str> = got.iter().map(|j| j["oid"].as_str().unwrap()).collect();
        assert_eq!(oids, vec!["clm00001", "ord00002", "clm00003"]);
        assert_eq!(got[1], json!({ "oid": "ord00002", "kind": "order", "character": "Mem Ber", "lines": [{ "itemId": 13446, "qty": 5, "price": 12000 }] }));
        assert!(got[0].get("qty").is_none(), "no qty: the server claims what is left");
        assert_eq!(got[2]["qty"], 2);
        assert!(outbox(&["TorporSimDB = { }".into(), "garbage {{".into()]).is_empty());
    }

    #[test]
    fn status_changes_and_cancels_go_up_checked() {
        let sv = r#"TorporSimDB = { ["ordersOut"] = {
            ["stat0001"] = { ["kind"] = "status", ["char"] = "Offy", ["t"] = 1, ["orderId"] = 42, ["claimId"] = 7, ["status"] = "sent" },
            ["stat0002"] = { ["kind"] = "status", ["char"] = "Offy", ["t"] = 2, ["orderId"] = 42, ["claimId"] = 7, ["status"] = "open" },
            ["stat0003"] = { ["kind"] = "status", ["char"] = "Offy", ["t"] = 3, ["orderId"] = 42, ["status"] = "paid" },
            ["canc0001"] = { ["kind"] = "cancel", ["char"] = "Mem Ber", ["t"] = 4, ["orderId"] = 42 },
            ["canc0002"] = { ["kind"] = "cancel", ["char"] = "Mem Ber", ["t"] = 5, ["orderId"] = 0 },
        } }"#;
        let got = outbox(&[sv.into()]);
        assert_eq!(got, vec![
            json!({ "oid": "stat0001", "kind": "status", "orderId": 42, "claimId": 7, "status": "sent" }),
            json!({ "oid": "canc0001", "kind": "cancel", "orderId": 42 }),
        ]);
    }

    #[test]
    fn kit_orders_and_self_buy_go_up_checked() {
        let sv = r#"TorporSimDB = { ["ordersOut"] = {
            ["kit00001"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["t"] = 1, ["kit"] = "healer", ["tier"] = "bis", ["lines"] = { { ["itemId"] = 13444, ["qty"] = 5 } } },
            ["kit00002"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["t"] = 2, ["kit"] = "Bad Kit", ["lines"] = { { ["itemId"] = 13444, ["qty"] = 5 } } },
            ["kit00003"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["t"] = 3, ["lines"] = { { ["itemId"] = 13444, ["qty"] = 5 } } },
            ["self0001"] = { ["kind"] = "selfbuy", ["char"] = "Mem Ber", ["t"] = 4, ["orderId"] = 42, ["itemId"] = 13446 },
            ["self0002"] = { ["kind"] = "selfbuy", ["char"] = "Mem Ber", ["t"] = 5, ["orderId"] = 42, ["itemId"] = 13446, ["on"] = false },
            ["self0003"] = { ["kind"] = "selfbuy", ["char"] = "Mem Ber", ["t"] = 6, ["orderId"] = 42 },
        } }"#;
        let got = outbox(&[sv.into()]);
        assert_eq!(got, vec![
            json!({ "oid": "kit00001", "kind": "order", "character": "Mem Ber", "kit": "healer", "tier": "bis", "lines": [{ "itemId": 13444, "qty": 5 }] }),
            json!({ "oid": "self0001", "kind": "selfbuy", "orderId": 42, "itemId": 13446, "on": true }),
            json!({ "oid": "self0002", "kind": "selfbuy", "orderId": 42, "itemId": 13446, "on": false }),
        ]);
    }

    #[test]
    fn craft_commissions_and_materials_barter_go_up_checked() {
        let sv = r#"TorporSimDB = { ["ordersOut"] = {
            ["crt00001"] = { ["kind"] = "craft", ["char"] = "Mem Ber", ["t"] = 1, ["qty"] = 3, ["itemId"] = 13444, ["tip"] = 500 },
            ["crt00002"] = { ["kind"] = "craft", ["char"] = "Mem Ber", ["t"] = 2, ["sub"] = "enchant", ["enchant"] = { ["name"] = "Enchant Weapon - Major Agility", ["spellId"] = 20022 } },
            ["crt00003"] = { ["kind"] = "craft", ["char"] = "Mem Ber", ["t"] = 3, ["sub"] = "gather", ["itemId"] = 2449, ["note"] = "for the guild" },
            ["crt00004"] = { ["kind"] = "craft", ["char"] = "Mem Ber", ["t"] = 4, ["sub"] = "bogus", ["itemId"] = 1 },
            ["crt00005"] = { ["kind"] = "craft", ["char"] = "Mem Ber", ["t"] = 5 },
            ["crst0001"] = { ["kind"] = "craftstatus", ["char"] = "Mem Ber", ["t"] = 6, ["orderId"] = 42, ["status"] = "crafted" },
            ["crst0002"] = { ["kind"] = "craftstatus", ["char"] = "Mem Ber", ["t"] = 7, ["orderId"] = 42, ["status"] = "bogus" },
            ["mat00001"] = { ["kind"] = "mat", ["char"] = "Mem Ber", ["t"] = 8, ["itemId"] = 2589, ["qty"] = 10, ["copperEach"] = 30, ["give"] = { { ["itemId"] = 2592, ["qty"] = 4 } }, ["preferred"] = "Offy", ["note"] = "hi" },
            ["mat00002"] = { ["kind"] = "mat", ["char"] = "Mem Ber", ["t"] = 9, ["itemId"] = 2589, ["qty"] = 0 },
            ["mata0001"] = { ["kind"] = "mataccept", ["char"] = "Offy", ["t"] = 10, ["orderId"] = 7 },
            ["matd0001"] = { ["kind"] = "matdone", ["char"] = "Offy", ["t"] = 11, ["orderId"] = 7 },
            ["matc0001"] = { ["kind"] = "matcancel", ["char"] = "Mem Ber", ["t"] = 12, ["orderId"] = 7 },
            ["matr0001"] = { ["kind"] = "matcounter", ["char"] = "Offy", ["t"] = 13, ["orderId"] = 7, ["copperEach"] = 40, ["give"] = { { ["itemId"] = 4306, ["qty"] = 2 } } },
            ["matr0002"] = { ["kind"] = "matcounter", ["char"] = "Offy", ["t"] = 14, ["orderId"] = 7 },
        } }"#;
        let got = outbox(&[sv.into()]);
        assert_eq!(got, vec![
            json!({ "oid": "crt00001", "kind": "craft", "character": "Mem Ber", "sub": "craft", "itemId": 13444, "qty": 3, "tip": 500 }),
            json!({ "oid": "crt00002", "kind": "craft", "character": "Mem Ber", "sub": "enchant", "enchant": { "name": "Enchant Weapon - Major Agility", "spellId": 20022 }, "qty": 1 }),
            json!({ "oid": "crt00003", "kind": "craft", "character": "Mem Ber", "sub": "gather", "itemId": 2449, "qty": 1, "note": "for the guild" }),
            json!({ "oid": "crst0001", "kind": "craftstatus", "orderId": 42, "status": "crafted" }),
            json!({ "oid": "mat00001", "kind": "mat", "character": "Mem Ber", "itemId": 2589, "qty": 10, "copperEach": 30, "give": [{ "itemId": 2592, "qty": 4 }], "preferred": "Offy", "note": "hi" }),
            json!({ "oid": "mata0001", "kind": "mataccept", "orderId": 7 }),
            json!({ "oid": "matd0001", "kind": "matdone", "orderId": 7 }),
            json!({ "oid": "matc0001", "kind": "matcancel", "orderId": 7 }),
            json!({ "oid": "matr0001", "kind": "matcounter", "orderId": 7, "copperEach": 40, "give": [{ "itemId": 4306, "qty": 2 }] }),
        ]);
    }

    #[test]
    fn answers_become_sync_ids_and_hostile_ids_are_dropped() {
        let v = json!({ "acked": ["ord00002", "bad id\"]]", 5], "rejected": [{ "id": "clm00003", "reason": "over_remaining" }, { "id": "clm00004", "reason": "Evil\"]] x" }, { "id": "no" }] });
        assert_eq!(ack_ids(&v), vec!["o.ord00002", "x.clm00003.over_remaining", "x.clm00004.vilx"]);
        assert!(ack_ids(&json!({})).is_empty());
    }
}
