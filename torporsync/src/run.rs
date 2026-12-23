//! `torporsync run`: up-sync, down-sync, screenshot question bridge and answer inbox (+ voice), one thread each.
use crate::{api::{self, Api}, config::Dirs, down, inbox, strip, up, voice};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use anyhow::Result;
use notify::{RecursiveMode, Watcher};
use std::{path::{Path, PathBuf}, sync::{Arc, mpsc}, thread, time::{Duration, Instant}};

/// What the no-argument (double-click) start does, in order.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Step {
    AskWow,
    Install,
    Link,
    Run,
}

/// AskWow only when the game was not found; Link only when this computer is not linked yet. Without the game folder nothing else can happen.
pub fn plan(wow_found: bool, linked: bool) -> Vec<Step> {
    if !wow_found {
        return vec![Step::AskWow];
    }
    let mut v = vec![Step::Install];
    if !linked {
        v.push(Step::Link);
    }
    v.push(Step::Run);
    v
}

pub fn addons(wow: &Path) -> PathBuf {
    wow.join("Interface").join("AddOns")
}

/// Write Sync.lua; the signed updates (and the member's own lists) are fetched at most every 10 minutes (and on the first call), or now when `fresh` (an order went up:
/// the next /reload should list it). A failed fetch is logged and keeps the updates already in the file.
fn write_sync(api: &Api, dirs: &Dirs, wow: &Path, acked: &[String], fresh: bool) -> Result<()> {
    static LAST: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
    let due = {
        let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let due = fresh || l.is_none_or(|t| t.elapsed() >= Duration::from_secs(600));
        if due {
            *l = Some(std::time::Instant::now());
        }
        due
    };
    let ups = match due.then(|| api.updates()) {
        Some(Err(e)) => {
            dirs.log(&format!("site updates: {e}"));
            crate::wants::denied(&e).then(Vec::new) // not a member (any more) or unlinked: no raid, order or loot note of the guild stays on this computer
        }
        u => u.and_then(Result::ok),
    };
    // the member's own Shopping / Plan-to-sell lists (mylists.rs), on the same schedule; a failed fetch keeps the file's
    let lists = if due { crate::mylists::fetch(api).map_err(|e| dirs.log(&format!("my lists: {e}"))).ok() } else { None };
    // the member's playstyle + mount goal ticks (me.rs), same schedule; a failed fetch keeps the file's
    let me = if due { crate::me::fetch(api).map_err(|e| dirs.log(&format!("playstyle / mount goal: {e}"))).ok() } else { None };
    inbox::write_sync_lists(&addons(wow), acked, ups.as_deref(), lists.as_deref(), me.as_deref())
}

/// Sync.lua again with what the site has now (every 10 minutes; the game reads it at the next login or /reload)
pub fn refresh_sync(api: &Api, dirs: &Dirs, wow: &Path) {
    if let Err(e) = write_sync(api, dirs, wow, &[], true) { dirs.log(&format!("site updates: {e}")) }
}

