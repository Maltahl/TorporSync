//! What the sync threads are doing, for the UI Status screen: the last up / down result (kept in state.json, so it is right after a restart),
//! when the next down check is due, and the last errors. Loops call these next to their `dirs.log` lines.
use crate::config::{Dirs, LastRun};
use std::{collections::VecDeque, sync::Mutex};

#[derive(Default)]
pub struct Status {
    pub running: bool,
    pub up_next: Option<u64>,
    pub down_next: Option<u64>,
    pub errors: VecDeque<(u64, String)>, // newest last, 10 kept; redacted by the UI before it leaves
}

static STATUS: Mutex<Status> = Mutex::new(Status { running: false, up_next: None, down_next: None, errors: VecDeque::new() });

fn st() -> std::sync::MutexGuard<'static, Status> {
    STATUS.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn set_running(on: bool) {
    st().running = on;
}

/// (running, next up, next down, errors)
pub type Snap = (bool, Option<u64>, Option<u64>, Vec<(u64, String)>);

pub fn snapshot() -> Snap {
    let s = st();
    (s.running, s.up_next, s.down_next, s.errors.iter().cloned().collect())
}

/// One line under "Latest errors" on the Status screen
pub fn error(msg: &str) {
    let mut s = st();
    s.errors.push_back((now(), msg.chars().take(300).collect()));
    while s.errors.len() > 10 {
        s.errors.pop_front();
    }
}

pub fn up_ok(dirs: &Dirs, n: usize) {
    let _ = dirs.update_state(|s| s.last_up = Some(LastRun { at: now(), ok: true, n: n as u64, ..Default::default() }));
}
pub fn up_err(dirs: &Dirs, msg: &str) {
    error(msg);
    let _ = dirs.update_state(|s| s.last_up = Some(LastRun { at: now(), ok: false, err: Some(msg.chars().take(300).collect()), ..Default::default() }));
}
pub fn down_ok(dirs: &Dirs, build: Option<&str>) {
    let _ = dirs.update_state(|s| s.last_down = Some(LastRun { at: now(), ok: true, build: build.map(String::from), ..Default::default() }));
}
pub fn down_err(dirs: &Dirs, msg: &str) {
    error(msg);
    let _ = dirs.update_state(|s| s.last_down = Some(LastRun { at: now(), ok: false, err: Some(msg.chars().take(300).collect()), ..Default::default() }));
}
/// "up" or "down": the next scheduled check is `secs` from now (the up loop wakes on file writes, so it only ever sets None)
pub fn tick_due(kind: &str, secs: u64) {
    let at = Some(now() + secs);
    let mut s = st();
    if kind == "up" { s.up_next = at } else { s.down_next = at }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn results_persist_and_errors_are_capped() {
        let t = tempfile::tempdir().unwrap();
        let d = Dirs::under(t.path());
        up_ok(&d, 3);
        down_err(&d, "boom");
        let s = d.load_state();
        assert_eq!(s.last_up.as_ref().map(|r| (r.ok, r.n)), Some((true, 3)));
        assert_eq!(s.last_down.as_ref().and_then(|r| r.err.clone()).as_deref(), Some("boom"));
        for i in 0..15 {
            up_err(&d, &format!("e{i}"));
        }
        assert!(snapshot().3.len() <= 10);
        tick_due("down", 60);
        assert!(snapshot().2.unwrap() >= now() + 59);
    }
}
