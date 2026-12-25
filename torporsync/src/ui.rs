//! The TorporSync window: a local web page served by this process (spec: runbooks/ai/specs/parity/torporsync-ui.md).
//! Security first: loopback only, a one-use launch code, an HttpOnly session cookie, CSRF + Origin + Host checks, a strict CSP,
//! and never the token, the ntfy topic or the webhook on the wire. The page is vanilla JS in `ui/`, embedded below.
use crate::{api::Api, config::{self, Config, Dirs}, discover, down, run, selfupdate, shortcut, status, up};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}, mpsc},
    time::Duration,
};

pub const MAX_BODY: usize = 64 * 1024;
pub const CODE_TTL: u64 = 60;
pub const SESSION_IDLE: u64 = 12 * 3600;
pub const MAX_SESSIONS: usize = 4;
const WORKERS: usize = 4;
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

const INDEX: &str = include_str!("../ui/index.html");
const APP_JS: &str = include_str!("../ui/app.js");
const UI_CSS: &str = include_str!("../ui/ui.css");
const FONTS: [(&str, &[u8]); 3] = [
    ("cinzel-700.woff2", include_bytes!("../ui/fonts/cinzel-700.woff2")),
    ("inter-latin-var.woff2", include_bytes!("../ui/fonts/inter-latin-var.woff2")),
    ("jetbrains-mono-latin-400.woff2", include_bytes!("../ui/fonts/jetbrains-mono-latin-400.woff2")),
];

/// Consent kind -> the words the Privacy screen shows (copied from Consent.lua's kinds; an unknown kind shows its raw key).
pub const CONSENT_LABELS: [(&str, &str); 47] = [
    ("net", "Talk to guildmates' TorporSim"), ("relay", "Relay my progress"), ("activity", "Activity notes"), ("position", "Map position"),
    ("voice", "Proximity voice"), ("prices", "AH prices"), ("farms", "Farming"), ("podium", "Run podium"), ("trail", "Trail"),
    ("routes", "Dungeon routes"), ("profcd", "Profession cooldowns"), ("wants", "Items I want"), ("gear", "Gear score"),
    ("shipshare", "Boat and zeppelin timings"), ("stats", "Lifetime statistics"), ("rep", "Reputations"), ("pings", "Map pings"),
    ("groupxp", "Level and XP to my group"), ("goals", "Goals"), ("guildbank", "Guild bank ledger"), ("qparty", "Quest progress to my party"),
    ("deathpins", "Where I die"), ("raidprep", "Raid readiness"), ("pvpladder", "PvP numbers"), ("partyquests", "Dungeon quests"),
    ("lfgcards", "Group finder cards"), ("errors", "Error reports"), ("lfg", "Looking-for-group post"), ("raretimers", "Rare timers"),
    ("personal", "Personal data"), ("pvplists", "PvP lists"), ("ratings", "Player ratings"), ("friendsmap", "Position to friends"),
    ("playercache", "Players I see"), ("fellowship", "Who I group with"), ("goldboard", "Gold board"), ("emotestats", "Emote stats"),
    ("duesbank", "Dues and bank log"), ("wpvp", "World-PvP captures"), ("bankchar", "Guild bank character"), ("goldfarm", "Gold farming"), ("raidprep2", "Raid readiness (more)"), ("signups", "Raid signups"),
    ("journey", "Journey events"), ("orders", "Crafting orders"), ("softres", "Soft-reserve lists"), ("items", "Item scan"),
];

// ---------------------------------------------------------------- request / response

pub struct Req {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn h(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn q(&self, key: &str) -> Option<String> {
        self.query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| urldecode(v))
    }
    fn json(&self) -> Result<Value, Resp> {
        serde_json::from_slice(&self.body).map_err(|_| Resp::err(400, "The request body is not JSON."))
    }
}

pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    fn new(status: u16, ctype: &str, body: Vec<u8>) -> Resp {
        Resp { status, headers: vec![("Content-Type".into(), ctype.into())], body }
    }
    fn json(status: u16, v: Value) -> Resp {
        Resp::new(status, "application/json", v.to_string().into_bytes())
    }
    fn ok(v: Value) -> Resp {
        Resp::json(200, v)
    }
    fn err(status: u16, msg: &str) -> Resp {
        Resp::json(status, json!({ "error": msg }))
    }
}

pub fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'%' if  b.get(i + 1).zip(b.get(i + 2)).is_some_and(|(x, y)| x.is_ascii_hexdigit() && y.is_ascii_hexdigit()) => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap_or(b'?'));
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("the OS random source");
    selfupdate::hex(&b)
}

/// Compare two secrets without stopping at the first difference.
pub fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

// ---------------------------------------------------------------- redaction

