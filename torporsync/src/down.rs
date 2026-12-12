//! Down-sync: the members-only TorporSim_Guild addon, replaced atomically only when the site's build changed.
use crate::{api::{self, Api}, config::Dirs, fsx, inbox};
use anyhow::{Context, Result, bail};
use std::{fs, io::{Cursor, Read}, path::Path, time::Duration};

pub const ADDON: &str = "TorporSim_Guild";

/// Unpack a zip into `dest`, dropping a leading `TorporSim_Guild/` folder if the zip has one. Refuses paths that escape `dest`.
pub fn extract(bytes: &[u8], dest: &Path) -> Result<usize> {
    let mut z = zip::ZipArchive::new(Cursor::new(bytes)).context("not a zip")?;
    fs::create_dir_all(dest)?;
    let (mut n, mut total) = (0, 0u64);
    if z.len() > 5000 {
        bail!("zip has too many entries");
    }
    for i in 0..z.len() {
        let mut f = z.by_index(i)?;
        let Some(name) = f.enclosed_name() else { bail!("unsafe path in zip") };
        let rel = name.strip_prefix(ADDON).unwrap_or(&name).to_path_buf();
        if rel.as_os_str().is_empty() {
            continue;
        }
        let out = dest.join(rel);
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
    Ok(n)
}

/// true when a new build was installed
pub fn sync_guild(api: &Api, dirs: &Dirs, addons: &Path, delays: &[Duration]) -> Result<bool> {
    let build = api::retry(delays, || api.guild_version())?;
    let mut cfg = dirs.load();
    let target = addons.join(ADDON);
    if cfg.guild_build.as_deref() == Some(&build) && target.is_dir() {
        return Ok(false);
    }
    let bytes = api::retry(delays, || api.guild_zip())?;
    let tmp = fsx::sibling(&target, ".new");
    let _ = fs::remove_dir_all(&tmp);
    let r = extract(&bytes, &tmp).and_then(|_| fsx::replace_dir(&tmp, &target));
    if r.is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    r?;
    inbox::write_sync(addons, &[])?; // the replace dropped the syncer flag file
    if let Err(e) = crate::prices::restore(dirs, addons) { dirs.log(&format!("price master restore: {e}")) } // and the price master (next 6-hourly fetch retries)
    if let Err(e) = crate::wants::restore(dirs, addons) { dirs.log(&format!("guild wants restore: {e}")) } // and the guild's wants
    cfg.guild_build = Some(build);
    dirs.save(&cfg)?;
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
        let z = make_zip(&[("TorporSim_Guild/TorporSim_Guild.toc", "t"), ("TorporSim_Guild/Data/a.lua", "a")]);
        assert_eq!(extract(&z, &t.path().join("o")).unwrap(), 2);
        assert!(t.path().join("o/Data/a.lua").is_file());
        assert!(extract(&make_zip(&[("../evil.lua", "x")]), &t.path().join("p")).is_err());
        assert!(!t.path().join("evil.lua").exists());
        assert!(extract(b"nope", &t.path().join("q")).is_err());
    }
}
