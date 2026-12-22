//! The TorporSync window server over a real loopback socket (spec torporsync-ui.md "Launch, session and security").
use std::{fs, io::{Read, Write}, net::TcpStream, path::Path, sync::{Arc, Condvar, Mutex, atomic::{AtomicU64, Ordering}}, time::Duration};
use torporsync::{api::Api, config::Dirs, ui::{self, Hooks, Ui}};

const MARKER: &str = "TOKENMARKERzzzz9876";

struct T {
    ui: Arc<Ui>,
    dirs: Dirs,
    dir: tempfile::TempDir,
    clock: Arc<AtomicU64>,
    started: Arc<Mutex<Vec<String>>>,
    gate: Arc<(Mutex<bool>, Condvar)>, // sync_once waits until true
}

fn setup() -> T {
    // SAFETY: every test of this file sets the same value before anything reads it
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let dir = tempfile::tempdir().unwrap();
    let dirs = Dirs::under(&dir.path().join("home"));
    let clock = Arc::new(AtomicU64::new(1_000_000));
    let started = Arc::new(Mutex::new(vec![]));
    let gate = Arc::new((Mutex::new(true), Condvar::new()));
    let (g2, s2) = (gate.clone(), started.clone());
    let hooks = Hooks {
        sync_once: Box::new(move |_, _| {
            let (m, c) = &*g2;
            let mut open = m.lock().unwrap();
            while !*open {
                open = c.wait(open).unwrap();
            }
            Ok(())
        }),
        start: Box::new(move |_, w| {
            s2.lock().unwrap().push(w.display().to_string());
            Ok(())
        }),
        open_url: Box::new(|_| {}),
        open_path: Box::new(|_| {}),
    };
    let c2 = clock.clone();
    let ui = Ui::bind(dirs.clone(), hooks, Box::new(move || c2.load(Ordering::SeqCst))).unwrap();
    ui::serve(&ui);
    T { ui, dirs, dir, clock, started, gate }
}

struct Out {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}
impl Out {
    fn h(&self, n: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(n)).map(|(_, v)| v.as_str())
    }
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("not json ({e}): {}", self.body))
    }
}

fn raw(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Out {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        req += &format!("Host: 127.0.0.1:{port}\r\n");
    }
    for (k, v) in headers {
        req += &format!("{k}: {v}\r\n");
    }
    req += &format!("Content-Length: {}\r\n\r\n", body.len());
    s.write_all(req.as_bytes()).unwrap();
    let _ = s.write_all(body);
    let mut buf = vec![];
    let _ = s.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let mut lines = head.lines();
    let status = lines.next().unwrap_or("").split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Out { status, headers, body: body.to_string() }
}

struct Sess {
    cookie: String,
    csrf: String,
}

fn login(t: &T) -> Sess {
    let code = t.ui.new_code();
    let r = raw(t.ui.port(), "GET", &format!("/open/{code}"), &[], b"");
    assert_eq!(r.status, 303, "{}", r.body);
    let cookie = r.h("Set-Cookie").unwrap().split(';').next().unwrap().to_string();
    let s = raw(t.ui.port(), "GET", "/api/session", &[("Cookie", &cookie)], b"");
    Sess { cookie, csrf: s.json()["csrf"].as_str().unwrap().to_string() }
}

impl T {
    fn get(&self, s: &Sess, path: &str) -> Out {
        raw(self.ui.port(), "GET", path, &[("Cookie", &s.cookie)], b"")
    }
    fn post(&self, s: &Sess, path: &str, body: serde_json::Value) -> Out {
        raw(self.ui.port(), "POST", path, &[("Cookie", &s.cookie), ("X-CSRF", &s.csrf), ("Content-Type", "application/json")], body.to_string().as_bytes())
    }
}

