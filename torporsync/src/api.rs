//! Client for the aggro.torpor.dk sync API (docs/plans/2026-12-07-sync-protocol.md, section "TorporSync").
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, hash::{DefaultHasher, Hash, Hasher}, io::Read, sync::Mutex, time::Duration};

pub struct Api {
    pub base: String,
    pub token: Option<String>,
    http: reqwest::blocking::Client,
}

#[derive(Deserialize, Debug)]
pub struct LinkStart {
    pub code: String,
    pub poll: String,
    #[serde(rename = "expiresIn", default = "ten_min")]
    pub expires_in: u64,
}
fn ten_min() -> u64 {
    600
}

/// One map point of an answer (zone name as the game shows it, x and y 0-100).
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct Pin {
    #[serde(default)]
    pub zone: String,
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub label: String,
    /// route step 1..=30 (None: a plain point)
    #[serde(default)]
    pub n: Option<i64>,
    #[serde(default)]
    pub kind: Option<String>,
    /// uiMapID, instead of a zone name
    #[serde(default)]
    pub map: Option<i64>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct Answer {
    pub id: String,
    pub ts: u64,
    pub text: String,
    #[serde(default)]
    pub guide: Option<String>,
    /// the /way line for the copy box
    #[serde(default)]
    pub copy: Option<String>,
    #[serde(default)]
    pub pins: Vec<Pin>,
    /// F300: John's tool calls for the addon's registry (Tools.lua checks each against its schema)
    #[serde(default)]
    pub tools: Vec<ToolCall>,
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
pub struct ToolCall {
    pub name: String,
    #[serde(default)]
    pub args: serde_json::Map<String, Value>,
}

#[derive(Deserialize, Debug)]
pub struct Answers {
    #[serde(default)]
    pub answers: Vec<Answer>,
    #[serde(default)]
    pub cursor: String,
}

/// Network trouble and 5xx/429 are worth retrying; other 4xx are not.
#[derive(Debug)]
pub struct Retryable(pub String);
impl std::fmt::Display for Retryable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for Retryable {}

/// Any other refusal (4xx), with the site's own short word for why ("wrong_realm")
#[derive(Debug)]
pub struct Refused {
    pub code: String,
    text: String,
}
impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.text)
    }
}
impl std::error::Error for Refused {}

/// Run `f`, retrying Retryable errors after each delay in `delays` (so delays.len()+1 tries).
pub fn retry<T>(delays: &[Duration], mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut i = 0;
    loop {
        match f() {
            Err(e) if e.downcast_ref::<Retryable>().is_some() && i < delays.len() => {
                std::thread::sleep(delays[i]);
                i += 1;
            }
            r => return r,
        }
    }
}

/// The site refused the body as too big (HTTP 413): never worth sending again as it is
pub fn too_big(e: &anyhow::Error) -> bool {
    e.to_string().starts_with("HTTP 413")
}
/// The site does not take this link (HTTP 401): revoked, as when the computer is linked again while the program runs. That says nothing about what was sent: it waits for the new link
pub fn unlinked(e: &anyhow::Error) -> bool {
    e.to_string().starts_with("HTTP 401")
}
/// The bodies refused with a 413, by hash. Every uploader tries again on its next pass, and the same bytes would only be refused again.
static TOO_BIG: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());

pub fn backoff() -> Vec<Duration> {
    [2, 5, 15, 60, 300].iter().map(|s| Duration::from_secs(*s)).collect()
}

/// Signed updates kept per fetch and written to Sync.lua; the addon reads as many from 4.28.4 on (Updates.lua IngestSync, 26 before). The server puts what
/// older addons do not know last.
pub const MAX_UPDATES: usize = 40;

/// `<16 hex>.<base64url>.<base64url>`, <= 16000 chars. Payloads are written into Lua source, so this whitelist is the injection guard.
pub fn update_ok(p: &str) -> bool {
    let mut it = p.split('.');
    let b64 = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_');
    p.len() <= 16000 && matches!((it.next(), it.next(), it.next(), it.next()), (Some(a), Some(b), Some(c), None) if a.len() == 16 && a.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) && b64(b) && b64(c))
}