fn is_tok(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Replace the value after `marker` (case-insensitive) up to a space, quote, `&` or `)` with [hidden].
fn hide_after(s: &str, marker: &str) -> String {
    let (lower, m) = (s.to_ascii_lowercase(), marker.to_ascii_lowercase());
    let (mut out, mut at) = (String::new(), 0);
    while let Some(i) = lower[at..].find(&m) {
        let start = at + i + m.len();
        out.push_str(&s[at..start]);
        let end = s[start..].find(|c: char| c.is_whitespace() || "\"'&)".contains(c)).map_or(s.len(), |e| start + e);
        if end > start {
            out.push_str("[hidden]");
        }
        at = end;
    }
    out.push_str(&s[at..]);
    out
}

/// Log lines leave the computer's screen into a browser (and a Copy button): hide anything that looks like a secret.
pub fn redact(line: &str) -> String {
    let mut s = hide_after(line, "webhooks/");
    for m in ["Bearer ", "token=", "?code=", "&code=", "code=", "topic=", "secret="] {
        s = hide_after(&s, m);
    }
    let (mut out, mut run_start) = (String::new(), None::<usize>);
    let push_run = |out: &mut String, run: &str| out.push_str(if run.chars().count() >= 24 { "[hidden]" } else { run });
    for (i, c) in s.char_indices() {
        if is_tok(c) {
            run_start.get_or_insert(i);
        } else {
            if let Some(st) = run_start.take() {
                push_run(&mut out, &s[st..i]);
            }
            out.push(c);
        }
    }
    if let Some(st) = run_start {
        push_run(&mut out, &s[st..]);
    }
    out
}

pub struct Scrubber(Vec<String>);
impl Scrubber {
    pub fn apply(&self, line: &str) -> String {
        let mut out = line.to_string();
        for s in &self.0 {
            out = out.replace(s.as_str(), "[hidden]");
        }
        redact(&out)
    }
}

// ---------------------------------------------------------------- launch file / single instance

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct LaunchInfo {
    pub pid: u32,
    pub port: u16,
    pub launch_secret: String,
    pub started_at: u64,
}

pub fn launch_file(dirs: &Dirs) -> PathBuf {
    dirs.data.join("ui.json")
}

/// 0600 from the start (the same pattern as the token fallback file), then renamed into place.
pub fn write_launch_file(dirs: &Dirs, info: &LaunchInfo) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(&dirs.data)?;
    let f = launch_file(dirs);
    let tmp = crate::fsx::sibling(&f, ".tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(&tmp)?.write_all(serde_json::to_string(info)?.as_bytes())?;
    std::fs::rename(&tmp, &f)?;
    Ok(())
}

fn client() -> reqwest::blocking::Client {
    reqwest::blocking::Client::builder().timeout(Duration::from_secs(3)).redirect(reqwest::redirect::Policy::none()).no_proxy().build().expect("http client")
}

/// A TorporSync that answers on the port `ui.json` names (a stale file, a dead pid or another program there: None).
pub fn live_instance(dirs: &Dirs) -> Option<LaunchInfo> {
    let info: LaunchInfo = serde_json::from_str(&std::fs::read_to_string(launch_file(dirs)).ok()?).ok()?;
    let r = client().get(format!("http://127.0.0.1:{}/api/ping", info.port)).header("X-Launch", &info.launch_secret).send().ok()?;
    let v: Value = r.json().ok()?;
    (v["ok"] == true && v["pid"].as_u64() == Some(info.pid as u64)).then_some(info)
}

/// Ask a running instance for a launch code -> the URL that opens its window.
pub fn request_launch(info: &LaunchInfo) -> Result<String> {
    let r = client().post(format!("http://127.0.0.1:{}/api/launch", info.port)).header("X-Launch", &info.launch_secret).send()?;
    if !r.status().is_success() {
        bail!("the running TorporSync refused the launch request (HTTP {})", r.status().as_u16());
    }
    let v: Value = r.json()?;
    let code = v["code"].as_str().context("no launch code in the answer")?;
    Ok(format!("http://127.0.0.1:{}/open/{code}", info.port))
}

// ---------------------------------------------------------------- the server

struct Session {
    id: String,
    csrf: String,
    last: u64,
}

struct LinkState {
    poll: String,
    expires: u64,
    code: String, // the site shows the same one: the member compares them
    url: String,
}

/// Things the server does to the outside world, replaceable in tests.
pub type SyncFn = Box<dyn Fn(&Dirs, &Path) -> Result<()> + Send + Sync>;
pub type StartFn = Box<dyn Fn(Dirs, PathBuf) -> Result<()> + Send + Sync>;

pub struct Hooks {
    pub sync_once: SyncFn,
    pub start: StartFn,
    pub open_url: Box<dyn Fn(&str) + Send + Sync>,
    pub open_path: Box<dyn Fn(&Path) + Send + Sync>,
}

impl Hooks {
    pub fn real(no_browser: bool) -> Hooks {
        Hooks {
            sync_once: Box::new(run::sync_once),
            start: Box::new(|d, w| {
                run::start(d, w)?; // the threads run for the life of the process
                Ok(())
            }),
            open_url: Box::new(move |u| if !no_browser { run::open_browser(u) }),
            open_path: Box::new(open_folder),
        }
    }
}

fn open_folder(p: &Path) {
    let (cmd, arg) = if cfg!(windows) { ("explorer", p.as_os_str()) } else if cfg!(target_os = "macos") { ("open", p.as_os_str()) } else { ("xdg-open", p.as_os_str()) };
    let _ = std::process::Command::new(cmd).arg(arg).spawn();
}

pub struct Ui {
    dirs: Dirs,
    port: u16,
    addr: std::net::SocketAddr,
    secret: String,
    codes: Mutex<Vec<(String, u64)>>,
    sessions: Mutex<Vec<Session>>,
    clock: Box<dyn Fn() -> u64 + Send + Sync>,
    hooks: Hooks,
    busy: AtomicBool,
    started: AtomicBool,
    restart_needed: AtomicBool, // the running sync threads hold the old token: a new link needs a restart
    link: Mutex<Option<LinkState>>,
    update_cache: Mutex<Option<(u64, Value)>>,
    server: Mutex<Option<tiny_http::Server>>,
}

fn secs() -> u64 {
    status::now()
}

impl Ui {
    /// Bind 127.0.0.1 on a port the OS picks. Never any other address.
    pub fn bind(dirs: Dirs, hooks: Hooks, clock: Box<dyn Fn() -> u64 + Send + Sync>) -> Result<Arc<Ui>> {
        let server = tiny_http::Server::http("127.0.0.1:0").map_err(|e| anyhow::anyhow!("cannot start the window server: {e}"))?;
        let addr = server.server_addr().to_ip().context("no ip address")?;
        let port = addr.port();
        Ok(Arc::new(Ui {
            dirs, port, addr, secret: rand_hex(32), codes: Mutex::new(vec![]), sessions: Mutex::new(vec![]), clock, hooks,
            busy: AtomicBool::new(false), started: AtomicBool::new(false), restart_needed: AtomicBool::new(false), link: Mutex::new(None), update_cache: Mutex::new(None),
            server: Mutex::new(Some(server)),
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn addr(&self) -> std::net::SocketAddr {
        self.addr
    }
    pub fn launch_secret(&self) -> &str {
        &self.secret
    }
    pub fn info(&self) -> LaunchInfo {
        LaunchInfo { pid: std::process::id(), port: self.port, launch_secret: self.secret.clone(), started_at: secs() }
    }
    fn now(&self) -> u64 {
        (self.clock)()
    }

    /// A one-use code (60 s) for `/open/<code>`.
    pub fn new_code(&self) -> String {
        let (code, now) = (rand_hex(32), self.now());
        let mut c = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        c.retain(|(_, t)| now < t + CODE_TTL);
        c.push((code.clone(), now));
        if c.len() > 8 {
            c.remove(0);
        }
        code
    }
    pub fn open_url(&self, code: &str) -> String {
        format!("http://127.0.0.1:{}/open/{code}", self.port)
    }

    fn take_code(&self, code: &str) -> bool {
        let now = self.now();
        let mut c = self.codes.lock().unwrap_or_else(|e| e.into_inner());
        let pos = c.iter().position(|(k, _)| ct_eq(k, code));
        match pos.map(|i| c.remove(i)) {
            Some((_, t)) => now < t + CODE_TTL,
            None => false,
        }
    }

    fn new_session(&self) -> String {
        let (id, now) = (rand_hex(32), self.now());
        let mut s = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|x| now < x.last + SESSION_IDLE);
        s.push(Session { id: id.clone(), csrf: rand_hex(32), last: now });
        while s.len() > MAX_SESSIONS {
            s.remove(0);
        }
        id
    }

    /// The csrf value of a live session (touches its idle clock).
    fn session(&self, req: &Req) -> Option<String> {
        let cookie = req.h("Cookie")?;
        let id = cookie.split(';').filter_map(|c| c.trim().strip_prefix("ts_s=")).next()?;
        let now = self.now();
        let mut s = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        s.retain(|x| now < x.last + SESSION_IDLE);
        let x = s.iter_mut().find(|x| ct_eq(&x.id, id))?;
        x.last = now;
        Some(x.csrf.clone())
    }

    /// Every response carries these.
    fn finish(&self, mut r: Resp) -> Resp {
        for (k, v) in [
            ("Content-Security-Policy", CSP),
            ("X-Content-Type-Options", "nosniff"),
            ("Referrer-Policy", "no-referrer"),
            ("Cache-Control", "no-store"),
        ] {
            r.headers.push((k.into(), v.into()));
        }
        r
    }

    pub fn handle(self: &Arc<Self>, req: &Req) -> Resp {
        let r = self.route(req);
        self.finish(r)
    }

    fn route(self: &Arc<Self>, req: &Req) -> Resp {
        // DNS rebinding: only the exact loopback host and port
        if req.h("Host") != Some(&format!("127.0.0.1:{}", self.port)) {
            return Resp::err(421, "Wrong host.");
        }
        let (m, p) = (req.method.as_str(), req.path.as_str());
        if m == "POST" && p == "/api/launch" {
            return match req.h("X-Launch") {
                Some(s) if ct_eq(s, &self.secret) => Resp::ok(json!({ "code": self.new_code() })),
                _ => Resp::err(403, "Not allowed."),
            };
        }
        if m == "GET" && let Some(code) = p.strip_prefix("/open/") {
            if !self.take_code(code) {
                return Resp::err(401, "That link was already used or has expired. Open TorporSync from its shortcut or run `torporsync ui`.");
            }
            let id = self.new_session();
            let mut r = Resp::new(303, "text/plain", vec![]);
            r.headers.push(("Location".into(), "/".into()));
            r.headers.push(("Set-Cookie".into(), format!("ts_s={id}; HttpOnly; SameSite=Strict; Path=/")));
            return r;
        }
        if m == "GET" && p == "/api/ping" && req.h("X-Launch").is_some_and(|s| ct_eq(s, &self.secret)) {
            return Resp::ok(json!({ "ok": true, "pid": std::process::id() }));
        }
        let Some(csrf) = self.session(req) else {
            return if p.starts_with("/api/") {
                Resp::err(401, "No session. Open TorporSync from its shortcut or run `torporsync ui`.")
            } else {
                Resp::new(401, "text/html; charset=utf-8", b"<!doctype html><meta charset=utf-8><title>TorporSync</title><p>Open TorporSync from its shortcut or run <code>torporsync ui</code>.</p>".to_vec())
            };
        };
        if m != "GET" {
            let origin_ok = req.h("Origin").is_none_or(|o| o == format!("http://127.0.0.1:{}", self.port));
            let fetch_ok = req.h("Sec-Fetch-Site").is_none_or(|s| s == "same-origin");
            let ctype_ok = req.h("Content-Type").is_some_and(|c| c.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json"));
            if !(req.h("X-CSRF").is_some_and(|c| ct_eq(c, &csrf)) && ctype_ok && origin_ok && fetch_ok) {
                return Resp::err(403, "Request refused (missing or wrong CSRF details).");
            }
        }
        if m == "GET" && !p.starts_with("/api/") {
            return self.asset(p);
        }
        match self.api(req, &csrf) {
            Ok(r) | Err(r) => r,
        }
    }

    fn asset(&self, p: &str) -> Resp {
        match p {
            "/" | "/index.html" => Resp::new(200, "text/html; charset=utf-8", INDEX.as_bytes().to_vec()),
            "/app.js" => Resp::new(200, "text/javascript; charset=utf-8", APP_JS.as_bytes().to_vec()),
            "/ui.css" => Resp::new(200, "text/css; charset=utf-8", UI_CSS.as_bytes().to_vec()),
            _ => match p.strip_prefix("/fonts/").and_then(|n| FONTS.iter().find(|(f, _)| *f == n)) {
                Some((_, b)) => Resp::new(200, "font/woff2", b.to_vec()),
                None => Resp::err(404, "Not found."),
            },
        }
    }

    /// `redact` plus the exact secrets this computer holds (token, ntfy topic, webhook), whatever they look like.
    fn scrubber(&self) -> Scrubber {
        let cfg = self.cfg();
        let mut secrets: Vec<String> = self.dirs.token_get().into_iter().collect();
        for s in [cfg.ntfy_topic, cfg.discord_webhook].into_iter().flatten() {
            secrets.extend(s.rsplit('/').filter(|p| !p.is_empty()).take(2).map(String::from));
            secrets.push(s);
        }
        secrets.retain(|s| s.len() >= 4);
        Scrubber(secrets)
    }
    fn scrub(&self, line: &str) -> String {
        self.scrubber().apply(line)
    }

    fn clean_run(&self, mut r: config::LastRun) -> config::LastRun {
        r.err = r.err.map(|e| self.scrub(&e));
        r
    }

    fn cfg(&self) -> Config {
        self.dirs.load()
    }
    fn wow(&self) -> Option<PathBuf> {
        self.cfg().wow.as_deref().and_then(discover::resolve)
    }
    fn site_api(&self) -> Api {
        Api::new(&self.dirs.api(), self.dirs.token_get())
    }

    /// Start the sync threads once the game folder is valid and the computer is linked.
    pub fn maybe_start(&self) {
        if self.started.load(Ordering::SeqCst) || self.dirs.token_get().is_none() {
            return;
        }
        let Some(w) = self.wow() else { return };
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Err(e) = (self.hooks.start)(self.dirs.clone(), w) {
            self.started.store(false, Ordering::SeqCst);
            self.dirs.log(&format!("could not start syncing: {e}"));
            status::up_err(&self.dirs, &format!("could not start syncing: {e}"));
        }
    }

    fn api(self: &Arc<Self>, req: &Req, csrf: &str) -> Result<Resp, Resp> {
        let bad = |m: &str| Resp::err(400, m);
        let unsaved = |e: anyhow::Error| Resp::err(500, &format!("The setting could not be saved: {e}"));
        let (m, p) = (req.method.as_str(), req.path.as_str());
        Ok(match (m, p) {
            ("GET", "/api/session") => Resp::ok(json!({ "csrf": csrf, "version": env!("CARGO_PKG_VERSION") })),
            ("GET", "/api/ping") => Resp::ok(json!({ "ok": true, "pid": std::process::id() })),
            ("GET", "/api/status") => Resp::ok(self.status_json()),
            ("POST", "/api/sync-now") => {
                let (Some(w), true) = (self.wow(), self.dirs.token_get().is_some()) else { return Err(bad("Choose the game folder and link this computer first.")) };
                if self.busy.swap(true, Ordering::SeqCst) {
                    return Ok(Resp::json(409, json!({ "busy": true })));
                }
                let (dirs, ui) = (self.dirs.clone(), self.clone());
                std::thread::spawn(move || {
                    if let Err(e) = (ui.hooks.sync_once)(&dirs, &w) {
                        dirs.log(&format!("sync now: {e}"));
                        status::up_err(&dirs, &format!("sync now: {e}"));
                    }
                    ui.busy.store(false, Ordering::SeqCst);
                });
                Resp::json(202, json!({ "started": true }))
            }
            ("GET", "/api/wow/candidates") => Resp::ok(self.candidates_json()),
            ("GET", "/api/fs/list") => return fs_list(&req.q("path").unwrap_or_default()),
            ("POST", "/api/wow/check") => {
                let path = req.json()?["path"].as_str().map(String::from).ok_or_else(|| bad("path is missing"))?;
                if is_network_path(&path) {
                    return Err(bad("Network folders are not supported. Pick a folder on this computer."));
                }
                let (f, problems) = discover::validate(Path::new(&path), self.cfg().guild_build.as_deref());
                let ok = f.is_some() && !problems.iter().any(|p| p.level == "error");
                Resp::ok(json!({ "ok": ok, "path": f.map_or(path, |f| f.display().to_string()), "problems": problems }))
            }
            ("POST", "/api/wow") => {
                let path = req.json()?["path"].as_str().map(String::from).ok_or_else(|| bad("path is missing"))?;
                if is_network_path(&path) {
                    return Err(bad("Network folders are not supported. Pick a folder on this computer."));
                }
                let (f, problems) = discover::validate(Path::new(&path), self.cfg().guild_build.as_deref());
                let has_error = problems.iter().any(|p| p.level == "error");
                if let (Some(f), false) = (&f, has_error) {
                    if self.started.load(Ordering::SeqCst) && self.wow().as_ref() != Some(f) { self.restart_needed.store(true, Ordering::SeqCst) } // the running threads hold the old folder
                    self.dirs.update_config(|c| c.wow = Some(f.clone())).map_err(unsaved)?;
                    if let Err(e) = crate::inbox::install(&run::addons(f)) {
                        self.dirs.log(&format!("inbox addons: {e}"));
                    }
                    self.maybe_start();
                    Resp::ok(json!({ "ok": true, "path": f.display().to_string(), "problems": problems }))
                } else {
                    Resp::ok(json!({ "ok": false, "path": path, "problems": problems }))
                }
            }
            ("POST", "/api/link/start") => {
                let host = std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "this computer".into());
                let api = self.site_api();
                let s = api.link_start(&host).map_err(|e| Resp::err(502, &self.scrub(&format!("The link could not be started: {e}"))))?;
                let url = format!("{}/#/me?link={}", api.base, s.code);
                *self.link.lock().unwrap_or_else(|e| e.into_inner()) = Some(LinkState { poll: s.poll, expires: self.now() + s.expires_in, code: s.code.clone(), url: url.clone() });
                (self.hooks.open_url)(&url);
                Resp::ok(json!({ "url": url, "code": s.code }))
            }
            ("GET", "/api/link/poll") => Resp::ok(self.link_poll()),
            ("POST", "/api/link/cancel") => {
                self.link.lock().unwrap_or_else(|e| e.into_inner()).take(); // or the Account page would go on with it when it is opened again
                Resp::ok(json!({ "ok": true }))
            }
            ("POST", "/api/unlink") => {
                let revoked = self.dirs.token_get().is_none_or(|_| self.site_api().unlink().is_ok());
                self.dirs.token_clear();
                self.restart_needed.store(self.started.load(Ordering::SeqCst), Ordering::SeqCst);
                self.update_cache.lock().unwrap_or_else(|e| e.into_inner()).take();
                Resp::ok(json!({ "ok": true, "revoked": revoked }))
            }
            ("POST", "/api/site") => {
                let api = req.json()?["api"].as_str().map(|s| s.trim().trim_end_matches('/').to_string()).ok_or_else(|| bad("api is missing"))?;
                if !site_ok(&api) {
                    return Err(bad("The site must start with https:// (http://127.0.0.1 and http://localhost are for testing)."));
                }
                if self.cfg().api.as_deref().unwrap_or(config::DEFAULT_API) != api {
                    if self.dirs.token_get().is_some() {
                        let _ = self.site_api().unlink();
                        self.dirs.token_clear();
                        self.restart_needed.store(self.started.load(Ordering::SeqCst), Ordering::SeqCst);
                    }
                    self.dirs.update_config(|c| c.api = Some(api.clone())).map_err(unsaved)?;
                }
                Resp::ok(json!({ "ok": true, "site": api }))
            }
            ("GET", "/api/consent") => Resp::ok(self.consent_json()),
            ("POST", "/api/veto") => {
                let b = req.json()?;
                let kind = b["kind"].as_str().filter(|k| config::UPLOAD_KINDS.contains(k)).ok_or_else(|| bad("Unknown upload kind."))?.to_string();
                let on = b["on"].as_bool().ok_or_else(|| bad("on must be true or false"))?;
                let c = self.dirs.update_config(|c| {
                    c.upload_veto.retain(|k| *k != kind);
                    if on {
                        c.upload_veto.push(kind);
                    }
                }).map_err(unsaved)?;
                Resp::ok(json!({ "ok": true, "veto": c.upload_veto }))
            }
            ("GET", "/api/chars") => Resp::ok(self.chars_json()),
            ("POST", "/api/chars/skip") => {
                let b = req.json()?;
                let (name, realm, skip) = (b["name"].as_str().unwrap_or(""), b["realm"].as_str().unwrap_or(""), b["skip"].as_bool());
                let ok = |s: &str| !s.is_empty() && s.chars().count() <= 64 && !s.chars().any(char::is_control);
                if !ok(name) || !ok(realm) || skip.is_none() {
                    return Err(bad("name, realm and skip are needed."));
                }
                let key = format!("{name}-{realm}");
                self.dirs.update_config(|c| {
                    c.skip_chars.retain(|k| *k != key);
                    if skip == Some(true) {
                        c.skip_chars.push(key);
                    }
                }).map_err(unsaved)?;
                Resp::ok(json!({ "ok": true }))
            }
            ("GET", "/api/log") => {
                let n = req.q("lines").and_then(|l| l.parse::<usize>().ok()).unwrap_or(500).clamp(1, 2000);
                Resp::ok(self.log_json(n, &req.q("q").unwrap_or_default()))
            }
            ("POST", "/api/open") => {
                let t = req.json()?["target"].as_str().map(String::from).unwrap_or_default();
                let p = match t.as_str() {
                    "log" | "data" => self.dirs.data.clone(),
                    "addons" => run::addons(&self.wow().ok_or_else(|| bad("Choose the game folder first."))?),
                    _ => return Err(bad("Unknown folder.")),
                };
                let _ = std::fs::create_dir_all(&p);
                (self.hooks.open_path)(&p);
                Resp::ok(json!({ "ok": true }))
            }
            ("GET", "/api/update") => Resp::ok(self.update_json()),
            ("POST", "/api/update/guild") => {
                let w = self.wow().ok_or_else(|| bad("Choose the game folder first."))?;
                if self.dirs.token_get().is_none() {
                    return Err(bad("Link this computer first."));
                }
                let r = down::sync_guild(&self.site_api(), &self.dirs, &run::addons(&w), &crate::api::backoff()[..1]);
                self.update_cache.lock().unwrap_or_else(|e| e.into_inner()).take();
                match r {
                    Ok(installed) => {
                        status::down_ok(&self.dirs, self.cfg().guild_build.as_deref());
                        Resp::ok(json!({ "installed": installed, "build": self.cfg().guild_build }))
                    }
                    Err(e) => {
                        status::down_err(&self.dirs, &format!("guild addon: {e}"));
                        Resp::err(502, &self.scrub(&format!("The guild addon update failed: {e}")))
                    }
                }
            }
            ("POST", "/api/update/self") => {
                if self.dirs.token_get().is_none() {
                    return Err(bad("Link this computer first."));
                }
                let exe = selfupdate::update_now(&self.site_api(), env!("CARGO_PKG_VERSION")).map_err(|e| Resp::err(502, &self.scrub(&format!("The update failed, TorporSync is unchanged: {e:#}"))))?;
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(600));
                    selfupdate::restart(&exe);
                });
                Resp::ok(json!({ "restarting": true }))
            }
            ("POST", "/api/shortcut") => match shortcut::create() {
                Ok(p) => Resp::ok(json!({ "ok": true, "path": p.display().to_string() })),
                Err(e) => Resp::err(500, &self.scrub(&format!("Could not make the shortcut: {e:#}"))),
            },
            _ => Resp::err(404, "Not found."),
        })
    }

    fn status_json(&self) -> Value {
        let (cfg, st) = (self.cfg(), self.dirs.load_state());
        let (running, _up_next, down_next, errors) = status::snapshot();
        let sc = self.scrubber();
        let now = secs();
        let wow = cfg.wow.as_ref().map(|p| {
            let (_, problems) = discover::validate_with(p, None, false);
            json!({ "path": p.display().to_string(), "ok": !problems.iter().any(|x| x.level == "error"), "problems": problems })
        });
        let tok = self.dirs.token_get();
        let hint = tok.as_ref().map(|t| format!("...{}", t.chars().rev().take(4).collect::<Vec<_>>().into_iter().rev().collect::<String>()));
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "running": running,
            "sync_busy": self.busy.load(Ordering::SeqCst),
            "restart_needed": self.restart_needed.load(Ordering::SeqCst) && self.dirs.token_get().is_some(),
            "wow": wow,
            "linked": tok.is_some(),
            "account": { "name": Value::Null, "token_hint": hint },
            "site": self.dirs.api(),
            "last_up": st.last_up.map(|r| self.clean_run(r)), "last_down": st.last_down.map(|r| self.clean_run(r)),
            "next_up_in": Value::Null,
            "next_down_in": down_next.map(|t| t.saturating_sub(now)),
            "errors": errors.iter().map(|(at, m)| json!({ "at": at, "msg": sc.apply(m) })).collect::<Vec<_>>(),
            "guild_build": cfg.guild_build,
            "voice": crate::voice::configured(&cfg),
            "phone": cfg.ntfy_topic.is_some() || cfg.discord_webhook.is_some(),
            "shortcut": shortcut::exists(),
        })
    }

    fn candidates_json(&self) -> Value {
        let cfg = self.cfg();
        let mut env = discover::Env::system();
        env.saved = cfg.wow.clone();
        let guild = cfg.guild_build.as_deref();
        let list: Vec<Value> = discover::find_all(discover::this_os(), &env)
            .into_iter()
            .map(|(p, src)| {
                let (_, problems) = discover::validate_with(&p, guild, false);
                json!({ "path": p.display().to_string(), "source": src.tag(), "ok": !problems.iter().any(|x| x.level == "error"), "problems": problems, "torporsim": discover::torporsim_version(&p) })
            })
            .collect();
        Value::Array(list)
    }

    fn link_poll(&self) -> Value {
        let mut l = self.link.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = l.as_ref() else {
            // linked already, when the page missed that answer: starting to sync took longer than it waits
            return if self.dirs.token_get().is_some() { json!({ "state": "linked", "msg": "" }) } else { json!({ "state": "error", "msg": "Press \"Link this computer\" first." }) };
        };
        if self.now() >= s.expires {
            *l = None;
            return json!({ "state": "expired", "msg": "The link code expired. Press the button again." });
        }
        match self.site_api().link_poll(&s.poll) {
            Ok(None) => json!({ "state": "waiting", "msg": "", "code": s.code, "url": s.url }),
            Ok(Some(tok)) => {
                *l = None;
                drop(l);
                if let Err(e) = run::linked(&self.dirs, &self.dirs.api(), &tok) {
                    return json!({ "state": "error", "msg": self.scrub(&format!("Linked, but the token could not be saved: {e}")) });
                }
                self.maybe_start();
                json!({ "state": "linked", "msg": "" })
            }
            // busy (429, 5xx) or no network: the code stays good until it expires
            Err(e) if e.downcast_ref::<crate::api::Retryable>().is_some() => json!({ "state": "waiting", "msg": self.scrub(&run::still_waiting(&e)), "code": s.code, "url": s.url }),
            Err(e) => {
                *l = None;
                json!({ "state": "error", "msg": self.scrub(&e.to_string()) })
            }
        }
    }

    /// (account label, SavedVariables account file) in a stable order: "WoW account 1", "WoW account 2" ... (the folder names stay private)
    fn accounts(&self) -> Vec<(String, PathBuf)> {
        let Some(w) = self.wow() else { return vec![] };
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(w.join("WTF/Account")).map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default();
        dirs.sort();
        dirs.into_iter().enumerate().map(|(i, d)| (format!("WoW account {}", i + 1), d)).collect()
    }

    fn consent_json(&self) -> Value {
        let cfg = self.cfg();
        let accounts: Vec<Value> = self
            .accounts()
            .into_iter()
            .map(|(label, dir)| {
                let file = dir.join("SavedVariables").join(up::FILE);
                let mut consent = serde_json::Map::new();
                if let Ok(t) = up::read_sv(&file) {
                    for (n, v) in crate::lua::parse_file(&t).unwrap_or_default().iter() {
                        if let (true, Some(crate::lua::Lv::Table(c))) = (n == "TorporSimDB", v.get("comms").and_then(|c| c.get("consent"))) {
                            for (k, x) in c {
                                if let Some(k) = k.str().filter(|k| k.len() <= 40 && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
                                    consent.insert(k.to_string(), match x { crate::lua::Lv::Bool(b) => json!(b), _ => Value::Null });
                                }
                            }
                        }
                    }
                }
                json!({ "label": label, "file_at": std::fs::metadata(&file).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()), "consent": consent })
            })
            .collect();
        let veto: serde_json::Map<String, Value> = config::UPLOAD_KINDS.iter().map(|k| (k.to_string(), json!(config::vetoed(&cfg, k)))).collect();
        let labels: serde_json::Map<String, Value> = CONSENT_LABELS.iter().map(|(k, l)| (k.to_string(), json!(l))).collect();
        json!({ "accounts": accounts, "veto": veto, "upload_kinds": config::UPLOAD_KINDS, "labels": labels })
    }

    fn chars_json(&self) -> Value {
        let (cfg, st) = (self.cfg(), self.dirs.load_state());
        let sc = self.scrubber();
        let mut rows: std::collections::BTreeMap<String, String> = Default::default(); // key -> account label
        if let Some(w) = self.wow() {
            let accs = self.accounts();
            for p in up::saved_variable_files(&w) {
                let label = accs.iter().find(|(_, d)| p.starts_with(d)).map(|(l, _)| l.clone()).unwrap_or_default();
                if let Ok(t) = up::read_sv(&p) {
                    for key in up::char_keys(&t).into_values() {
                        rows.entry(key).or_insert(label.clone());
                    }
                }
            }
        }
        for k in st.char_ups.keys() {
            rows.entry(k.clone()).or_default();
        }
        Value::Array(rows.into_iter().map(|(key, label)| {
            let (name, realm) = key.split_once('-').unwrap_or((&key, ""));
            let last = st.char_ups.get(&key);
            json!({ "name": name, "realm": realm, "account_label": label, "last_at": last.map(|l| l.at), "ok": last.map(|l| l.ok), "err": last.and_then(|l| l.err.as_deref().map(|e| sc.apply(e))), "skip": cfg.skip_chars.contains(&key) })
        }).collect())
    }

    fn log_json(&self, n: usize, q: &str) -> Value {
        let text = std::fs::read_to_string(self.dirs.data.join("torporsync.log")).unwrap_or_default();
        let sc = self.scrubber();
        let q = q.to_lowercase();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| {
                let (at, msg) = l.split_once(' ').map_or((0, l), |(a, m)| (a.parse().unwrap_or(0), m));
                (at, sc.apply(msg))
            })
            .filter(|(_, m)| q.is_empty() || m.to_lowercase().contains(&q))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .take(n)
            .rev()
            .map(|(at, msg)| json!({ "at": at, "msg": msg }))
            .collect();
        json!({ "lines": lines, "path_hint": "torporsync.log" })
    }

    fn update_json(&self) -> Value {
        let now = secs();
        if let Some((t, v)) = &*self.update_cache.lock().unwrap_or_else(|e| e.into_inner()) && now < t + 600 {
            return v.clone();
        }
        let cfg = self.cfg();
        let (self_v, guild_v);
        if self.dirs.token_get().is_none() {
            let why = "Link this computer first.";
            self_v = json!({ "current": env!("CARGO_PKG_VERSION"), "latest": Value::Null, "notes_url": Value::Null, "can_install": false, "err": why });
            guild_v = json!({ "current": cfg.guild_build, "latest": Value::Null, "err": why });
        } else {
            let api = self.site_api();
            self_v = match selfupdate::fetch_release(&api) {
                Ok(rel) => {
                    let (latest, a) = selfupdate::plan(&rel, env!("CARGO_PKG_VERSION"));
                    let url = latest.as_ref().map(|v| format!("https://github.com/Maltahl/TorporSync/releases/tag/v{v}"));
                    json!({ "current": env!("CARGO_PKG_VERSION"), "latest": latest, "notes_url": url, "can_install": a.is_ok(), "err": a.err() })
                }
                Err(e) => json!({ "current": env!("CARGO_PKG_VERSION"), "latest": Value::Null, "notes_url": Value::Null, "can_install": false, "err": self.scrub(&format!("{e:#}")) }),
            };
            guild_v = match api.guild_version() {
                Ok(b) => json!({ "current": cfg.guild_build, "latest": b, "err": Value::Null }),
                Err(e) => json!({ "current": cfg.guild_build, "latest": Value::Null, "err": self.scrub(&e.to_string()) }),
            };
        }
        let v = json!({ "self": self_v, "guild": guild_v });
        *self.update_cache.lock().unwrap_or_else(|e| e.into_inner()) = Some((now, v.clone()));
        v
    }
}

