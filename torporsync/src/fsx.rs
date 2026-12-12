//! Atomic file and folder replacement.
use anyhow::{Context, Result};
use std::{fs, path::{Path, PathBuf}};

pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    let tmp = sibling(path, ".tmp");
    fs::write(&tmp, data).with_context(|| format!("write {}", tmp.display()))?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

pub fn sibling(p: &Path, suffix: &str) -> PathBuf {
    let mut n = p.file_name().unwrap_or_default().to_os_string();
    n.push(suffix);
    p.with_file_name(n)
}

/// Swap folder `new` in as `target`, keeping the previous `target` as `<target>.bak` (one backup). On failure the old folder is put back.
pub fn replace_dir(new: &Path, target: &Path) -> Result<()> {
    let bak = sibling(target, ".bak");
    if bak.exists() {
        fs::remove_dir_all(&bak)?;
    }
    let had = target.exists();
    if had {
        fs::rename(target, &bak).context("move old folder aside")?;
    }
    if let Err(e) = fs::rename(new, target) {
        if had {
            let _ = fs::rename(&bak, target);
        }
        return Err(e).context("move new folder in");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replace_keeps_one_backup() {
        let t = tempfile::tempdir().unwrap();
        let (tgt, n1, n2) = (t.path().join("G"), t.path().join("n1"), t.path().join("n2"));
        for (d, v) in [(&tgt, "old"), (&n1, "one"), (&n2, "two")] {
            fs::create_dir(d).unwrap();
            fs::write(d.join("f"), v).unwrap();
        }
        replace_dir(&n1, &tgt).unwrap();
        assert_eq!(fs::read_to_string(tgt.join("f")).unwrap(), "one");
        assert_eq!(fs::read_to_string(sibling(&tgt, ".bak").join("f")).unwrap(), "old");
        replace_dir(&n2, &tgt).unwrap();
        assert_eq!(fs::read_to_string(tgt.join("f")).unwrap(), "two");
        assert_eq!(fs::read_to_string(sibling(&tgt, ".bak").join("f")).unwrap(), "one");
        // missing source: target untouched
        assert!(replace_dir(&t.path().join("nope"), &tgt).is_err());
        assert_eq!(fs::read_to_string(tgt.join("f")).unwrap(), "two");
        write_atomic(&t.path().join("a.txt"), b"x").unwrap();
        write_atomic(&t.path().join("a.txt"), b"y").unwrap();
        assert_eq!(fs::read_to_string(t.path().join("a.txt")).unwrap(), "y");
    }
}