/// (code, sentence) of the site's refusal, {"error": "<code>", "message": "<sentence>"} or the older {"error": {"code", "message"}}. Without a sentence the body as it came
/// (at most 200 characters), nothing for a web page: that is the proxy's in front of the site, or a hotel's login.
fn said(body: &str) -> (String, String) {
    let v: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let e = &v["error"];
    let code = e.as_str().or(e["code"].as_str()).unwrap_or("");
    let text = v["message"].as_str().or(e["message"].as_str()).unwrap_or(if code.is_empty() { body.trim() } else { code });
    (code.into(), if text.starts_with('<') { String::new() } else { text.chars().take(200).collect() })
}

/// While the player waits for a link: the window's own server answers within 30 seconds, so the site gets less
const LINK_WAIT: Duration = Duration::from_secs(20);

impl Api {
    pub fn new(base: &str, token: Option<String>) -> Api {
        let http = reqwest::blocking::Client::builder().timeout(Duration::from_secs(60)).redirect(reqwest::redirect::Policy::none()).user_agent(concat!("torporsync/", env!("CARGO_PKG_VERSION"))).build().expect("http client");
        Api { base: base.trim_end_matches('/').into(), token, http }
    }
    fn req(&self, m: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        let r = self.http.request(m, format!("{}{}", self.base, path));
        match &self.token {
            Some(t) => r.bearer_auth(t),
            None => r,
        }
    }
    fn send(&self, r: reqwest::blocking::RequestBuilder) -> Result<reqwest::blocking::Response> {
        // the innermost reason ("Connection refused"): reqwest itself only says "error sending request"
        let network = |e: reqwest::Error| {
            let why = std::iter::successors(Some(&e as &dyn std::error::Error), |x| x.source()).last().map(|x| x.to_string()).unwrap_or_default();
            anyhow::Error::new(Retryable(format!("the guild site did not answer ({why})")))
        };
        let r = r.build().map_err(network)?;
        let (path, body) = (r.url().path(), r.body().and_then(|b| b.as_bytes()).unwrap_or_default());
        let gave_up = format!("HTTP 413: {path} is too big for the guild site ({} KB), not sent again until it changes", body.len() / 1000);
        let mut h = DefaultHasher::new();
        (r.url().as_str(), body).hash(&mut h);
        let (id, refused) = (h.finish(), || TOO_BIG.lock().unwrap_or_else(|e| e.into_inner()));
        if refused().contains(&id) { bail!(gave_up) }
        let resp = self.http.execute(r).map_err(network)?;
        let s = resp.status();
        if s.is_success() {
            // the site never answers with a web page: that is something between here and there (a filter, a login page)
            if resp.headers().get("content-type").is_some_and(|c| c.as_bytes().starts_with(b"text/html")) {
                return Err(Retryable("a web page came back, not the guild site's answer".into()).into());
            }
            return Ok(resp);
        }
        if s.as_u16() == 413 {
            refused().insert(id);
            crate::status::error(&gave_up);
            bail!(gave_up)
        }
        let (code, text) = said(&resp.text().unwrap_or_default());
        let text = format!("HTTP {}: {}", s.as_u16(), if text.is_empty() { s.canonical_reason().unwrap_or("no reason given") } else { &text });
        if s.is_server_error() || s.as_u16() == 429 { Err(Retryable(text).into()) } else { Err(Refused { code, text }.into()) }
    }