pub fn site_ok(s: &str) -> bool {
    let host_ok = |rest: &str| rest.split('/').next().is_some_and(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:".contains(c)));
    if let Some(r) = s.strip_prefix("https://") {
        return host_ok(r) && !s.contains(['?', '#', '@', ' ']);
    }
    ["http://127.0.0.1", "http://localhost"].iter().any(|p| s.strip_prefix(p).is_some_and(|r| r.is_empty() || (r.starts_with(':') && r[1..].chars().all(|c| c.is_ascii_digit()) && r.len() > 1)))
}

/// \\server\share, //server/share, \\?\ ... : never listed, never saved
pub fn is_network_path(p: &str) -> bool {
    p.starts_with("\\\\") || p.starts_with("//") || p.contains("\\\\") && p.starts_with('\\')
}

fn roots() -> Vec<String> {
    if cfg!(windows) {
        (b'A'..=b'Z').map(|c| format!("{}:\\", c as char)).filter(|p| Path::new(p).is_dir()).collect()
    } else if cfg!(target_os = "macos") {
        vec!["/".into(), "/Volumes".into(), "/Applications".into()]
    } else {
        vec!["/".into()]
    }
}

/// Directory names only: never files, never contents.
fn fs_list(path: &str) -> Result<Resp, Resp> {
    if is_network_path(path) {
        return Err(Resp::err(400, "Network folders are not supported. Pick a folder on this computer."));
    }
    let p = if path.is_empty() { dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")) } else { PathBuf::from(path) };
    if !p.is_absolute() {
        return Err(Resp::err(400, "Give a full folder path."));
    }
    let rd = std::fs::read_dir(&p).map_err(|_| Resp::err(404, "That folder cannot be opened."))?;
    let mut names: Vec<String> = rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect();
    names.sort_by_key(|n| n.to_lowercase());
    names.truncate(500);
    Ok(Resp::ok(json!({ "path": p.display().to_string(), "parent": p.parent().map(|x| x.display().to_string()).filter(|x| !x.is_empty()), "dirs": names, "roots": roots() })))
}

// ---------------------------------------------------------------- the HTTP loop

type Refused = Box<(tiny_http::Request, Resp)>;

fn read_req(mut r: tiny_http::Request) -> Result<(Req, tiny_http::Request), Refused> {
    let url = r.url().to_string();
    let (path, query) = url.split_once('?').map_or((url.clone(), String::new()), |(p, q)| (p.to_string(), q.to_string()));
    let headers: Vec<(String, String)> = r.headers().iter().map(|h| (h.field.to_string(), h.value.to_string())).collect();
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.parse::<usize>().ok());
    if len.is_some_and(|l| l > MAX_BODY) {
        return Err(Box::new((r, Resp::err(413, "That request is too large."))));
    }
    let mut body = vec![];
    let _ = std::io::Read::read_to_end(&mut std::io::Read::take(r.as_reader(), MAX_BODY as u64 + 1), &mut body);
    if body.len() > MAX_BODY {
        return Err(Box::new((r, Resp::err(413, "That request is too large."))));
    }
    let method = r.method().to_string();
    Ok((Req { method, path, query, headers, body }, r))
}

fn send(r: tiny_http::Request, resp: Resp) {
    let mut out = tiny_http::Response::from_data(resp.body).with_status_code(resp.status);
    for (k, v) in resp.headers {
        if let Ok(h) = tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()) {
            out.add_header(h);
        }
    }
    let _ = r.respond(out);
}