/// F336: a config backup each time TorporSync starts while the game is closed (unchanged files make no new copy).
fn auto_backup(dirs: &Dirs, wow: &Path) {
    if !matches!(crate::backup::game_running(), Ok(false)) {
        return;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    match crate::backup::snapshot(wow, &dirs.backups(), &crate::backup::picked(&dirs.load().backup_addons), now, false) {
        Ok(Some(id)) => dirs.log(&format!("config backup {id} taken")),
        Ok(None) => {}
        Err(e) => dirs.log(&format!("config backup: {e:#}")),
    }
}

pub fn run(dirs: Dirs, wow: PathBuf) -> Result<()> {
    for h in start(dirs, wow)? {
        let _ = h.join();
    }
    Ok(())
}

/// Start the sync threads (up, down, LFG, screenshots, prices, wants, ratings, dues, answers) and return their handles; `run` joins them,
/// the UI (`ui.rs`) leaves them running next to its server.
pub fn start(dirs: Dirs, wow: PathBuf) -> Result<Vec<thread::JoinHandle<()>>> {
    auto_backup(&dirs, &wow);
    let token = dirs.token_get().ok_or_else(|| anyhow::anyhow!("not linked: run `torporsync link` first"))?;
    let api = Arc::new(Api::new(&dirs.api(), Some(token)));
    let dirs = Arc::new(dirs);
    inbox::install(&addons(&wow))?;
    write_sync(&api, &dirs, &wow, &[], false)?;
    dirs.log(&format!("running against {}", wow.display()));
    after_a_silence(&dirs);
    let mut hs = vec![];
    {
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || up_loop(&api, &dirs, &wow)));
    }
    {
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || {
            let period = Duration::from_secs(15 * 60);
            let mut next = Instant::now();
            loop {
                match down::sync_guild(&api, &dirs, &addons(&wow), &api::backoff()[..3]) {
                    Ok(_) => crate::status::down_ok(&dirs, dirs.load().guild_build.as_deref()),
                    Err(e) => {
                        dirs.log(&format!("guild sync: {e}"));
                        crate::status::down_err(&dirs, &format!("guild sync: {e}"));
                    }
                }
                crate::status::tick_due("down", period.as_secs());
                next += period; // fixed cadence: a slow sync never drifts the deadline
                let now = Instant::now();
                if next > now { thread::sleep(next - now); } else { next = now; }
                after_a_silence(&dirs); // it slept for a month with TorporSync running
            }
        }));
    }
    {
        // Guild LFG board cards (lfg.rs): at start, then every 10 minutes
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || loop {
            match crate::lfg::sync(&api, &dirs, &addons(&wow)) {
                Ok(n) => dirs.log(&format!("guild lfg: {n} bytes")),
                Err(e) => dirs.log(&format!("guild lfg: {e}")),
            }
            thread::sleep(Duration::from_secs(10 * 60));
            refresh_sync(&api, &dirs, &wow); // raids, sign-ups, orders: without it the next login shows the site as it was when the game last wrote its file
        }));
    }
    {
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || shot_loop(&api, &dirs, &wow)));
    }
    {
        // the guild master price history: at start, then every 6 hours (the addon reads it at the next /reload)
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || loop {
            match crate::prices::sync_master(&api, &dirs, &addons(&wow)) {
                Ok(n) => dirs.log(&format!("price master: {n} bytes")),
                Err(e) => dirs.log(&format!("price master: {e}")),
            }
            thread::sleep(Duration::from_secs(6 * 3600));
        }));
    }
    {
        // the guild's wants (consent "wants"): at start, then every hour (the addon's loot roll advice reads them at the next /reload)
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || loop {
            match crate::wants::sync(&api, &dirs, &addons(&wow)) {
                Ok(n) => dirs.log(&format!("guild wants: {n} bytes")),
                Err(e) => dirs.log(&format!("guild wants: {e}")),
            }
            thread::sleep(Duration::from_secs(3600));
        }));
    }
    {
        // the guild's rating totals (consent "ratings"): at start, then every hour; the addon reads them at the next /reload
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || loop {
            match crate::ratings::sync(&api, &dirs, &addons(&wow), &wow) {
                Ok(n) => dirs.log(&format!("guild ratings: {n} bytes")),
                Err(e) => dirs.log(&format!("guild ratings: {e}")),
            }
            thread::sleep(Duration::from_secs(3600));
        }));
    }
    {
        // my dues (17E): at start, then every hour; the addon's Guild > Bank "Dues" line reads them at the next /reload
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || loop {
            match crate::dues::sync(&api, &dirs, &addons(&wow)) {
                Ok(n) => dirs.log(&format!("guild dues: {n} bytes")),
                Err(e) => dirs.log(&format!("guild dues: {e}")),
            }
            thread::sleep(Duration::from_secs(3600));
        }));
    }
    {
        let (api, dirs, wow) = (api.clone(), dirs.clone(), wow.clone());
        hs.push(thread::spawn(move || answer_loop(&api, &dirs, &wow, 25)));
    }
    crate::status::set_running(true);
    Ok(hs)
}

