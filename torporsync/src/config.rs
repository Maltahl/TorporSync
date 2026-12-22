//! Config (OS config dir), state and logs (OS data dir), token storage (keychain, 0600 file fallback).
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::{Path, PathBuf}};

pub const DEFAULT_API: &str = "https://aggro.torpor.dk";

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Config {
    pub wow: Option<PathBuf>, // the flavour folder (…/_forever_)
    pub api: Option<String>,
    pub guild_build: Option<String>,
    /// optional spoken answers (README): the `piper` binary (default: found on PATH) and the .onnx voice model; needs ffmpeg too
    #[serde(default)]
    pub piper: Option<String>,
    #[serde(default)]
    pub piper_model: Option<PathBuf>,
    /// F336: addons backed up besides TorporSim (SavedVariables file names), set with `torporsync backup <addon>`
    #[serde(default)]
    pub backup_addons: Vec<String>,
    /// F166 phone alerts, this computer only (never uploaded): a ntfy topic name or https URL, and/or a Discord webhook URL
    #[serde(default)]
    pub ntfy_topic: Option<String>,
    #[serde(default)]
    pub discord_webhook: Option<String>,
    /// TorporSync UI "Pause on this computer": upload kinds (consent kinds) this computer does not upload; nothing already on the site is deleted
    #[serde(default)]
    pub upload_veto: Vec<String>,
    /// TorporSync UI Characters screen: "Name-Realm" of characters whose export is not uploaded
    #[serde(default)]
    pub skip_chars: Vec<String>,
}

/// The kinds a TorporSync module uploads under (consent kinds); the UI's Privacy screen offers a pause switch for each.
pub const UPLOAD_KINDS: [&str; 23] = ["prices", "farms", "trail", "lfg", "personal", "routes", "ratings", "pvplists", "pvpladder", "goldboard", "emotestats", "bankchar", "profcd", "signups", "podium", "position", "activity", "journey", "orders", "softres", "items", "errors", "duesbank"];

/// true when the player paused this upload kind on this computer (the module then skips its whole pass)
pub fn vetoed(cfg: &Config, kind: &str) -> bool {
    cfg.upload_veto.iter().any(|k| k == kind)
}

/// Result of the last up or down pass (shown on the UI Status screen, so it is right after a restart).
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct LastRun {
    pub at: u64,
    pub ok: bool,
    #[serde(default)]
    pub n: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
}

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct State {
    pub uploaded: Vec<u64>, // hashes of export JSONs the site already took
    pub session: Option<String>,
    pub used_slots: Vec<u8>,
    #[serde(default)]
    pub voice_used: Vec<u8>, // voice slots handed out (voice.rs: they come back a day after the last one)
    #[serde(default)]
    pub voice_last: u64, // when the last one was, unix seconds
    #[serde(default)]
    pub asks: Vec<Ask>, // questions of this session waiting for their answer
    #[serde(default)]
    pub price_marks: std::collections::HashMap<String, crate::prices::Mark>, // prices.rs: per "<SavedVariables path>|<realm>|<AH>" what went up, "forgot|<src>" = forgotten after a withdrawal
    #[serde(default)]
    pub phone_sent: std::collections::HashMap<String, u64>, // alerts.rs: per SavedVariables path the highest phone alert id handled
    #[serde(default)]
    pub farm_sent: std::collections::HashMap<String, u64>, // farms.rs: per SavedVariables path the hash of the loot snapshot that went up, "forgot|<src>" = forgotten after a withdrawal
    #[serde(default)]
    pub board_sent: std::collections::HashMap<String, u64>, // boards.rs: per "<kind>|<SavedVariables path>" the hash of the rows that went up, "forgot|<kind>|<src>" = forgotten after a withdrawal; also dues.rs "bank|<path>", guildbank.rs "bankchar|<path>"
    #[serde(default)]
    pub route_sent: std::collections::HashMap<String, u64>, // routerec.rs: per SavedVariables path the hash of the staged runs that went up, "forgot|<src>" = forgotten after a withdrawal
    #[serde(default)]
    pub rating_sent: std::collections::HashMap<String, u64>, // ratings.rs: "all" = the hash of the shared ratings (the union of the consenting files) that went up, "<SavedVariables path>" = that file has some in it, "forgot|all" = forgotten after the last consent went
    #[serde(default)]
    pub items_sent: std::collections::HashMap<String, u64>, // itemscan.rs: per SavedVariables path the `at` of the item scan that went up
    #[serde(default)]
    pub lfg_sent: std::collections::HashMap<String, u64>, // lfg.rs: per account SavedVariables path the hash of live LFG posts sent, "forgot|<src>" = forgotten
    #[serde(default)]
    pub sr_done: std::collections::HashMap<String, f64>, // softres.rs: code -> the `at` whose upload completed or was dropped for good; a queue entry with that `at` or older is never uploaded again (WoW overwrites the SavedVariables file on /reload, so the file cannot remember)
    #[serde(default)]
    pub sr_forgotten: std::collections::HashMap<String, f64>, // softres.rs: code ("*" = all own uploads) -> the `at` of the srForget entry ("/tsroll clear") whose DELETE went through
    #[serde(default)]
    pub last_up: Option<LastRun>, // status.rs: the last up pass
    #[serde(default)]
    pub last_down: Option<LastRun>, // status.rs: the last guild addon check
    #[serde(default)]
    pub char_ups: std::collections::HashMap<String, LastRun>, // up.rs: per "Name-Realm" the last export upload (UI Characters screen)
}