/// Serve until the process ends: 4 worker threads share the listener; a request that takes more than 30 s is answered 503.
pub fn serve(ui: &Arc<Ui>) -> Vec<std::thread::JoinHandle<()>> {
    let server = Arc::new(ui.server.lock().unwrap_or_else(|e| e.into_inner()).take().expect("serve called once"));
    (0..WORKERS)
        .map(|_| {
            let (server, ui) = (server.clone(), ui.clone());
            std::thread::spawn(move || {
                while let Ok(r) = server.recv() {
                    match read_req(r) {
                        Err(b) => { let (r, resp) = *b; send(r, ui.finish(resp)) }
                        Ok((req, r)) => {
                            let (tx, rx) = mpsc::channel();
                            let ui2 = ui.clone();
                            std::thread::spawn(move || {
                                let _ = tx.send(ui2.handle(&req));
                            });
                            let resp = rx.recv_timeout(REQUEST_LIMIT).unwrap_or_else(|_| ui.finish(Resp::err(503, "That took too long.")));
                            send(r, resp);
                        }
                    }
                }
            })
        })
        .collect()
}

// ---------------------------------------------------------------- entry points used by main

pub struct Opts {
    pub no_browser: bool,
    pub headless_check: bool,
}

/// The one saved or detected folder when nothing is saved yet (a single clean candidate is taken without asking).
fn auto_pick_wow(dirs: &Dirs, arg: &Option<PathBuf>) {
    if let Some(p) = arg {
        if let (Some(f), pr) = discover::validate(p, None) && !pr.iter().any(|x| x.level == "error") {
            let _ = dirs.update_config(|c| c.wow = Some(f));
        }
        return;
    }
    if dirs.load().wow.as_deref().and_then(discover::resolve).is_some() {
        return;
    }
    let found = discover::find_all(discover::this_os(), &discover::Env::system());
    if let [(p, _)] = found.as_slice() {
        let _ = dirs.update_config(|c| c.wow = Some(p.clone()));
    }
}

