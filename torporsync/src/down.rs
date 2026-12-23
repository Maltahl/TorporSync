//! Down-sync: the members-only guild zip (TorporSim, TorporSim_Data, TorporSim_Guild), each addon folder replaced atomically only when the site's build changed.
use crate::{api::{self, Api}, config::Dirs, fsx, inbox};
use anyhow::{Context, Result, bail};
use std::{fs, io::{Cursor, Read}, path::{Component, Path, PathBuf}};
use std::time::Duration;

pub const ADDON: &str = "TorporSim_Guild";
/// The only top-level folders the guild zip may carry (tools/build-guild-addon.mjs); each goes to AddOns/<folder>.
pub const FOLDERS: [&str; 3] = ["TorporSim", "TorporSim_Data", ADDON];
/// Folders 0.3.0/0.4.0 unpacked inside TorporSim_Guild, where WoW never loads them.
const NESTED: [&str; 2] = ["TorporSim", "TorporSim_Data"];

/// Unpack the zip into `<addons>/<folder>.new`, one per top-level folder, and return those folders.
/// Layouts: every entry under one of FOLDERS, or (older guild-only zips) no entry under any of them: all of it is TorporSim_Guild.
/// A mix, any other top-level folder, or a path that escapes is refused, and nothing staged is left behind.
pub fn extract(bytes: &[u8], addons: &Path) -> Result<Vec<&'static str>> {
    let r = unpack(bytes, addons);
    if r.is_err() {
        for f in FOLDERS {
            let _ = fs::remove_dir_all(fsx::sibling(&addons.join(f), ".new"));
        }
    }
    r
}

fn unpack(bytes: &[u8], addons: &Path) -> Result<Vec<&'static str>> {
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).context("not a zip")?;
    if z.len() > 5000 {
        bail!("zip has too many entries");
    }
    let mut names = vec![];
    for i in 0..z.len() {
        let f = z.by_index(i)?;
        let Some(name) = f.enclosed_name().filter(|n| n.components().all(|c| matches!(c, Component::Normal(_)))) else { bail!("unsafe path in zip") };
        let top = FOLDERS.iter().find(|d| name.starts_with(d)).copied();
        names.push((top, name));
    }
    let foldered = names.iter().any(|n| n.0.is_some());
    if foldered && names.iter().any(|n| n.0.is_none()) {
        bail!("zip has a top-level entry that is not one of {FOLDERS:?}");
    }
    let mut used: Vec<&'static str> = vec![];
    for top in names.iter().map(|n| n.0.unwrap_or(ADDON)) {
        if !used.contains(&top) {
            let tmp = fsx::sibling(&addons.join(top), ".new");
            let _ = fs::remove_dir_all(&tmp);
            fs::create_dir_all(&tmp)?;
            used.push(top);
        }
    }
    let (mut n, mut total) = (0, 0u64);
    for (i, (top, name)) in names.into_iter().enumerate() {
        let rel: PathBuf = match top {
            Some(t) => name.strip_prefix(t)?.to_path_buf(),
            None => name,
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = fsx::sibling(&addons.join(top.unwrap_or(ADDON)), ".new").join(rel);
        let mut f = z.by_index(i)?;
        if f.is_dir() {
            fs::create_dir_all(&out)?;
        } else {
            fs::create_dir_all(out.parent().unwrap())?;
            let mut buf = vec![];
            f.by_ref().take(64 << 20).read_to_end(&mut buf)?;
            total += buf.len() as u64;
            if total > 256 << 20 {
                bail!("zip unpacks to more than 256 MB");
            }
            fs::write(&out, buf)?;
            n += 1;
        }
    }
    if n == 0 {
        bail!("empty zip");
    }
    Ok(used)
}