/// `torporsync sync --now`: one up + down pass (what the daemon's ticks do), then exit.
pub fn sync_once(dirs: &Dirs, wow: &Path) -> Result<()> {
    let token = dirs.token_get().ok_or_else(|| anyhow::anyhow!("not linked: run `torporsync link` first"))?;
    let api = Api::new(&dirs.api(), Some(token));
    after_a_silence(dirs);
    let mut bank = crate::guildbank::start(dirs, wow);
    let mut upped = 0;
    let mut failed = false;
    let mut acked = vec![];
    for p in up::saved_variable_files(wow) {
        match up::upload_file(&api, dirs, &p, &api::backoff()[..4]) {
            Ok((n, a)) => { upped += n; acked.extend(a); }
            Err(e) => { failed = true; dirs.log(&format!("up-sync {}: {e}", p.display())); crate::status::up_err(dirs, &format!("up-sync: {e}")); }
        }
    }
    // the outboxes that ride the same SavedVariables files, as the daemon's ticks do: orders, the softres queue, price deltas
    acked.extend(crate::orders::post_orders(&api, dirs, wow, &mut std::collections::HashSet::new()));
    crate::prices::post_prices(&api, dirs, wow);
    crate::routerec::post_routes(&api, dirs, wow); // SYNC-01: consent "routes" only
    crate::guildbank::post_guildbank(&api, dirs, wow, &mut bank);
    crate::errors::post_errors(&api, dirs, wow); // GLD-04: consent "errors" only
    crate::pvplists::post_pvplists(&api, dirs, wow); // 14D
    crate::duels::post_duels(&api, dirs, wow); // PvP duel ladder: consent "pvpladder" only
    crate::ratings::post_ratings(&api, dirs, wow); // SOC-09: consent "ratings" only
    acked.extend(crate::softres::post(&api, dirs, wow));
    let _ = write_sync(&api, dirs, wow, &acked, false);
    dirs.log(&format!("sync --now: uploaded {upped} character export(s)"));
    if crate::lfg::post_lfg(&api, dirs, wow) {
        let _ = crate::lfg::sync(&api, dirs, &addons(wow));
    }
    match crate::lfg::sync(&api, dirs, &addons(wow)) {
        Ok(n) => dirs.log(&format!("guild lfg: {n} bytes")),
        Err(e) => dirs.log(&format!("guild lfg: {e}")),
    }
    if !failed { crate::status::up_ok(dirs, upped); }
    match down::sync_guild(&api, dirs, &addons(wow), &api::backoff()[..3]) {
        Ok(_) => { dirs.log("sync --now: guild board down"); crate::status::down_ok(dirs, dirs.load().guild_build.as_deref()); }
        Err(e) => { dirs.log(&format!("guild sync: {e}")); crate::status::down_err(dirs, &format!("guild sync: {e}")); }
    }
    println!("synced now: {upped} export(s) up; guild board + LFG down. The log is {}", dirs.data.join("torporsync.log").display());
    Ok(())
}

