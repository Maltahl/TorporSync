//! Find the WoW: Forever flavour folder (`_forever_`, the one with Interface/AddOns).
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Os {
    Windows,
    Mac,
    Linux,
}

pub fn this_os() -> Os {
    if cfg!(windows) { Os::Windows } else if cfg!(target_os = "macos") { Os::Mac } else { Os::Linux }
}

/// Everything the lookup needs from the machine, so tests can fake it.
#[derive(Default, Clone)]
pub struct Env {
    pub home: PathBuf,
    pub program_files: Vec<PathBuf>, // Windows: C:\Program Files (x86), C:\Program Files, other drives
    pub registry: Vec<PathBuf>,      // Windows: Blizzard "World of Warcraft" InstallPath values
    pub wineprefix: Option<PathBuf>,
}

impl Env {
    pub fn system() -> Env {
        Env {
            home: dirs::home_dir().unwrap_or_default(),
            program_files: ["ProgramFiles(x86)", "ProgramFiles", "ProgramW6432"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect(),
            registry: registry_paths(),
            wineprefix: std::env::var_os("WINEPREFIX").map(PathBuf::from),
        }
    }
}

#[cfg(windows)]
fn registry_paths() -> Vec<PathBuf> {
    use winreg::{RegKey, enums::*};
    let mut out = vec![];
    for (hive, sub) in [
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node\Blizzard Entertainment\World of Warcraft"),
        (HKEY_LOCAL_MACHINE, r"SOFTWARE\Blizzard Entertainment\World of Warcraft"),
        (HKEY_CURRENT_USER, r"SOFTWARE\Blizzard Entertainment\World of Warcraft"),
    ] {
        if let Ok(k) = RegKey::predef(hive).open_subkey(sub)
            && let Ok(v) = k.get_value::<String, _>("InstallPath")
        {
            out.push(PathBuf::from(v));
        }
    }
    out
}
#[cfg(not(windows))]
fn registry_paths() -> Vec<PathBuf> {
    vec![]
}

fn children(d: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(d).map(|r| r.filter_map(|e| e.ok()).map(|e| e.path()).collect()).unwrap_or_default();
    v.sort();
    v
}

/// Candidate install roots (not yet checked), best first.
pub fn candidates(os: Os, env: &Env) -> Vec<PathBuf> {
    let wow = "World of Warcraft";
    let mut out: Vec<PathBuf> = vec![];
    match os {
        Os::Windows => {
            for r in &env.registry {
                out.push(r.clone());
                // InstallPath often names a flavour folder (…\World of Warcraft\_retail_\): also try its parent
                if r.file_name().map(|n| n.to_string_lossy().starts_with('_')).unwrap_or(false)
                    && let Some(p) = r.parent()
                {
                    out.push(p.to_path_buf());
                }
            }
            for pf in &env.program_files {
                out.push(pf.join(wow));
            }
            for d in ["C:\\Program Files (x86)", "C:\\Program Files", "D:\\Games", "D:\\Program Files (x86)", "D:\\Program Files"] {
                out.push(Path::new(d).join(wow));
            }
        }
        Os::Mac => {
            out.push(Path::new("/Applications").join(wow));
            out.push(env.home.join("Applications").join(wow));
        }
        Os::Linux => {
            let mut drives: Vec<PathBuf> = vec![];
            if let Some(w) = &env.wineprefix {
                drives.push(w.join("drive_c"));
            }
            drives.push(env.home.join(".wine/drive_c"));
            for base in [
                "Games", // Lutris, Heroic, manual prefixes (e.g. ~/Games/battlenet)
                ".local/share/wineprefixes",
                ".local/share/lutris/prefixes",
                ".local/share/bottles/bottles",
                ".var/app/com.usebottles.bottles/data/bottles/bottles",
                ".var/app/net.lutris.Lutris/data/lutris/prefixes",
                ".local/share/Steam/steamapps/compatdata",
                ".steam/steam/steamapps/compatdata",
                ".var/app/com.valvesoftware.Steam/data/Steam/steamapps/compatdata",
            ] {
                for c in children(&env.home.join(base)) {
                    drives.push(c.join("drive_c"));
                    drives.push(c.join("pfx/drive_c"));
                }
            }
            for d in drives {
                out.push(d.join("Program Files (x86)").join(wow));
                out.push(d.join("Program Files").join(wow));
            }
        }
    }
    out
}

/// A folder is "the flavour folder" when it has Interface/AddOns; accepts the flavour folder itself or the WoW root above it.
pub fn resolve(p: &Path) -> Option<PathBuf> {
    [p.to_path_buf(), p.join("_forever_")].into_iter().find(|c| c.join("Interface").join("AddOns").is_dir())
}

pub fn find(os: Os, env: &Env) -> Option<PathBuf> {
    candidates(os, env).iter().find_map(|c| resolve(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn tree(root: &Path, rel: &str) -> PathBuf {
        let p = root.join(rel);
        fs::create_dir_all(p.join("_forever_/Interface/AddOns")).unwrap();
        p.join("_forever_")
    }

    #[test]
    fn per_os_fake_trees() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        // Linux: the owner's battlenet prefix, incl. a space and parens
        let lin = tree(r, "home/Games/battlenet/drive_c/Program Files (x86)/World of Warcraft");
        let env = Env { home: r.join("home"), ..Default::default() };
        assert_eq!(find(Os::Linux, &env), Some(lin));
        // Linux: Bottles + Steam compatdata
        let b = tree(r, "h2/.local/share/bottles/bottles/WoW/drive_c/Program Files/World of Warcraft");
        assert_eq!(find(Os::Linux, &Env { home: r.join("h2"), ..Default::default() }), Some(b));
        let s = tree(r, "h3/.local/share/Steam/steamapps/compatdata/123/pfx/drive_c/Program Files (x86)/World of Warcraft");
        assert_eq!(find(Os::Linux, &Env { home: r.join("h3"), ..Default::default() }), Some(s));
        // WINEPREFIX
        let w = tree(r, "wp/drive_c/Program Files (x86)/World of Warcraft");
        assert_eq!(find(Os::Linux, &Env { home: r.join("none"), wineprefix: Some(r.join("wp")), ..Default::default() }), Some(w));
        // Windows: registry value naming a flavour folder with a trailing separator, non-ASCII user
        let win = tree(r, "C/Spil/Brugere/Søren/World of Warcraft");
        let reg = win.parent().unwrap().join("_retail_");
        let e = Env { registry: vec![reg], ..Default::default() };
        assert_eq!(find(Os::Windows, &e), Some(win));
        let pf = tree(r, "PF/World of Warcraft");
        assert_eq!(find(Os::Windows, &Env { program_files: vec![r.join("PF")], ..Default::default() }), Some(pf));
        // macOS candidate list
        assert_eq!(candidates(Os::Mac, &Env::default())[0], Path::new("/Applications/World of Warcraft"));
        // a classic-only install (no _forever_/AddOns) is not accepted
        fs::create_dir_all(r.join("cl/World of Warcraft/_classic_era_/Interface/AddOns")).unwrap();
        assert_eq!(find(Os::Windows, &Env { program_files: vec![r.join("cl")], ..Default::default() }), None);
        // --wow override: root or flavour folder both resolve
        assert_eq!(resolve(&r.join("PF/World of Warcraft")), resolve(&r.join("PF/World of Warcraft/_forever_")));
        assert!(resolve(&r.join("nowhere")).is_none());
    }
}