    pub fn link_start(&self, device: &str) -> Result<LinkStart> {
        let s: LinkStart = self.send(self.req(reqwest::Method::POST, "/api/sync/link/start").json(&json!({ "device": device })).timeout(LINK_WAIT))?.json()?;
        // the code goes into a URL handed to `cmd /c start` on Windows: letters, digits, - and _ only (no & | ^ ...)
        if s.code.is_empty() || s.code.len() > 64 || !s.code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            anyhow::bail!("the site sent a link code that is not valid");
        }
        Ok(s)
    }
    /// None while the member has not confirmed on the site yet.
    pub fn link_poll(&self, poll: &str) -> Result<Option<String>> {
        let r = self.send(self.req(reqwest::Method::POST, "/api/sync/link/poll").json(&json!({ "poll": poll })).timeout(LINK_WAIT))?;
        let accepted = r.status().as_u16() == 202;
        let v: Value = r.json().unwrap_or(Value::Null);
        if accepted {
            return Ok(None);
        }
        Ok(v["token"].as_str().map(String::from))
    }
    pub fn unlink(&self) -> Result<()> {
        self.send(self.req(reqwest::Method::DELETE, "/api/sync/link"))?;
        Ok(())
    }
    /// A TSIM-* string to the same import the site's paste box uses.
    pub fn import(&self, string: &str) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/import").json(&json!({ "string": string })))?.json()?)
    }
    /// Sealed relay blobs [(kid, bid, sealed)] -> "<kid>.<bid>" ids to list as acked: stored, duplicate or rejected for good (the addon may drop all of them).
    /// The server answers per blob: `acked: ["kid.bid"]`, `rejected: [{id: "kid.bid", reason}]`; a 5xx is retried by the caller (api::retry), nothing dropped.
    pub fn relay(&self, blobs: &[(String, String, String)]) -> Result<Vec<String>> {
        let b: Vec<Value> = blobs.iter().map(|(k, i, b)| json!({ "kid": k, "bid": i, "sealed": b })).collect();
        let v: Value = self.send(self.req(reqwest::Method::POST, "/api/sync/relay").json(&json!({ "blobs": b })))?.json()?;
        let ids = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str().or(x["id"].as_str()).map(String::from)).collect::<Vec<_>>()).unwrap_or_default();
        Ok([ids("acked"), ids("rejected")].concat())
    }
    /// Guild activity items (who, type, ts, text) -> `{"stored":N}`.
    pub fn activity(&self, items: &[(String, String, u64, String)]) -> Result<Value> {
        let a: Vec<Value> = items.iter().map(|(w, t, ts, x)| json!({ "who": w, "type": t, "ts": ts, "text": x })).collect();
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/activity").json(&json!({ "items": a })))?.json()?)
    }
    /// Journey events of one character ("Name-Realm") -> `{"stored":N}`; 403 when the character is not on this account.
    pub fn journey(&self, char: &str, events: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/journey").json(&json!({ "char": char, "events": events })))?.json()?)
    }
    /// Run awards and trophies of one character ("First-Surname") -> `{"stored":N,"trophies":N}`; 403 when the character is not on this account.
    pub fn runs(&self, char: &str, runs: &[&Value], trophies: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/runs").json(&json!({ "char": char, "runs": runs, "trophies": trophies })))?.json()?)
    }
    /// Confirmed loot awards of one character ("First-Surname") -> `{"stored":N}`; 403 when the character is not on this account.
    pub fn awards(&self, char: &str, awards: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/loot-awards").json(&json!({ "char": char, "awards": awards })))?.json()?)
    }
    /// In-game raid sign-ups of one character ("First-Surname") -> `{"stored":N}`; 403 when the character is not on this account.
    pub fn signups(&self, char: &str, signups: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/signups").json(&json!({ "char": char, "signups": signups })))?.json()?)
    }
    /// Raid boss tries of one character ("First-Surname"), <= 100 -> `{"stored":N}`; 403 when the character is not on this account.
    pub fn raid_tries(&self, char: &str, tries: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/raidtries").json(&json!({ "char": char, "tries": tries })))?.json()?)
    }
    /// Trail chunks of one character ("Name-Realm") -> `{"stored":N}`; 403 when the character is not on this account.
    pub fn trail(&self, char: &str, chunks: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/trail").json(&json!({ "char": char, "chunks": chunks })))?.json()?)
    }
    /// "Upload my trail" turned off: the server deletes the character's trail, share and events -> `{"deleted":N}`.
    pub fn trail_forget(&self, char: &str) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/trail/forget").json(&json!({ "char": char })))?.json()?)
    }
    /// Trail events of one character (owner-only on the server) -> `{"stored":N}`.
    pub fn trail_events(&self, char: &str, events: &[&Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/trail/events").json(&json!({ "char": char, "events": events })))?.json()?)
    }
    /// Guild member positions + dungeon map bounds -> `{"stored":N}`.
    pub fn positions(&self, items: &[Value], bounds: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/positions").json(&json!({ "items": items, "mapBounds": bounds })))?.json()?)
    }
    /// Members' profession cooldowns (profcd.rs) -> `{"stored":N}`.
    pub fn profcd(&self, items: &[Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/profcd").json(&json!({ "items": items })))?.json()?)
    }
    /// The addon's order outbox items (orders.rs) -> `{"acked":[oid],"rejected":[{id,reason}]}`.
    pub fn orders(&self, items: &[Value]) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/orders").json(&json!({ "items": items })))?.json()?)
    }
    /// One softres.it raid code's reserves (softres.rs) -> `{"stored":N,"rejected":M}`; stored 0 means the entry stays queued, a 4xx
    /// means the caller drops the entry, 429/5xx keeps it queued. `raid`: the softres.it raid/instance name when the raid JSON
    /// carries one (server/softres.js keeps it, the addon scopes the shared list with it).
    pub fn softres(&self, code: &str, at: u64, reserves: &[Value], raid: Option<&str>) -> Result<Value> {
        let mut b = json!({ "code": code, "at": at, "reserves": reserves });
        if let Some(r) = raid {
            b["raid"] = json!(r);
        }
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/softres").json(&b))?.json()?)
    }
    /// `/tsroll clear`: forget the member's own server uploads for one code, or all of them (code = None) -> `{"forgotten":N}`.
    pub fn softres_forget(&self, code: Option<&str>) -> Result<Value> {
        let path = match code {
            Some(c) => format!("/api/sync/softres?code={c}"),
            None => "/api/sync/softres".into(),
        };
        Ok(self.send(self.req(reqwest::Method::DELETE, &path))?.json()?)
    }
    /// One book's price deltas (prices.rs) -> `{"stored":{raw,daily}}`.
    pub fn prices(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/prices").json(body))?.json()?)
    }
    /// Consent withdrawn: the server forgets this account's shared prices.
    pub fn prices_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/prices"))?.json()?)
    }
    /// One SavedVariables file's own loot per mob (farms.rs) -> `{"stored":N,"rejected":N}`.
    pub fn farms(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/farms").json(body))?.json()?)
    }
    /// SYNC-01: one SavedVariables file's finished dungeon runs (routerec.rs, consent "routes") -> `{"stored":N}`.
    pub fn routes(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/routes").json(body))?.json()?)
    }
    /// Route sharing turned off in one SavedVariables file: the server forgets that file's runs (src: farms::src_of, hex).
    pub fn routes_forget(&self, src: &str) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, &format!("/api/sync/routes?src={src}")))?.json()?)
    }
    /// GLD-04: the addon's scrubbed errors (errors.rs, consent "errors") -> `{"stored":N}`.
    pub fn errors(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/errors").json(body))?.json()?)
    }
    /// Error reports turned off: the server forgets this account's.
    pub fn errors_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/errors"))?.json()?)
    }
    /// SOC-09: the shared player ratings of one account (ratings.rs, consent "ratings") -> `{"stored","rejected"}`.
    pub fn ratings(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/ratings").json(body))?.json()?)
    }
    /// Rating sharing turned off: the server forgets this account's ratings.
    pub fn ratings_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/ratings"))?.json()?)
    }
    /// The guild's rating totals (ratings.rs) -> `{"at","ratings":{"<realm>/<first surname>":{"up","down","raters","score","tags"}}}`.
    pub fn ratings_aggregate(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/ratings/aggregate"))?.take(4 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// 4.20.1 "Scan server": one part of a finished in-game item scan (itemscan.rs) -> `{"part","parts","done"}`.
    pub fn items(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/items").json(body).timeout(Duration::from_secs(120)))?.json()?)
    }
    /// Gold board / emote stats rows (boards.rs) -> `{"gold":N,"emotes":N,"rejected":N}`.
    pub fn boards(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/boards").json(body))?.json()?)
    }
    /// A board consent turned off (kind "gold" | "emotes"): the server forgets this account's rows of that kind.
    pub fn boards_forget(&self, kind: &str) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, &format!("/api/sync/boards?kind={kind}")))?.json()?)
    }
    /// Farm sharing turned off in one SavedVariables file: the server forgets that file's loot (src: farms::src_of, hex).
    pub fn farms_forget(&self, src: &str) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, &format!("/api/sync/farms?src={src}")))?.json()?)
    }
    /// The guild master price history (prices.rs master_lua).
    pub fn prices_master(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/sync/prices/master"))?.take(64 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// The Blizzard feed's current prices (prices.rs now_lua); `have`: the `at` of the ones on this computer, the same again is `{"at", "same": true}`
    pub fn prices_now(&self, have: u64) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/sync/prices/now").query(&[("have", have)]))?.take(16 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// The member's own Shopping and Plan-to-sell lists (mylists.rs) -> `{"now", "shop": [..], "sell": [..]}`.
    pub fn my_lists(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/me/lists"))?.take(1 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// The member's own record, strongest character first (me.rs) -> `{"role", "characters": [{"name", "realm", ..}]}`.
    pub fn me(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/me"))?.take(1 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// One character's mount goal ticks (me.rs; `name` = "Ann/Stone" with a surname) -> `{"level", "money", "goals": {..}}`.
    pub fn mount_goal(&self, realm: &str, name: &str) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, &format!("/api/mount-goal/{realm}/{name}")))? .take(1 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// The member's detected playstyle (me.rs) -> `{"style", "reason", "override", "signals"}`.
    pub fn playstyle(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/playstyle"))?.take(1 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// My guild dues (dues.rs) -> `{"rule", "periods", "owed", "paid", "balance", "exempt"}`.
    pub fn treasury_me(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/treasury/me"))?.take(1 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// A treasurer's bank money log deposits (dues.rs) -> `{"stored","rejected"}`.
    pub fn treasury_bank(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/treasury").json(body))?.json()?)
    }
    /// The guild's wants (wants.rs) -> `{"at", "wants": {"<itemId>": [{"n", "g"?}]}}`.
    pub fn guild_wants(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/guild/wants"))?.take(4 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// The guild bank character's reads (guildbank.rs, consent "bankchar") -> `{"stored": N}`.
    pub fn guildbank_post(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/guildbank").json(body))?.json()?)
    }
    /// Consent "bankchar" withdrawn: the server forgets this account's guild bank parts.
    pub fn guildbank_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/guildbank"))?.json()?)
    }
    /// Guild LFG board (lfg.rs down-sync) -> `{"at", "ttl", "staleAfter", "posts": [...]}`.
    pub fn guild_lfg(&self) -> Result<Value> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/guild/lfg"))?.take(2 << 20).read_to_end(&mut out)?;
        Ok(serde_json::from_slice(&out)?)
    }
    /// Live in-game LFG posts (lfg.rs) -> `{"stored": N}`.
    pub fn lfg_post(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/lfg").json(body))?.json()?)
    }
    /// Own PvP list entries (pvplists.rs) -> `{"stored": N}`.
    pub fn pvplists_post(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/pvplists").json(body))?.json()?)
    }
    /// Consent "pvplists" withdrawn: the server forgets this account's entries.
    pub fn pvplists_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/pvplists"))?.json()?)
    }
    /// Own guild duels (duels.rs) -> `{"stored": N, "dropped": N}`.
    pub fn duels_post(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/duels").json(body))?.json()?)
    }
    /// Consent "pvpladder" withdrawn: the server forgets this account's duel lines.
    pub fn duels_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/duels"))?.json()?)
    }
    /// Consent "lfg" withdrawn: the server forgets this account's live LFG posts.
    pub fn lfg_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/lfg"))?.json()?)
    }
    /// The last scan's ladders of one AH (prices.rs) -> `{"stored":N}` | `{"stored":0,"stale":true}`.
    pub fn ladder(&self, body: &Value) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::POST, "/api/sync/ah-ladder").json(body))?.json()?)
    }
    /// Consent withdrawn: the server forgets this account's ladders.
    pub fn ladder_forget(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::DELETE, "/api/sync/ah-ladder"))?.json()?)
    }
    pub fn guild_version(&self) -> Result<String> {
        let v: Value = self.send(self.req(reqwest::Method::GET, "/api/addon/guild/version"))?.json()?;
        match (v["build"].as_str(), v["version"].as_str()) {
            (Some(b), Some(ver)) => Ok(format!("{b}/{ver}")),
            (Some(b), None) => Ok(b.into()),
            _ => bail!("version reply has no build"),
        }
    }
    /// TorporSync's own newest release as the site lists it (selfupdate.rs); `{"version": null}` when none
    pub fn torporsync_latest(&self) -> Result<Value> {
        Ok(self.send(self.req(reqwest::Method::GET, "/api/sync/torporsync/latest"))?.json()?)
    }
    pub fn guild_zip(&self) -> Result<Vec<u8>> {
        let mut out = vec![];
        self.send(self.req(reqwest::Method::GET, "/api/addon/guild.zip"))?.take(64 << 20).read_to_end(&mut out)?;
        Ok(out)
    }
    /// Signed site updates for the addon (`GET /api/sync/updates`): only payloads that pass `update_ok`, at most `MAX_UPDATES`.
    pub fn updates(&self) -> Result<Vec<String>> {
        let v: Value = self.send(self.req(reqwest::Method::GET, "/api/sync/updates").query(&[("since", "0")]))?.json()?;
        Ok(v["updates"].as_array().map(|a| a.iter().filter_map(|u| u["payload"].as_str()).filter(|p| update_ok(p)).take(MAX_UPDATES).map(String::from).collect()).unwrap_or_default())
    }
    /// One John question: `snapshot` = the reassembled TSJ1 payload (base64url of the snapshot JSON)
    pub fn ask_relay(&self, session: &str, id: &str, snapshot: &str) -> Result<()> {
        self.send(self.req(reqwest::Method::POST, "/api/ai/ask/relay").json(&json!({ "session": session, "id": id, "snapshot": snapshot })))?;
        Ok(())
    }
    /// Long-poll: returns as soon as there are answers after `after`, or empty after about `wait` seconds.
    pub fn answers(&self, after: &str, wait: u64) -> Result<Answers> {
        let r = self.req(reqwest::Method::GET, "/api/ai/ask/answers").query(&[("after", after), ("wait", &wait.to_string())]).timeout(Duration::from_secs(wait + 15));
        Ok(self.send(r)?.json()?)
    }
}