fn up_loop(api: &Api, dirs: &Dirs, wow: &Path) {
    while !wow.join("WTF/Account").is_dir() { thread::sleep(Duration::from_secs(5)) } // the game makes it at the first login
    let last_activity = std::cell::Cell::new(None);
    let trail = std::cell::RefCell::new(crate::trail::TrailState::load(dirs));
    let journey = std::cell::RefCell::new(crate::journey::JourneyState::load(dirs));
    let runs = std::cell::RefCell::new(crate::runs::RunsState::load(dirs));
    let pos = std::cell::RefCell::new(crate::positions::PosState::default());
    let cd = std::cell::RefCell::new(crate::profcd::CdState::default());
    let orders_done = std::cell::RefCell::new(std::collections::HashSet::new());
    let bank = std::cell::RefCell::new(crate::guildbank::start(dirs, wow));
    let go = |p: &Path| {
        let orders = crate::orders::post_orders(api, dirs, wow, &mut orders_done.borrow_mut());
        // the softres outbox (TorporSimDB.srQueue): the SavedVariables files are only read; its acks ("sr.<code>") ride Sync.lua
        let sr = crate::softres::post(api, dirs, wow);
        let fresh = orders.iter().any(|a| a.starts_with("o."));
        match up::upload_file(api, dirs, p, &api::backoff()[..4]) {
            Ok((n, acked)) => {
                if n > 0 {
                    dirs.log(&format!("uploaded {n} character export(s)"));
                }
                crate::status::up_ok(dirs, n);
                let _ = write_sync(api, dirs, wow, &[orders, sr, acked].concat(), fresh);
            }
            Err(e) => {
                dirs.log(&format!("up-sync {}: {e}", p.display()));
                crate::status::up_err(dirs, &format!("up-sync: {e}"));
                if !orders.is_empty() || !sr.is_empty() {
                    let _ = write_sync(api, dirs, wow, &[orders, sr].concat(), fresh);
                }
            }
        }
        let mut l = last_activity.get();
        up::post_activity(api, dirs, wow, &mut l);
        last_activity.set(l);
        crate::trail::post_trail(api, dirs, wow, &mut trail.borrow_mut());
        crate::journey::post_journey(api, dirs, wow, &mut journey.borrow_mut());
        crate::runs::post_runs(api, dirs, wow, &mut runs.borrow_mut());
        crate::signups::post_signups(api, dirs, wow, &mut runs.borrow_mut());
        crate::positions::post_positions(api, dirs, wow, &mut pos.borrow_mut());
        crate::profcd::post_profcd(api, dirs, wow, &mut cd.borrow_mut()); // CRF-02: members' profession cooldowns, consent "profcd" only
        crate::prices::post_prices(api, dirs, wow);
        crate::farms::post_farms(api, dirs, wow);
        crate::dues::post_bank(api, dirs, wow); // 17E: a treasurer's bank log, consent duesbank only
        crate::boards::post_boards(api, dirs, wow); // 17D: gold board + emote stats, consents goldboard / emotestats only
        crate::routerec::post_routes(api, dirs, wow); // SYNC-01: finished dungeon runs, consent "routes" only
        crate::errors::post_errors(api, dirs, wow); // GLD-04: consent "errors" only
        if crate::lfg::post_lfg(api, dirs, wow) {
            let _ = crate::lfg::sync(api, dirs, &addons(wow)); // a changed post: pull the fresh board right away
        }
        crate::guildbank::post_guildbank(api, dirs, wow, &mut bank.borrow_mut()); // GLD-03: consent "bankchar" only
        crate::ratings::post_ratings(api, dirs, wow); // SOC-09: shared player ratings, consent "ratings" only
        crate::pvplists::post_pvplists(api, dirs, wow); // 14D: own PvP list entries, consent "pvplists" only
        crate::duels::post_duels(api, dirs, wow); // PvP duel ladder, consent "pvpladder" only
        crate::alerts::send_alerts(dirs, wow, now_secs()); // F166: local push only, no guild server
        crate::itemscan::post_items(api, dirs, wow); // 4.20.1 "Scan server": last, a new scan takes minutes (paced parts)
    };
    for p in up::saved_variable_files(wow) {
        go(&p);
    }
    let (tx, rx) = mpsc::channel();
    let w = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
        if let Ok(e) = e && wakes(&e.kind) {
            for p in e.paths {
                if up::is_ours(&p) {
                    let _ = tx.send(p);
                }
            }
        }
    });
    let mut w = match w {
        Ok(w) => w,
        Err(e) => return dirs.log(&format!("cannot watch files: {e}")),
    };
    if let Err(e) = w.watch(&wow.join("WTF/Account"), RecursiveMode::Recursive) {
        return dirs.log(&format!("cannot watch WTF/Account: {e}"));
    }
    let mut deb = up::Debounce::new(Duration::from_secs(3));
    loop {
        if let Ok(p) = rx.recv_timeout(Duration::from_millis(500)) {
            deb.note(p, Instant::now());
        }
        for p in deb.due(Instant::now()) {
            go(&p);
        }
    }
}

/// A question strip in a new screenshot: session bookkeeping, then the question goes to the site. The file is deleted by `strip::scan`.
fn ask(api: &Api, dirs: &Dirs, wow: &Path, payload: &[u8]) {
    let Some((sid, qid, json)) = strip::parse_question(payload) else { return dirs.log("strip: payload is not a question") };
    let sched = strip::parse_schedule(&json);
    if sched.is_none() {
        dirs.log(&format!("question {qid}: no ib/ts in the strip, its answer cannot be placed"));
    }
    let _ = dirs.update_state(|st| {
        let _ = inbox::observe_session(&addons(wow), st, &sid);
        if let Some((ib, ts, reads)) = sched {
            inbox::note_ask(st, &qid, ib, ts, reads);
        }
    });
    match api::retry(&api::backoff()[..3], || api.ask_relay(&sid, &qid, &URL_SAFE_NO_PAD.encode(json.as_bytes()))) {
        Ok(()) => dirs.log(&format!("question {qid} sent to John")),
        Err(e) => dirs.log(&format!("ask relay: {e}")),
    }
}