/// true when a new build was installed
pub fn sync_guild(api: &Api, dirs: &Dirs, addons: &Path, delays: &[Duration]) -> Result<bool> {
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(()); // the loop, "Sync now" and "Update guild addon now" unpack into the same <folder>.new: the second one waits, then finds the build installed
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let build = api::retry(delays, || api.guild_version())?;
    let target = addons.join(ADDON);
    let nested = NESTED.iter().any(|d| target.join(d).exists());
    if dirs.load().guild_build.as_deref() == Some(&build) && target.is_dir() && !nested {
        return Ok(false);
    }
    let bytes = api::retry(delays, || api.guild_zip())?;
    let folders = extract(&bytes, addons)?;
    // replace_dir wipes the old folder and TorporSim_Guild/Sync.lua goes with it (the syncer flag with its
    // unread acks and kept updates/lists/me). Keep a copy so write_sync merges it back instead of the
    // flag file starting empty and the next up-cycle re-relaying acked answers.
    let old_sync = fs::read(target.join("Sync.lua")).ok();
    for (i, f) in folders.iter().enumerate() {
        let dest = addons.join(f);
        if let Err(e) = fsx::replace_dir(&fsx::sibling(&dest, ".new"), &dest) {
            for g in &folders[i..] {
                let _ = fs::remove_dir_all(fsx::sibling(&addons.join(g), ".new"));
            }
            // a folder after TorporSim_Guild failed: its replace already wiped the acks. Writing the
            // read-back copy is a no-op when the guild folder survived or was renamed back by replace_dir.
            if let Some(t) = &old_sync {
                let _ = fs::write(target.join("Sync.lua"), t);
            }
            bail!("{f} could not be replaced, close the game if it is open: {e}");
        }
    }
    // what 0.3.0/0.4.0 nested inside TorporSim_Guild (also in its backup) is dead weight WoW never loads
    for d in [target.clone(), fsx::sibling(&target, ".bak")] {
        for n in NESTED {
            let _ = fs::remove_dir_all(d.join(n));
        }
    }
    if let Some(t) = old_sync {
        let _ = fs::write(target.join("Sync.lua"), t); // the acks ride the replace back into write_sync's merge
    }
    inbox::write_sync(addons, &[])?; // the replace dropped the syncer flag file
    if let Err(e) = crate::prices::restore(dirs, addons) { dirs.log(&format!("price master restore: {e}")) } // and the price master (next 6-hourly fetch retries)
    if let Err(e) = crate::wants::restore(dirs, addons) { dirs.log(&format!("guild wants restore: {e}")) } // and the guild's wants
    if let Err(e) = crate::dues::restore(dirs, addons) { dirs.log(&format!("guild dues restore: {e}")) } // and my dues (17E)
    if let Err(e) = crate::lfg::restore(dirs, addons) { dirs.log(&format!("guild lfg restore: {e}")) } // and the downloaded guild LFG cards
    if let Err(e) = crate::ratings::restore(dirs, addons) { dirs.log(&format!("guild ratings restore: {e}")) } // and the guild's rating totals
    dirs.update_config(|c| c.guild_build = Some(build))?; // read again: the player may have changed a setting during the download
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn make_zip(files: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
        let mut w = zip::ZipWriter::new(Cursor::new(vec![]));
        for (n, c) in files {
            w.start_file(*n, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(c.as_bytes()).unwrap();
        }
        w.finish().unwrap().into_inner()
    }
    #[test]
    fn extract_strips_prefix_and_rejects_escape() {
        let t = tempfile::tempdir().unwrap();
        let g = |d: &str| t.path().join(d).join("TorporSim_Guild.new");
        let z = make_zip(&[("TorporSim_Guild/TorporSim_Guild.toc", "t"), ("TorporSim_Guild/Data/a.lua", "a")]);
        assert_eq!(extract(&z, &t.path().join("o")).unwrap(), vec![ADDON]);
        assert!(g("o").join("Data/a.lua").is_file());
        // an old guild-only zip with the files at its root
        assert_eq!(extract(&make_zip(&[("TorporSim_Guild.toc", "t"), ("Data/a.lua", "a")]), &t.path().join("r")).unwrap(), vec![ADDON]);
        assert!(g("r").join("Data/a.lua").is_file());
        assert!(extract(&make_zip(&[("../evil.lua", "x")]), &t.path().join("p")).is_err());
        assert!(!t.path().join("evil.lua").exists());
        assert!(extract(b"nope", &t.path().join("q")).is_err());
    }
    #[test]
    fn extract_splits_the_three_addon_folders() {
        let t = tempfile::tempdir().unwrap();
        let z = make_zip(&[("TorporSim/TorporSim.toc", "m"), ("TorporSim/Voice/slot01.ogg", "o"), ("TorporSim_Data/TorporSim_Data.toc", "d"), ("TorporSim_Guild/TorporSim_Guild.toc", "g")]);
        assert_eq!(extract(&z, t.path()).unwrap(), vec!["TorporSim", "TorporSim_Data", ADDON]);
        assert_eq!(fs::read_to_string(t.path().join("TorporSim.new/TorporSim.toc")).unwrap(), "m");
        assert!(t.path().join("TorporSim.new/Voice/slot01.ogg").is_file());
        assert!(t.path().join("TorporSim_Data.new/TorporSim_Data.toc").is_file());
        assert!(t.path().join("TorporSim_Guild.new/TorporSim_Guild.toc").is_file());
        assert!(!t.path().join("TorporSim_Guild.new/TorporSim").exists());
        // a folder that is not ours (or a guild-root file next to the folders) is refused and nothing stays staged
        for bad in [vec![("TorporSim/a.lua", "a"), ("Evil/Evil.toc", "x")], vec![("TorporSim/a.lua", "a"), ("loose.lua", "x")], vec![("TorporSimX/a.lua", "a"), ("TorporSim/b.lua", "b")]] {
            let d = tempfile::tempdir().unwrap();
            assert!(extract(&make_zip(&bad), d.path()).is_err(), "{bad:?}");
            assert_eq!(fs::read_dir(d.path()).unwrap().count(), 0, "{bad:?}");
        }
    }
}