/// `torporsync ui` / no command: open the running window, or start this process's server and open it.
pub fn run_ui(dirs: Dirs, wow_arg: Option<PathBuf>, o: Opts) -> Result<()> {
    selfupdate::cleanup();
    if let Some(info) = live_instance(&dirs) {
        println!("TorporSync is already running; opening its window");
        let url = request_launch(&info)?;
        show(&url, o.no_browser);
        return Ok(());
    }
    auto_pick_wow(&dirs, &wow_arg);
    let ui = Ui::bind(dirs.clone(), Hooks::real(o.no_browser), Box::new(secs))?;
    write_launch_file(&dirs, &ui.info())?;
    println!("TorporSync UI: http://127.0.0.1:{}/", ui.port());
    let workers = serve(&ui);
    ui.maybe_start();
    let url = ui.open_url(&ui.new_code());
    if o.headless_check {
        let r = headless_check(&ui, &url);
        let _ = std::fs::remove_file(launch_file(&dirs));
        return r;
    }
    show(&url, o.no_browser);
    println!("Leave this window open while you play. Close it when you're done.");
    for w in workers {
        let _ = w.join();
    }
    let _ = std::fs::remove_file(launch_file(&dirs));
    Ok(())
}

fn show(url: &str, no_browser: bool) {
    if no_browser {
        println!("UI {url}");
    } else {
        run::open_browser(url);
    }
}