/// Only a file being created, written, renamed or removed wakes a loop. Access events (open/read/close without writing) must not:
/// the loop's own scan opens the folder and its files, so waking on them made shot_loop spin at 100 % CPU (owner's PC, 2026-12-07).
fn wakes(k: &notify::EventKind) -> bool {
    match k {
        notify::EventKind::Access(a) => matches!(a, notify::event::AccessKind::Close(notify::event::AccessMode::Write)),
        _ => true,
    }
}

/// Watch <wow>/Screenshots (notify wakes the loop; a 1 s rescan covers a folder that appears later or missed events).
/// Screenshots that were there at start are never looked at.
fn shot_loop(api: &Api, dirs: &Dirs, wow: &Path) {
    let dir = wow.join("Screenshots");
    let mut seen = strip::list(&dir);
    let (tx, rx) = mpsc::channel();
    let mut w = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
        if e.is_ok_and(|e| wakes(&e.kind)) {
            let _ = tx.send(());
        }
    })
    .map_err(|e| dirs.log(&format!("cannot watch screenshots: {e}")))
    .ok();
    let mut watching = false;
    loop {
        if !watching && dir.is_dir() && let Some(w) = w.as_mut() {
            watching = w.watch(&dir, RecursiveMode::NonRecursive).is_ok();
        }
        let _ = rx.recv_timeout(Duration::from_secs(1));
        strip::scan(&dir, &mut seen, |p| ask(api, dirs, wow, &p));
    }
}

/// Optional voice: the answer spoken into the next never-played slot (None: not set up, no slot left, or it failed: text only).
fn speak(dirs: &Dirs, wow: &Path, text: &str) -> Option<u8> {
    let cfg = dirs.load();
    if cfg.piper_model.is_none() || !voice::configured(&cfg) {
        return None;
    }
    let n = dirs.update_state(voice::reserve).ok()??;
    match voice::write_slot(&addons(wow), n, text, &|t, out| voice::piper_ogg(&cfg, &dirs.data, t, out)) {
        Ok(()) => Some(n),
        Err(e) => {
            dirs.log(&format!("voice: {e:#}"));
            let _ = dirs.update_state(|st| voice::release(st, n));
            None
        }
    }
}

/// `wait`: long-poll seconds; the loop never ends
pub fn answer_loop(api: &Api, dirs: &Dirs, wow: &Path, wait: u64) {
    let mut cursor = String::new();
    let mut fails = 0u32;
    loop {
        match api.answers(&cursor, wait) {
            Ok(r) => {
                fails = 0;
                for a in r.answers {
                    let v = speak(dirs, wow, &a.text);
                    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
                    match dirs.update_state(|st| inbox::deliver_with(&addons(wow), st, &a, v, at)) {
                        Ok(Ok(Some(n))) => dirs.log(&format!("answer {} -> inbox {n:02}{}", a.id, v.map(|v| format!(", voice slot {v:02}")).unwrap_or_default())),
                        Ok(Ok(None)) => {
                            dirs.log(&format!("answer {} dropped: unknown question or every inbox read has passed", a.id));
                            if let Some(v) = v {
                                let _ = dirs.update_state(|st| voice::release(st, v));
                            }
                        }
                        Ok(Err(e)) | Err(e) => dirs.log(&format!("inbox write: {e}")),
                    }
                }
                if !r.cursor.is_empty() {
                    cursor = r.cursor;
                }
            }
            Err(e) => {
                fails += 1;
                dirs.log(&format!("answers: {e}"));
                thread::sleep(Duration::from_secs(2u64.pow(fails.min(5))));
            }
        }
    }
}

/// To the server a new link is a new computer, and one that was silent for 30 days is gone (server/db.js ownRows): what it keeps per computer (ratings, PvP lists, farm
/// loot, dungeon routes) is nobody's then and the next upload of the member's other computer replaces it, so it goes up once more. The marks become 0, no hash of anything,
/// and stay marks: a list that is empty by now goes up as well. Those of a carried out No and of the error reports (one list per account) are left alone.
fn send_again(dirs: &Dirs) {
    let _ = dirs.update_state(|st| {
        let sets = st.rating_sent.iter_mut().chain(&mut st.farm_sent).chain(&mut st.route_sent).filter(|(k, _)| !k.starts_with("forgot|") && !k.starts_with("errors|"));
        for (_, h) in sets.chain(st.lfg_sent.iter_mut().filter(|(k, _)| k.starts_with("pvp|"))) { *h = 0 }
    });
}
/// Before the first pass of a start. While TorporSync runs it asks for the guild addon every 15 minutes: so long ago it last ran.
fn after_a_silence(dirs: &Dirs) {
    if dirs.load_state().last_down.is_some_and(|r| r.at + 30 * 86400 < now_secs()) { send_again(dirs) }
}