fn enc(p: &str) -> String {
    p.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn wow_tree(root: &Path, flavour: &str) -> std::path::PathBuf {
    let f = root.join("World of Warcraft").join(flavour);
    fs::create_dir_all(f.join("Interface/AddOns")).unwrap();
    fs::create_dir_all(f.join("WTF/Account/ACC1/SavedVariables")).unwrap();
    f
}

#[test]
fn binds_loopback_only() {
    let t = setup();
    let a = t.ui.addr();
    assert!(a.ip().is_loopback() && a.is_ipv4() && a.port() != 0, "{a}");
    assert_eq!(a.ip().to_string(), "127.0.0.1");
}

#[test]
fn no_session_no_service_and_security_headers_everywhere() {
    let t = setup();
    for p in ["/", "/api/status", "/api/session", "/app.js", "/ui.css", "/fonts/cinzel-700.woff2", "/api/log"] {
        let r = raw(t.ui.port(), "GET", p, &[], b"");
        assert_eq!(r.status, 401, "{p}");
        assert!(r.h("Content-Security-Policy").unwrap().contains("default-src 'none'") && r.h("X-Content-Type-Options") == Some("nosniff"), "{p}");
        assert_eq!(r.h("Referrer-Policy"), Some("no-referrer"));
        assert!(r.h("Access-Control-Allow-Origin").is_none());
    }
    assert!(raw(t.ui.port(), "GET", "/", &[], b"").body.contains("torporsync ui"));
    let s = login(&t);
    for (p, ct) in [("/", "text/html"), ("/app.js", "text/javascript"), ("/ui.css", "text/css"), ("/fonts/cinzel-700.woff2", "font/woff2")] {
        let r = t.get(&s, p);
        assert_eq!(r.status, 200, "{p}");
        assert!(r.h("Content-Type").unwrap().starts_with(ct));
        assert!(r.h("Content-Security-Policy").unwrap().contains("script-src 'self'") && r.h("Cache-Control") == Some("no-store"));
    }
    assert_eq!(t.get(&s, "/api/nope").status, 404);
    let c = raw(t.ui.port(), "POST", "/api/sync-now", &[("Cookie", "ts_s=forged")], b"{}");
    assert_eq!(c.status, 401, "a made-up cookie is no session");
}

#[test]
fn launch_code_works_once_and_expires() {
    let t = setup();
    let c1 = t.ui.new_code();
    assert_eq!(raw(t.ui.port(), "GET", &format!("/open/{c1}"), &[], b"").status, 303);
    assert_eq!(raw(t.ui.port(), "GET", &format!("/open/{c1}"), &[], b"").status, 401, "second use");
    let c2 = t.ui.new_code();
    t.clock.fetch_add(61, Ordering::SeqCst);
    assert_eq!(raw(t.ui.port(), "GET", &format!("/open/{c2}"), &[], b"").status, 401, "after 60 s");
    let r = raw(t.ui.port(), "GET", "/open/not-a-code", &[], b"");
    assert_eq!(r.status, 401);
    let ck = raw(t.ui.port(), "GET", &format!("/open/{}", t.ui.new_code()), &[], b"");
    let sc = ck.h("Set-Cookie").unwrap();
    assert!(sc.contains("HttpOnly") && sc.contains("SameSite=Strict") && sc.contains("Path=/") && !sc.contains("Secure"), "{sc}");
    assert_eq!(ck.h("Location"), Some("/"));
}

#[test]
fn x_launch_header_is_checked() {
    let t = setup();
    assert_eq!(raw(t.ui.port(), "POST", "/api/launch", &[("X-Launch", "wrong")], b"").status, 403);
    assert_eq!(raw(t.ui.port(), "POST", "/api/launch", &[], b"").status, 403);
    let ok = raw(t.ui.port(), "POST", "/api/launch", &[("X-Launch", t.ui.launch_secret())], b"");
    assert_eq!(ok.status, 200);
    let code = ok.json()["code"].as_str().unwrap().to_string();
    assert_eq!(code.len(), 64);
    assert_eq!(raw(t.ui.port(), "GET", &format!("/open/{code}"), &[], b"").status, 303);
    assert_eq!(raw(t.ui.port(), "GET", "/api/ping", &[("X-Launch", t.ui.launch_secret())], b"").json()["ok"], true);
    assert_eq!(raw(t.ui.port(), "GET", "/api/ping", &[("X-Launch", "no")], b"").status, 401);
}

#[test]
fn wrong_host_is_421_even_with_a_session() {
    let t = setup();
    let s = login(&t);
    let p = t.ui.port();
    for host in [format!("evil.example:{p}"), "127.0.0.1".to_string(), format!("localhost:{p}"), format!("127.0.0.1:{}", p.wrapping_add(1))] {
        let r = raw(p, "GET", "/api/status", &[("Host", &host), ("Cookie", &s.cookie)], b"");
        assert_eq!(r.status, 421, "{host}");
        assert_eq!(raw(p, "POST", "/api/launch", &[("Host", &host), ("X-Launch", t.ui.launch_secret())], b"").status, 421);
    }
}

#[test]
fn posts_need_csrf_json_and_same_origin() {
    let t = setup();
    let s = login(&t);
    let p = t.ui.port();
    let body = br#"{"kind":"farms","on":true}"#;
    let ck = ("Cookie", s.cookie.as_str());
    assert_eq!(raw(p, "POST", "/api/veto", &[ck, ("Content-Type", "application/json")], body).status, 403, "no X-CSRF");
    assert_eq!(raw(p, "POST", "/api/veto", &[ck, ("X-CSRF", "wrong"), ("Content-Type", "application/json")], body).status, 403, "wrong csrf");
    assert_eq!(raw(p, "POST", "/api/veto", &[ck, ("X-CSRF", &s.csrf), ("Content-Type", "application/x-www-form-urlencoded")], body).status, 403, "form type");
    assert_eq!(raw(p, "POST", "/api/veto", &[ck, ("X-CSRF", &s.csrf)], body).status, 403, "no type");
    assert_eq!(raw(p, "POST", "/api/veto", &[ck, ("X-CSRF", &s.csrf), ("Content-Type", "application/json"), ("Origin", "https://evil.example")], body).status, 403, "foreign origin");
    assert_eq!(raw(p, "POST", "/api/veto", &[ck, ("X-CSRF", &s.csrf), ("Content-Type", "application/json"), ("Sec-Fetch-Site", "cross-site")], body).status, 403);
    assert!(t.dirs.load().upload_veto.is_empty(), "nothing saved by the refused ones");
    let origin = format!("http://127.0.0.1:{p}");
    let ok = raw(p, "POST", "/api/veto", &[ck, ("X-CSRF", &s.csrf), ("Content-Type", "application/json; charset=utf-8"), ("Origin", &origin), ("Sec-Fetch-Site", "same-origin")], body);
    assert_eq!(ok.status, 200, "{}", ok.body);
    assert_eq!(t.dirs.load().upload_veto, vec!["farms"]);
    assert_eq!(t.post(&s, "/api/veto", serde_json::json!({ "kind": "../etc", "on": true })).status, 400, "only known upload kinds");
}

#[test]
fn big_bodies_are_413() {
    let t = setup();
    let s = login(&t);
    let big = vec![b'a'; 64 * 1024 + 1];
    let r = raw(t.ui.port(), "POST", "/api/veto", &[("Cookie", &s.cookie), ("X-CSRF", &s.csrf), ("Content-Type", "application/json")], &big);
    assert_eq!(r.status, 413);
    assert!(r.h("Content-Security-Policy").is_some());
}

#[test]
fn sessions_cap_and_idle_expiry() {
    let t = setup();
    let all: Vec<Sess> = (0..5).map(|_| login(&t)).collect();
    assert_eq!(t.get(&all[0], "/api/session").status, 401, "the oldest of 5 is gone (max 4)");
    assert_eq!(t.get(&all[4], "/api/session").status, 200);
    t.clock.fetch_add(12 * 3600 - 10, Ordering::SeqCst);
    assert_eq!(t.get(&all[4], "/api/session").status, 200, "touching renews");
    t.clock.fetch_add(12 * 3600 + 1, Ordering::SeqCst);
    assert_eq!(t.get(&all[4], "/api/session").status, 401, "12 h idle");
}

#[test]
fn the_token_and_log_secrets_never_leave() {
    let t = setup();
    t.dirs.token_set(MARKER).unwrap();
    let mut c = t.dirs.load();
    c.ntfy_topic = Some("NTFYTOPICSECRETvalue123".into());
    c.discord_webhook = Some("https://discord.com/api/webhooks/1234567/WEBHOOKSECRETvalue".into());
    t.dirs.save(&c).unwrap();
    t.dirs.log(&format!("up-sync failed: HTTP 401 Bearer {MARKER}"));
    t.dirs.log("webhook https://discord.com/api/webhooks/1234567/WEBHOOKSECRETvalue gone");
    t.dirs.log("phone alert: could not reach https://ntfy.sh/NTFYTOPICSECRETvalue123");
    torporsync::status::up_err(&t.dirs, &format!("boom token={MARKER}"));
    let s = login(&t);
    let mut seen = String::new();
    for p in ["/api/session", "/api/status", "/api/wow/candidates", "/api/consent", "/api/chars", "/api/log?lines=2000", "/api/update", "/api/fs/list?path="] {
        let r = t.get(&s, p);
        assert!(r.status < 500, "{p} {}", r.status);
        seen += &r.body;
    }
    for secret in [MARKER, "NTFYTOPICSECRETvalue123", "WEBHOOKSECRETvalue"] {
        assert!(!seen.contains(secret), "{secret} leaked");
    }
    let st = t.get(&s, "/api/status").json();
    assert_eq!(st["account"]["token_hint"], "...9876");
    assert_eq!(st["phone"], true);
    let log = t.get(&s, "/api/log").json();
    assert!(log["lines"].as_array().unwrap().iter().any(|l| l["msg"].as_str().unwrap().contains("[hidden]")));
    let q = t.get(&s, "/api/log?q=webhook").json();
    assert_eq!(q["lines"].as_array().unwrap().len(), 1);
    assert_eq!(t.get(&s, "/api/log?lines=1").json()["lines"].as_array().unwrap().len(), 1);
}

#[test]
fn folder_browser_lists_directories_only_and_refuses_network_paths() {
    let t = setup();
    let s = login(&t);
    let root = t.dir.path().join("browse");
    fs::create_dir_all(root.join("beta")).unwrap();
    fs::create_dir_all(root.join("Alpha")).unwrap();
    fs::write(root.join("secret.txt"), "x").unwrap();
    let r = t.get(&s, &format!("/api/fs/list?path={}", enc(&root.display().to_string())));
    assert_eq!(r.status, 200);
    let j = r.json();
    assert_eq!(j["dirs"], serde_json::json!(["Alpha", "beta"]));
    assert!(!r.body.contains("secret.txt"));
    assert!(j["parent"].is_string() && !j["roots"].as_array().unwrap().is_empty());
    for bad in ["\\\\host\\share", "//host/share", "%5C%5Chost%5Cshare", "relative/dir"] {
        assert_eq!(t.get(&s, &format!("/api/fs/list?path={bad}")).status, 400, "{bad}");
    }
    assert_eq!(t.get(&s, &format!("/api/fs/list?path={}", enc(&root.join("not-here").display().to_string()))).status, 404);
    assert!(t.get(&s, "/api/fs/list").json()["path"].is_string(), "empty path = home");
    assert_eq!(t.post(&s, "/api/wow", serde_json::json!({ "path": "\\\\host\\share" })).status, 400);
    assert_eq!(t.post(&s, "/api/open", serde_json::json!({ "target": "/etc" })).status, 400, "fixed targets only");
}

#[test]
fn wow_folder_is_checked_before_it_is_saved_and_syncing_starts_when_linked() {
    let t = setup();
    let s = login(&t);
    let classic = wow_tree(&t.dir.path().join("a"), "_classic_era_");
    let r = t.post(&s, "/api/wow", serde_json::json!({ "path": classic.display().to_string() })).json();
    assert_eq!(r["ok"], false);
    assert_eq!(r["problems"][0]["code"], "wrong_flavour");
    assert!(t.dirs.load().wow.is_none(), "a classic-only tree is never saved");
    assert_eq!(t.post(&s, "/api/wow", serde_json::json!({ "path": "/no/such/folder" })).json()["problems"][0]["code"], "missing");
    let good = wow_tree(&t.dir.path().join("b"), "_forever_");
    let chk = t.post(&s, "/api/wow/check", serde_json::json!({ "path": good.parent().unwrap().display().to_string() })).json();
    assert_eq!(chk["ok"], true);
    assert!(t.dirs.load().wow.is_none(), "check does not save");
    let r = t.post(&s, "/api/wow", serde_json::json!({ "path": good.parent().unwrap().display().to_string() })).json();
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(t.dirs.load().wow, Some(good.clone()));
    assert!(t.started.lock().unwrap().is_empty(), "not linked yet: no sync threads");
    t.dirs.token_set("tok").unwrap();
    t.post(&s, "/api/wow", serde_json::json!({ "path": good.display().to_string() }));
    assert_eq!(t.started.lock().unwrap().len(), 1, "linked + valid folder: started once");
    t.post(&s, "/api/wow", serde_json::json!({ "path": good.display().to_string() }));
    assert_eq!(t.started.lock().unwrap().len(), 1);
    let st = t.get(&s, "/api/status").json();
    assert_eq!(st["wow"]["ok"], true);
    assert_eq!(st["linked"], true);
}

#[test]
fn sync_now_is_409_while_one_runs() {
    let t = setup();
    let s = login(&t);
    assert_eq!(t.post(&s, "/api/sync-now", serde_json::json!({})).status, 400, "needs a folder and a link");
    let good = wow_tree(&t.dir.path().join("b"), "_forever_");
    let mut c = t.dirs.load();
    c.wow = Some(good);
    t.dirs.save(&c).unwrap();
    t.dirs.token_set("tok").unwrap();
    *t.gate.0.lock().unwrap() = false;
    assert_eq!(t.post(&s, "/api/sync-now", serde_json::json!({})).status, 202);
    assert_eq!(t.get(&s, "/api/status").json()["sync_busy"], true);
    let second = t.post(&s, "/api/sync-now", serde_json::json!({}));
    assert_eq!(second.status, 409);
    assert_eq!(second.json()["busy"], true);
    *t.gate.0.lock().unwrap() = true;
    t.gate.1.notify_all();
    for _ in 0..100 {
        if t.get(&s, "/api/status").json()["sync_busy"] == false {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(t.get(&s, "/api/status").json()["sync_busy"], false);
    assert_eq!(t.post(&s, "/api/sync-now", serde_json::json!({})).status, 202, "free again");
}

#[test]
fn launch_file_is_private_and_a_live_instance_is_found_once() {
    let t = setup();
    ui::write_launch_file(&t.dirs, &t.ui.info()).unwrap();
    #[cfg(unix)]
    assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(ui::launch_file(&t.dirs)).unwrap().permissions()) & 0o777, 0o600);
    let live = ui::live_instance(&t.dirs).expect("a live instance");
    assert_eq!(live.port, t.ui.port());
    let url = ui::request_launch(&live).unwrap();
    assert!(url.starts_with(&format!("http://127.0.0.1:{}/open/", t.ui.port())) && !url.contains('&'));
    assert_eq!(raw(t.ui.port(), "GET", url.strip_prefix(&format!("http://127.0.0.1:{}", t.ui.port())).unwrap(), &[], b"").status, 303);
    // a stale file: the port is not ours / the secret is wrong
    let mut stale = t.ui.info();
    stale.pid += 1;
    ui::write_launch_file(&t.dirs, &stale).unwrap();
    assert!(ui::live_instance(&t.dirs).is_none(), "pid does not match");
    stale.pid = std::process::id();
    stale.launch_secret = "x".repeat(64);
    ui::write_launch_file(&t.dirs, &stale).unwrap();
    assert!(ui::live_instance(&t.dirs).is_none());
    fs::remove_file(ui::launch_file(&t.dirs)).unwrap();
    assert!(ui::live_instance(&t.dirs).is_none());
}

#[test]
fn link_flow_saves_the_token_and_starts_syncing() {
    let polls = Arc::new(AtomicU64::new(0));
    let p2 = polls.clone();
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", srv.server_addr().to_ip().unwrap());
    std::thread::spawn(move || {
        for mut r in srv.incoming_requests() {
            let mut b = String::new();
            let _ = r.as_reader().read_to_string(&mut b);
            let (code, body) = match r.url() {
                "/api/sync/link/start" => (200, r#"{"code":"AB-CD","poll":"pp","expiresIn":600}"#.to_string()),
                "/api/sync/link/poll" if p2.fetch_add(1, Ordering::SeqCst) == 0 => (202, "{}".to_string()),
                "/api/sync/link/poll" => (200, r#"{"token":"tsy_newtoken"}"#.to_string()),
                _ => (404, "{}".to_string()),
            };
            let _ = r.respond(tiny_http::Response::from_string(body).with_status_code(code));
        }
    });
    let t = setup();
    let s = login(&t);
    assert_eq!(t.get(&s, "/api/link/poll").json()["state"], "error", "poll before start");
    assert_eq!(t.post(&s, "/api/site", serde_json::json!({ "api": "http://example.com" })).status, 400, "https only");
    assert_eq!(t.post(&s, "/api/site", serde_json::json!({ "api": base })).status, 200, "loopback http is allowed for dev");
    let good = wow_tree(&t.dir.path().join("b"), "_forever_");
    let mut c = t.dirs.load();
    c.wow = Some(good);
    t.dirs.save(&c).unwrap();
    let st = t.post(&s, "/api/link/start", serde_json::json!({})).json();
    assert_eq!((&st["url"], &st["code"]), (&serde_json::json!(format!("{base}/#/me?link=AB-CD")), &serde_json::json!("AB-CD")), "the site asks to compare the code");
    let w = t.get(&s, "/api/link/poll").json();
    assert_eq!((&w["state"], &w["code"], &w["url"]), (&serde_json::json!("waiting"), &st["code"], &st["url"]), "a page opened again goes on waiting with the same code");
    assert_eq!(t.get(&s, "/api/link/poll").json()["state"], "linked");
    assert_eq!(t.get(&s, "/api/link/poll").json()["state"], "linked", "a page that missed that answer asks again");
    assert_eq!(t.dirs.token_get().as_deref(), Some("tsy_newtoken"));
    assert_eq!(t.started.lock().unwrap().len(), 1);
    assert_eq!(t.get(&s, "/api/status").json()["account"]["token_hint"], "...oken");
    // unlink while the sync threads run: linking again needs a restart (they hold the old token), and the page is told
    assert_eq!(t.get(&s, "/api/status").json()["restart_needed"], false);
    assert_eq!(t.post(&s, "/api/unlink", serde_json::json!({})).status, 200);
    assert!(t.dirs.token_get().is_none());
    t.post(&s, "/api/link/start", serde_json::json!({}));
    t.get(&s, "/api/link/poll");
    assert_eq!(t.get(&s, "/api/status").json()["restart_needed"], true);
}

// round 2 P-2: the page asks "linked yet?" every 4 seconds. A busy site (429, 5xx) or no network ended the link, although the code was still good
#[test]
fn a_link_goes_on_waiting_while_the_site_is_busy_or_away_and_can_be_stopped() {
    let (answers, asked) = (Arc::new(Mutex::new(Vec::<(u16, &'static str)>::new())), Arc::new(AtomicU64::new(0)));
    let (a2, n2) = (answers.clone(), asked.clone());
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", srv.server_addr().to_ip().unwrap());
    std::thread::spawn(move || {
        for r in srv.incoming_requests() {
            let (code, body) = if r.url().ends_with("/start") { (200, r#"{"code":"AB-CD","poll":"pp","expiresIn":600}"#) } else { n2.fetch_add(1, Ordering::SeqCst); a2.lock().unwrap().pop().unwrap_or((202, "{}")) };
            let _ = r.respond(tiny_http::Response::from_string(body).with_status_code(code));
        }
    });
    let t = setup();
    let s = login(&t);
    let site = |b: &str| { t.dirs.update_config(|c| c.api = Some(b.into())).unwrap(); };
    let poll = || { let p = t.get(&s, "/api/link/poll").json(); (p["state"].as_str().unwrap().to_string(), p["msg"].as_str().unwrap().to_string(), p["code"].as_str().unwrap_or("").to_string()) };
    let start = || assert_eq!(t.post(&s, "/api/link/start", serde_json::json!({})).status, 200);
    site(&base);
    start();
    for (answer, said) in [((429, r#"{"error":"rate_limited","message":"Too many writes: wait a minute"}"#), "Too many writes: wait a minute"), ((502, "<html></html>"), "Bad Gateway")] {
        answers.lock().unwrap().push(answer);
        let (state, msg, code) = poll();
        assert!(state == "waiting" && code == "AB-CD" && msg.starts_with("Still waiting") && msg.contains(said), "{state}: {msg}");
    }
    site("http://127.0.0.1:1"); // no network
    let (state, msg, _) = poll();
    assert!(state == "waiting" && msg.contains("did not answer"), "{state}: {msg}");
    site(&base);
    assert_eq!(poll(), ("waiting".into(), "".into(), "AB-CD".into()), "the site answers again");
    // nobody pressed Confirm: over when the code is, whatever the site answers
    t.clock.fetch_add(601, Ordering::SeqCst);
    assert_eq!(poll().0, "expired");
    // Cancel: the program forgets the code too, or the Account page would go on with it when it is opened again
    start();
    let n = asked.load(Ordering::SeqCst);
    assert_eq!(t.post(&s, "/api/link/cancel", serde_json::json!({})).status, 200);
    assert_eq!((poll().0, asked.load(Ordering::SeqCst)), ("error".into(), n), "the site is not asked any more");
    // an answer that will not change ends it, and says why
    start();
    answers.lock().unwrap().push((410, r#"{"error":"gone","message":"Unknown or expired code: start the link again"}"#));
    let (state, msg, _) = poll();
    assert!(state == "error" && msg.contains("Unknown or expired code: start the link again") && !msg.contains('{'), "{state}: {msg}");
}

#[test]
fn consent_is_read_per_account_and_veto_and_skip_are_saved() {
    let t = setup();
    let s = login(&t);
    let good = wow_tree(&t.dir.path().join("b"), "_forever_");
    fs::create_dir_all(good.join("WTF/Account/ZZZ/SavedVariables")).unwrap();
    fs::write(good.join("WTF/Account/ACC1/SavedVariables/TorporSim.lua"), r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true, ["net"] = false, ["brandnew"] = true } }, ["chars"] = { ["Maltahl-Blackwater"] = { ["charJson"] = "{\"name\":\"Maltahl\"}" } } }"#).unwrap();
    let mut c = t.dirs.load();
    c.wow = Some(good);
    t.dirs.save(&c).unwrap();
    let j = t.get(&s, "/api/consent").json();
    assert_eq!(j["accounts"][0]["label"], "WoW account 1");
    assert_eq!(j["accounts"][0]["consent"], serde_json::json!({ "farms": true, "net": false, "brandnew": true }));
    assert_eq!(j["accounts"][1]["label"], "WoW account 2");
    assert!(!j.to_string().contains("ACC1"), "account folder names stay private");
    assert!(j["upload_kinds"].as_array().unwrap().iter().any(|k| k == "farms"));
    let ch = t.get(&s, "/api/chars").json();
    assert_eq!(ch[0]["name"], "Maltahl");
    assert_eq!(ch[0]["realm"], "Blackwater");
    assert_eq!(ch[0]["skip"], false);
    t.post(&s, "/api/chars/skip", serde_json::json!({ "name": "Maltahl", "realm": "Blackwater", "skip": true }));
    assert_eq!(t.dirs.load().skip_chars, vec!["Maltahl-Blackwater"]);
    assert_eq!(t.get(&s, "/api/chars").json()[0]["skip"], true);
    t.post(&s, "/api/veto", serde_json::json!({ "kind": "prices", "on": true }));
    t.post(&s, "/api/veto", serde_json::json!({ "kind": "prices", "on": false }));
    assert!(t.dirs.load().upload_veto.is_empty());
    assert_eq!(t.post(&s, "/api/chars/skip", serde_json::json!({ "name": "", "realm": "x", "skip": true })).status, 400);
    // a setting that cannot be saved says so, and why
    fs::remove_dir_all(&t.dirs.config).unwrap();
    fs::write(&t.dirs.config, "a file where the folder belongs").unwrap();
    let r = t.post(&s, "/api/veto", serde_json::json!({ "kind": "prices", "on": true }));
    assert!(r.status == 500 && r.json()["error"].as_str().unwrap().starts_with("The setting could not be saved: ") && r.body.contains("os error"), "{}", r.body);
}

// ---- the veto and skip switches act inside the upload modules (no window needed)

type Rec = Arc<Mutex<Vec<(String, String)>>>;
fn mock() -> (String, Rec) {
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", srv.server_addr().to_ip().unwrap());
    let log: Rec = Arc::new(Mutex::new(vec![]));
    let l2 = log.clone();
    std::thread::spawn(move || {
        for mut r in srv.incoming_requests() {
            let mut b = String::new();
            let _ = r.as_reader().read_to_string(&mut b);
            l2.lock().unwrap().push((r.method().to_string(), r.url().to_string()));
            let _ = r.respond(tiny_http::Response::from_string(r#"{"stored":1,"rejected":0}"#));
        }
    });
    (base, log)
}

#[test]
fn a_paused_kind_makes_no_upload_and_resumes_when_the_pause_ends() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let (base, log) = mock();
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    fs::write(sv.join("TorporSim.lua"), r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true } }, ["farmLoot"] = { ["Defias Thug"] = { ["k"] = 20, ["c"] = 400, ["i"] = { [2589] = 7 } } } }"#).unwrap();
    let api = Api::new(&base, Some("tok".into()));
    let mut c = d.load();
    c.upload_veto = vec!["farms".into()];
    d.save(&c).unwrap();
    torporsync::farms::post_farms(&api, &d, t.path());
    assert!(log.lock().unwrap().iter().all(|(m, _)| m != "POST"), "paused: the mock site sees no POST: {:?}", log.lock().unwrap());
    c.upload_veto.clear();
    d.save(&c).unwrap();
    torporsync::farms::post_farms(&api, &d, t.path());
    assert!(log.lock().unwrap().iter().any(|(m, u)| m == "POST" && u == "/api/sync/farms"), "resumed");
}

#[test]
fn a_skipped_character_is_not_imported_and_the_result_is_recorded() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let (base, log) = mock();
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let f = t.path().join("TorporSim.lua");
    fs::write(&f, r#"TorporSimDB = { ["chars"] = { ["Ann-R"] = { ["charJson"] = "{\"name\":\"Ann\"}" }, ["Bo-R"] = { ["charJson"] = "{\"name\":\"Bo\"}" } } }"#).unwrap();
    let api = Api::new(&base, Some("tok".into()));
    let mut c = d.load();
    c.skip_chars = vec!["Bo-R".into()];
    d.save(&c).unwrap();
    let (n, _) = torporsync::up::upload_file(&api, &d, &f, &[]).unwrap();
    assert_eq!(n, 1);
    assert_eq!(log.lock().unwrap().iter().filter(|(_, u)| u == "/api/import").count(), 1, "only Ann");
    let st = d.load_state();
    assert!(st.char_ups.get("Ann-R").is_some_and(|r| r.ok) && !st.char_ups.contains_key("Bo-R"));
    c.skip_chars.clear();
    d.save(&c).unwrap();
    let (n, _) = torporsync::up::upload_file(&api, &d, &f, &[]).unwrap();
    assert_eq!(n, 1, "Bo goes up once un-skipped; Ann is not sent again");
}