/// `torporsync ui --headless-check`: fetch /open/<code> and /api/status over loopback.
fn headless_check(ui: &Arc<Ui>, url: &str) -> Result<()> {
    let c = client();
    let r = c.get(url).send()?;
    if r.status().as_u16() != 303 {
        bail!("open answered {}", r.status());
    }
    let cookie = r.headers().get("set-cookie").and_then(|v| v.to_str().ok()).and_then(|v| v.split(';').next()).context("no session cookie")?.to_string();
    let s = c.get(format!("http://127.0.0.1:{}/api/status", ui.port())).header("Cookie", cookie).send()?;
    if !s.status().is_success() {
        bail!("status answered {}", s.status());
    }
    let v: Value = s.json()?;
    if v["version"] != env!("CARGO_PKG_VERSION") {
        bail!("status has the wrong version");
    }
    println!("headless check ok");
    Ok(())
}

/// `torporsync run`: also serve the window (no browser opened); the URL needs a launch code from `torporsync ui`.
pub fn spawn_for_run(dirs: &Dirs) -> Result<()> {
    let ui = Ui::bind(dirs.clone(), Hooks::real(true), Box::new(secs))?;
    write_launch_file(dirs, &ui.info())?;
    serve(&ui);
    ui.started.store(true, Ordering::SeqCst); // `run` starts the sync threads itself
    println!("TorporSync UI: http://127.0.0.1:{}/ (run `torporsync ui` to open it)", ui.port());
    std::mem::forget(ui); // lives until the process ends
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pausable_upload_kind_has_a_privacy_label() {
        for k in config::UPLOAD_KINDS {
            assert!(CONSENT_LABELS.iter().any(|(c, _)| *c == k), "no label for {k}");
        }
    }

    #[test]
    fn redact_hides_secrets_and_keeps_text() {
        let tok = "abcdefghijklmnopqrstuvwxyz0123456789";
        for (i, must_not) in [
            (format!("up-sync: HTTP 401 Bearer {tok}"), tok),
            (format!("call https://x/y?token={tok} failed"), tok),
            (format!("https://discord.com/api/webhooks/123456/{tok}"), tok),
            (format!("link ?code={tok}&x=1"), tok),
            (format!("plain {tok}"), tok),
            ("hash 0123456789abcdef0123456789abcdef".to_string(), "0123456789abcdef0123456789abcdef"),
        ] {
            let r = redact(&i);
            assert!(!r.contains(must_not) && r.contains("[hidden]"), "{i} -> {r}");
        }
        let plain = "uploaded 2 character export(s) in /home/ö/Games/WoW";
        assert_eq!(redact(plain), plain);
        assert_eq!(redact("short abc123 ok"), "short abc123 ok");
        assert_eq!(redact("x&code=abc&y=1"), "x&code=[hidden]&y=1");
    }

    #[test]
    fn site_and_network_paths() {
        for ok in ["https://aggro.torpor.dk", "http://127.0.0.1:8080", "http://localhost", "http://localhost:3000"] {
            assert!(site_ok(ok), "{ok}");
        }
        for bad in ["http://aggro.torpor.dk", "ftp://x", "https://", "https://a b", "https://x@y", "http://127.0.0.1.evil.example", "http://localhost:", "javascript:1"] {
            assert!(!site_ok(bad), "{bad}");
        }
        for n in ["\\\\server\\share", "//server/share", "\\\\?\\C:\\x"] {
            assert!(is_network_path(n), "{n}");
        }
        assert!(!is_network_path("C:\\Games") && !is_network_path("/home/a"));
    }

    #[test]
    fn url_decoding() {
        assert_eq!(urldecode("a%20b+c%2Fd%zz%"), "a b c/d%zz%");
        assert_eq!(urldecode("%C3%B8"), "ø");
    }

    #[test]
    fn constant_time_compare() {
        assert!(ct_eq("abc", "abc") && !ct_eq("abc", "abd") && !ct_eq("abc", "ab"));
    }
}
