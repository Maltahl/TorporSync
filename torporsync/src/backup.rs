//! F336 config backup: local copies of WTF SavedVariables (TorporSim + addons the player picks), taken and restored only while
//! WoW is closed (the game reads them at login and writes them at logout/reload, so a copy made while it runs can be stale and a
//! restore would be overwritten). Snapshots live in `<data>/backups/<unix secs>/` mirroring the paths under WTF; the newest KEEP
//! stay. Nothing here goes over the network.
use anyhow::{Context, Result, anyhow, bail};
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}, process::Command};

pub const KEEP: usize = 10;
pub const DEFAULT: &str = "TorporSim";

const CLOSED: &str = "close World of Warcraft first: the game rewrites these files when you log out, so backup and restore run only while it is closed";

/// An addon name as it appears in `SavedVariables/<name>.lua`: letters, digits, `_ - .`, not starting with a dot (no paths).
pub fn valid_name(a: &str) -> bool {
    !a.is_empty() && !a.starts_with('.') && a.chars().all(|c| c.is_ascii_alphanumeric() || "_-.".contains(c))
}

fn dirs_in(d: &Path) -> Vec<PathBuf> {
    fs::read_dir(d).map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default()
}

/// The picked addons' SavedVariables under a WTF folder (or a snapshot of one): path relative to it -> bytes.
/// Account files `Account/<A>/SavedVariables/<addon>.lua` and per character `Account/<A>/<realm>/<char>/SavedVariables/<addon>.lua`.
pub fn files(wtf: &Path, addons: &[String]) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut sv = vec![];
    for acc in dirs_in(&wtf.join("Account")) {
        sv.push(acc.join("SavedVariables"));
        for realm in dirs_in(&acc) {
            sv.extend(dirs_in(&realm).into_iter().map(|ch| ch.join("SavedVariables")));
        }
    }
    let mut out = BTreeMap::new();
    for d in sv {
        for a in addons.iter().filter(|a| valid_name(a)) {
            let p = d.join(format!("{a}.lua"));
            if let (Ok(b), Ok(rel)) = (fs::read(&p), p.strip_prefix(wtf)) {
                out.insert(rel.to_path_buf(), b);
            }
        }
    }
    out
}

/// Every file of a snapshot, path relative to it -> bytes.
fn walk(dir: &Path, base: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result<()> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            walk(&p, base, out)?;
        } else {
            out.insert(p.strip_prefix(base)?.to_path_buf(), fs::read(&p)?);
        }
    }
    Ok(())
}

/// Snapshot ids (unix seconds), newest first. Half-written `<id>.tmp` folders are not snapshots.
fn ids(root: &Path) -> Vec<u64> {
    let mut v: Vec<u64> = dirs_in(root).iter().filter_map(|p| p.file_name()?.to_str()?.parse().ok()).collect();
    v.sort_unstable_by(|a, b| b.cmp(a));
    v
}

/// Copy the picked addons' SavedVariables into a new snapshot and drop all but the newest KEEP.
/// -> the new id, or None when there is nothing to copy or nothing changed since the newest snapshot.
pub fn snapshot(wow: &Path, root: &Path, addons: &[String], now: u64, running: bool) -> Result<Option<String>> {
    if running {
        bail!(CLOSED);
    }
    let cur = files(&wow.join("WTF"), addons);
    let known = ids(root);
    if cur.is_empty() || known.first().is_some_and(|n| files(&root.join(n.to_string()), addons) == cur) {
        return Ok(None);
    }
    let id = known.first().map_or(now, |&n| now.max(n + 1));
    let tmp = root.join(format!("{id}.tmp"));
    if tmp.exists() {
        fs::remove_dir_all(&tmp)?;
    }
    for (rel, b) in &cur {
        let p = tmp.join(rel);
        fs::create_dir_all(p.parent().unwrap_or(&tmp))?;
        fs::write(&p, b).with_context(|| format!("write {}", p.display()))?;
    }
    fs::rename(&tmp, root.join(id.to_string())).context("finish the snapshot")?;
    for old in ids(root).into_iter().skip(KEEP) {
        let _ = fs::remove_dir_all(root.join(old.to_string()));
    }
    Ok(Some(id.to_string()))
}

/// (id, number of files), newest first.
pub fn list(root: &Path) -> Vec<(String, usize)> {
    ids(root)
        .into_iter()
        .map(|n| (n.to_string(), read_snap(root, &n.to_string()).map(|m| m.len()).unwrap_or(0)))
        .collect()
}

/// The files of snapshot `id` (only ids `list` gives), relative to WTF -> bytes.
fn read_snap(root: &Path, id: &str) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let snap = root.join(id.parse::<u64>().map_err(|_| anyhow!("no backup {id}"))?.to_string());
    if !snap.is_dir() {
        bail!("no backup {id}");
    }
    let mut m = BTreeMap::new();
    walk(&snap, &snap, &mut m)?;
    Ok(m)
}