/// Save the token of a new link and revoke the one this computer had: a token left alive would count as another computer for 30 days, and what it sent
/// (ratings, PvP lists) would stay beside what this one sends.
pub fn linked(dirs: &Dirs, base: &str, token: &str) -> Result<()> {
    let old = dirs.token_get().filter(|o| o != token);
    dirs.token_set(token)?;
    if let Some(e) = old.and_then(|o| Api::new(base, Some(o)).unlink().err()) { dirs.log(&format!("the old link could not be revoked: {e}")) }
    send_again(dirs);
    dirs.log("linked");
    Ok(())
}

/// How often to ask "linked yet?" (ui/app.js the same): the site takes 30 writes a minute from an address, and the browser the player logs in with shares it
pub const LINK_POLL: Duration = Duration::from_secs(4);

/// Device-code link: show the code, open the site, poll until a token arrives. `open` shows the URL (the browser in the CLI).
pub fn link(dirs: &Dirs, api: &Api, open: impl Fn(&str), interval: Duration) -> Result<()> {
    let host = std::env::var("HOSTNAME").or_else(|_| std::env::var("COMPUTERNAME")).unwrap_or_else(|_| "this computer".into());
    let s = api.link_start(&host)?;
    let url = format!("{}/#/me?link={}", api.base, s.code);
    println!("Link code: {}\nOpen {url} and confirm (logged in).", s.code);
    open(&url);
    let end = Instant::now() + Duration::from_secs(s.expires_in);
    let mut said = String::new();
    while Instant::now() < end {
        match api.link_poll(&s.poll) {
            Ok(Some(t)) => {
                linked(dirs, &api.base, &t)?;
                println!("Linked.");
                return Ok(());
            }
            Ok(None) => {}
            Err(e) => {
                // busy (429, 5xx) or no network: the code stays good until it expires
                if e.downcast_ref::<api::Retryable>().is_none() { return Err(e) }
                if said != e.to_string() { said = e.to_string(); println!("{}", still_waiting(&e)) }
            }
        }
        thread::sleep(interval);
    }
    anyhow::bail!("the code expired; run `torporsync link` again")
}

/// What the player reads while a link waits and the site could not answer
pub fn still_waiting(e: &anyhow::Error) -> String { format!("Still waiting, TorporSync asks again in a moment. Last try: {e}") }

pub fn open_browser(url: &str) {
    let r = if cfg!(windows) {
        std::process::Command::new("cmd").args(["/c", "start", "", url]).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(url).spawn()
    };
    if r.is_err() {
        println!("(could not open a browser; open this link yourself: {url})");
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_argument_flow_decisions() {
        assert_eq!(plan(true, true), vec![Step::Install, Step::Run]);
        assert_eq!(plan(true, false), vec![Step::Install, Step::Link, Step::Run], "link before run");
        assert_eq!(plan(false, true), vec![Step::AskWow]);
        assert_eq!(plan(false, false), vec![Step::AskWow], "nothing else without the game folder");
    }
}

#[cfg(test)]
mod wake_tests {
    use super::wakes;
    use notify::event::{AccessKind, AccessMode, CreateKind, EventKind, ModifyKind, RemoveKind};

    #[test]
    fn own_reads_do_not_wake_a_loop_but_new_or_changed_files_do() {
        assert!(!wakes(&EventKind::Access(AccessKind::Open(AccessMode::Any))));
        assert!(!wakes(&EventKind::Access(AccessKind::Close(AccessMode::Read))));
        assert!(!wakes(&EventKind::Access(AccessKind::Read)));
        assert!(wakes(&EventKind::Access(AccessKind::Close(AccessMode::Write))), "a finished write is real");
        assert!(wakes(&EventKind::Create(CreateKind::File)));
        assert!(wakes(&EventKind::Modify(ModifyKind::Any)));
        assert!(wakes(&EventKind::Remove(RemoveKind::File)));
    }
}