/// Read schedule of one question (from its strip): the addon reads slot `ib` at game time `ts` + reads[0] s, and so on.
/// `reads` empty: the old inbox::READS (no `rs` in the strip, or an old state file).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Ask {
    pub id: String,
    pub ib: u8,
    pub ts: u64,
    #[serde(default)]
    pub reads: Vec<u64>,
}

/// Where everything lives. `TORPORSYNC_HOME` puts all of it under one folder (tests, portable use).
#[derive(Clone, Debug)]
pub struct Dirs {
    pub config: PathBuf,
    pub data: PathBuf,
}

impl Dirs {
    pub fn system() -> Result<Dirs> {
        if let Some(h) = std::env::var_os("TORPORSYNC_HOME") {
            return Ok(Dirs::under(Path::new(&h)));
        }
        Ok(Dirs {
            config: dirs::config_dir().context("no config dir")?.join("torporsync"),
            data: dirs::data_dir().context("no data dir")?.join("torporsync"),
        })
    }
    pub fn under(p: &Path) -> Dirs {
        Dirs { config: p.join("config"), data: p.join("data") }
    }
    pub fn load(&self) -> Config {
        let mut c: Config = fs::read_to_string(self.config.join("config.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        c.wow = c.wow.filter(|w| !crate::discover::other_flavour(w)); // up to 0.6.4 a _retail_ folder could be saved: as if none was chosen yet
        c
    }
    pub fn save(&self, c: &Config) -> Result<()> {
        fs::create_dir_all(&self.config)?;
        crate::fsx::write_atomic(&self.config.join("config.json"), serde_json::to_string_pretty(c)?.as_bytes())
    }
    /// Read-modify-write config.json under one process-wide lock: the window and the sync threads both change it. -> the saved config
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) -> Result<Config> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = self.load();
        f(&mut c);
        self.save(&c)?;
        Ok(c)
    }
    pub fn load_state(&self) -> State {
        fs::read_to_string(self.data.join("state.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
    }
    pub fn save_state(&self, s: &State) -> Result<()> {
        fs::create_dir_all(&self.data)?;
        crate::fsx::write_atomic(&self.data.join("state.json"), serde_json::to_string(s)?.as_bytes())
    }
    /// Read-modify-write state.json under one process-wide lock (the upload and answer threads all touch it).
    pub fn update_state<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut st = self.load_state();
        let r = f(&mut st);
        self.save_state(&st)?;
        Ok(r)
    }
    /// One line to torporsync.log (truncated when over 1 MiB). Callers never pass tokens or export contents.
    pub fn log(&self, msg: &str) {
        eprintln!("{msg}");
        let f = self.data.join("torporsync.log");
        let _ = fs::create_dir_all(&self.data);
        if fs::metadata(&f).map(|m| m.len() > 1 << 20).unwrap_or(false) {
            let _ = fs::remove_file(&f);
        }
        if let Ok(mut h) = fs::OpenOptions::new().create(true).append(true).open(f) {
            let _ = writeln!(h, "{} {msg}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0));
        }
    }
    /// F336 config backups (backup.rs), this computer only
    pub fn backups(&self) -> PathBuf {
        self.data.join("backups")
    }
    pub fn api(&self) -> String {
        std::env::var("TORPORSYNC_API").ok().or(self.load().api).unwrap_or(DEFAULT_API.into()).trim_end_matches('/').to_string()
    }
    // ponytail: the fallback file is 0600 plain text, not encrypted; add a machine-bound key if a keyring-less box matters.
    pub fn token_set(&self, tok: &str) -> Result<()> {
        if !self.no_keyring() && keyring::Entry::new("torporsync", "token").and_then(|e| e.set_password(tok)).is_ok() {
            let _ = fs::remove_file(self.data.join("token"));
            return Ok(());
        }
        fs::create_dir_all(&self.data)?;
        let f = self.data.join("token");
        // created 0600 from the start (a chmod after the write leaves a window where the token is world-readable)
        let tmp = crate::fsx::sibling(&f, ".tmp");
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        o.open(&tmp)?.write_all(tok.as_bytes())?;
        fs::rename(&tmp, &f)?;
        Ok(())
    }
    pub fn token_get(&self) -> Option<String> {
        if !self.no_keyring() && let Ok(p) = keyring::Entry::new("torporsync", "token").and_then(|e| e.get_password()) {
            return Some(p);
        }
        fs::read_to_string(self.data.join("token")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
    pub fn token_clear(&self) {
        if !self.no_keyring() && let Ok(e) = keyring::Entry::new("torporsync", "token") {
            let _ = e.delete_credential();
        }
        let _ = fs::remove_file(self.data.join("token"));
    }
    fn no_keyring(&self) -> bool {
        std::env::var_os("TORPORSYNC_NO_KEYRING").is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn token_file_roundtrip_and_config() {
        // SAFETY: only this test touches the variable
        unsafe { std::env::set_var("TORPORSYNC_NO_KEYRING", "1") };
        let t = tempfile::tempdir().unwrap();
        let d = Dirs::under(t.path());
        assert_eq!(d.token_get(), None);
        d.token_set("abc").unwrap();
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(t.path().join("data/token")).unwrap().permissions()) & 0o777, 0o600);
        assert_eq!(d.token_get().as_deref(), Some("abc"));
        d.token_clear();
        assert_eq!(d.token_get(), None);
        let c = Config { wow: Some("/x/ü".into()), ..Default::default() };
        d.save(&c).unwrap();
        assert_eq!(d.load().wow, c.wow);
        // the window and the sync threads change it at the same time
        std::thread::scope(|s| for i in 0..8 { let d = &d; s.spawn(move || d.update_config(|c| c.skip_chars.push(i.to_string())).unwrap()); });
        assert_eq!((d.load().skip_chars.len(), d.load().wow), (8, c.wow));
    }
}