/// The files a restore of `id` would write, relative to WTF.
pub fn contents(root: &Path, id: &str) -> Result<Vec<PathBuf>> {
    Ok(read_snap(root, id)?.into_keys().collect())
}

/// Write snapshot `id` back under WTF (files the snapshot does not hold stay as they are). The files it replaces are snapshotted
/// first, so a restore can itself be undone. -> number of files written.
pub fn restore(wow: &Path, root: &Path, id: &str, now: u64, running: bool) -> Result<usize> {
    if running {
        bail!(CLOSED);
    }
    let saved = read_snap(root, id)?; // in memory before the undo snapshot can rotate this one out
    let mut addons: Vec<String> = saved.keys().filter_map(|p| Some(p.file_stem()?.to_str()?.to_string())).collect();
    addons.sort();
    addons.dedup();
    snapshot(wow, root, &addons, now, false)?;
    let wtf = wow.join("WTF");
    for (rel, b) in &saved {
        let p = wtf.join(rel);
        fs::create_dir_all(p.parent().unwrap_or(&wtf))?;
        crate::fsx::write_atomic(&p, b)?;
    }
    Ok(saved.len())
}

/// "YYYY-MM-DD HH:MM UTC" of a snapshot id (unix seconds).
pub fn when(id: &str) -> String {
    let t: i64 = id.parse().unwrap_or(0);
    let (z, secs) = (t.div_euclid(86400) + 719468, t.rem_euclid(86400)); // days to civil date (H. Hinnant)
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02} UTC", secs / 3600, secs % 3600 / 60)
}

/// TorporSim first, then the player's picks (valid names, no repeats).
pub fn picked(extra: &[String]) -> Vec<String> {
    let mut v = vec![DEFAULT.to_string()];
    for a in extra {
        if valid_name(a) && !v.contains(a) {
            v.push(a.clone());
        }
    }
    v
}

/// A process name (or path) of the game client: Windows/Wine `Wow*.exe`, the Mac app `World of Warcraft`.
/// ponytail: name list, not the real Forever exe name; add it here if Forever ships another one.
pub fn is_wow(name: &str) -> bool {
    let n = name.trim().rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase();
    let b = n.strip_suffix(".exe").unwrap_or(&n);
    ["wow", "wowt", "wowb"].contains(&b) || ["wow-", "wowclassic", "wowforever", "world of warcraft"].iter().any(|p| b.starts_with(p))
}