#[cfg(test)]
mod update_tests {
    use super::update_ok;
    #[test]
    fn whitelist() {
        assert!(update_ok("0123456789abcdef.abc-_Z9.x_y-"));
        for bad in ["0123456789abcde.a.b", "0123456789ABCDEF.a.b", "0123456789abcdef.a.b.c", "0123456789abcdef.a", "0123456789abcdef..b", "0123456789abcdef.a\"b.c", "0123456789abcdef.a]].c", "0123456789abcdef.a.b\n", "0123456789abcdef.a.b=", ""] {
            assert!(!update_ok(bad), "{bad}");
        }
        assert!(!update_ok(&format!("0123456789abcdef.{}.b", "a".repeat(16000))));
        assert!(update_ok(&format!("0123456789abcdef.{}.b", "a".repeat(15900))));
    }
}

#[cfg(test)]
mod said_tests {
    use super::said;
    #[test]
    fn an_error_shows_the_sites_sentence_not_its_json() {
        // server/app.js: out = { error: e.code, message: e.message }
        for (body, code, text) in [(r#"{"error":"forbidden","message":"Not your guild character"}"#, "forbidden", "Not your guild character"), (r#"{"error":{"code":"forbidden","message":"Not your guild character"}}"#, "forbidden", "Not your guild character"),
            (r#"{"error":"wrong_realm"}"#, "wrong_realm", "wrong_realm"), ("<html>502 Bad Gateway</html>", "", ""), (r#"{"ok":false}"#, "", r#"{"ok":false}"#)] { assert_eq!(said(body), (code.into(), text.into())) }
        assert_eq!(said(&"ø".repeat(300)).1.chars().count(), 200);
    }
}
