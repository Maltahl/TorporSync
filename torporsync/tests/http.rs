//! Client flows against a mock aggro.torpor.dk (tiny_http). The real server does not have these routes yet:
//! docs/plans/2026-12-07-sync-protocol.md, section "TorporSync", is the contract both sides build to.
use std::{fs, sync::{Arc, Mutex}, time::Duration};
use torporsync::{api::{self, Answer, Api}, config::Dirs, down, inbox, run, up};

type Rec = (String, String, Option<String>, String); // method, url, authorization, body
type Handler = dyn Fn(&Rec) -> (u16, Vec<u8>) + Send + Sync;

struct Mock {
    base: String,
    log: Arc<Mutex<Vec<Rec>>>,
}

fn mock(h: impl Fn(&Rec) -> (u16, Vec<u8>) + Send + Sync + 'static) -> Mock {
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", srv.server_addr().to_ip().unwrap());
    let log = Arc::new(Mutex::new(vec![]));
    let (l2, h): (_, Arc<Handler>) = (log.clone(), Arc::new(h));
    std::thread::spawn(move || {
        for mut r in srv.incoming_requests() {
            let mut body = String::new();
            let _ = std::io::Read::read_to_string(r.as_reader(), &mut body);
            let auth = r.headers().iter().find(|x| x.field.equiv("Authorization")).map(|x| x.value.to_string());
            let rec = (r.method().to_string(), r.url().to_string(), auth, body);
            let (code, out) = h(&rec);
            l2.lock().unwrap().push(rec);
            let _ = r.respond(tiny_http::Response::from_data(out).with_status_code(code));
        }
    });
    Mock { base, log }
}

fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write;
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(vec![]));
    for (n, c) in files {
        w.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
        w.write_all(c.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn json(s: &str) -> Vec<u8> {
    s.as_bytes().to_vec()
}
const FAST: [Duration; 3] = [Duration::from_millis(1), Duration::from_millis(1), Duration::from_millis(1)];

#[test]
fn link_polls_until_token_and_stores_it() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let n = Arc::new(Mutex::new(0));
    let m = mock(move |r| match r.1.as_str() {
        "/api/sync/link/start" => (200, json(r#"{"code":"ABCD-EFGH","poll":"sekret","expiresIn":30}"#)),
        "/api/sync/link/poll" => {
            let mut n = n.lock().unwrap();
            *n += 1;
            if *n < 3 { (202, json(r#"{"pending":true}"#)) } else { (200, json(r#"{"token":"tok123"}"#)) }
        }
        _ => (404, vec![]),
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let opened = Arc::new(Mutex::new(String::new()));
    let o2 = opened.clone();
    run::link(&d, &Api::new(&m.base, None), move |u| *o2.lock().unwrap() = u.into(), Duration::from_millis(5)).unwrap();
    assert_eq!(d.token_get().as_deref(), Some("tok123"));
    assert_eq!(*opened.lock().unwrap(), format!("{}/#/me?link=ABCD-EFGH", m.base));
    let polls: Vec<_> = m.log.lock().unwrap().iter().filter(|r| r.1.ends_with("/poll")).map(|r| r.3.clone()).collect();
    assert_eq!(polls.len(), 3);
    assert!(polls[0].contains("sekret"));
    // no secret reaches the log
    let log = fs::read_to_string(d.data.join("torporsync.log")).unwrap_or_default();
    assert!(!log.contains("tok123") && !log.contains("sekret"));
}

#[test]
fn upload_sends_new_exports_once_with_token_and_retries_503() {
    let fails = Arc::new(Mutex::new(1));
    let f2 = fails.clone();
    let m = mock(move |r| {
        if r.1 == "/api/import" {
            let mut f = f2.lock().unwrap();
            if *f > 0 {
                *f -= 1;
                return (503, json("busy"));
            }
            return (200, json(r#"{"ok":true}"#));
        }
        if r.1 == "/api/sync/relay" {
            return (200, json(r#"{"acked":["kid1.abcd1234"],"rejected":[]}"#));
        }
        (404, vec![])
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("wow/WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    let f = sv.join("TorporSim.lua");
    fs::write(&f, r#"TorporSimDB = { ["chars"] = { ["A-R"] = { ["charJson"] = "{\"name\":\"A\"}" } }, ["relay"] = { ["inbox"] = { ["abcd1234"] = { ["kid"] = "kid1", ["b"] = "QQ" } } } }"#).unwrap();
    let api = Api::new(&m.base, Some("tok123".into()));
    let (n, acked) = up::upload_file(&api, &d, &f, &FAST).unwrap();
    assert_eq!((n, acked), (1, vec!["kid1.abcd1234".to_string()]));
    let (n, _) = up::upload_file(&api, &d, &f, &FAST).unwrap(); // unchanged: not sent again
    assert_eq!(n, 0);
    let log = m.log.lock().unwrap();
    let imports: Vec<_> = log.iter().filter(|r| r.1 == "/api/import").collect();
    assert_eq!(imports.len(), 2); // 503, then ok
    assert_eq!(imports[1].2.as_deref(), Some("Bearer tok123"));
    assert!(imports[1].3.contains("TSIM-CHAR1:"));
    let l = fs::read_to_string(d.data.join("torporsync.log")).unwrap_or_default();
    assert!(!l.contains("tok123"));
}

#[test]
fn relay_acks_are_kid_dot_bid_rejected_blobs_are_dropped_and_a_5xx_backs_off() {
    let calls = Arc::new(Mutex::new(0));
    let c2 = calls.clone();
    let m = mock(move |r| {
        if r.1 != "/api/sync/relay" {
            return (404, vec![]);
        }
        let mut c = c2.lock().unwrap();
        *c += 1;
        if *c == 1 { (503, json("busy")) } else { (200, json(r#"{"acked":["kid1.abcd1234"],"rejected":[{"id":"kid2.ef56gh78","reason":"bad_seal"}]}"#)) }
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("wow/WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    let f = sv.join("TorporSim.lua");
    fs::write(&f, r#"TorporSimDB = { ["relay"] = { ["inbox"] = { ["abcd1234"] = { ["kid"] = "kid1", ["b"] = "QQ" }, ["ef56gh78"] = { ["kid"] = "kid2", ["b"] = "QQ" } } } }"#).unwrap();
    let api = Api::new(&m.base, Some("t".into()));
    let (_, mut acked) = up::upload_file(&api, &d, &f, &FAST).unwrap();
    assert_eq!(*calls.lock().unwrap(), 2, "the 503 is retried after a delay");
    acked.sort();
    assert_eq!(acked, vec!["kid1.abcd1234".to_string(), "kid2.ef56gh78".to_string()], "the rejected blob is dropped too");
    let addons = t.path().join("AddOns");
    fs::create_dir_all(addons.join("TorporSim_Guild")).unwrap();
    inbox::write_sync(&addons, &acked).unwrap();
    let s = fs::read_to_string(addons.join("TorporSim_Guild/Sync.lua")).unwrap();
    assert!(s.contains(r#""kid1.abcd1234""#) && s.contains(r#""kid2.ef56gh78""#), "{s}");
}

#[test]
fn a_4xx_is_not_retried() {
    let m = mock(|_| (400, json("bad")));
    let api = Api::new(&m.base, Some("t".into()));
    assert!(api::retry(&FAST, || api.import("TSIM-CHAR1:x")).is_err());
    assert_eq!(m.log.lock().unwrap().len(), 1);
}

#[test]
fn guild_zip_installed_only_when_the_build_changes() {
    let zip = make_zip(&[("TorporSim_Guild/TorporSim_Guild.toc", "v1"), ("TorporSim_Guild/Data.lua", "x")]);
    let build = Arc::new(Mutex::new("2026-12-07".to_string()));
    let b2 = build.clone();
    let m = mock(move |r| match r.1.as_str() {
        "/api/addon/guild/version" => (200, json(&format!(r#"{{"build":"{}"}}"#, b2.lock().unwrap()))),
        "/api/addon/guild.zip" => (200, zip.clone()),
        _ => (404, vec![]),
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let ad = t.path().join("AddOns");
    fs::create_dir_all(ad.join("TorporSim_Guild")).unwrap();
    fs::write(ad.join("TorporSim_Guild/old.lua"), "old").unwrap();
    let api = Api::new(&m.base, Some("t".into()));
    assert!(down::sync_guild(&api, &d, &ad, &FAST).unwrap());
    assert!(ad.join("TorporSim_Guild/Data.lua").is_file() && !ad.join("TorporSim_Guild/old.lua").exists());
    assert!(ad.join("TorporSim_Guild.bak/old.lua").is_file());
    assert!(!down::sync_guild(&api, &d, &ad, &FAST).unwrap());
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1.ends_with(".zip")).count(), 1);
    *build.lock().unwrap() = "2026-12-08".into();
    assert!(down::sync_guild(&api, &d, &ad, &FAST).unwrap());
}

// 4.20 hotfix: the guild zip carries three addons (build-guild-addon.mjs); 0.3.0/0.4.0 nested TorporSim + TorporSim_Data inside TorporSim_Guild
#[test]
fn guild_zip_installs_each_addon_folder_and_heals_the_old_nesting() {
    let zip = make_zip(&[
        ("TorporSim/", ""),
        ("TorporSim/TorporSim.toc", "## Version: 4.20.0"),
        ("TorporSim/Voice/slot01.ogg", "OggS"),
        ("TorporSim_Data/TorporSim_Data.toc", "d"),
        ("TorporSim_Guild/TorporSim_Guild.toc", "g"),
        ("TorporSim_Guild/Data.lua", "x"),
    ]);
    let m = mock(move |r| match r.1.as_str() {
        "/api/addon/guild/version" => (200, json(r#"{"build":"2026-12-11"}"#)),
        "/api/addon/guild.zip" => (200, zip.clone()),
        _ => (404, vec![]),
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let ad = t.path().join("AddOns");
    // what 0.4.0 left behind for this very build: the main addon still 4.19, 4.20 nested where WoW never loads it
    fs::create_dir_all(ad.join("TorporSim")).unwrap();
    fs::write(ad.join("TorporSim/TorporSim.toc"), "## Version: 4.19.0").unwrap();
    fs::create_dir_all(ad.join("TorporSim_Guild/TorporSim")).unwrap();
    fs::create_dir_all(ad.join("TorporSim_Guild/TorporSim_Data")).unwrap();
    fs::write(ad.join("TorporSim_Guild/TorporSim_Guild.toc"), "g").unwrap();
    let mut cfg = d.load();
    cfg.guild_build = Some("2026-12-11".into());
    d.save(&cfg).unwrap();
    let api = Api::new(&m.base, Some("t".into()));
    assert!(down::sync_guild(&api, &d, &ad, &FAST).unwrap(), "same build, but nested: installed again");
    assert_eq!(fs::read_to_string(ad.join("TorporSim/TorporSim.toc")).unwrap(), "## Version: 4.20.0");
    assert!(ad.join("TorporSim/Voice/slot01.ogg").is_file());
    assert!(ad.join("TorporSim_Data/TorporSim_Data.toc").is_file());
    assert!(ad.join("TorporSim_Guild/Data.lua").is_file() && ad.join("TorporSim_Guild/Sync.lua").is_file());
    for n in ["TorporSim", "TorporSim_Data"] {
        assert!(!ad.join("TorporSim_Guild").join(n).exists(), "{n} still nested");
        assert!(!ad.join("TorporSim_Guild.bak").join(n).exists(), "{n} still nested in the backup");
    }
    assert!(!fs::read_dir(&ad).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".new")), "no staging left");
    assert!(!down::sync_guild(&api, &d, &ad, &FAST).unwrap(), "healed: no reinstall");
}

// Review P2 (0.6.2): replace_dir wipes the old TorporSim_Guild folder, Sync.lua with its unread acks and
// kept updates goes with it; write_sync then started from an empty flag file. The acks must survive an
// update, or the next up-cycle re-relays answers the member already acked.
#[test]
fn guild_update_keeps_the_unread_acks_and_updates_in_sync_lua() {
    let zip = make_zip(&[("TorporSim_Guild/TorporSim_Guild.toc", "v2")]);
    let m = mock(move |r| match r.1.as_str() {
        "/api/addon/guild/version" => (200, json(r#"{"build":"2026-12-17"}"#)),
        "/api/addon/guild.zip" => (200, zip.clone()),
        _ => (404, vec![]),
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let ad = t.path().join("AddOns");
    fs::create_dir_all(ad.join("TorporSim_Guild")).unwrap();
    fs::write(ad.join("TorporSim_Guild/Sync.lua"),
        "TorporSimSync = { syncer = true, ts = 100, acked = { \"kid1.bid1\", \"kid2.bid2\" }, updates = { \"0123456789abcdef.ABC-def_GHI.j0k\" } }\n").unwrap();
    let api = Api::new(&m.base, Some("t".into()));
    assert!(down::sync_guild(&api, &d, &ad, &FAST).unwrap());
    let s = fs::read_to_string(ad.join("TorporSim_Guild/Sync.lua")).unwrap();
    assert!(s.contains("\"kid1.bid1\"") && s.contains("\"kid2.bid2\""), "the unread acks survive the guild update: {s}");
    assert!(s.contains("0123456789abcdef.ABC-def_GHI.j0k"), "the kept updates survive the guild update: {s}");
    assert!(s.contains("syncer = true"), "the syncer flag is rewritten for the new build: {s}");
}

#[test]
fn ask_relay_and_answers_land_in_inbox_slots() {
    let m = mock(|r| match r.1.split('?').next().unwrap() {
        "/api/ai/ask/relay" => (202, json("{}")),
        "/api/ai/ask/answers" => (200, json(r#"{"answers":[{"id":"q1","ts":5,"text":"hej"},{"id":"q2","ts":6,"text":"yo","guide":"TSIM-GUIDE1:x.00"}],"cursor":"c2"}"#)),
        _ => (404, vec![]),
    });
    let api = Api::new(&m.base, Some("t".into()));
    api.ask_relay("sess1234", "q0001", "Zm9v").unwrap();
    let b = m.log.lock().unwrap()[0].3.clone();
    assert!(b.contains("\"session\":\"sess1234\"") && b.contains("\"snapshot\":\"Zm9v\""));
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let r = api.answers("c1", 1).unwrap();
    assert_eq!(r.cursor, "c2");
    assert!(m.log.lock().unwrap()[1].1.contains("after=c1&wait=1"));
    let ad = t.path().join("AddOns");
    d.update_state(|st| {
        inbox::note_ask(st, "q1", 1, 1000, vec![]);
        inbox::note_ask(st, "q2", 1, 1000, vec![]);
    })
    .unwrap();
    // q1 answered 1 s after its strip (read at +3 s: slot 1), q2 8 s after (read at +12 s: slot 2)
    for (a, at) in r.answers.into_iter().zip([1001.0, 1008.0]) {
        d.update_state(|st| inbox::deliver_with(&ad, st, &a, None, at)).unwrap().unwrap();
    }
    assert!(fs::read_to_string(ad.join("TorporSim_Inbox01/Inbox.lua")).unwrap().contains("text = \"hej\""));
    assert!(fs::read_to_string(ad.join("TorporSim_Inbox02/Inbox.lua")).unwrap().contains("guide = \"TSIM-GUIDE1:x.00\""));
    assert_eq!(d.load_state().used_slots, vec![1, 2]);
    let _ = Answer { id: String::new(), ts: 0, text: String::new(), guide: None, ..Default::default() };
}

#[test]
fn relay_goes_up_in_batches_of_eight_so_the_server_body_cap_is_never_hit() {
    let sizes = Arc::new(Mutex::new(vec![]));
    let s2 = sizes.clone();
    let m = mock(move |r| {
        let v: serde_json::Value = serde_json::from_str(&r.3).unwrap();
        let ids: Vec<String> = v["blobs"].as_array().unwrap().iter().map(|b| format!("{}.{}", b["kid"].as_str().unwrap(), b["bid"].as_str().unwrap())).collect();
        s2.lock().unwrap().push(ids.len());
        (200, json(&serde_json::json!({ "acked": ids, "rejected": [] }).to_string()))
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    let f = sv.join("TorporSim.lua");
    let blobs: Vec<String> = (0..20).map(|i| format!(r#"["bid{i:05}"] = {{ ["kid"] = "kid1", ["b"] = "QQ" }}"#)).collect();
    fs::write(&f, format!(r#"TorporSimDB = {{ ["relay"] = {{ ["inbox"] = {{ {} }} }} }}"#, blobs.join(", "))).unwrap();
    let (_, acked) = up::upload_file(&Api::new(&m.base, Some("t".into())), &d, &f, &FAST).unwrap();
    assert_eq!(*sizes.lock().unwrap(), vec![8, 8, 4]);
    assert_eq!(acked.len(), 20);
}

#[test]
fn activity_is_posted_once_per_change_with_token_and_survives_errors() {
    let m = mock(|r| if r.1 == "/api/sync/activity" { (200, json(r#"{"stored":2}"#)) } else { (404, json("")) });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let item = |w: &str, ts: u64| format!(r#"{{ ["who"] = "{w}", ["type"] = "lvl", ["ts"] = {ts}, ["text"] = "hit 20" }}"#);
    fs::write(sv.join("TorporSim.lua"), format!(r#"TorporSimDB = {{ ["activityOut"] = {{ {}, {} }} }}"#, item("Ann", now - 5), item("Bo", now - 9))).unwrap();
    let api = Api::new(&m.base, Some("tok".into()));
    let mut last = None;
    up::post_activity(&api, &d, t.path(), &mut last);
    up::post_activity(&api, &d, t.path(), &mut last); // unchanged: no second post
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 2);
        assert_eq!(v["items"][0]["who"], "Ann");
    }
    fs::write(sv.join("TorporSim.lua"), format!(r#"TorporSimDB = {{ ["activityOut"] = {{ {} }} }}"#, item("Cy", now - 1))).unwrap();
    up::post_activity(&api, &d, t.path(), &mut last);
    assert_eq!(m.log.lock().unwrap().len(), 2);
    // a failing server: logged, hash not stored, so it is retried next time
    let bad = mock(|_| (400, json("no")));
    let mut l2 = None;
    up::post_activity(&Api::new(&bad.base, Some("t".into())), &d, t.path(), &mut l2);
    assert!(l2.is_none());
}

fn trail_sv(chars: &[(&str, usize, usize)]) -> String {
    // (name, chunk count, d points per chunk)
    let cs: Vec<String> = chars.iter().map(|(n, k, pts)| {
        let d = vec!["1,2,3"; *pts].join(";");
        let ch: Vec<String> = (0..*k).map(|i| format!(r#"{{ ["m"] = {i}, ["s"] = 1000, ["w"] = 1, ["i"] = "Zone", ["d"] = "{d}" }}"#)).collect();
        format!(r#"["{n}"] = {{ ["trail"] = {{ ["v"] = 1, ["chunks"] = {{ {} }} }} }}"#, ch.join(", "))
    }).collect();
    format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["trail"] = true }} }}, ["chars"] = {{ {} }} }}"#, cs.join(", ")) // "Upload my trail" given
}

fn trail_setup(sv_text: &str) -> (tempfile::TempDir, Dirs, std::path::PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    fs::write(sv.join("TorporSim.lua"), sv_text).unwrap();
    let f = sv.join("TorporSim.lua");
    (t, d, f)
}

#[test]
fn trail_parses_batches_uploads_only_grown_and_survives_restart() {
    let m = mock(|r| if r.1 == "/api/sync/trail" { (200, json(r#"{"stored":1}"#)) } else { (404, json("")) });
    let (t, d, f) = trail_setup(&trail_sv(&[("Ann-Realm", 120, 1)]));
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    {
        let log = m.log.lock().unwrap();
        let sizes: Vec<usize> = log.iter().map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()["chunks"].as_array().unwrap().len()).collect();
        assert_eq!(sizes, vec![50, 50, 20]);
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["char"], "Ann-Realm");
        assert_eq!(v["chunks"][0], serde_json::json!({"m":0,"s":1000,"w":1,"i":"Zone","d":"1,2,3"}));
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
    }
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st); // nothing new
    assert_eq!(m.log.lock().unwrap().len(), 3);
    // restart: state comes from disk; one chunk grew, the others are gone from the file
    fs::write(&f, trail_sv(&[("Ann-Realm", 1, 2)])).unwrap();
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 4);
    assert_eq!(st.sent.len(), 1);
    assert_eq!(torporsync::trail::TrailState::load(&d).sent.len(), 1);
}

#[test]
fn trail_batches_stay_under_the_byte_cap_and_invalid_chunks_are_skipped() {
    let m = mock(|_| (200, json(r#"{"stored":1}"#)));
    // 20 chunks of ~60 KB = ~1.2 MB -> at least 2 requests, each <= 900 KB
    let mut text = trail_sv(&[("Ann-Realm", 20, 10000)]);
    text.push_str(r#"
TorporSimDB2 = { ["chars"] = { ["Bad-Realm"] = { ["trail"] = { ["chunks"] = { { ["m"] = 0, ["s"] = 1, ["d"] = "oops" } } } } } }"#);
    let (t, d, _) = trail_setup(&text);
    let mut st = torporsync::trail::TrailState::default();
    torporsync::trail::post_trail(&Api::new(&m.base, Some("t".into())), &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    assert!(log.len() >= 2);
    assert!(log.iter().all(|r| r.3.len() <= 900 * 1024 && !r.3.contains("Bad-Realm")));
    assert_eq!(st.sent.len(), 20);
}

#[test]
fn trail_403_skips_that_character_for_the_session() {
    let m = mock(|r| if r.3.contains("Ann-Realm") { (403, json("no")) } else { (200, json(r#"{"stored":1}"#)) });
    let (t, d, _) = trail_setup(&trail_sv(&[("Ann-Realm", 1, 1), ("Bo-Realm", 1, 1)]));
    let api = Api::new(&m.base, Some("t".into()));
    let mut st = torporsync::trail::TrailState::default();
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    assert_eq!(log.iter().filter(|r| r.3.contains("Ann-Realm")).count(), 1);
    assert_eq!(log.iter().filter(|r| r.3.contains("Bo-Realm")).count(), 1);
}

fn journey_sv(n: usize, from: i64) -> String {
    let ev: Vec<String> = (0..n).map(|i| format!(r#"{{ ["k"] = "zone", ["t"] = {}, ["lv"] = 5, ["z"] = "Zone", ["src"] = "fj" }}"#, from + i as i64)).collect();
    format!(r#"TorporSimDB = {{ ["chars"] = {{ ["Ann-Realm"] = {{ ["journey"] = {{ ["v"] = 1, ["events"] = {{ {} }} }} }} }} }}"#, ev.join(", "))
}

#[test]
fn journey_batches_uploads_only_new_and_survives_restart() {
    let m = mock(|r| if r.1 == "/api/sync/journey" { (200, json(r#"{"stored":1}"#)) } else { (404, json("")) });
    let (t, d, f) = trail_setup(&journey_sv(1200, 100));
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::journey::JourneyState::load(&d);
    torporsync::journey::post_journey(&api, &d, t.path(), &mut st);
    {
        let log = m.log.lock().unwrap();
        let sizes: Vec<usize> = log.iter().map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()["events"].as_array().unwrap().len()).collect();
        assert_eq!(sizes, vec![500, 500, 200]);
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["char"], "Ann-Realm");
        assert_eq!(v["events"][0], serde_json::json!({"k":"zone","t":100,"lv":5,"z":"Zone","src":"fj"}));
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
    }
    torporsync::journey::post_journey(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 3);
    fs::write(&f, journey_sv(1202, 100)).unwrap(); // two newer events; restart
    let mut st = torporsync::journey::JourneyState::load(&d);
    assert_eq!(st.sent["Ann-Realm"], 1299);
    torporsync::journey::post_journey(&api, &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    assert_eq!(log.len(), 4);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&log[3].3).unwrap()["events"].as_array().unwrap().len(), 2);
}

#[test]
fn journey_403_skips_that_character_for_the_session() {
    let m = mock(|_| (403, json("no")));
    let (t, d, _) = trail_setup(&journey_sv(2, 1));
    let api = Api::new(&m.base, Some("t".into()));
    let mut st = torporsync::journey::JourneyState::default();
    torporsync::journey::post_journey(&api, &d, t.path(), &mut st);
    torporsync::journey::post_journey(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 1);
    assert!(st.sent.is_empty());
}

// review 2026-12-09: the live guild server has no /api/sync/journey yet; a 404 must not be retried (and logged) on every pass
#[test]
fn journey_404_no_route_is_not_retried_for_the_session() {
    let m = mock(|_| (404, json("")));
    let (t, d, _) = trail_setup(&journey_sv(2, 1));
    let api = Api::new(&m.base, Some("t".into()));
    let mut st = torporsync::journey::JourneyState::default();
    for _ in 0..3 {
        torporsync::journey::post_journey(&api, &d, t.path(), &mut st);
    }
    assert_eq!(m.log.lock().unwrap().len(), 1);
    assert!(st.sent.is_empty());
}

#[test]
fn positions_upload_only_when_changed_and_drop_invalid() {
    let m = mock(|r| if r.1 == "/api/sync/positions" { (200, json(r#"{"stored":1}"#)) } else { (404, json("")) });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let sv = format!(r#"TorporSimDB = {{ ["guildPos"] = {{ ["Ann-Smith"] = {{ ["t"] = {now}, ["src"] = "addon", ["zone"] = "Barrens", ["x"] = 0.5, ["y"] = 0.4 }}, ["Bo"] = {{ ["t"] = 5, ["src"] = "addon", ["zone"] = "Old" }} }}, ["mapBounds"] = {{ [33] = {{ ["xMin"] = 1, ["xMax"] = 2, ["yMin"] = 3, ["yMax"] = 4 }} }} }}"#);
    let (t, d, f) = trail_setup(&sv);
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::positions::PosState::default();
    torporsync::positions::post_positions(&api, &d, t.path(), &mut st);
    torporsync::positions::post_positions(&api, &d, t.path(), &mut st); // unchanged
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 1);
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 1);
        assert_eq!(v["items"][0]["name"], "Ann-Smith");
        assert_eq!(v["mapBounds"]["33"], serde_json::json!([1.0, 2.0, 3.0, 4.0]));
    }
    fs::write(&f, sv.replace("Barrens", "Elwynn")).unwrap();
    torporsync::positions::post_positions(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 2);
}

/// The site answers 200 with `unmatched` when no raid has that title and time (moved, renamed): such a sign-up stays open until the raid has begun
#[test]
fn a_signup_for_a_moved_raid_is_sent_again() {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let known = Arc::new(Mutex::new(false));
    let k = known.clone();
    let m = mock(move |_| if *k.lock().unwrap() { (200, json(r#"{"stored":1,"unmatched":0}"#)) } else { (200, json(r#"{"stored":0,"unmatched":1}"#)) });
    let sv = |start: u64| format!(r#"TorporSimDB = {{ ["signups"] = {{ {{ ["char"] = "Ann Stone-Stone", ["event"] = "Hyjal", ["start"] = {start}, ["status"] = "yes", ["role"] = "healer", ["at"] = {} }} }} }}"#, now - 9);
    let (t, d, f) = trail_setup(&sv(now + 9000));
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::runs::RunsState::load(&d);
    let mut post = || { torporsync::signups::post_signups(&api, &d, t.path(), &mut st); m.log.lock().unwrap().len() };
    assert_eq!((post(), post()), (1, 2), "not on the site yet: asked again");
    *known.lock().unwrap() = true;
    assert_eq!((post(), post()), (3, 3), "taken: once");
    *known.lock().unwrap() = false;
    fs::write(&f, sv(now - 60)).unwrap();
    assert_eq!((post(), post()), (4, 4), "the raid has begun: no use");
}

fn runs_sv(n: usize, from: i64) -> String {
    let r: Vec<String> = (0..n).map(|i| format!(r#"{{ ["id"] = "dm-{w}", ["inst"] = "dm", ["title"] = "Deadmines", ["when"] = {w}, ["dur"] = 900, ["bosses"] = 6, ["deaths"] = 0, ["flawless"] = false, ["src"] = "ts", ["slots"] = {{ {{ ["name"] = "Ann Bo", ["class"] = "SHAMAN" }} }} }}"#, w = from + i as i64)).collect();
    format!(r#"TorporSimDB = {{ ["chars"] = {{ ["Ann-Bo"] = {{ ["runs"] = {{ {} }}, ["trophies"] = {{ {{ ["id"] = "t1", ["name"] = "Cup", ["when"] = 50 }}, {{ ["id"] = "t1", ["name"] = "Cup", ["when"] = 60 }} }} }} }} }}"#, r.join(", "))
}

#[test]
fn runs_batch_upload_only_new_trophies_once_and_survive_restart() {
    let m = mock(|r| if r.1 == "/api/sync/runs" { (200, json(r#"{"stored":1}"#)) } else { (404, json("")) });
    let (t, d, f) = trail_setup(&runs_sv(250, 100));
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::runs::RunsState::load(&d);
    torporsync::runs::post_runs(&api, &d, t.path(), &mut st);
    {
        let log = m.log.lock().unwrap();
        let v: Vec<serde_json::Value> = log.iter().map(|r| serde_json::from_str(&r.3).unwrap()).collect();
        assert_eq!(v.iter().map(|x| x["runs"].as_array().unwrap().len()).collect::<Vec<_>>(), vec![200, 50]);
        assert_eq!((v[0]["trophies"].as_array().unwrap().len(), v[1]["trophies"].as_array().unwrap().len()), (2, 0), "the same award in two runs is two trophies");
        assert_eq!(v[0]["char"], "Ann-Bo");
    }
    torporsync::runs::post_runs(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 2);
    fs::write(&f, runs_sv(251, 100)).unwrap();
    let mut st = torporsync::runs::RunsState::load(&d);
    torporsync::runs::post_runs(&api, &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    assert_eq!(log.len(), 3);
    let v: serde_json::Value = serde_json::from_str(&log[2].3).unwrap();
    assert_eq!((v["runs"].as_array().unwrap().len(), v["trophies"].as_array().unwrap().len()), (1, 0));
}

#[test]
fn runs_403_skips_that_character_for_the_session() {
    let m = mock(|_| (403, json("no")));
    let (t, d, _) = trail_setup(&runs_sv(2, 1));
    let api = Api::new(&m.base, Some("t".into()));
    let mut st = torporsync::runs::RunsState::default();
    torporsync::runs::post_runs(&api, &d, t.path(), &mut st);
    torporsync::runs::post_runs(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 1);
    assert!(st.sent.is_empty());
}

#[test]
fn site_updates_keep_40_so_every_kind_and_every_part_reaches_the_addon() {
    // the server's set: 17 kinds, the market in 9, and from 4.28.4 on sign-ups, orders and loot in parts. A lower cap cuts the last ones every time
    let ups: Vec<String> = (0..45).map(|i| format!("0123456789abcdef.sig{i}.json{i}")).collect();
    let body = serde_json::json!({ "updates": ups.iter().map(|p| serde_json::json!({ "kind": "x", "ts": 1, "payload": p })).collect::<Vec<_>>() }).to_string();
    let m = mock(move |r| if r.1.starts_with("/api/sync/updates") { (200, json(&body)) } else { (404, vec![]) });
    let got = Api::new(&m.base, Some("t".into())).updates().unwrap();
    assert_eq!(got, ups[..40]);
    let t = tempfile::tempdir().unwrap();
    fs::create_dir(t.path().join(down::ADDON)).unwrap();
    inbox::write_sync_with(t.path(), &[], Some(&ups)).unwrap();
    let s = fs::read_to_string(t.path().join(down::ADDON).join("Sync.lua")).unwrap();
    assert!(s.contains("\"0123456789abcdef.sig39.json39\"") && !s.contains("sig40"), "{s}");
}

/// Sync.lua is fetched every 10 minutes, not only when the game wrote its file: what the officers changed in the afternoon is there at the evening's login.
/// Who left the guild (403) or was unlinked (401) keeps none of it; a site that is down changes nothing.
#[test]
fn the_guilds_updates_stay_fresh_and_go_when_the_member_goes() {
    let say = Arc::new(Mutex::new((200u16, r#"{"updates":[{"kind":"raids","ts":1,"payload":"0123456789abcdef.sig.one"}]}"#.to_string())));
    let s2 = say.clone();
    let m = mock(move |r| if r.1.starts_with("/api/sync/updates") || r.1.starts_with("/api/sync/prices/master") { let s = s2.lock().unwrap(); (s.0, json(&s.1)) } else { (404, vec![]) });
    let t = tempfile::tempdir().unwrap();
    let (d, guild) = (Dirs::under(t.path()), run::addons(t.path()).join(down::ADDON));
    fs::create_dir_all(&guild).unwrap();
    let (api, sync) = (Api::new(&m.base, Some("t".into())), || fs::read_to_string(guild.join("Sync.lua")).unwrap());
    run::refresh_sync(&api, &d, t.path());
    assert!(sync().contains("sig.one"));
    say.lock().unwrap().1 = r#"{"updates":[{"kind":"raids","ts":2,"payload":"0123456789abcdef.sig.two"}]}"#.into();
    run::refresh_sync(&api, &d, t.path());
    assert!(sync().contains("sig.two") && !sync().contains("sig.one"), "asked again though the last answer is a second old");
    *say.lock().unwrap() = (503, String::new());
    run::refresh_sync(&api, &d, t.path());
    assert!(sync().contains("sig.two"), "the site is down: nothing goes");
    for f in [guild.join("PriceMaster.lua"), d.data.join("PriceMaster.lua")] { fs::create_dir_all(f.parent().unwrap()).unwrap(); fs::write(f, "x = 1").unwrap(); }
    *say.lock().unwrap() = (403, r#"{"error":"forbidden","message":"Needs the guild"}"#.into());
    run::refresh_sync(&api, &d, t.path());
    assert!(!sync().contains("sig."), "{}", sync());
    assert!(torporsync::prices::sync_master(&api, &d, &run::addons(t.path())).is_err());
    assert!(!guild.join("PriceMaster.lua").exists() && !d.data.join("PriceMaster.lua").exists(), "the guild's prices too");
}

#[test]
fn trail_half_written_savedvariables_keep_the_sent_state() {
    // the game writes SavedVariables on /reload or logout; a read mid-write must not forget what was uploaded
    let m = mock(|_| (200, json(r#"{"stored":1}"#)));
    let (t, d, f) = trail_setup(&trail_sv(&[("Ann-Realm", 3, 1)]));
    let api = Api::new(&m.base, Some("t".into()));
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(st.sent.len(), 3);
    let full = fs::read_to_string(&f).unwrap();
    fs::write(&f, &full[..full.len() / 2]).unwrap(); // half-written
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(st.sent.len(), 3, "a file that does not parse must not purge the sent-state");
    fs::write(&f, &full).unwrap();
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 1, "nothing is uploaded twice");
}

#[test]
fn order_outbox_goes_up_once_and_its_answer_lands_in_sync_lua() {
    let m = mock(|r| match r.1.as_str() {
        "/api/sync/orders" => (200, json(r#"{"acked":["ord00001"],"rejected":[{"id":"clm00002","reason":"over_remaining"}]}"#)),
        _ => (404, json("")),
    });
    let sv = r#"TorporSimDB = { ["ordersOut"] = { ["ord00001"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["t"] = 1, ["lines"] = { { ["itemId"] = 13446, ["qty"] = 5, ["price"] = 12000 } } },
        ["clm00002"] = { ["kind"] = "claim", ["char"] = "Mem Ber", ["t"] = 2, ["orderId"] = 41, ["itemId"] = 13444 }, ["clm00003"] = { ["kind"] = "claim", ["char"] = "Mem Ber", ["t"] = 3, ["orderId"] = 41, ["itemId"] = 13445 } } }"#;
    let (t, d, _f) = trail_setup(sv);
    let api = Api::new(&m.base, Some("tok".into()));
    let mut done = std::collections::HashSet::new();
    let ids = torporsync::orders::post_orders(&api, &d, t.path(), &mut done);
    assert_eq!(ids, vec!["o.ord00001", "x.clm00002.over_remaining"]);
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"), "sent with the sync token");
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["items"].as_array().unwrap().iter().map(|x| x["oid"].as_str().unwrap()).collect::<Vec<_>>(), vec!["ord00001", "clm00002", "clm00003"]);
        assert_eq!(v["items"][0]["lines"][0]["price"], 12000);
    }
    // answered ones are not sent again; clm00003 (in neither list: the hourly limit) is
    torporsync::orders::post_orders(&api, &d, t.path(), &mut done);
    {
        let log = m.log.lock().unwrap();
        let v: serde_json::Value = serde_json::from_str(&log[1].3).unwrap();
        assert_eq!(v["items"].as_array().unwrap().iter().map(|x| x["oid"].as_str().unwrap()).collect::<Vec<_>>(), vec!["clm00003"]);
    }
    // the ids go into Sync.lua's acked list next to relay ids
    let ad = t.path().join("Interface/AddOns");
    fs::create_dir_all(ad.join("TorporSim_Guild")).unwrap();
    inbox::write_sync(&ad, &[ids, vec!["kid1.bid1".into()]].concat()).unwrap();
    let s = fs::read_to_string(ad.join("TorporSim_Guild/Sync.lua")).unwrap();
    assert!(s.contains(r#"acked = { "o.ord00001", "x.clm00002.over_remaining", "kid1.bid1" }"#), "{s}");
    // a server error leaves everything for the next upload
    let m2 = mock(|_| (503, json("")));
    let api2 = Api::new(&m2.base, Some("tok".into()));
    assert!(torporsync::orders::post_orders(&api2, &d, t.path(), &mut std::collections::HashSet::new()).is_empty());
}

#[test]
fn prices_go_up_as_deltas_with_consent_and_the_master_lands_in_the_guild_addon() {
    static FAIL_FORGET: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true); // the first ladder forget fails
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("POST", "/api/sync/prices") => (200, json(r#"{"stored":{"raw":1,"daily":1}}"#)),
        ("DELETE", "/api/sync/prices") => (200, json(r#"{"forgotten":2}"#)),
        ("POST", "/api/sync/ah-ladder") => (200, json(r#"{"stored":1}"#)),
        ("DELETE", "/api/sync/ah-ladder") if FAIL_FORGET.swap(false, std::sync::atomic::Ordering::SeqCst) => (503, json("")),
        ("DELETE", "/api/sync/ah-ladder") => (200, json(r#"{"forgotten":1}"#)),
        ("GET", "/api/sync/prices/master") => (200, json(r#"{"v":1,"at":9,"realm":"pvp","bytes":20,"ah":{"Alliance":{"13446":"fg,2o,2p,2q,2p,4,3;"}}}"#)),
        _ => (404, json("")),
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let b36 = |mut n: u64| { let mut o = String::new(); while n > 0 { o.insert(0, std::char::from_digit((n % 36) as u32, 36).unwrap()); n /= 36; } o };
    let at = |s: u64| b36(now - s);
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["prices"] = true }}, ["ver"] = {{ ["prices"] = 2 }} }}, ["ph"] = {{ ["ah"] = {{ ["PvP-Alliance"] = {{ [13446] = {{ ["r"] = "{},2s,32,5,0;{},2s,32,5,0,i;", ["d"] = "{},2o,2p,2q,2p,4,3;" }} }} }} }}, ["ah"] = {{ ["PvP-Alliance"] = {{ ["full"] = true, ["at"] = {}, ["dist"] = {{ [2589] = {{ 10, 5, 12, 20 }} }} }} }} }}"#, at(100), at(50), b36(now / 86400 - 5), now - 60);
    let (t, d, f) = trail_setup(&sv);
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::prices::post_prices(&api, &d, t.path());
    torporsync::prices::post_prices(&api, &d, t.path()); // nothing new: no second call
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 2, "prices + the scan's ladders, once");
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
        assert_eq!(log[1].1, "/api/sync/ah-ladder");
        let l: serde_json::Value = serde_json::from_str(&log[1].3).unwrap();
        assert_eq!(l, serde_json::json!({ "realm": "PvP", "ah": "Alliance", "at": now - 60, "items": [[2589, 10, 5, 12, 20]] }));
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!((v["realm"].as_str(), v["ah"].as_str()), (Some("PvP"), Some("Alliance")));
        assert_eq!(v["raw"].as_array().unwrap().len(), 1, "the imported point stays private");
        assert_eq!(v["daily"][0], serde_json::json!([13446, now / 86400 - 5, 96, 97, 98, 4, 3]));
    }
    // consent off: nothing more goes up even with new points; a failed ladder forget (503) keeps the marks, so the next pass asks
    // again, and once both are forgotten nothing more is asked
    fs::write(&f, sv.replace("[\"prices\"] = true }", "[\"prices\"] = false }").replace(&at(100), &at(10))).unwrap();
    torporsync::prices::post_prices(&api, &d, t.path());
    assert!(!d.load_state().price_marks.is_empty(), "the ladder forget failed: marks kept");
    torporsync::prices::post_prices(&api, &d, t.path());
    torporsync::prices::post_prices(&api, &d, t.path());
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.iter().skip(1).map(|r| format!("{} {}", r.0, r.1)).collect::<Vec<_>>(),
            ["POST /api/sync/ah-ladder", "DELETE /api/sync/ah-ladder", "DELETE /api/sync/prices", "DELETE /api/sync/ah-ladder", "DELETE /api/sync/prices"]);
    }
    assert_eq!(d.load_state().price_marks.keys().filter(|k| !k.starts_with("forgot|")).count(), 0);
    // down: the master in TorporSim_Guild/PriceMaster.lua, put back after a guild-addon replace
    let ad = t.path().join("Interface/AddOns");
    fs::create_dir_all(ad.join("TorporSim_Guild")).unwrap();
    let n = torporsync::prices::sync_master(&api, &d, &ad).unwrap();
    let s = fs::read_to_string(ad.join("TorporSim_Guild/PriceMaster.lua")).unwrap();
    assert_eq!(n, s.len());
    assert!(s.starts_with("TorporSimPriceMaster = { v = 1, at = 9, realm = \"pvp\"") && s.contains("[13446]=\"fg,2o,2p,2q,2p,4,3;\""), "{s}");
    fs::remove_dir_all(ad.join("TorporSim_Guild")).unwrap();
    fs::create_dir_all(ad.join("TorporSim_Guild")).unwrap();
    torporsync::prices::restore(&d, &ad).unwrap();
    assert_eq!(fs::read_to_string(ad.join("TorporSim_Guild/PriceMaster.lua")).unwrap(), s);
}

#[test]
fn a_big_first_price_upload_resumes_after_a_429_instead_of_starting_over() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let posts = Arc::new(AtomicUsize::new(0));
    let p2 = posts.clone();
    let m = mock(move |r| match (r.0.as_str(), p2.fetch_add(usize::from(r.0 == "POST"), Ordering::SeqCst)) {
        ("POST", 1) => (429, json(r#"{"error":"rate_limited"}"#)),
        _ => (200, json(r#"{"stored":{}}"#)),
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let b36 = |mut n: u64| { let mut o = String::new(); while n > 0 { o.insert(0, std::char::from_digit((n % 36) as u32, 36).unwrap()); n /= 36; } o };
    let (a1, a2) = (b36(now - 7200), b36(now - 60));
    let items: String = (1..=5000).map(|i| format!("[{i}] = {{ [\"r\"] = \"{a1},2s,32,5,0;{a2},2t,33,5,0;\" }},")).collect();
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["prices"] = true }}, ["ver"] = {{ ["prices"] = 2 }} }}, ["ph"] = {{ ["ah"] = {{ ["PvP-Horde"] = {{ {items} }} }} }} }}"#);
    let (t, d, _) = trail_setup(&sv);
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::prices::post_prices(&api, &d, t.path()); // chunk 1 stored, chunk 2 refused
    let rows = |i: usize| { let l = m.log.lock().unwrap(); serde_json::from_str::<serde_json::Value>(&l[i].3).unwrap()["raw"].as_array().unwrap().len() };
    assert_eq!((rows(0), rows(1)), (6000, 4000));
    torporsync::prices::post_prices(&api, &d, t.path()); // goes on from the second scan, not from the start
    assert_eq!(rows(2), 5000);
    torporsync::prices::post_prices(&api, &d, t.path());
    assert_eq!(m.log.lock().unwrap().len(), 3, "all up: nothing more");
}

#[test]
fn a_refused_book_does_not_block_the_next_one() {
    let m = mock(|r| if r.3.contains("\"PvE\"") { (400, json(r#"{"error":"wrong_realm"}"#)) } else { (200, json(r#"{"stored":{}}"#)) });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let b36 = |mut n: u64| { let mut o = String::new(); while n > 0 { o.insert(0, std::char::from_digit((n % 36) as u32, 36).unwrap()); n /= 36; } o };
    let a = b36(now - 60);
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["prices"] = true }}, ["ver"] = {{ ["prices"] = 2 }} }}, ["ph"] = {{ ["ah"] = {{ ["PvE-Alliance"] = {{ [1] = {{ ["r"] = "{a},2s,32,5,0;" }} }}, ["PvP-Horde"] = {{ [1] = {{ ["r"] = "{a},2s,32,5,0;" }} }} }} }} }}"#);
    let (t, d, _) = trail_setup(&sv);
    torporsync::prices::post_prices(&Api::new(&m.base, Some("tok".into())), &d, t.path());
    let log = m.log.lock().unwrap();
    assert!(log.iter().any(|r| r.3.contains("\"PvP\"")), "the guild realm's book went up");
}

#[test]
fn farm_loot_goes_up_with_consent_once_per_change_and_is_forgotten_when_withdrawn() {
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("POST", "/api/sync/farms") => (200, json(r#"{"stored":1,"rejected":0}"#)),
        ("DELETE", u) if u.starts_with("/api/sync/farms?src=") => (200, json(r#"{"forgotten":1}"#)),
        _ => (404, json("")),
    });
    let sv = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true } }, ["farmLoot"] = { ["Defias Thug"] = { ["k"] = 20, ["c"] = 400, ["i"] = { [2589] = 7 } } } }"#;
    let (t, d, f) = trail_setup(sv);
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::farms::post_farms(&api, &d, t.path());
    torporsync::farms::post_farms(&api, &d, t.path()); // unchanged: no second call
    fs::write(&f, sv.replace("= 20,", "= 21,")).unwrap();
    torporsync::farms::post_farms(&api, &d, t.path());
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["mobs"], serde_json::json!([{ "n": "Defias Thug", "k": 20, "c": 400, "i": [[2589, 7]] }]));
        assert_eq!(v["src"].as_str().map(|s| s.len()), Some(16));
    }
    fs::write(&f, sv.replace("= true }", "= false }")).unwrap();
    torporsync::farms::post_farms(&api, &d, t.path());
    torporsync::farms::post_farms(&api, &d, t.path());
    let log = m.log.lock().unwrap();
    assert_eq!(log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["POST", "POST", "DELETE"], "forgotten once");
    assert_eq!(d.load_state().farm_sent.keys().filter(|k| !k.starts_with("forgot|")).count(), 0);
}

#[test]
fn trail_events_upload_once_with_a_time_watermark() {
    let m = mock(|r| if r.1 == "/api/sync/trail/events" { (200, json(r#"{"stored":2}"#)) } else { (200, json(r#"{"stored":1}"#)) });
    let t0 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 1000;
    let ev = |n: usize| (1..=n).map(|i| format!(r#"{{ ["t"] = {}, ["k"] = "pvp", ["n"] = "P{i}" }}"#, t0 + i as u64)).collect::<Vec<_>>().join(", ");
    let sv = |n: usize| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["trail"] = true }} }}, ["chars"] = {{ ["Ann-Realm"] = {{ ["trail"] = {{ ["chunks"] = {{}}, ["events"] = {{ {} }} }} }} }} }}"#, ev(n));
    let (t, d, f) = trail_setup(&sv(2));
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st); // nothing new
    fs::write(&f, sv(3)).unwrap();
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    let sent: Vec<usize> = log.iter().map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()["events"].as_array().unwrap().len()).collect();
    assert_eq!(sent, vec![2, 2], "the watermark's own second is sent again with the new one (server upserts)");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&log[1].3).unwrap()["events"][1]["n"], "P3");
}

#[test]
fn trail_events_403_denies_the_character_for_the_session() {
    let m = mock(|r| if r.1 == "/api/sync/trail/events" { (403, json(r#"{"error":"forbidden"}"#)) } else { (200, json(r#"{"stored":1}"#)) });
    let t0 = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() - 100;
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["trail"] = true }} }}, ["chars"] = {{ ["Ann-Realm"] = {{ ["trail"] = {{ ["chunks"] = {{}}, ["events"] = {{ {{ ["t"] = {t0}, ["k"] = "pvp" }} }} }} }} }} }}"#);
    let (t, d, _) = trail_setup(&sv);
    let api = Api::new(&m.base, Some("tok".into()));
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert!(st.denied.contains("Ann-Realm"));
    assert!(!st.sent.contains_key("Ann-Realm|events"), "nothing marked sent");
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st); // denied: not asked again this session
    assert_eq!(m.log.lock().unwrap().len(), 1);
}

#[test]
fn trail_needs_upload_consent_and_turning_it_off_deletes_the_upload() {
    let m = mock(|r| match r.1.as_str() { "/api/sync/trail/forget" => (200, json(r#"{"deleted":3}"#)), _ => (200, json(r#"{"stored":1}"#)) });
    let api = Api::new(&m.base, Some("tok".into()));
    let yes = trail_sv(&[("Ann-Realm", 2, 1)]);
    let no = yes.replace(r#"["trail"] = true"#, r#"["trail"] = false"#);
    let never = yes.replace(r#"["comms"] = { ["consent"] = { ["trail"] = true } }, "#, "");
    assert_ne!(never, yes);
    // never asked: nothing goes up, nothing to delete
    let (t, d, f) = trail_setup(&never);
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail").count(), 0, "off by default: no upload");
    assert_eq!(m.log.lock().unwrap().len(), 0, "never asked is no No: another computer of this member may upload it");
    // an explicit No deletes once, also what this install never tracked
    fs::write(&f, &no).unwrap();
    for _ in 0..2 { torporsync::trail::post_trail(&api, &d, t.path(), &mut st); }
    assert_eq!(m.log.lock().unwrap().iter().map(|r| r.1.clone()).collect::<Vec<_>>(), ["/api/sync/trail/forget"]);
    // ticked: uploads
    fs::write(&f, &yes).unwrap();
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail").count(), 1);
    // unticked: the server deletes it once, the sent state is cleared (also on disk)
    fs::write(&f, &no).unwrap();
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    let forgets: Vec<_> = log.iter().filter(|r| r.1 == "/api/sync/trail/forget").collect();
    assert_eq!(forgets.len(), 2, "once before the tick, once after the untick");
    assert_eq!(serde_json::from_str::<serde_json::Value>(&forgets[1].3).unwrap()["char"], "Ann-Realm");
    assert_eq!(st.sent.keys().cloned().collect::<Vec<_>>(), vec!["Ann-Realm|forgot".to_string()]);
    assert_eq!(torporsync::trail::TrailState::load(&d).sent.len(), 1);
}

#[test]
fn trail_forget_failure_keeps_the_state_and_retries() {
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let f2 = fail.clone();
    let m = mock(move |r| if r.1 == "/api/sync/trail/forget" && f2.load(std::sync::atomic::Ordering::SeqCst) { (500, json("no")) } else { (200, json(r#"{"stored":1,"deleted":1}"#)) });
    let api = Api::new(&m.base, Some("tok".into()));
    let yes = trail_sv(&[("Ann-Realm", 1, 1)]);
    let (t, d, f) = trail_setup(&yes);
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    fs::write(&f, yes.replace(r#"["trail"] = true"#, r#"["trail"] = false"#)).unwrap();
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(st.sent.len(), 1, "a failed delete is not forgotten");
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(st.sent.keys().cloned().collect::<Vec<_>>(), vec!["Ann-Realm|forgot".to_string()]);
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail/forget").count(), 2);
}

#[test]
fn trail_consent_is_decided_by_the_newest_file_listing_the_character() {
    let m = mock(|_| (200, json(r#"{"stored":1,"deleted":0}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let yes = trail_sv(&[("Ann-Realm", 1, 1)]);
    let never = yes.replace(r#"["comms"] = { ["consent"] = { ["trail"] = true } }, "#, "");
    let (t, d, f) = trail_setup(&yes);
    let old = t.path().join("WTF/Account/OLD/SavedVariables");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("TorporSim.lua"), &never).unwrap();
    let day = std::time::Duration::from_secs(86400);
    fs::File::options().write(true).open(old.join("TorporSim.lua")).unwrap().set_modified(std::time::SystemTime::now() - day).unwrap();
    let mut st = torporsync::trail::TrailState::load(&d);
    for _ in 0..3 { torporsync::trail::post_trail(&api, &d, t.path(), &mut st); }
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.iter().filter(|r| r.1 == "/api/sync/trail/forget").count(), 0, "a stale folder without consent never deletes");
        assert_eq!(log.iter().filter(|r| r.1 == "/api/sync/trail").count(), 1, "uploaded once, no churn");
    }
    // the newer file now says no (and the stale one is older still): deleted
    fs::write(&f, yes.replace(r#"["trail"] = true"#, r#"["trail"] = false"#)).unwrap();
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail/forget").count(), 1);
}

#[test]
fn trail_never_deletes_when_the_newest_file_could_not_be_read() {
    let m = mock(|_| (200, json(r#"{"stored":1,"deleted":0}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let yes = trail_sv(&[("Ann-Realm", 1, 1)]);
    let never = yes.replace(r#"["comms"] = { ["consent"] = { ["trail"] = true } }, "#, "");
    let (t, d, f) = trail_setup(&yes);
    let old = t.path().join("WTF/Account/OLD/SavedVariables");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("TorporSim.lua"), &never).unwrap();
    fs::write(&f, "TorporSimDB = { [\"trail\"] = {").unwrap(); // the game is still writing it
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail/forget").count(), 0);
}

#[test]
fn trail_forget_403_is_not_asked_again_after_a_restart() {
    let m = mock(|_| (403, json(r#"{"error":"not_yours"}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let no = trail_sv(&[("Ann-Realm", 1, 1)]).replace(r#"["trail"] = true"#, r#"["trail"] = false"#);
    let (t, d, _f) = trail_setup(&no);
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    let mut st = torporsync::trail::TrailState::load(&d); // restart: denied is not saved, the marker is
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail/forget").count(), 1);
}

#[test]
fn trail_uploads_nothing_while_the_newest_file_could_not_be_read() {
    let m = mock(|_| (200, json(r#"{"stored":1,"deleted":0}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let yes = trail_sv(&[("Ann-Realm", 1, 1)]);
    let (t, d, f) = trail_setup(&yes);
    let old = t.path().join("WTF/Account/OLD/SavedVariables");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("TorporSim.lua"), &yes).unwrap(); // an old folder that said yes
    fs::write(&f, "TorporSimDB = { [\"trail\"] = {").unwrap(); // the newest, mid-write (may say no)
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    assert_eq!(m.log.lock().unwrap().len(), 0, "nothing goes up or is deleted on a partial read");
}

#[test]
fn trail_consent_tie_means_no() {
    let m = mock(|_| (200, json(r#"{"stored":1,"deleted":0}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let yes = trail_sv(&[("Ann-Realm", 1, 1)]);
    let no = yes.replace(r#"["trail"] = true"#, r#"["trail"] = false"#);
    let (t, d, f) = trail_setup(&yes);
    let old = t.path().join("WTF/Account/OLD/SavedVariables");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("TorporSim.lua"), &no).unwrap();
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    for p in [f.clone(), old.join("TorporSim.lua")] { fs::File::options().write(true).open(p).unwrap().set_modified(when).unwrap(); }
    let mut st = torporsync::trail::TrailState::load(&d);
    torporsync::trail::post_trail(&api, &d, t.path(), &mut st);
    let log = m.log.lock().unwrap();
    assert_eq!(log.iter().filter(|r| r.1 == "/api/sync/trail").count(), 0);
    assert_eq!(log.iter().filter(|r| r.1 == "/api/sync/trail/forget").count(), 1);
}

// release review 4.19 f4-1: a withdrawal forgets the farms once, even when this install never tracked an upload (lost state.json,
// reinstall, moved WoW folder, another install); marked per src, cleared by a new Yes; 403 marks it done, other errors retry
#[test]
fn farms_withdrawal_forgets_once_even_without_local_state() {
    use std::sync::atomic::{AtomicU16, Ordering};
    static CODE: AtomicU16 = AtomicU16::new(500);
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("POST", "/api/sync/farms") => (200, json(r#"{"stored":1,"rejected":0}"#)),
        ("DELETE", u) if u.starts_with("/api/sync/farms?src=") => (CODE.load(Ordering::SeqCst), json(r#"{"forgotten":1}"#)),
        _ => (404, json("")),
    });
    let yes = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true } }, ["farmLoot"] = { ["Defias Thug"] = { ["k"] = 20, ["c"] = 400, ["i"] = { [2589] = 7 } } } }"#;
    let no = yes.replace("= true }", "= false }");
    let (t, d, f) = trail_setup(&no);
    let api = Api::new(&m.base, Some("tok".into()));
    let deletes = || m.log.lock().unwrap().iter().filter(|r| r.0 == "DELETE").count();
    torporsync::farms::post_farms(&api, &d, t.path()); // 500: not done
    assert_eq!(deletes(), 1, "forgotten although this install never uploaded");
    CODE.store(200, Ordering::SeqCst);
    torporsync::farms::post_farms(&api, &d, t.path());
    torporsync::farms::post_farms(&api, &d, t.path());
    assert_eq!(deletes(), 2, "retried after the error, then done");
    fs::write(&f, "TorporSimDB = { [\"farmLoot\"] = {").unwrap(); // mid-write
    torporsync::farms::post_farms(&api, &d, t.path());
    fs::write(&f, yes).unwrap();
    torporsync::farms::post_farms(&api, &d, t.path());
    fs::write(&f, &no).unwrap();
    torporsync::farms::post_farms(&api, &d, t.path());
    torporsync::farms::post_farms(&api, &d, t.path());
    assert_eq!(deletes(), 3, "a new Yes clears the mark: the next withdrawal forgets again, once");
    // a 403: one forget, marked, never again
    CODE.store(403, Ordering::SeqCst);
    let (t2, d2, f2) = trail_setup(&no);
    for _ in 0..3 { torporsync::farms::post_farms(&api, &d2, t2.path()); }
    assert_eq!(deletes(), 4);
    // never answered here is no withdrawal: this src may be another computer's, whose member said Yes
    fs::write(&f2, yes.replace(r#"["comms"] = { ["consent"] = { ["farms"] = true } }, "#, "")).unwrap();
    d2.update_state(|st| st.farm_sent.clear()).unwrap();
    torporsync::farms::post_farms(&api, &d2, t2.path());
    assert_eq!(deletes(), 4);
}

// release review 4.19 f4-2: the prices and ladder forgets go once per withdrawal, whether or not this install kept price marks
#[test]
fn prices_withdrawal_forgets_once_even_without_local_state() {
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("DELETE", "/api/sync/prices") | ("DELETE", "/api/sync/ah-ladder") => (200, json(r#"{"forgotten":0}"#)),
        _ => (200, json(r#"{"stored":{}}"#)),
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let b36 = |mut n: u64| { let mut o = String::new(); while n > 0 { o.insert(0, std::char::from_digit((n % 36) as u32, 36).unwrap()); n /= 36; } o };
    let yes = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["prices"] = true }}, ["ver"] = {{ ["prices"] = 2 }} }}, ["ph"] = {{ ["ah"] = {{ ["PvP-Horde"] = {{ [1] = {{ ["r"] = "{},2s,32,5,0;" }} }} }} }} }}"#, b36(now - 60));
    let no = yes.replace("[\"prices\"] = true }", "[\"prices\"] = false }");
    let (t, d, f) = trail_setup(&no);
    // extra round: a real install also has per-character files (TorporSimCharDB, no TorporSimDB); they never block a forget
    let pc = t.path().join("WTF/Account/A/Realm/Char/SavedVariables");
    fs::create_dir_all(&pc).unwrap();
    fs::write(pc.join("TorporSim.lua"), "TorporSimCharDB = { }\n").unwrap();
    let api = Api::new(&m.base, Some("tok".into()));
    let deletes = || m.log.lock().unwrap().iter().filter(|r| r.0 == "DELETE").map(|r| r.1.clone()).collect::<Vec<_>>();
    torporsync::prices::post_prices(&api, &d, t.path());
    torporsync::prices::post_prices(&api, &d, t.path());
    assert_eq!(deletes(), ["/api/sync/ah-ladder", "/api/sync/prices"], "forgotten once although this install kept no marks");
    fs::write(&f, &yes).unwrap();
    torporsync::prices::post_prices(&api, &d, t.path());
    fs::write(&f, &no).unwrap();
    torporsync::prices::post_prices(&api, &d, t.path());
    torporsync::prices::post_prices(&api, &d, t.path());
    assert_eq!(deletes().len(), 4, "a new Yes clears the mark: the next withdrawal forgets again, once");
    // an addon without the consent key (4.17/4.18, a trial account) never asked: no forget (the server's forget is user-wide)
    let (t2, d2, _) = trail_setup(&yes.replace(r#"["consent"] = { ["prices"] = true }, "#, ""));
    for _ in 0..3 { torporsync::prices::post_prices(&api, &d2, t2.path()); }
    assert_eq!(deletes().len(), 4, "never asked is not a withdrawal");
    // round 2: a second account that says no does not wipe the prices a consenting account shares (the forget is user-wide)
    let (t3, d3, _) = trail_setup(&yes);
    let b = t3.path().join("WTF/Account/B/SavedVariables");
    fs::create_dir_all(&b).unwrap();
    fs::write(b.join("TorporSim.lua"), &no).unwrap();
    for _ in 0..2 { torporsync::prices::post_prices(&api, &d3, t3.path()); }
    assert_eq!(deletes().len(), 4, "another account's Yes in this pass: no user-wide forget");
    // round 3: a file half-written by WoW might be that yes: no forget this pass either
    fs::write(t3.path().join("WTF/Account/A/SavedVariables/TorporSim.lua"), "TorporSimDB = { [\"comms\"] = {").unwrap();
    torporsync::prices::post_prices(&api, &d3, t3.path());
    assert_eq!(deletes().len(), 4, "an unparsed file in this pass: no user-wide forget");
    // ... but one that has stayed unparsed for long (cut short by a crash) does not block forgets for ever
    let a = t3.path().join("WTF/Account/A/SavedVariables/TorporSim.lua");
    fs::File::options().write(true).open(&a).unwrap().set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(600)).unwrap();
    torporsync::prices::post_prices(&api, &d3, t3.path());
    assert_eq!(deletes().len(), 6, "a stale unparsed file: the No is honoured");
    // a Yes under the old guildmates-only text keeps nothing on the server: it does not block another account's No
    let (t4, d4, _) = trail_setup(&yes.replace("[\"prices\"] = 2", "[\"prices\"] = 1"));
    let b4 = t4.path().join("WTF/Account/B/SavedVariables");
    fs::create_dir_all(&b4).unwrap();
    fs::write(b4.join("TorporSim.lua"), &no).unwrap();
    torporsync::prices::post_prices(&api, &d4, t4.path());
    assert_eq!(deletes().len(), 8, "an old-text Yes does not block a real No");
}

// release review 4.19 f4-3: a 404 on the trail forget (server without the route) is not asked again this session; a 429 is retried
// next pass but logged once a session
#[test]
fn trail_forget_404_waits_for_a_restart_and_429_is_logged_once() {
    use std::sync::atomic::{AtomicU16, Ordering};
    static CODE: AtomicU16 = AtomicU16::new(404);
    let m = mock(|r| if r.1 == "/api/sync/trail/forget" { (CODE.load(Ordering::SeqCst), json("{}")) } else { (200, json(r#"{"stored":1}"#)) });
    let api = Api::new(&m.base, Some("tok".into()));
    let no = trail_sv(&[("Ann-Realm", 1, 1)]).replace(r#"["trail"] = true"#, r#"["trail"] = false"#);
    let (t, d, _f) = trail_setup(&no);
    let forgets = || m.log.lock().unwrap().iter().filter(|r| r.1 == "/api/sync/trail/forget").count();
    let mut st = torporsync::trail::TrailState::load(&d);
    for _ in 0..3 { torporsync::trail::post_trail(&api, &d, t.path(), &mut st); }
    assert_eq!(forgets(), 1, "404: not asked again this session");
    CODE.store(429, Ordering::SeqCst);
    let mut st = torporsync::trail::TrailState::load(&d); // restart: asked again
    for _ in 0..3 { torporsync::trail::post_trail(&api, &d, t.path(), &mut st); }
    assert_eq!(forgets(), 4, "429: retried every pass");
    let log = fs::read_to_string(d.data.join("torporsync.log")).unwrap();
    assert_eq!(log.lines().filter(|l| l.contains("HTTP 429")).count(), 1, "429 logged once a session: {log}");
}

#[test]
fn item_scan_parts_ride_out_the_per_ip_write_limit() {
    // the server takes 30 writes a minute per IP: a 429 partway must wait and go on, or a scan over 30 parts never finishes (review 4.20.1 r2)
    let n = Arc::new(Mutex::new(0));
    let m = mock(move |r| {
        if r.1 != "/api/sync/items" { return (404, json("")) }
        let mut n = n.lock().unwrap();
        *n += 1;
        if *n == 3 { (429, json(r#"{"error":"rate_limited"}"#)) } else { (200, json(r#"{"done":false}"#)) }
    });
    let rec = "x".repeat(5000);
    let items: Vec<String> = (1..=400).map(|i| format!("[{i}] = \"{rec}\"")).collect();
    let (t, d, _f) = trail_setup(&format!(r#"TorporSimDB = {{ ["itemScan"] = {{ ["at"] = 1765000000, ["items"] = {{ {} }} }} }}"#, items.join(", ")));
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::itemscan::post_items_paced(&api, &d, t.path(), Duration::ZERO, &FAST);
    let log = m.log.lock().unwrap();
    let parts: Vec<u64> = log.iter().map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()["part"].as_u64().unwrap()).collect();
    let total = serde_json::from_str::<serde_json::Value>(&log[0].3).unwrap()["parts"].as_u64().unwrap();
    assert!(total >= 3, "{total} parts");
    assert_eq!(parts, [vec![0, 1, 2], (2..total).collect::<Vec<_>>()].concat(), "part 2 again after the 429, then the rest");
    assert_eq!(d.load_state().items_sent.len(), 1, "the scan is done");
}

fn sr_setup(sv_text: &str) -> (tempfile::TempDir, Dirs) {
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    fs::write(sv.join("TorporSim.lua"), sv_text).unwrap();
    (t, d)
}

fn sr_raid_json() -> Vec<u8> {
    json(r#"{"raid":"Molten Core","reserves":[{"name":"Bo Fox","items":[19019,19020],"note":"main"}]}"#)
}

#[test]
fn softres_queue_goes_up_once_savedvariables_are_never_written_and_the_ack_lands_in_sync_lua() {
    let ups = Arc::new(Mutex::new(0));
    let u2 = ups.clone();
    let m = mock(move |r| match r.1.as_str() {
        p if p.starts_with("/api/raid/") => (200, sr_raid_json()),
        "/api/sync/softres" => { *u2.lock().unwrap() += 1; (200, json(r#"{"stored":1,"rejected":0}"#)) }
        _ => (404, json("")),
    });
    let sv = r#"TorporSimDB = { ["srQueue"] = { { ["code"] = "QbY6DPKd", ["at"] = 100 } } }"#;
    let (t, d) = sr_setup(sv);
    let f = t.path().join("WTF/Account/A/SavedVariables/TorporSim.lua");
    let before = fs::read(&f).unwrap();
    let api = Api::new(&m.base, Some("tok".into()));
    let ids = torporsync::softres::post_with(&api, &d, t.path(), &m.base);
    assert_eq!(ids, vec!["sr.QbY6DPKd".to_string()]);
    assert_eq!(fs::read(&f).unwrap(), before, "the SavedVariables file is never written: WoW owns it and overwrites on /reload");
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 2, "one fetch + one upload");
        let v: serde_json::Value = serde_json::from_str(&log[1].3).unwrap();
        assert_eq!(v["code"], "QbY6DPKd");
        assert_eq!(v["raid"], "Molten Core", "the raid name rides the upload");
        assert_eq!(v["reserves"][0]["n"], "Bo Fox");
        assert_eq!(v["reserves"][0]["note"], "main");
    }
    // a second run (WoW /reload'ed and the file still holds the entry) uploads nothing again: state.json remembers
    let ids2 = torporsync::softres::post_with(&api, &d, t.path(), &m.base);
    assert!(ids2.is_empty());
    assert_eq!(*ups.lock().unwrap(), 1, "the queued entry is not re-uploaded after /reload");
    // the ack goes into Sync.lua's acked list next to the order ids; the addon prunes the queue from it
    let ad = t.path().join("Interface/AddOns");
    fs::create_dir_all(ad.join("TorporSim_Guild")).unwrap();
    inbox::write_sync(&ad, &ids).unwrap();
    let s = fs::read_to_string(ad.join("TorporSim_Guild/Sync.lua")).unwrap();
    assert!(s.contains(r#"acked = { "sr.QbY6DPKd" }"#), "{s}");
}

#[test]
fn link_start_refuses_a_code_that_is_not_plain() {
    let m = mock(|r| match r.1.as_str() {
        "/api/sync/link/start" => (200, json(r#"{"code":"A&calc.exe","poll":"p","expiresIn":30}"#)),
        _ => (404, json("")),
    });
    let api = Api::new(&m.base, None);
    assert!(api.link_start("pc").is_err(), "a code with & would run as a second cmd command on Windows");
}

#[test]
fn softres_round_keeps_what_another_thread_wrote_to_state_json_meanwhile() {
    let sv = r#"TorporSimDB = { ["srQueue"] = { { ["code"] = "QbY6DPKd", ["at"] = 100 } } }"#;
    let (t, d) = sr_setup(sv);
    let d2 = d.clone();
    let m = mock(move |r| match r.1.as_str() {
        p if p.starts_with("/api/raid/") => (200, sr_raid_json()),
        "/api/sync/softres" => {
            // the shot/answer threads write state.json while a softres round is on the wire
            d2.update_state(|st| st.used_slots.push(7)).unwrap();
            (200, json(r#"{"stored":1,"rejected":0}"#))
        }
        _ => (404, json("")),
    });
    let api = Api::new(&m.base, Some("tok".into()));
    let ids = torporsync::softres::post_with(&api, &d, t.path(), &m.base);
    assert_eq!(ids, vec!["sr.QbY6DPKd".to_string()]);
    let st = d.load_state();
    assert!(st.sr_done.contains_key("QbY6DPKd"), "the round's own result is saved");
    assert_eq!(st.used_slots, vec![7], "a write by another thread during the round is not lost");
}

#[test]
fn softres_forget_deletes_own_uploads_once_per_entry() {
    let dels = Arc::new(Mutex::new(0));
    let d2 = dels.clone();
    let m = mock(move |r| match r.1.as_str() {
        u if u.starts_with("/api/sync/softres") => { *d2.lock().unwrap() += 1; (200, json(r#"{"forgotten":1}"#)) }
        _ => (404, json("")),
    });
    let sv = r#"TorporSimDB = { ["srForget"] = { { ["code"] = "QbY6DPKd", ["at"] = 5 }, { ["at"] = 6 } } }"#;
    let (t, d) = sr_setup(sv);
    let api = Api::new(&m.base, Some("tok".into()));
    let ids = torporsync::softres::post_with(&api, &d, t.path(), &m.base);
    assert!(ids.is_empty(), "a forget is not an upload: no ack id");
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!((log[0].0.as_str(), log[0].1.as_str()), ("DELETE", "/api/sync/softres?code=QbY6DPKd"), "/tsroll clear forgets the code's uploads");
        assert_eq!((log[1].0.as_str(), log[1].1.as_str()), ("DELETE", "/api/sync/softres"), "an entry without a code forgets all own uploads");
    }
    torporsync::softres::post_with(&api, &d, t.path(), &m.base);
    assert_eq!(*dels.lock().unwrap(), 2, "the same srForget entries are not forgotten again after a restart");
}

#[test]
fn sync_once_uploads_softres_and_orders_and_acks_them_in_sync_lua() {
    let m = mock(|r| match r.1.as_str() {
        p if p.starts_with("/api/raid/") => (200, sr_raid_json()),
        "/api/sync/softres" => (200, json(r#"{"stored":1,"rejected":0}"#)),
        "/api/sync/orders" => (200, json(r#"{"acked":["ord00001"],"rejected":[]}"#)),
        _ => (404, json("")),
    });
    let sv = r#"TorporSimDB = { ["srQueue"] = { { ["code"] = "QbY6DPKd", ["at"] = 100 } },
        ["ordersOut"] = { ["ord00001"] = { ["kind"] = "order", ["char"] = "Mem Ber", ["t"] = 1, ["lines"] = { { ["itemId"] = 13446, ["qty"] = 5, ["price"] = 12000 } } } } }"#;
    let (t, d) = sr_setup(sv);
    d.token_set("tok").unwrap();
    d.save(&torporsync::config::Config { api: Some(m.base.clone()), ..Default::default() }).unwrap(); // sync_once takes the API from the config
    let ad = t.path().join("Interface/AddOns/TorporSim_Guild");
    fs::create_dir_all(&ad).unwrap();
    run::sync_once(&d, t.path()).unwrap();
    let s = fs::read_to_string(ad.join("Sync.lua")).unwrap();
    assert!(s.contains("sr.QbY6DPKd"), "the softres ack rides `torporsync sync --now` too: {s}");
    assert!(s.contains("o.ord00001"), "{s}");
    {
        // the raid download itself goes to softres.it (post_with covers the mock there); here the queue must go up to the guild
        let log = m.log.lock().unwrap();
        assert!(log.iter().any(|r| r.1 == "/api/sync/softres"), "the softres queue went up");
        assert!(log.iter().any(|r| r.1 == "/api/sync/orders"), "the order outbox went up");
    }
}

// SYNC-01: the route recorder's staged runs go up with consent "routes" once per change, carry the consent flag, and are forgotten
// once when the consent goes; nothing goes up while it is off, whatever the file holds
#[test]
fn routes_go_up_with_consent_once_per_change_and_are_forgotten_when_withdrawn() {
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("POST", "/api/sync/routes") => (200, json(r#"{"stored":1}"#)),
        ("DELETE", u) if u.starts_with("/api/sync/routes?src=") => (200, json(r#"{"forgotten":1}"#)),
        _ => (404, json("")),
    });
    let sv = r#"TorporSimDB = { ["comms"] = { ["consent"] = { ["routes"] = true } }, ["routerec"] = { ["upload"] = { ["v"] = 1, ["runs"] = {
        { ["n"] = "The Deadmines", ["i"] = 36, ["s"] = 1000, ["e"] = 2800, ["b"] = { { ["n"] = "Sneed", ["k"] = 1, ["t"] = 700 } }, ["c"] = { { ["n"] = "Bob Stone-PvP" } } } } } } }"#;
    let (t, d, f) = trail_setup(sv);
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::routerec::post_routes(&api, &d, t.path());
    torporsync::routerec::post_routes(&api, &d, t.path()); // unchanged: no second call
    fs::write(&f, sv.replace("= 2800,", "= 2900,")).unwrap();
    torporsync::routerec::post_routes(&api, &d, t.path());
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["consent"], true);
        assert_eq!(v["v"], 1);
        assert_eq!(v["src"].as_str().map(|s| s.len()), Some(16));
        assert_eq!(v["runs"][0]["b"], serde_json::json!([{ "n": "Sneed", "k": 1, "t": 700 }]));
        assert_eq!(v["runs"][0]["c"], serde_json::json!([]), "a player-like click never goes up");
        assert!(!log[0].3.contains("Bob"), "no player name in the body");
    }
    fs::write(&f, sv.replace("[\"routes\"] = true", "[\"routes\"] = false")).unwrap();
    torporsync::routerec::post_routes(&api, &d, t.path());
    torporsync::routerec::post_routes(&api, &d, t.path());
    let log = m.log.lock().unwrap();
    assert_eq!(log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["POST", "POST", "DELETE"], "forgotten once, staged runs without consent never sent");
    assert_eq!(d.load_state().route_sent.keys().filter(|k| !k.starts_with("forgot|")).count(), 0);
}

// SOC-09: shared player ratings go up with consent "ratings" once per change (unshared ones and private notes never), are forgotten once when the
// consent goes; the guild totals come down into TorporSim_Guild/Ratings.lua only while some file has the consent
#[test]
fn ratings_go_up_with_consent_filtered_once_per_change_and_totals_come_down_only_with_consent() {
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("POST", "/api/sync/ratings") => (200, json(r#"{"stored":1,"rejected":0}"#)),
        ("DELETE", "/api/sync/ratings") => (200, json(r#"{"forgotten":1}"#)),
        ("GET", "/api/ratings/aggregate") => (200, json(r#"{"at":5,"ratings":{"pvp/dax holt":{"up":3,"down":1,"raters":4,"score":0.5,"tags":{"1":2}}}}"#)),
        _ => (404, json("")),
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = true }} }}, ["ratings"] = {{ ["me"] = "Ann Stone", ["main"] = "Ann Stone", ["r"] = {{
        ["pvp/dax holt"] = {{ ["nm"] = "Dax Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["note"] = "SECRETNOTE", ["s"] = true, ["sn"] = false, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }},
        ["pvp/gus holt"] = {{ ["nm"] = "Gus Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = -1, ["tg"] = 64, ["note"] = "PRIVATENAME", ["s"] = false, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }} }} }} }}"#,
        e = now - 3600, a = now - 60);
    let (t, d, f) = trail_setup(&sv);
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::ratings::post_ratings(&api, &d, t.path());
    torporsync::ratings::post_ratings(&api, &d, t.path()); // unchanged: no second call
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].2.as_deref(), Some("Bearer tok"));
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!((v["consent"].clone(), v["v"].clone(), v["char"].clone()), (true.into(), 1.into(), "Ann Stone".into()));
        assert_eq!(v["ratings"].as_array().unwrap().len(), 1, "only the shared rating goes");
        assert!(!log[0].3.contains("SECRETNOTE") && !log[0].3.contains("PRIVATENAME") && !log[0].3.contains("Gus"), "no private note, no unshared player: {}", log[0].3);
    }
    // the totals come down into the guild addon folder
    let addons = t.path().join("AddOns");
    fs::create_dir_all(addons.join("TorporSim_Guild")).unwrap();
    assert!(torporsync::ratings::sync(&api, &d, &addons, t.path()).unwrap() > 0);
    let lua = fs::read_to_string(addons.join("TorporSim_Guild/Ratings.lua")).unwrap();
    assert!(lua.contains("TorporSimRatings") && lua.contains("pvp/dax holt"), "{lua}");
    // consent off: forgotten once, nothing staged goes up, the totals file goes
    fs::write(&f, sv.replace("[\"ratings\"] = true", "[\"ratings\"] = false")).unwrap();
    torporsync::ratings::post_ratings(&api, &d, t.path());
    torporsync::ratings::post_ratings(&api, &d, t.path());
    assert_eq!(torporsync::ratings::sync(&api, &d, &addons, t.path()).unwrap(), 0);
    assert!(!addons.join("TorporSim_Guild/Ratings.lua").exists(), "no consent: no guild ratings on this machine");
    let log = m.log.lock().unwrap();
    assert_eq!(log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["POST", "GET", "DELETE"], "forgotten once; the download needs consent");
}

// SOC-09: two WoW accounts, one says yes and one no: the "no" file must not make the server forget the "yes" file's ratings, and the union goes up as one set
#[test]
fn ratings_of_two_files_go_up_as_one_set_and_a_no_file_forgets_nothing() {
    let m = mock(|r| match (r.0.as_str(), r.1.as_str()) {
        ("POST", "/api/sync/ratings") => (200, json(r#"{"stored":2,"rejected":0}"#)),
        ("DELETE", "/api/sync/ratings") => (200, json(r#"{"forgotten":1}"#)),
        _ => (404, json("")),
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let sv = |yes: bool, who: &str, me: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = {yes} }} }}, ["ratings"] = {{ ["me"] = "{me}", ["main"] = "{me}", ["r"] = {{
        ["x"] = {{ ["nm"] = "{who}", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["s"] = true, ["w"] = 0.8, ["e"] = {e}, ["at"] = {a} }} }} }} }}"#, e = now - 3600, a = now - 60);
    let (t, d, _f) = trail_setup(&sv(true, "Dax Holt", "Ann Stone"));
    let b = t.path().join("WTF/Account/B/SavedVariables");
    fs::create_dir_all(&b).unwrap();
    fs::write(b.join("TorporSim.lua"), sv(false, "Fay Holt", "Bo Vale")).unwrap();
    let api = Api::new(&m.base, Some("tok".into()));
    torporsync::ratings::post_ratings(&api, &d, t.path());
    {
        let log = m.log.lock().unwrap();
        assert_eq!(log.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["POST"], "a file without consent forgets nothing while another consents");
        let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
        assert_eq!(v["ratings"].as_array().unwrap().len(), 1, "only the consenting file's ratings: {}", log[0].3);
    }
    fs::write(b.join("TorporSim.lua"), sv(true, "Fay Holt", "Bo Vale")).unwrap();
    torporsync::ratings::post_ratings(&api, &d, t.path());
    let log = m.log.lock().unwrap();
    let v: serde_json::Value = serde_json::from_str(&log[1].3).unwrap();
    assert_eq!(v["ratings"].as_array().unwrap().len(), 2, "both files' shared ratings as one set");
}

// ---------------------------------------------------------------- 0.6.5

/// One install with several WoW accounts: (folder name, its TorporSim.lua)
fn accounts(files: &[(&str, &[u8])]) -> (tempfile::TempDir, Dirs) {
    let t = tempfile::tempdir().unwrap();
    for (a, sv) in files { put(t.path(), a, sv) }
    let d = Dirs::under(t.path());
    (t, d)
}
fn put(wow: &std::path::Path, account: &str, sv: &[u8]) {
    let p = wow.join("WTF/Account").join(account).join("SavedVariables");
    fs::create_dir_all(&p).unwrap();
    fs::write(p.join("TorporSim.lua"), sv).unwrap();
}
const HALF: &[u8] = b"TorporSimDB = { [\"comms\"] = {"; // WoW is half-way through writing the file

// review 6: the addon cuts texts by bytes, so a file can end a note with half a letter; that costs the letter, not every upload
#[test]
fn half_a_letter_stops_no_upload() {
    let m = mock(|_| (200, json("{}")));
    let sv = |note: &[u8]| [br#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = true } }, ["chars"] = { ["A-R"] = { ["charJson"] = "{\"name\":\"A\"}" } },
        ["farmLoot"] = { ["Defias Thug"] = { ["k"] = 20, ["c"] = 400, ["i"] = { [2589] = 7 } } }, ["note"] = ""#.as_slice(), note, b"\" }"].concat();
    let (t, d) = accounts(&[("A", &sv(b"calm tank, ventede p\xC3"))]);
    let api = Api::new(&m.base, Some("tok".into()));
    let f = t.path().join("WTF/Account/A/SavedVariables/TorporSim.lua");
    assert_eq!(up::upload_file(&api, &d, &f, &[]).unwrap().0, 1);
    torporsync::farms::post_farms(&api, &d, t.path());
    assert_eq!(m.log.lock().unwrap().iter().map(|r| r.1.clone()).collect::<Vec<_>>(), ["/api/import", "/api/sync/farms"]);
}

// ... and no module reads a SavedVariables file any other way (this names our own files, the only ones read as strict UTF-8)
#[test]
fn savedvariables_are_read_in_one_place() {
    let own = ["join(\"config.json\")", "join(\"state.json\")", "join(\"token\")", "join(\"journey.json\")", "join(\"runs.json\")", "join(\"trail.json\")", "join(\"torporsync.log\")", "launch_file(", "TorporSim.toc", "join(\"Sync.lua\")", "(&tp)", "join(NOW)", "join(down::ADDON).join(file)", "inbox::slot_file("];
    for f in fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap().map(|f| f.unwrap().path()) {
        let text = fs::read_to_string(&f).unwrap();
        for l in text.split("#[cfg(test)]").next().unwrap().lines().filter(|l| l.contains("read_to_string(") && !l.contains("Read::read_to_string") && !l.contains(".read_to_string(")) {
            assert!(own.iter().any(|o| l.contains(o)), "{}: use up::read_sv for a file of the game: {l}", f.display());
        }
    }
}

type Post = fn(&Api, &Dirs, &std::path::Path);
/// every consent whose No makes the guild server delete something: (kind, its uploader, the delete covers the member's whole account)
const FORGETS: [(&str, Post, bool); 11] = [
    ("prices", |a, d, w| torporsync::prices::post_prices(a, d, w), true),
    ("lfg", |a, d, w| { torporsync::lfg::post_lfg(a, d, w); }, true),
    ("ratings", |a, d, w| torporsync::ratings::post_ratings(a, d, w), true),
    ("errors", |a, d, w| torporsync::errors::post_errors(a, d, w), true),
    ("goldboard", |a, d, w| torporsync::boards::post_boards(a, d, w), true),
    ("emotestats", |a, d, w| torporsync::boards::post_boards(a, d, w), true),
    ("pvplists", |a, d, w| torporsync::pvplists::post_pvplists(a, d, w), true),
    ("pvpladder", |a, d, w| torporsync::duels::post_duels(a, d, w), true),
    ("bankchar", |a, d, w| torporsync::guildbank::post_guildbank(a, d, w, &mut Default::default()), true),
    ("farms", |a, d, w| torporsync::farms::post_farms(a, d, w), false),
    ("routes", |a, d, w| torporsync::routerec::post_routes(a, d, w), false),
];

// review 6: shared data is deleted on the server only after an explicit No: never because nobody was asked on this computer (another one may share),
// never because a file could not be read, never while another WoW account here still says Yes
#[test]
fn only_an_explicit_no_makes_the_server_forget() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let sv = |kind: &str, v: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["x"] = true, ["{kind}"] = {v} }}, ["ver"] = {{ ["{kind}"] = 9 }} }} }}"#).into_bytes();
    let mut wrong = vec![];
    for (kind, post, whole) in FORGETS {
        let deletes = |t: &std::path::Path, d: &Dirs| {
            m.log.lock().unwrap().clear();
            for _ in 0..2 { post(&api, d, t) }
            let l = m.log.lock().unwrap();
            let mut u: Vec<_> = l.iter().filter(|r| r.0 == "DELETE").map(|r| r.1.clone()).collect();
            let n = u.len();
            u.sort();
            u.dedup();
            if n != u.len() { u.push("twice".into()) }
            u
        };
        let mut want = |what: &str, got: Vec<String>, ok: bool| if !ok { wrong.push(format!("{kind}, {what}: {got:?}")) };
        let (t, d) = accounts(&[("A", b"TorporSimDB = { [\"chars\"] = {} }")]);
        let got = deletes(t.path(), &d);
        want("never asked", got.clone(), got.is_empty());
        let (t, d) = accounts(&[("A", HALF)]);
        let got = deletes(t.path(), &d);
        want("half-written", got.clone(), got.is_empty());
        let (t, d) = accounts(&[("A", HALF), ("B", &sv(kind, "false"))]);
        let got = deletes(t.path(), &d);
        want("A half-written, B says No", got.clone(), got.len() == usize::from(!whole));
        // two minutes later nobody is writing that file any more: the No counts
        let f = fs::File::options().write(true).open(t.path().join("WTF/Account/A/SavedVariables/TorporSim.lua")).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(300)).unwrap();
        let got = deletes(t.path(), &d);
        want("A broken for minutes, B says No", got.clone(), got.len() == match kind { "prices" => 2, _ => usize::from(whole) });
        let (t, d) = accounts(&[("A", &sv(kind, "true")), ("B", &sv(kind, "false"))]);
        let got = deletes(t.path(), &d);
        want("A says Yes, B says No", got.clone(), got.len() == usize::from(!whole));
        let (t, d) = accounts(&[("A", b"TorporSimDB = { }"), ("B", &sv(kind, "false"))]);
        let got = deletes(t.path(), &d);
        want("A never asked, B says No", got.clone(), got.len() == if kind == "prices" { 2 } else { 1 });
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// review 6: the shared ratings go up as one set that replaces the last one, so a file that cannot be read now may not cost its ratings either
#[test]
fn ratings_wait_while_a_file_cannot_be_read() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let sv = |who: &str, me: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = true }} }}, ["ratings"] = {{ ["me"] = "{me}", ["main"] = "{me}", ["r"] = {{
        ["x"] = {{ ["nm"] = "{who}", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["s"] = true, ["w"] = 0.8, ["e"] = {now}, ["at"] = {now} }} }} }} }}"#).into_bytes();
    let (t, d) = accounts(&[("A", &sv("Dax Holt", "Ann Stone")), ("B", &sv("Fay Holt", "Bo Vale"))]);
    let post = || { torporsync::ratings::post_ratings(&api, &d, t.path()); let l = m.log.lock().unwrap(); l.iter().map(|r| format!("{} {}", r.0, r.3.matches("\"n\":").count())).collect::<Vec<_>>() };
    assert_eq!(post(), ["POST 2"]);
    put(t.path(), "A", HALF);
    assert_eq!(post(), ["POST 2"], "neither deleted nor replaced by B's half");
    put(t.path(), "A", b"TorporSimDB = { }");
    put(t.path(), "B", HALF);
    assert_eq!(post(), ["POST 2"], "nobody said No");
    put(t.path(), "A", &sv("Gus Holt", "Ann Stone"));
    put(t.path(), "B", &sv("Fay Holt", "Bo Vale"));
    assert_eq!(post(), ["POST 2", "POST 2"], "both files are whole again");
}

// review 5, the client's half: the server keeps one set per computer, so two WoW accounts on it must go up together, not one over the other
#[test]
fn pvp_lists_of_two_accounts_go_up_as_one_set() {
    let m = mock(|_| (200, json(r#"{"stored":2}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let sv = |target: &str, by: &str, kills: u32| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["pvplists"] = true }} }}, ["pvplists"] = {{
        ["kos"] = {{ ["x"] = {{ ["n"] = "{target}", ["t"] = 1796990000, ["by"] = "{by}", ["own"] = true }} }}, ["hunt"] = {{ ["by"] = "{by}", ["kills"] = {kills}, ["seen"] = 9 }} }} }}"#).into_bytes();
    let (t, d) = accounts(&[("A", &sv("Evil Orc", "Ann Stone", 4)), ("B", &sv("Bad Troll", "Bo Vale", 7))]);
    for _ in 0..2 { torporsync::pvplists::post_pvplists(&api, &d, t.path()) } // unchanged: no second call
    let bodies = || m.log.lock().unwrap().iter().map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()).collect::<Vec<_>>();
    let l = bodies();
    assert_eq!(l.len(), 1, "{l:?}");
    let mut names: Vec<_> = l[0]["kos"].as_array().unwrap().iter().map(|k| k["n"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!((names, &l[0]["hunt"]["kills"]), (vec!["Bad Troll", "Evil Orc"], &serde_json::json!(7)));
    put(t.path(), "A", HALF);
    torporsync::pvplists::post_pvplists(&api, &d, t.path());
    assert_eq!(bodies().len(), 1, "a file that cannot be read now does not cost its entries");
}

// review 7: Windows names the game version installed last, so "World of Warcraft/_retail_" was taken for Forever (and saved)
#[test]
fn another_versions_folder_is_never_taken_for_forever() {
    use torporsync::{config::Config, discover::{self, Env, Os}};
    let t = tempfile::tempdir().unwrap();
    let wow = t.path().join("World of Warcraft");
    for f in ["_retail_", "_classic_era_", "_ptr_", "_forever_"] { fs::create_dir_all(wow.join(f).join("Interface/AddOns")).unwrap() }
    for f in ["_retail_", "_classic_era_", "_ptr_"] { assert_eq!(discover::resolve(&wow.join(f)), None, "{f}") }
    assert_eq!(discover::resolve(&wow), Some(wow.join("_forever_")));
    let env = Env { registry: vec![wow.join("_retail_")], ..Default::default() };
    assert_eq!(discover::find_all(Os::Windows, &env).into_iter().map(|c| c.0).collect::<Vec<_>>(), [wow.join("_forever_")]);
    // what 0.6.4 saved: as if no folder was chosen yet; every other setting stays
    let d = Dirs::under(t.path());
    d.save(&Config { wow: Some(wow.join("_retail_")), upload_veto: vec!["prices".into()], ..Default::default() }).unwrap();
    assert_eq!((d.load().wow, d.load().upload_veto), (None, vec!["prices".to_string()]));
    // a Forever folder that is only missing right now (a drive not mounted yet) is kept
    d.save(&Config { wow: Some(t.path().join("usb/_forever_")), ..Default::default() }).unwrap();
    assert!(d.load().wow.is_some());
}

/// the guild site as members reach it: its proxy (Caddy, deploy/compose.yaml) answers 413 to a body over 1,000,000 bytes
fn behind_caddy() -> Mock { mock(|r| if r.3.len() > 1_000_000 { (413, vec![]) } else { (200, json("{}")) }) }
fn b36(mut n: u64) -> String { let mut o = String::new(); while n > 0 { o.insert(0, std::char::from_digit((n % 36) as u32, 36).unwrap()); n /= 36; } o }
fn unix_now() -> u64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() }

// review 8: a first price upload is up to 15000 raw and 15000 daily rows; the site refused such a body and it was sent again forever
#[test]
fn price_uploads_stay_under_the_sites_body_cap() {
    let m = behind_caddy();
    let (at, day, max) = (b36(unix_now() - 60), b36(unix_now() / 86400 - 20), b36(9_999_999_999)); // the longest numbers the server takes
    let items: String = (985_001..=1_000_000).map(|i| format!("[{i}] = {{ [\"r\"] = \"{at},{max},{max},lfls,0;\", [\"d\"] = \"{day},{max},{max},{max},{max},lfls,rs;\" }},")).collect();
    let dist: String = (985_001..=997_000).map(|i| format!("[{i}] = {{ {} }},", (0..8).map(|k| format!("{}, 1000000", 9_999_999_000u64 + k)).collect::<Vec<_>>().join(", "))).collect();
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["prices"] = true }}, ["ver"] = {{ ["prices"] = 2 }} }}, ["ph"] = {{ ["ah"] = {{ ["PvP-Alliance"] = {{ {items} }} }} }},
        ["ah"] = {{ ["PvP-Alliance"] = {{ ["at"] = {}, ["full"] = true, ["dist"] = {{ {dist} }} }} }} }}"#, unix_now() - 60);
    let (t, d, _) = trail_setup(&sv);
    let api = Api::new(&m.base, Some("tok".into()));
    for _ in 0..2 { torporsync::prices::post_prices(&api, &d, t.path()) }
    let log = m.log.lock().unwrap();
    let rows = |url: &str, key: &str| log.iter().filter(|r| r.1 == url).map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()[key].as_array().unwrap().len()).collect::<Vec<_>>();
    assert!(log.iter().all(|r| r.3.len() < 900_000), "well under the cap: {:?}", log.iter().map(|r| r.3.len()).collect::<Vec<_>>());
    assert_eq!((rows("/api/sync/prices", "raw").iter().sum(), rows("/api/sync/prices", "daily").iter().sum()), (15000, 15000), "everything once");
    assert_eq!(rows("/api/sync/ah-ladder", "items").iter().sum::<usize>(), 12000);
    let ats: std::collections::HashSet<_> = log.iter().filter(|r| r.1 == "/api/sync/ah-ladder").map(|r| serde_json::from_str::<serde_json::Value>(&r.3).unwrap()["at"].as_u64()).collect();
    assert_eq!(ats.len(), 1, "one scan: the server adds up the parts of one time");
}

// review 8: the farm loot is one snapshot, so it cannot go in parts: the mobs killed most, as far as they fit
#[test]
fn farm_loot_stays_under_the_sites_body_cap() {
    let m = behind_caddy();
    let items: String = (1..=100).map(|i| format!("[{}] = 100000,", 9_000_000 + i)).collect();
    let mobs: String = (1..=3000).map(|i| format!("[\"Some Creature {i}\"] = {{ [\"k\"] = {}, [\"c\"] = 5, [\"i\"] = {{ {items} }} }},", 1000 + i)).collect();
    let (t, d, _) = trail_setup(&format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["farms"] = true }} }}, ["farmLoot"] = {{ {mobs} }} }}"#));
    torporsync::farms::post_farms(&Api::new(&m.base, Some("tok".into())), &d, t.path());
    let log = m.log.lock().unwrap();
    let v: serde_json::Value = serde_json::from_str(&log[0].3).unwrap();
    assert!(log[0].3.len() < 900_000, "{} bytes", log[0].3.len());
    assert_eq!(v["mobs"][0]["k"], 4000, "the most killed first");
    assert!(v["mobs"].as_array().unwrap().len() > 400, "{} mobs", v["mobs"].as_array().unwrap().len());
}

// review 8: a body the site refuses as too big is refused every time: it goes out once, the Status screen says so, and a changed one is tried again
#[test]
fn a_413_is_given_up_and_said() {
    // in a process of its own: "Latest errors" is one list of ten for every test in here, and another test's errors push this one's line out
    if std::env::var_os("TS_ALONE").is_none() {
        let o = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", "a_413_is_given_up_and_said"]).env("TS_ALONE", "1").output().unwrap();
        return assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stdout));
    }
    let m = mock(|r| if r.0 == "POST" { (413, vec![]) } else { (200, json("{}")) });
    let api = Api::new(&m.base, Some("tok".into()));
    let now = unix_now();
    let sv = |kills: u32| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["farms"] = true, ["bankchar"] = true, ["prices"] = true }}, ["ver"] = {{ ["prices"] = 2 }} }},
        ["farmLoot"] = {{ ["Defias Thug"] = {{ ["k"] = {kills}, ["c"] = 400, ["i"] = {{ [2589] = 7 }} }} }},
        ["bankshare"] = {{ ["G-PvP"] = {{ ["guild"] = "G", ["me"] = "Ann Stone", ["money"] = 5, ["moneyT"] = 20, ["moneyMine"] = true }} }},
        ["ph"] = {{ ["ah"] = {{ ["PvP-Alliance"] = {{ {} }} }} }} }}"#, (1..=9000).map(|i| format!("[{i}] = {{ [\"r\"] = \"{},2s,32,5,0;\" }},", b36(now - 60 - i % 2 * 3600))).collect::<String>());
    let (t, d, f) = trail_setup(&sv(20));
    let mut bank = Default::default();
    let mut pass = || {
        m.log.lock().unwrap().clear();
        torporsync::farms::post_farms(&api, &d, t.path());
        torporsync::guildbank::post_guildbank(&api, &d, t.path(), &mut bank);
        torporsync::prices::post_prices(&api, &d, t.path());
        m.log.lock().unwrap().iter().map(|r| r.1.clone()).collect::<Vec<_>>()
    };
    assert_eq!(pass(), ["/api/sync/farms", "/api/sync/guildbank", "/api/sync/prices", "/api/sync/prices"], "a refused part of the prices does not stop the next one");
    assert_eq!(pass(), Vec::<String>::new(), "the same bodies are not sent again");
    let said: Vec<String> = torporsync::status::snapshot().3.into_iter().map(|e| e.1).filter(|e| e.contains("HTTP 413") && e.contains("/api/sync/farms")).collect();
    assert_eq!(said.len(), 1, "one line on the Status screen: {said:?}");
    fs::write(&f, sv(21)).unwrap();
    assert_eq!(pass(), ["/api/sync/farms"], "changed: tried again");
}

// review 12: the answer as the server sends it (bnet-ah.js addonFeed: the houses sit under hist.ah; a year of days is far over 96 characters)
#[test]
fn the_blizzard_history_reaches_the_addon() {
    let year = "fg,2o,2p,4;".repeat(300);
    let v = serde_json::json!({ "v": 1, "at": 9, "realm": "pvp", "ah": {}, "bnet": { "v": 1, "at": 8, "realm": "pvp", "ah": { "Alliance": { "13446": "2s,3c,c,3k,4g" } },
        "hist": { "ah": { "Alliance": { "days": { "13446": year, "7": "1,1,1,1;".repeat(600) }, "points": { "13446": "3k,2s,3c,2;" } }, "Neutral": { "days": { "13446": "3c,3k,2,3;" }, "points": {} } }, "bytes": 1, "items": 2, "cut": 0 } } });
    let lua = torporsync::prices::master_lua(&v).unwrap();
    let p = torporsync::lua::parse_file(&lua).unwrap();
    let hist = p[0].1.get("bnet").unwrap().get("hist").expect("hist");
    let part = |ah: &str, k: &str| match hist.get(ah).and_then(|h| h.get(k)) { Some(torporsync::lua::Lv::Table(t)) => t.iter().filter_map(|(_, x)| x.str().map(str::len)).collect::<Vec<_>>(), _ => vec![] };
    assert_eq!((part("Alliance", "days"), part("Alliance", "points"), part("Neutral", "days")), (vec![year.len()], vec![11], vec![10]), "a string over 4096 characters is dropped");
}

// review 12: the mount goal ticks are asked for by the full name: with two members called Ann the first name alone names nobody
#[test]
fn mount_goals_are_asked_for_by_the_full_name() {
    let m = mock(|r| match r.1.as_str() {
        "/api/me" => (200, json(r#"{"role":"member","characters":[{"name":"Ann","surname":"Stone","realm":"pvp"}]}"#)),
        "/api/mount-goal/pvp/Ann/Stone" => (200, json(r#"{"level":60,"goals":{"mount":{"have":true}}}"#)),
        "/api/playstyle" => (200, json(r#"{"style":"casual","reason":""}"#)),
        _ => (404, vec![]),
    });
    let s = torporsync::me::fetch(&Api::new(&m.base, Some("tok".into()))).unwrap();
    assert!(s.contains(r#""owned":["mount"]"#), "{s}");
}

// review 14: a setting changed while the guild addon downloads (the zip takes minutes on a slow line) was undone when the download was noted
#[test]
fn a_setting_changed_during_the_guild_download_stays() {
    let zip = make_zip(&[("TorporSim_Guild/TorporSim_Guild.toc", "v1")]);
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let ui = d.clone();
    let m = mock(move |r| match r.1.as_str() {
        "/api/addon/guild/version" => (200, json(r#"{"build":"b1"}"#)),
        "/api/addon/guild.zip" => {
            let mut c = ui.load(); // "Pause on this computer" pressed meanwhile
            c.upload_veto.push("prices".into());
            ui.save(&c).unwrap();
            (200, zip.clone())
        }
        _ => (404, vec![]),
    });
    let ad = t.path().join("AddOns");
    fs::create_dir_all(&ad).unwrap();
    assert!(down::sync_guild(&Api::new(&m.base, Some("t".into())), &d, &ad, &[]).unwrap());
    assert_eq!((d.load().upload_veto, d.load().guild_build), (vec!["prices".to_string()], Some("b1".to_string())));
}

// ---------------------------------------------------------------- 0.6.5, review round 1

/// "METHOD /path" (no query) of every call since the last look
fn calls(m: &Mock) -> Vec<String> { m.log.lock().unwrap().drain(..).map(|r| format!("{} {}", r.0, r.1.split('?').next().unwrap())).collect() }

/// A TorporSim.lua that shares something under every kind whose delete covers the whole login; the answer to `kind` is `v`, to the others Yes
fn shares(kind: &str, v: &str, who: &str) -> Vec<u8> {
    let now = unix_now();
    let answers: String = ["prices", "lfg", "ratings", "errors", "goldboard", "emotestats", "pvplists", "bankchar", "farms", "routes"].iter().map(|k| format!(r#"["{k}"] = {}, "#, if *k == kind { v } else { "true" })).collect();
    format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ {answers} }}, ["ver"] = {{ ["prices"] = 2 }} }},
      ["ph"] = {{ ["ah"] = {{ ["PvP-Horde"] = {{ [1] = {{ ["r"] = "{},2s,32,5,0;" }} }} }} }},
      ["lfg"] = {{ ["live"] = {{ ["n"] = "{who}", ["d"] = "The Deadmines", ["r"] = "tank", ["need"] = {{ "healer" }}, ["at"] = {now} }} }},
      ["ledger"] = {{ ["days"] = {{ ["{who}-PvP"] = {{ [{}] = {{ ["auction"] = 5000 }} }} }} }},
      ["emoteStats"] = {{ ["{who}-PvP"] = {{ ["sent"] = {{ ["wave"] = 3 }}, ["seen"] = {{ }} }} }},
      ["farmLoot"] = {{ ["Defias Thug"] = {{ ["k"] = 20, ["c"] = 400, ["i"] = {{ [2589] = 7 }} }} }},
      ["bankshare"] = {{ ["Aggro Guild-EUPvP"] = {{ ["guild"] = "Aggro Guild", ["me"] = "{who}", ["money"] = 500, ["moneyT"] = 20, ["moneyMine"] = true }} }} }}"#, b36(now - 60), now / 86400).into_bytes()
}

// I6: two WoW accounts on one computer shared; then one says No. Up to 0.6.4 that No did nothing while the other account said Yes. The guild server's delete
// covers the whole login, so what the other account shares goes up again in the same pass
#[test]
fn a_no_in_one_account_removes_what_it_shared_and_the_other_accounts_goes_up_again() {
    let m = mock(|_| (200, json(r#"{"stored":1}"#)));
    let api = Api::new(&m.base, Some("tok".into()));
    let mut wrong = vec![];
    for (kind, path, deletes) in [("goldboard", "/api/sync/boards", 1), ("emotestats", "/api/sync/boards", 1), ("prices", "/api/sync/prices", 2), ("lfg", "/api/sync/lfg", 1), ("bankchar", "/api/sync/guildbank", 1)] {
        let post = FORGETS.iter().find(|f| f.0 == kind).unwrap().1;
        let (t, d) = accounts(&[("A", &shares(kind, "true", "Ann Stone")), ("B", &shares(kind, "true", "Bo Vale"))]);
        post(&api, &d, t.path());
        let first = calls(&m).iter().filter(|c| **c == format!("POST {path}")).count();
        put(t.path(), "B", &shares(kind, "false", "Bo Vale"));
        post(&api, &d, t.path());
        let second = calls(&m);
        let at = |c: &str| second.iter().position(|x| *x == format!("{c} {path}"));
        let ok = first >= 2 && second.iter().filter(|c| c.starts_with("DELETE")).count() == deletes && at("DELETE").is_some() && at("DELETE") < at("POST");
        post(&api, &d, t.path());
        let third: Vec<_> = calls(&m).into_iter().filter(|c| c.starts_with("DELETE") || kind != "bankchar").collect(); // (this test's bank uploader forgets what it sent)
        if !ok || !third.is_empty() { wrong.push(format!("{kind}: first {first}, then {second:?}, then {third:?}")) }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// ... the same for the duel log, which sits in each character's own file
#[test]
fn a_no_in_one_account_takes_its_duels_off_the_ladder() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let (t, d) = accounts(&[]);
    let now = unix_now();
    let set = |acct: &str, name: &str, v: &str| {
        put(t.path(), acct, format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["pvpladder"] = {v} }} }} }}"#).as_bytes());
        let c = t.path().join("WTF/Account").join(acct).join("Realm").join(name.replace(' ', "-")).join("SavedVariables");
        fs::create_dir_all(&c).unwrap();
        fs::write(c.join("TorporSim.lua"), format!(r#"TorporSimCharDB = {{ ["pvpLadder"] = {{ ["log"] = {{ {{ ["t"] = {now}, ["w"] = "{name}", ["l"] = "Cy Holt", ["lw"] = 60, ["ll"] = 60 }} }} }} }}"#)).unwrap();
    };
    set("A", "Ann Stone", "true");
    set("B", "Bo Vale", "true");
    torporsync::duels::post_duels(&api, &d, t.path());
    assert_eq!(calls(&m), ["POST /api/sync/duels"; 2]);
    set("B", "Bo Vale", "false");
    torporsync::duels::post_duels(&api, &d, t.path());
    assert_eq!(calls(&m), ["DELETE /api/sync/duels", "POST /api/sync/duels"], "gone, and Ann's again");
    torporsync::duels::post_duels(&api, &d, t.path());
    assert!(calls(&m).is_empty());
}

// ... and where all accounts go up as one set: a Yes with nothing of its own to send replaces nothing, so the No has to delete
#[test]
fn a_no_deletes_when_the_account_that_says_yes_has_nothing_to_replace_it() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let now = unix_now();
    let ratings = |v: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = {v} }} }}, ["ratings"] = {{ ["me"] = "Ann Stone", ["main"] = "Ann Stone", ["r"] = {{
        ["x"] = {{ ["nm"] = "Dax Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["s"] = true, ["w"] = 0.8, ["e"] = {now}, ["at"] = {now} }} }} }} }}"#);
    let errors = |v: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["errors"] = {v} }} }}, ["errorUpload"] = {{ ["v"] = 1, ["errors"] = {{
        {{ ["msg"] = "AH.lua:1: nil", ["ver"] = "4.28.3", ["count"] = 1, ["last"] = {now} }} }} }} }}"#);
    for (kind, post, sv) in [("ratings", torporsync::ratings::post_ratings as Post, &ratings as &dyn Fn(&str) -> String), ("errors", torporsync::errors::post_errors as Post, &errors)] {
        let quiet = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["{kind}"] = true }} }} }}"#);
        let (t, d) = accounts(&[("A", sv("true").as_bytes()), ("B", quiet.as_bytes())]);
        post(&api, &d, t.path());
        assert_eq!(calls(&m), [format!("POST /api/sync/{kind}")]);
        put(t.path(), "A", sv("false").as_bytes());
        for _ in 0..2 { post(&api, &d, t.path()) }
        assert_eq!(calls(&m), [format!("DELETE /api/sync/{kind}")]);
        put(t.path(), "A", sv("true").as_bytes());
        post(&api, &d, t.path());
        assert_eq!(calls(&m), [format!("POST /api/sync/{kind}")], "a new Yes shares again");
    }
}

// P19: "Pause on this computer" stops uploads, not a No
#[test]
fn a_no_counts_while_the_kind_is_paused() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let pause = |d: &Dirs| d.save(&torporsync::config::Config { upload_veto: torporsync::config::UPLOAD_KINDS.iter().map(|k| k.to_string()).collect(), ..Default::default() }).unwrap();
    let mut wrong = vec![];
    for (kind, post, _) in FORGETS {
        for (v, want) in [("true", 0), ("false", if kind == "prices" { 2 } else { 1 })] {
            let sv = if kind == "pvpladder" { format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["pvpladder"] = {v} }} }} }}"#).into_bytes() } else { shares(kind, v, "Ann Stone") };
            let (t, d) = accounts(&[("A", &sv)]);
            pause(&d);
            post(&api, &d, t.path());
            let l = calls(&m);
            if l.len() != want || l.iter().any(|c| !c.starts_with("DELETE")) { wrong.push(format!("{kind} = {v}: {l:?}")) }
        }
    }
    for (v, want) in [("true", 0), ("false", 1)] {
        let (t, d, _) = trail_setup(&trail_sv(&[("Ann-Realm", 1, 1)]).replace(r#"["trail"] = true"#, &format!(r#"["trail"] = {v}"#)));
        pause(&d);
        for _ in 0..2 { torporsync::trail::post_trail(&api, &d, t.path(), &mut torporsync::trail::TrailState::load(&d)) }
        let l = calls(&m);
        if l.len() != want || l.iter().any(|c| c != "POST /api/sync/trail/forget") { wrong.push(format!("trail = {v}: {l:?}")) }
    }
    // /tsroll clear is a No as well
    let (t, d) = accounts(&[("A", br#"TorporSimDB = { ["srForget"] = { { ["at"] = 1796990000 } } }"#)]);
    pause(&d);
    torporsync::softres::post_with(&api, &d, t.path(), &m.base);
    let l = calls(&m);
    if l.len() != 1 || !l[0].starts_with("DELETE") { wrong.push(format!("softres: {l:?}")) }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The folder was last changed five minutes ago. Windows opens a folder only with FILE_FLAG_BACKUP_SEMANTICS, and FILE_WRITE_ATTRIBUTES is what sets its time
fn five_minutes_old(dir: &std::path::Path) {
    let mut o = fs::OpenOptions::new();
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(std::os::windows::fs::OpenOptionsExt::access_mode(&mut o, 0x100), 0x0200_0000);
    #[cfg(not(windows))]
    o.read(true);
    o.open(dir).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(300)).unwrap();
}

// I7: an empty TorporSim.lua, or only TorporSim.lua.bak, is a file the game is writing (or crashed on), not an account that shares nothing
#[test]
fn an_empty_or_missing_file_costs_nobody_their_ratings() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let now = unix_now();
    let sv = |who: &str, me: &str| format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = true }} }}, ["ratings"] = {{ ["me"] = "{me}", ["main"] = "{me}", ["r"] = {{
        ["x"] = {{ ["nm"] = "{who}", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["s"] = true, ["w"] = 0.8, ["e"] = {now}, ["at"] = {now} }} }} }} }}"#).into_bytes();
    let (t, d) = accounts(&[("A", &sv("Dax Holt", "Ann Stone")), ("B", &sv("Fay Holt", "Bo Vale"))]);
    let post = || { torporsync::ratings::post_ratings(&api, &d, t.path()); calls(&m).len() };
    assert_eq!(post(), 1);
    put(t.path(), "A", b"");
    assert_eq!(post(), 0, "empty: B's half must not replace both");
    let f = t.path().join("WTF/Account/A/SavedVariables/TorporSim.lua");
    fs::rename(&f, f.with_extension("lua.bak")).unwrap();
    assert_eq!(post(), 0, "only the .bak: the new file is not written yet");
    // ... nor is it the end of a No in the other account: two minutes later nobody is writing any more
    put(t.path(), "B", br#"TorporSimDB = { ["comms"] = { ["consent"] = { ["ratings"] = false } } }"#);
    assert_eq!(post(), 0);
    five_minutes_old(f.parent().unwrap());
    assert_eq!(post(), 1, "the No counts");
    fs::remove_file(f.with_extension("lua.bak")).unwrap();
    put(t.path(), "B", &sv("Fay Holt", "Bo Vale"));
    assert_eq!(post(), 1, "account A is really gone: B's set alone");
}

// N8: a No that 0.6.3 or 0.6.4 carried out ("pvp-forgot|<account>") is not carried out again: another computer may share since
#[test]
fn an_old_pvp_forget_is_remembered() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let (t, d) = accounts(&[("A", br#"TorporSimDB = { ["comms"] = { ["consent"] = { ["pvplists"] = false } } }"#)]);
    d.update_state(|st| { st.lfg_sent.insert("pvp-forgot|0123456789abcdef".into(), 1); }).unwrap();
    torporsync::pvplists::post_pvplists(&api, &d, t.path());
    assert!(calls(&m).is_empty());
}

// N9: linking again revokes the token this computer had, or the server counts it as a second computer for 30 days
#[test]
fn linking_again_revokes_the_old_token() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let m = mock(|r| match r.1.as_str() {
        "/api/sync/link/start" => (200, json(r#"{"code":"ABCD-EFGH","poll":"p","expiresIn":30}"#)),
        "/api/sync/link/poll" => (200, json(r#"{"token":"newtok"}"#)),
        _ => (200, json("{}")),
    });
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let link = || run::link(&d, &Api::new(&m.base, None), |_| {}, Duration::from_millis(1)).unwrap();
    link();
    assert!(!calls(&m).iter().any(|c| c.starts_with("DELETE")), "nothing to revoke the first time");
    d.token_set("oldtok").unwrap();
    link();
    let l = m.log.lock().unwrap();
    let r = l.iter().find(|r| r.0 == "DELETE").expect("the old token is revoked");
    assert_eq!((r.1.as_str(), r.2.as_deref()), ("/api/sync/link", Some("Bearer oldtok")));
    assert_eq!(d.token_get().as_deref(), Some("newtok"));
}

// ---------------------------------------------------------------- 0.6.5, review round 2

/// A TorporSim.lua that shares what the guild server keeps per computer (ratings, PvP lists, farm loot, dungeon routes) and its error reports; `n` ratings and list entries
fn per_computer(n: usize) -> Vec<u8> {
    let now = unix_now();
    let of = |row: String| (0..n).map(|i| format!("[{}] = {{ {row} }}, ", i + 1)).collect::<String>();
    let (rated, kos) = (of(format!(r#"["nm"] = "Dax Holt", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["s"] = true, ["w"] = 0.8, ["e"] = {now}, ["at"] = {now}"#)), of(format!(r#"["n"] = "Evil Orc", ["t"] = {now}, ["by"] = "Ann Stone", ["own"] = true"#)));
    format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["ratings"] = true, ["pvplists"] = true, ["farms"] = true, ["routes"] = true, ["errors"] = true }} }},
      ["ratings"] = {{ ["me"] = "Ann Stone", ["main"] = "Ann Stone", ["r"] = {{ {rated} }} }}, ["pvplists"] = {{ ["kos"] = {{ {kos} }} }},
      ["farmLoot"] = {{ ["Defias Thug"] = {{ ["k"] = 20, ["c"] = 400, ["i"] = {{ [2589] = 7 }} }} }},
      ["routerec"] = {{ ["upload"] = {{ ["v"] = 1, ["runs"] = {{ {{ ["n"] = "The Deadmines", ["s"] = 1000, ["e"] = 2800 }} }} }} }},
      ["errorUpload"] = {{ ["v"] = 1, ["errors"] = {{ {{ ["msg"] = "AH.lua:1: nil", ["ver"] = "4.28.4", ["count"] = 1, ["last"] = 9 }} }} }} }}"#).into_bytes()
}

// I-2: to the guild server a new link is a new computer. What this one sent under the old link is nobody's then, and the member's other computer replaces it: it goes up once
// more, also after "Unlink". A No that was carried out and the error reports (one list per account) are not repeated
#[test]
fn a_new_link_sends_what_the_server_keeps_per_computer_once_more() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let m = mock(|r| match r.1.as_str() {
        "/api/sync/link/start" => (200, json(r#"{"code":"ABCD-EFGH","poll":"p","expiresIn":30}"#)),
        "/api/sync/link/poll" => (200, json(r#"{"token":"newtok"}"#)),
        _ => (200, json("{}")),
    });
    let (t, d) = accounts(&[("A", &per_computer(1)), ("B", br#"TorporSimDB = { ["comms"] = { ["consent"] = { ["farms"] = false, ["routes"] = false } } }"#)]);
    let link = || { run::link(&d, &Api::new(&m.base, None), |_| {}, Duration::from_millis(1)).unwrap(); calls(&m); };
    let pass = || {
        let api = Api::new(&m.base, d.token_get());
        for kind in ["ratings", "pvplists", "farms", "routes", "errors"] { FORGETS.iter().find(|f| f.0 == kind).unwrap().1(&api, &d, t.path()) }
        calls(&m)
    };
    let four = ["POST /api/sync/ratings", "POST /api/sync/pvplists", "POST /api/sync/farms", "POST /api/sync/routes"];
    link();
    let first = pass();
    assert_eq!((first.len(), first.iter().filter(|c| c.starts_with("DELETE")).count()), (7, 2), "the five of A and the two No of B: {first:?}");
    assert!(pass().is_empty());
    link();
    assert_eq!(pass(), four, "linked again");
    d.token_clear();
    link();
    assert_eq!(pass(), four, "unlinked first");
    assert!(pass().is_empty(), "once");
    // taken back in the game before the new link: the empty set goes up as well, or the server would keep the entries
    put(t.path(), "A", &per_computer(0));
    link();
    assert_eq!(pass(), four, "the lists are empty now");
}

// ... and one that was silent for 30 days is gone as well (server/db.js ownRows), with the link it still has: the laptop alone played for a month, then the PC starts again
#[test]
fn a_computer_that_was_silent_for_30_days_sends_it_once_more_too() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let m = mock(|_| (200, json("{}")));
    let (t, d) = accounts(&[("A", &per_computer(1))]);
    d.token_set("tok").unwrap();
    d.update_config(|c| c.api = Some(m.base.clone())).unwrap();
    let start = |days: u64| { // so long after the last time
        d.update_state(|st| if let Some(r) = &mut st.last_down { r.at -= days * 86400 }).unwrap();
        run::sync_once(&d, t.path()).unwrap();
        torporsync::farms::post_farms(&Api::new(&m.base, Some("tok".into())), &d, t.path());
        let mut l = calls(&m);
        l.retain(|c| c.starts_with("POST"));
        l.sort();
        l
    };
    let four = ["POST /api/sync/farms", "POST /api/sync/pvplists", "POST /api/sync/ratings", "POST /api/sync/routes"];
    assert_eq!(start(0).len(), 5, "and the error reports");
    assert!(start(0).is_empty() && start(29).is_empty());
    assert_eq!(start(31), four);
    assert!(start(0).is_empty(), "once");
}

// ... and until TorporSync is restarted what runs still has the old link, which the site refuses (401). That is no answer about what was sent: the ladders of a scan, the
// treasurer's bank log and a soft-reserve list were given up then, and did not go up with the new link either
#[test]
fn a_refused_link_gives_no_upload_up() {
    let m = mock(|r| if r.1.starts_with("/api/raid/") { (200, sr_raid_json()) } else if r.2.as_deref() == Some("Bearer old") { (401, json(r#"{"error":"bad_token","message":"Unknown or revoked sync token"}"#)) } else { (200, json(r#"{"stored":1}"#)) });
    let now = unix_now();
    let sv = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["prices"] = true, ["duesbank"] = true }}, ["ver"] = {{ ["prices"] = 3 }} }}, ["srQueue"] = {{ {{ ["code"] = "QbY6DPKd", ["at"] = 100 }} }},
        ["ah"] = {{ ["-Alliance"] = {{ ["full"] = true, ["at"] = {now}, ["dist"] = {{ [2592] = {{ 10, 5 }} }} }} }}, ["guildbank"] = {{ ["G-R"] = {{ ["log"] = {{ {{ ["t"] = {now}, ["k"] = "deposit", ["who"] = "Bo Vale", ["a"] = 300000 }} }} }} }} }}"#);
    let (t, d) = accounts(&[("A", sv.as_bytes())]);
    let pass = |token: &str| {
        let api = Api::new(&m.base, Some(token.into()));
        torporsync::prices::post_prices(&api, &d, t.path());
        torporsync::dues::post_bank(&api, &d, t.path());
        let acked = torporsync::softres::post_with(&api, &d, t.path(), &m.base).len();
        (calls(&m).into_iter().filter(|c| c.starts_with("POST")).collect::<Vec<_>>(), acked)
    };
    let three = ["POST /api/sync/ah-ladder", "POST /api/sync/treasury", "POST /api/sync/softres"].map(String::from).to_vec();
    assert_eq!(pass("old"), (three.clone(), 0));
    assert_eq!(pass("new"), (three, 1), "the new link");
    assert_eq!(pass("new"), (vec![], 0), "once");
}

// I-3: a price key without a realm ("-Alliance") is the realm most characters of that WoW account play on (AH.lua: TorporSimDB.ahHome), which need not be the guild's: TorporSync
// says which one. And a book the site refuses for its realm went up again in full at every /reload
#[test]
fn prices_name_the_accounts_home_realm_and_a_refused_book_waits_for_a_new_scan() {
    let m = mock(|r| if r.3.contains(r#""realm":"5003""#) { (400, json(r#"{"error":"wrong_realm","message":"Prices of another realm are not the guild's"}"#)) } else { (200, json("{}")) });
    let api = Api::new(&m.base, Some("tok".into()));
    let now = unix_now();
    let sv = |home: &str, scans: &[u64]| format!(r#"TorporSimDB = {{ {home} ["comms"] = {{ ["consent"] = {{ ["prices"] = true }}, ["ver"] = {{ ["prices"] = 3 }} }},
        ["ph"] = {{ ["ah"] = {{ ["-Alliance"] = {{ [2592] = {{ ["r"] = "{}", ["d"] = "{},2o,2p,2q,2p,4,3;" }} }}, ["6946-Alliance"] = {{ [2592] = {{ ["r"] = "{},2s,32,5,0;" }} }} }} }},
        ["ah"] = {{ ["-Alliance"] = {{ ["full"] = true, ["at"] = {}, ["dist"] = {{ [2592] = {{ 10, 5 }} }} }} }} }}"#,
        scans.iter().map(|s| format!("{},2s,32,5,0;", b36(now - s))).collect::<String>(), b36(now / 86400 - 5), b36(now - 600), now - scans.last().unwrap()).into_bytes();
    // (what, realm, raw rows, daily rows) of every upload since the last look
    let pass = |d: &Dirs, wow: &std::path::Path| {
        torporsync::prices::post_prices(&api, d, wow);
        let mut l: Vec<_> = m.log.lock().unwrap().drain(..).map(|r| { let v: serde_json::Value = serde_json::from_str(&r.3).unwrap(); let n = |k: &str| v[k].as_array().map_or(0, |a| a.len());
            (format!("{}{}", r.1.rsplit('/').next().unwrap(), v["src"].as_str().map(|s| format!(" {s}")).unwrap_or_default()), v["realm"].as_str().unwrap().to_string(), n("raw"), n("daily")) }).collect();
        l.sort();
        l
    };
    let row = |what: &str, realm: &str, raw: usize, daily: usize| (what.to_string(), realm.to_string(), raw, daily);
    // the home realm is another one: its scans, its ladders and the unnamed realm of another auction addon are refused, the alt on the guild's realm is not
    let (t, d) = accounts(&[("A", &sv(r#"["ahHome"] = "5003","#, &[7200, 600]))]);
    let dir = t.path().join("WTF/Account/A/SavedVariables");
    fs::write(dir.join("Blackthornes_TS.lua"), format!(r#"BlackthornesTSDB = {{ ["prices"] = {{ ["UnknownRealm-Alliance"] = {{ [2589] = {{ ["min"] = 100, ["quantity"] = 5, ["seen"] = {} }} }} }} }}"#, now - 600)).unwrap();
    assert_eq!(pass(&d, t.path()), [row("ah-ladder", "5003", 0, 0), row("prices", "5003", 2, 1), row("prices", "6946", 1, 0), row("prices blackthornes", "5003", 0, 1)]);
    assert!(pass(&d, t.path()).is_empty(), "nothing new: not asked again");
    let slash = |s: &str| s.replace('\\', "/"); // Windows
    let file = slash(&dir.join("TorporSim.lua").display().to_string());
    let mut marks: Vec<_> = d.load_state().price_marks.into_keys().map(|k| slash(&k).replace(&file, "F")).collect();
    marks.sort();
    assert_eq!(marks, ["F|6946|Alliance", "F||Alliance", "F||Alliance|blackthornes", "F||Alliance|ladder"], "the names of the marks are those of 0.6.4");
    put(t.path(), "A", &sv(r#"["ahHome"] = "5003","#, &[7200, 600, 60]));
    assert_eq!(pass(&d, t.path()), [row("ah-ladder", "5003", 0, 0), row("prices", "5003", 1, 0)], "a new scan: only that one");
    // the guild's realm is home: what 0.6.4 sent without a name is not sent again, the next scan names it
    let (t, d) = accounts(&[("A", &sv("", &[7200, 600]))]);
    assert_eq!(pass(&d, t.path()), [row("ah-ladder", "", 0, 0), row("prices", "", 2, 1), row("prices", "6946", 1, 0)], "a TorporSim up to 4.28.3 does not say its home realm");
    put(t.path(), "A", &sv(r#"["ahHome"] = "6946","#, &[7200, 600]));
    assert!(pass(&d, t.path()).is_empty());
    put(t.path(), "A", &sv(r#"["ahHome"] = "6946","#, &[7200, 600, 60]));
    assert_eq!(pass(&d, t.path()), [row("ah-ladder", "6946", 0, 0), row("prices", "6946", 1, 0)]);
}

// N-3: the ratings, PvP lists and error reports of all WoW accounts here are one set on the server, and a paused kind sends no new one that leaves an account out: its No has to
// delete. A pause alone sends nothing, also beside an account that never shared
#[test]
fn a_no_beside_a_yes_counts_while_the_kind_is_paused() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let now = unix_now();
    let sv = |kind: &str, v: &str, who: &str| {
        let data = match kind {
            "ratings" => format!(r#"["ratings"] = {{ ["me"] = "Ann Stone", ["main"] = "Ann Stone", ["r"] = {{ {{ ["nm"] = "{who}", ["rg"] = "PvP", ["f"] = "alliance", ["u"] = 1, ["tg"] = 1, ["s"] = true, ["w"] = 0.8, ["e"] = {now}, ["at"] = {now} }} }} }}"#),
            "pvplists" => format!(r#"["pvplists"] = {{ ["kos"] = {{ {{ ["n"] = "{who}", ["t"] = {now}, ["by"] = "Ann Stone", ["own"] = true }} }} }}"#),
            _ => format!(r#"["errorUpload"] = {{ ["v"] = 1, ["errors"] = {{ {{ ["msg"] = "{who}", ["ver"] = "4.28.4", ["count"] = 1, ["last"] = {now} }} }} }}"#),
        };
        format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["{kind}"] = {v} }} }}, {data} }}"#).into_bytes()
    };
    let mut wrong = vec![];
    for kind in ["ratings", "pvplists", "errors"] {
        let post = FORGETS.iter().find(|f| f.0 == kind).unwrap().1;
        let mut want = |what: &str, got: Vec<String>, want: &[&str]| if got != want.iter().map(|w| format!("{w} /api/sync/{kind}")).collect::<Vec<_>>() { wrong.push(format!("{kind}, {what}: {got:?}")) };
        let pause = |d: &Dirs, on: bool| { d.update_config(|c| c.upload_veto = if on { vec![kind.into()] } else { vec![] }).unwrap(); };
        let (t, d) = accounts(&[("A", &sv(kind, "true", "Dax Holt")), ("B", &sv(kind, "true", "Fay Holt"))]);
        let pass = |d: &Dirs, wow: &std::path::Path| { for _ in 0..3 { post(&api, d, wow) } calls(&m) };
        want("both say Yes", pass(&d, t.path()), &["POST"]);
        pause(&d, true);
        want("paused", pass(&d, t.path()), &[]);
        put(t.path(), "A", &sv(kind, "false", "Dax Holt"));
        want("paused, A says No", pass(&d, t.path()), &["DELETE"]);
        pause(&d, false);
        want("B's again after the pause", pass(&d, t.path()), &["POST"]);
        pause(&d, true);
        want("paused again, A's No is done", pass(&d, t.path()), &[]);
        // the set went up before 0.6.5, which is the first to note whose it is (or from another folder: the game moved): the next pass notes it, nothing new or not
        let (t, d) = accounts(&[("A", &sv(kind, "true", "Dax Holt")), ("B", &sv(kind, "true", "Fay Holt"))]);
        pass(&d, t.path());
        d.update_state(|st| for m in [&mut st.rating_sent, &mut st.lfg_sent, &mut st.route_sent] { m.retain(|k, _| k.ends_with("all")) }).unwrap();
        want("updated, nothing new", pass(&d, t.path()), &[]);
        pause(&d, true);
        put(t.path(), "A", &sv(kind, "false", "Dax Holt"));
        want("updated, paused, A says No", pass(&d, t.path()), &["DELETE"]);
        let (t, d) = accounts(&[("A", &sv(kind, "false", "Dax Holt")), ("B", &sv(kind, "true", "Fay Holt"))]);
        want("A never shared", pass(&d, t.path()), &["POST"]);
        pause(&d, true);
        want("A never shared, paused", pass(&d, t.path()), &[]);
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

// N-4: the site answers {"error": "<code>", "message": "<sentence>"} (server/app.js); the player read all of it as JSON. A page of the proxy in front of it is no sentence either
#[test]
fn a_refusal_reads_as_the_sites_sentence() {
    let said = |status: u16, body: &'static str| Api::new(&mock(move |_| (status, json(body))).base, None).ratings(&serde_json::json!({})).unwrap_err().to_string();
    assert_eq!(said(403, r#"{"error":"forbidden","message":"char must be one of your own characters in the guild"}"#), "HTTP 403: char must be one of your own characters in the guild");
    assert_eq!(said(403, r#"{"error":{"code":"forbidden","message":"Not your guild character"}}"#), "HTTP 403: Not your guild character", "the older shape");
    for (status, body, want) in [(400, r#"{"error":"wrong_realm"}"#, "HTTP 400: wrong_realm"), (502, "", "HTTP 502: Bad Gateway"), (502, "<html><h1>502</h1></html>", "HTTP 502: Bad Gateway"), (400, "bad", "HTTP 400: bad")] { assert_eq!(said(status, body), want) }
    // nobody there: why, without the address
    let away = Api::new("http://127.0.0.1:1", None);
    let e = away.ratings(&serde_json::json!({})).unwrap_err().to_string();
    assert!(e.contains("the guild site did not answer") && e.contains("refused") && !e.contains("127.0.0.1"), "{e}");
    // 200 and a web page: something between here and the site answered (a filter, a login page). It passes, and "error decoding response body for url (...)" says nothing
    let srv = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let page = Api::new(&format!("http://{}", srv.server_addr().to_ip().unwrap()), None);
    std::thread::spawn(move || for r in srv.incoming_requests() { let _ = r.respond(tiny_http::Response::from_string("<html></html>").with_header("Content-Type: text/html; charset=utf-8".parse::<tiny_http::Header>().unwrap())); });
    let e = page.link_start("x").unwrap_err();
    assert!(e.to_string() == "a web page came back, not the guild site's answer" && e.downcast_ref::<api::Retryable>().is_some(), "{e}");
    // the game stopped half-way through its file: what to do about it, not only what the parser missed
    let (t, d) = accounts(&[("A", HALF)]);
    let e = up::upload_file(&away, &d, &t.path().join("WTF/Account/A/SavedVariables/TorporSim.lua"), &[]).unwrap_err().to_string();
    assert!(e.contains("the next /reload or logout writes it again"), "{e}");
}

// N-4: "guild sync: install TorporSim" was all the window said when the game held the addon's folder (Windows). Here a backup that cannot be removed stands in the way
#[cfg(unix)]
#[test]
fn a_guild_addon_that_cannot_be_replaced_says_why() {
    let zip = make_zip(&[("TorporSim_Guild/TorporSim_Guild.toc", "v1")]);
    let m = mock(move |r| if r.1.ends_with("/version") { (200, json(r#"{"build":"b1"}"#)) } else { (200, zip.clone()) });
    let t = tempfile::tempdir().unwrap();
    let ad = t.path().join("AddOns");
    let held = ad.join("TorporSim_Guild.bak/Media");
    fs::create_dir_all(&held).unwrap();
    fs::write(held.join("a.tga"), "x").unwrap();
    let mode = |m| fs::set_permissions(&held, std::os::unix::fs::PermissionsExt::from_mode(m));
    mode(0o555).unwrap();
    let r = down::sync_guild(&Api::new(&m.base, Some("t".into())), &Dirs::under(t.path()), &ad, &[]);
    let _ = mode(0o755); // or the temporary folder could not be cleaned up (root has removed it: then there is nothing to say)
    if let Err(e) = r { assert!(e.to_string().contains("TorporSim_Guild could not be replaced, close the game if it is open") && e.to_string().contains("os error"), "{e}") }
}

// P-2: a busy site (429, 5xx) or a lost connection does not end a link: the code is good until it expires. Any other refusal does
#[test]
fn a_link_waits_through_errors_that_pass() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let site = |answers: Vec<(u16, &'static str)>| {
        let left = Mutex::new(answers.into_iter());
        mock(move |r| if r.1.ends_with("/start") { (200, json(r#"{"code":"ABCD-EFGH","poll":"p","expiresIn":30}"#)) } else { let (c, b) = left.lock().unwrap().next().unwrap_or((200, r#"{"token":"tok"}"#)); (c, json(b)) })
    };
    let t = tempfile::tempdir().unwrap();
    let link = |m: &Mock| run::link(&Dirs::under(t.path()), &Api::new(&m.base, None), |_| {}, Duration::from_millis(1));
    let busy = (429, r#"{"error":"rate_limited","message":"Too many writes: wait a minute"}"#);
    link(&site(vec![busy, busy, (503, ""), (202, "{}"), busy, busy, (502, "<html></html>")])).unwrap();
    let e = link(&site(vec![(410, r#"{"error":"gone","message":"Unknown or expired code: start the link again"}"#)])).unwrap_err();
    assert!(e.to_string().contains("Unknown or expired code"), "{e}");
}

// P-3: a No to "This is the guild bank character" was carried out again at every start of TorporSync, and emptied the bank page the member's laptop had filled
#[test]
fn a_no_to_the_guild_bank_is_carried_out_once_not_at_every_start() {
    let m = mock(|_| (200, json("{}")));
    let api = Api::new(&m.base, Some("tok".into()));
    let start = |d: &Dirs, wow: &std::path::Path| { // (what it sent is remembered in memory only)
        let mut sent = Default::default();
        for _ in 0..2 { torporsync::dues::post_bank(&api, d, wow); torporsync::guildbank::post_guildbank(&api, d, wow, &mut sent) }
        let mut l = calls(&m);
        l.sort();
        l
    };
    let (gone, sent, dues) = ("DELETE /api/sync/guildbank", "POST /api/sync/guildbank", "POST /api/sync/treasury");
    let (t, d) = accounts(&[("A", &shares("bankchar", "false", "Ann Stone"))]);
    assert_eq!((start(&d, t.path()), start(&d, t.path())), (vec![gone.to_string()], vec![]));
    put(t.path(), "A", &shares("bankchar", "true", "Ann Stone"));
    assert_eq!(start(&d, t.path()), [sent]);
    put(t.path(), "A", &shares("bankchar", "false", "Ann Stone"));
    assert_eq!((start(&d, t.path()), start(&d, t.path())), (vec![gone.to_string()], vec![]), "a new Yes, a new No");
    // a treasurer's account (bank log for the dues) that says No beside the bank character's: the mark of the dues is not the mark of the bank
    let log = format!(r#"TorporSimDB = {{ ["comms"] = {{ ["consent"] = {{ ["duesbank"] = true, ["bankchar"] = false }} }}, ["guildbank"] = {{ ["G-R"] = {{ ["log"] = {{ {{ ["t"] = {}, ["k"] = "deposit", ["who"] = "Bo Vale", ["a"] = 300000 }} }} }} }} }}"#, unix_now());
    let (t, d) = accounts(&[("A", log.as_bytes()), ("B", &shares("bankchar", "true", "Bo Vale"))]);
    assert_eq!((start(&d, t.path()), start(&d, t.path())), (vec![sent.to_string(), dues.into()], vec![sent.to_string()]));
    // a member no longer: said once as well
    let m = mock(|_| (403, json("{}")));
    let (t, d) = accounts(&[("A", &shares("bankchar", "false", "Ann Stone"))]);
    for _ in 0..2 { torporsync::guildbank::post_guildbank(&Api::new(&m.base, Some("tok".into())), &d, t.path(), &mut Default::default()) }
    assert_eq!(calls(&m), [gone]);
}

// ... and an update from 0.6.4, which noted that nowhere, is no new No. One that 0.6.4 did not carry out still counts: said after its last pass, or while the kind was paused
#[test]
fn a_bank_no_that_0_6_4_carried_out_is_not_repeated_by_the_update() {
    use torporsync::config::{Config, LastRun, State};
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let m = mock(|_| (200, json("{}")));
    for (what, said, pause, want) in [("before its last pass", 3600, false, 0), ("after its last pass", 0, false, 1), ("paused", 3600, true, 1)] {
        let (t, d) = accounts(&[("A", br#"TorporSimDB = { ["comms"] = { ["consent"] = { ["bankchar"] = false } } }"#)]);
        fs::File::options().write(true).open(t.path().join("WTF/Account/A/SavedVariables/TorporSim.lua")).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(said)).unwrap();
        d.save_state(&State { last_up: Some(LastRun { at: unix_now() - 60, ok: true, ..Default::default() }), ..Default::default() }).unwrap();
        d.token_set("tok").unwrap();
        d.save(&Config { api: Some(m.base.clone()), upload_veto: if pause { vec!["bankchar".into()] } else { vec![] }, ..Default::default() }).unwrap();
        for _ in 0..2 { run::sync_once(&d, t.path()).unwrap() }
        assert_eq!(calls(&m).iter().filter(|c| c.starts_with("DELETE")).count(), want, "{what}");
    }
}

// ---- the last review of 0.6.5
#[test]
fn two_installs_at_the_same_time_leave_a_whole_addon() {
    const N: usize = 600;
    let body = "x".repeat(40_000);
    let names: Vec<String> = (0..N).map(|i| format!("TorporSim/f{i:04}.lua")).collect();
    let z = make_zip(&names.iter().map(|n| (n.as_str(), body.as_str())).chain([("TorporSim_Guild/TorporSim_Guild.toc", "g")]).collect::<Vec<_>>());
    let m = mock(move |r| match r.1.as_str() { "/api/addon/guild/version" => (200, br#"{"build":"b1"}"#.to_vec()), "/api/addon/guild.zip" => (200, z.clone()), _ => (404, vec![]) });
    let mut wrong = vec![];
    for lag in [0u64, 30, 60, 100, 150, 250, 400] { // how much later the player clicks
        let t = tempfile::tempdir().unwrap();
        let (d, ad) = (Dirs::under(t.path()), t.path().join("AddOns"));
        fs::create_dir_all(&ad).unwrap();
        std::thread::scope(|s| for w in [0, lag] {
            let (d, ad, base) = (&d, &ad, &m.base);
            s.spawn(move || { std::thread::sleep(Duration::from_millis(w)); let _ = down::sync_guild(&Api::new(base, Some("t".into())), d, ad, &[]); });
        });
        let have = fs::read_dir(ad.join("TorporSim")).map_or(0, |r| r.count());
        let again = down::sync_guild(&Api::new(&m.base, Some("t".into())), &d, &ad, &[]).unwrap(); // the next check
        let after = fs::read_dir(ad.join("TorporSim")).map_or(0, |r| r.count());
        if have != N || after != N { wrong.push(format!("{lag} ms apart: {have} of {N} files, the next check installs again: {again}, then {after}")) }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[test]
fn runs_that_0_6_4_left_out_go_up_after_the_update() {
    let m = mock(|_| (200, b"{}".to_vec()));
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    let sv = t.path().join("WTF/Account/A/SavedVariables"); fs::create_dir_all(&sv).unwrap();
    let run = |inst: &str, title: &str, when: i64| format!(r#"{{ ["id"] = "x-{when}", ["inst"] = {inst}, ["title"] = "{title}", ["when"] = {when}, ["dur"] = 900, ["bosses"] = 6, ["deaths"] = 0, ["flawless"] = false, ["src"] = "ts", ["slots"] = {{ {{ ["name"] = "Ann Stone", ["class"] = "PRIEST" }} }} }}"#);
    fs::write(sv.join("TorporSim.lua"), format!(r#"TorporSimDB = {{ ["chars"] = {{ ["Ann Stone-Stone"] = {{ ["runs"] = {{ {}, {}, {} }} }} }} }}"#,
        run("36", "The Deadmines", 1_797_000_000), run("389", "Ragefire Chasm", 1_797_100_000), run("\"189:Armory\"", "Scarlet Monastery: Armory", 1_797_200_000))).unwrap();
    // what 0.6.4 leaves: it took the wing only (`inst` is text there) and noted its time
    fs::create_dir_all(&d.data).unwrap();
    fs::write(d.data.join("runs.json"), r#"{"Ann Stone-Stone":1797200000}"#).unwrap();
    let api = Api::new(&m.base, Some("t".into()));
    let go = || { torporsync::runs::post_runs(&api, &d, t.path(), &mut torporsync::runs::RunsState::load(&d)); let mut l: Vec<String> = vec![]; for r in m.log.lock().unwrap().drain(..) { let v: serde_json::Value = serde_json::from_str(&r.3).unwrap(); for x in v["runs"].as_array().unwrap() { l.push(x["title"].as_str().unwrap().into()) } } l };
    let l = go();
    assert!(l.contains(&"The Deadmines".to_string()) && l.contains(&"Ragefire Chasm".to_string()), "{l:?}");
    assert_eq!(go(), Vec::<String>::new(), "once");
}

#[test]
fn a_no_to_personal_data_counts_while_it_is_paused() {
    let m = mock(|_| (200, b"{}".to_vec()));
    let t = tempfile::tempdir().unwrap();
    let d = Dirs::under(t.path());
    d.save(&torporsync::config::Config { upload_veto: vec!["personal".into()], ..Default::default() }).unwrap();
    let f = t.path().join("TorporSim.lua");
    let api = Api::new(&m.base, Some("t".into()));
    let sent = |p: &str| { fs::write(&f, format!(r#"TorporSimDB = {{ ["chars"] = {{ ["Ann-R"] = {{ ["charJson"] = "{{\"name\":\"Ann\",\"personal\":{p}}}" }} }} }}"#)).unwrap(); up::upload_file(&api, &d, &f, &[]).unwrap();
        let r = m.log.lock().unwrap().pop().unwrap(); let v: serde_json::Value = serde_json::from_str(&r.3).unwrap(); let s = v["string"].as_str().unwrap().split(':').nth(1).unwrap().split('.').next().unwrap().to_string();
        String::from_utf8(base64::Engine::decode(&base64::engine::general_purpose::STANDARD, s).unwrap()).unwrap() };
    assert!(!sent(r#"{\"money\":5}"#).contains("money"), "paused: nothing personal goes up");
    assert!(sent(r#"{\"off\":1797000000}"#).contains("\"off\":1797000000"), "the No does");
}

// ---- 0.7.0: the site's auction prices in the addon, and a /reload that syncs both ways (wowsim-torpor docs/plans/2026-12-25-ah-prices-and-live-sync.md)

fn lua_of(p: &std::path::Path) -> Option<torporsync::lua::Lv> {
    torporsync::lua::parse_file(&fs::read_to_string(p).ok()?).ok()?.first().map(|(_, v)| v.clone())
}

/// `GET /api/sync/prices/now`: only what is newer than the file, only digits and base 36 into Lua source, and gone with the membership.
#[test]
fn the_prices_of_now_reach_the_addon() {
    let say = Arc::new(Mutex::new((200u16, r#"{"v":1,"at":1798193838,"realm":"pvp","rid":"6946","src":"Blizzard","ats":{"Alliance":1798193836,"Neutral":1798193838},"ah":{"Alliance":{"2589":"2s,3c,c,3c,3c,2w,5","7":"1,2,3","8\"]=1":"1,1,1,1,1,1,1","9":"1,1,1,1,1,1,\"x"},"Neutral":{"6889":"1j,1o,a,1o,1o,0,0"},"Horde":{"1":"1,1,1,1,1,1,1"}}}"#.to_string())));
    let s2 = say.clone();
    let m = mock(move |r| if r.1.starts_with("/api/sync/prices/now") { let s = s2.lock().unwrap(); (s.0, json(&s.1)) } else { (404, vec![]) });
    let t = tempfile::tempdir().unwrap();
    let (d, ad) = (Dirs::under(t.path()), run::addons(t.path()));
    let guild = ad.join(down::ADDON);
    for f in [&guild, &d.data] { fs::create_dir_all(f).unwrap() }
    let (api, asked) = (Api::new(&m.base, Some("t".into())), || m.log.lock().unwrap().last().unwrap().1.clone());
    assert!(torporsync::prices::sync_now(&api, &d, &ad).unwrap() > 0);
    assert_eq!(asked(), "/api/sync/prices/now?have=0");
    let v = lua_of(&guild.join("PriceNow.lua")).unwrap();
    assert_eq!((v.get("at").unwrap().num(), v.get("realm").unwrap().str(), v.get("rid").unwrap().str()), (Some(1798193838.0), Some("pvp"), Some("6946")));
    let house = |h: &str| match v.get("ah").unwrap().get(h) { Some(torporsync::lua::Lv::Table(t)) => t.iter().map(|(k, x)| (k.num().unwrap() as i64, x.str().unwrap().to_string())).collect::<Vec<_>>(), _ => vec![] };
    assert_eq!((house("Alliance"), house("Neutral"), house("Horde")), (vec![(2589, "2s,3c,c,3c,3c,2w,5".into())], vec![(6889, "1j,1o,a,1o,1o,0,0".into())], vec![]), "seven base-36 numbers an item, nothing else");
    assert_eq!(v.get("ats").unwrap().get("Alliance").unwrap().num(), Some(1798193836.0));
    // the same snapshot again: said, not sent, and the file stays; it comes back after a guild addon update wiped the folder
    *say.lock().unwrap() = (200, r#"{"v":1,"at":1798193838,"same":true}"#.into());
    fs::remove_file(guild.join("PriceNow.lua")).unwrap();
    assert_eq!(torporsync::prices::sync_now(&api, &d, &ad).unwrap(), 0);
    assert_eq!(asked(), "/api/sync/prices/now?have=1798193838");
    assert!(lua_of(&guild.join("PriceNow.lua")).is_some());
    // no feed (or a server without the route): what is there stays, the addon shows how old it is
    for (code, body) in [(200, r#"{"v":1,"at":0,"ah":{}}"#), (404, ""), (503, "")] {
        *say.lock().unwrap() = (code, body.into());
        let _ = torporsync::prices::sync_now(&api, &d, &ad);
        assert!(lua_of(&guild.join("PriceNow.lua")).is_some(), "{code}");
    }
    *say.lock().unwrap() = (403, r#"{"error":"forbidden","message":"Needs the guild"}"#.into());
    assert!(torporsync::prices::sync_now(&api, &d, &ad).is_err());
    assert!(!guild.join("PriceNow.lua").exists() && !d.data.join("PriceNow.lua").exists(), "not a member any more: the guild's prices go");
}

/// A /reload writes the game's file and reads ours a few seconds later. The site's news is fetched the moment that file changes, and once more when its content is on the
/// site; both times it also goes into the slots the running game still reads.
#[test]
fn a_reload_syncs_both_ways() {
    unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
    let n = Arc::new(Mutex::new(0)); // how many exports the site has: its news says so
    let n2 = n.clone();
    let m = mock(move |r| match r.1.as_str() {
        "/api/import" => { *n2.lock().unwrap() += 1; (200, json("{}")) }
        p if p.starts_with("/api/sync/updates") => (200, json(&format!(r#"{{"updates":[{{"payload":"0123456789abcdef.sig.have{}"}}]}}"#, n2.lock().unwrap()))),
        p if p.starts_with("/api/sync/prices/now") => (200, json(r#"{"v":1,"at":9,"realm":"pvp","ah":{"Alliance":{"5":"1,1,1,1,1,1,1"}}}"#)),
        "/api/guild/lfg" => (200, json(r#"{"at":1,"posts":[]}"#)),
        "/api/guild/wants" => (200, json(r#"{"at":1,"wants":{}}"#)),
        _ => (404, vec![]),
    });
    let t = tempfile::tempdir().unwrap();
    let (d, ad) = (Dirs::under(t.path()), run::addons(t.path()));
    fs::create_dir_all(ad.join(down::ADDON)).unwrap();
    fs::write(ad.join(down::ADDON).join("TorporSim_Guild.toc"), "").unwrap();
    let sv = t.path().join("WTF/Account/A/SavedVariables");
    fs::create_dir_all(&sv).unwrap();
    d.save(&torporsync::config::Config { api: Some(m.base.clone()), ..Default::default() }).unwrap();
    d.token_set("tok").unwrap();
    run::start(d.clone(), t.path().into()).unwrap();
    let slot = |n: u8| lua_of(&ad.join(inbox::slot_name(n)).join("Inbox.lua"));
    let news = |n: u8| match slot(n)?.get("TorporSimSync")?.get("updates")? { torporsync::lua::Lv::Table(u) => Some(u[0].1.str()?.to_string()), _ => None };
    let until = |what: &str, ok: &dyn Fn() -> bool| { for _ in 0..200 { if ok() { return } std::thread::sleep(Duration::from_millis(100)) } panic!("{what}: {:?}", m.log.lock().unwrap().iter().map(|r| r.1.clone()).collect::<Vec<_>>()) };
    until("the news at the start", &|| news(53).as_deref() == Some("0123456789abcdef.sig.have0"));
    std::thread::sleep(Duration::from_millis(1200)); // the watcher is on
    m.log.lock().unwrap().clear();
    fs::write(sv.join("TorporSim.lua"), r#"TorporSimDB = { ["chars"] = { ["A-R"] = { ["charJson"] = "{\"name\":\"A\"}" } } }"#).unwrap();
    until("what the upload changed on the site", &|| news(53).as_deref() == Some("0123456789abcdef.sig.have1"));
    let log: Vec<String> = m.log.lock().unwrap().iter().map(|r| r.1.split('?').next().unwrap().to_string()).collect();
    let at = |p: &str| log.iter().position(|x| x == p).unwrap_or(usize::MAX);
    assert!(at("/api/sync/updates") < at("/api/import"), "the news does not wait for the upload: {log:?}");
    assert_eq!(log.iter().filter(|x| *x == "/api/import").count(), 1, "{log:?}");
    for n in 53..=60 {
        let v = slot(n).unwrap();
        assert_eq!(v.get("live").and_then(|x| x.num()), Some(1.0), "slot {n}");
        assert!(v.get("TorporSimPriceNow").and_then(|p| p.get("ah")).is_some() && v.get("TorporSimGuildLfg").is_some() && v.get("TorporSimWants").is_some() && v.get("TorporSimRatings").is_none(), "slot {n}");
    }
    assert!(slot(1).is_none() && slot(52).is_none(), "John's slots stay his");
}

/// Every answer of the site carries its own clock, and two of ours carry this computer's: asked again ten minutes later, nothing is new. A search posted again is.
#[test]
fn asking_again_without_news_leaves_the_slots_alone() {
    let n = Arc::new(Mutex::new((0, 100))); // how often it was asked, and when the search was posted
    let n2 = n.clone();
    let m = mock(move |r| {
        let mut n = n2.lock().unwrap();
        n.0 += 1;
        let at = 1_798_000_000 + n.0 * 600;
        match r.1.split('?').next().unwrap() {
            "/api/me/lists" => (200, json(&format!(r#"{{"now":{at},"shop":[{{"id":5,"qty":2,"updated":1798000000}}],"sell":[]}}"#))),
            "/api/me" => (200, json(r#"{"characters":[{"realm":"pvp","name":"Ann","surname":"Stone"}]}"#)),
            "/api/playstyle" => (200, json(r#"{"style":"casual","reason":"28d"}"#)),
            p if p.starts_with("/api/mount-goal/") => (200, json(r#"{"goals":{"mount":{"have":true}},"level":60}"#)),
            "/api/guild/lfg" => (200, json(&format!(r#"{{"at":{at},"posts":[{{"n":"Bo Stone","dungeon":"Deadmines","role":"healer","note":"tonight","src":"site","at":{}}}]}}"#, n.1))),
            "/api/guild/wants" => (200, json(&format!(r#"{{"at":{at},"wants":{{}}}}"#))),
            _ => (404, vec![]),
        }
    });
    let t = tempfile::tempdir().unwrap();
    let (d, ad) = (Dirs::under(t.path()), run::addons(t.path()));
    fs::create_dir_all(ad.join(down::ADDON)).unwrap();
    inbox::install(&ad).unwrap();
    let api = Api::new(&m.base, Some("tok".into()));
    let f = ad.join("TorporSim_Inbox60/Inbox.lua");
    let pull = || { std::thread::sleep(Duration::from_millis(1100)); run::pull(&api, &d, t.path(), false); fs::metadata(&f).unwrap().modified().unwrap() };
    let first = pull();
    let sync = lua_of(&f).unwrap().get("TorporSimSync").cloned().unwrap();
    assert!(["lists", "me"].iter().all(|k| sync.get(k).and_then(|x| x.str()).is_some()), "both are in it: {sync:?}");
    assert_eq!(pull(), first, "nothing new");
    n.lock().unwrap().1 = 200;
    let posted = pull();
    assert!(posted > first, "Bo looks for a group again, with the same words");
    assert_eq!(pull(), posted);
}

/// The slots are eight files of half a megabyte: written again only when something in them is new, or when the game waits for them.
#[test]
fn the_live_slots_are_written_when_something_is_new() {
    let t = tempfile::tempdir().unwrap();
    let (ad, guild) = (t.path().to_path_buf(), t.path().join(down::ADDON));
    inbox::install(&ad).unwrap();
    let push = |always| torporsync::live::push(&ad, always).unwrap();
    assert!(!push(true), "no guild addon: nothing to say");
    fs::create_dir_all(&guild).unwrap();
    inbox::write_sync(&ad, &["o.one".into()]).unwrap();
    assert!(push(false));
    let (f, tm) = (ad.join("TorporSim_Inbox60/Inbox.lua"), || fs::metadata(ad.join("TorporSim_Inbox60/Inbox.lua")).unwrap().modified().unwrap());
    let was = tm();
    std::thread::sleep(Duration::from_millis(1100));
    inbox::write_sync(&ad, &["o.one".into()]).unwrap(); // the same news a second later: only its time is new
    assert!(!push(false) && tm() == was);
    assert!(push(true) && tm() > was, "after a /reload the game wants to know that nothing changed");
    fs::write(guild.join("Wants.lua"), "TorporSimWants = { at = 1, items = {").unwrap(); // half a file must not cost the others
    assert!(!push(false));
    fs::write(guild.join("Wants.lua"), "TorporSimWants = { at = 1, items = {} }\n").unwrap();
    assert!(push(false) && lua_of(&f).unwrap().get("TorporSimWants").is_some());
    fs::write(guild.join("Wants.lua"), "TorporSimWants = { at = 600, items = {} }\n").unwrap(); // the site stamps every answer with its time
    assert!(!push(false), "asked again ten minutes later: nothing new");
    fs::write(ad.join("TorporSim_Inbox55/Inbox.lua"), "TorporSimInbox55 = { live = 1 }\n").unwrap(); // the game had this one open the last time
    assert!(push(false) && lua_of(&ad.join("TorporSim_Inbox55/Inbox.lua")).unwrap().get("TorporSimWants").is_some());
    fs::write(guild.join("Wants.lua"), "TorporSimWants = { at = 600, items = { [5] = { { n = \"Bo\" } } } }\n").unwrap();
    assert!(push(false));
    let acked = lua_of(&f).unwrap().get("TorporSimSync").unwrap().get("acked").cloned();
    assert_eq!(acked, Some(torporsync::lua::Lv::Table(vec![(torporsync::lua::Lv::Num(1.0), torporsync::lua::Lv::Str("o.one".into()))])));
}