/// Is the game running on this computer? (Windows `tasklist`, else `ps`.) Err when neither can be asked.
pub fn game_running() -> Result<bool> {
    let out = if cfg!(windows) {
        Command::new("tasklist").args(["/fo", "csv", "/nh"]).output()
    } else {
        Command::new("ps").args(["-A", "-o", "comm="]).output()
    };
    let out = out.ok().filter(|o| o.status.success()).ok_or_else(|| anyhow!("cannot tell whether WoW is running (ps/tasklist failed)"))?;
    // tasklist: "Wow.exe","1234",... ; ps: one name or path per line
    Ok(String::from_utf8_lossy(&out.stdout).lines().any(|l| is_wow(l.trim().trim_start_matches('"').split('"').next().unwrap_or(""))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    /// fake WTF tree: account files, a per-character file, an addon nobody picked, a .bak the game makes
    fn fake_wow(t: &Path) -> PathBuf {
        let w = t.join("_forever_");
        let acc = w.join("WTF/Account/FREJ/SavedVariables");
        put(&acc.join("TorporSim.lua"), "TorporSimDB = {v=1}");
        put(&acc.join("Bagnon.lua"), "BagnonDB = {}");
        put(&acc.join("Other.lua"), "OtherDB = {}");
        put(&acc.join("TorporSim.lua.bak"), "old");
        put(&w.join("WTF/Account/FREJ/EU PvP/Maltahl/SavedVariables/TorporSim.lua"), "TorporSimCharDB = {}");
        put(&w.join("WTF/Config.wtf"), "SET x 1");
        w
    }
    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn snapshot_takes_only_picked_addons_and_never_while_wow_runs() {
        let t = tempfile::tempdir().unwrap();
        let (w, root) = (fake_wow(t.path()), t.path().join("backups"));
        assert!(snapshot(&w, &root, &names(&["TorporSim"]), 100, true).is_err(), "game running: no snapshot");
        assert!(list(&root).is_empty());
        let id = snapshot(&w, &root, &names(&["TorporSim", "Bagnon"]), 100, false).unwrap().unwrap();
        let got: Vec<String> = files(&root.join(&id), &names(&["TorporSim", "Bagnon"])).keys().map(|p| p.display().to_string()).collect();
        assert_eq!(got.len(), 3, "{got:?}");
        let snap = root.join(&id);
        assert!(snap.join("Account/FREJ/SavedVariables/TorporSim.lua").is_file());
        assert!(snap.join("Account/FREJ/SavedVariables/Bagnon.lua").is_file());
        assert!(snap.join("Account/FREJ/EU PvP/Maltahl/SavedVariables/TorporSim.lua").is_file());
        assert!(!snap.join("Account/FREJ/SavedVariables/Other.lua").exists(), "not picked");
        assert!(!snap.join("Account/FREJ/SavedVariables/TorporSim.lua.bak").exists());
        assert_eq!(list(&root), vec![(id, 3)]);
        // nothing changed: no new copy (keeps older versions from rotating out)
        assert_eq!(snapshot(&w, &root, &names(&["TorporSim", "Bagnon"]), 200, false).unwrap(), None);
    }

    #[test]
    fn keeps_the_newest_ten() {
        let t = tempfile::tempdir().unwrap();
        let (w, root) = (fake_wow(t.path()), t.path().join("backups"));
        let f = w.join("WTF/Account/FREJ/SavedVariables/TorporSim.lua");
        for i in 0..13u64 {
            fs::write(&f, format!("TorporSimDB = {{v={i}}}")).unwrap();
            snapshot(&w, &root, &names(&["TorporSim"]), 1000 + i, false).unwrap().unwrap();
        }
        let l = list(&root);
        assert_eq!(l.len(), KEEP);
        assert_eq!(l[0].0, "1012", "newest first");
        assert_eq!(l[KEEP - 1].0, "1003");
        // same second twice: a second folder, not an overwrite
        fs::write(&f, "TorporSimDB = {v=99}").unwrap();
        assert_eq!(snapshot(&w, &root, &names(&["TorporSim"]), 1012, false).unwrap().unwrap(), "1013");
    }

    #[test]
    fn restore_puts_files_back_and_keeps_what_it_replaced() {
        let t = tempfile::tempdir().unwrap();
        let (w, root) = (fake_wow(t.path()), t.path().join("backups"));
        let f = w.join("WTF/Account/FREJ/SavedVariables/TorporSim.lua");
        let id = snapshot(&w, &root, &names(&["TorporSim"]), 100, false).unwrap().unwrap();
        fs::write(&f, "TorporSimDB = {broken=true}").unwrap();
        fs::remove_file(w.join("WTF/Account/FREJ/EU PvP/Maltahl/SavedVariables/TorporSim.lua")).unwrap();
        assert!(restore(&w, &root, &id, 200, true).is_err(), "game running: no restore");
        assert_eq!(fs::read_to_string(&f).unwrap(), "TorporSimDB = {broken=true}");
        assert!(restore(&w, &root, "../../etc", 200, false).is_err(), "only snapshot ids");
        assert!(restore(&w, &root, "999", 200, false).is_err(), "unknown id");
        assert_eq!(restore(&w, &root, &id, 200, false).unwrap(), 2);
        assert_eq!(fs::read_to_string(&f).unwrap(), "TorporSimDB = {v=1}");
        assert!(w.join("WTF/Account/FREJ/EU PvP/Maltahl/SavedVariables/TorporSim.lua").is_file(), "missing file comes back");
        assert_eq!(fs::read_to_string(w.join("WTF/Account/FREJ/SavedVariables/Other.lua")).unwrap(), "OtherDB = {}", "untouched");
        // the state before the restore became a snapshot of its own (undo)
        let l = list(&root);
        assert_eq!(l.len(), 2);
        let undo = root.join(&l[0].0).join("Account/FREJ/SavedVariables/TorporSim.lua");
        assert_eq!(fs::read_to_string(undo).unwrap(), "TorporSimDB = {broken=true}");
    }

    #[test]
    fn addon_names_are_file_names_only() {
        for ok in ["TorporSim", "Bagnon", "Details_Forever", "TSM-Core", "AtlasLoot.Classic"] {
            assert!(valid_name(ok), "{ok}");
        }
        for bad in ["", "..", ".hidden", "a/b", "a\\b", "x y", "../TorporSim"] {
            assert!(!valid_name(bad), "{bad}");
        }
    }

    #[test]
    fn labels_and_picks() {
        assert_eq!(when("1796500000"), "2026-12-05 19:46 UTC");
        assert_eq!(when("951782400"), "2000-02-29 00:00 UTC");
        assert_eq!(picked(&names(&["Bagnon", "TorporSim", "../x"])), names(&["TorporSim", "Bagnon"]));
    }

    #[test]
    fn knows_the_game_process() {
        for yes in ["Wow.exe", "WowClassic.exe", "Wow-64.exe", "WowT.exe", "wow", "World of Warcraft", "/Applications/World of Warcraft/_forever_/World of Warcraft.app/Contents/MacOS/World of Warcraft", "C:\\Games\\WoW\\Wow.exe"] {
            assert!(is_wow(yes), "{yes}");
        }
        for no in ["WowUp.exe", "Battle.net.exe", "Agent.exe", "bash", "wowsim", "torporsync"] {
            assert!(!is_wow(no), "{no}");
        }
    }
}
