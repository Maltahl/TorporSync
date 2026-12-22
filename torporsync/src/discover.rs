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
    pub drives: Vec<PathBuf>, // Windows: the existing drive roots (C:\ .. Z:\)
    pub saved: Option<PathBuf>, // the folder TorporSync remembered (config.wow)
}

/// Where a candidate came from (the UI's source tag).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Saved,
    Registry,
    ProgramFiles,
    Drive,
    Mac,
    Wine,
    Proton,
    Lutris,
    Bottles,
    Heroic,
    Crossover,
}

impl Source {
    pub fn tag(self) -> &'static str {
        match self {
            Source::Saved => "saved",
            Source::Registry => "registry",
            Source::ProgramFiles => "program-files",
            Source::Drive => "drive",
            Source::Mac => "mac",
            Source::Wine => "wine",
            Source::Proton => "proton",
            Source::Lutris => "lutris",
            Source::Bottles => "bottles",
            Source::Heroic => "heroic",
            Source::Crossover => "crossover",
        }
    }
}

impl Env {
    pub fn system() -> Env {
        Env {
            home: dirs::home_dir().unwrap_or_default(),
            program_files: ["ProgramFiles(x86)", "ProgramFiles", "ProgramW6432"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect(),
            registry: registry_paths(),
            wineprefix: std::env::var_os("WINEPREFIX").map(PathBuf::from),
            drives: drive_roots(),
            saved: None,
        }
    }
}

#[cfg(windows)]
fn drive_roots() -> Vec<PathBuf> {
    (b'C'..=b'Z').map(|c| PathBuf::from(format!("{}:\\", c as char))).filter(|p| p.is_dir()).collect()
}
#[cfg(not(windows))]
fn drive_roots() -> Vec<PathBuf> {
    vec![]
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
    candidates_src(os, env).into_iter().map(|c| c.0).collect()
}

fn candidates_src(os: Os, env: &Env) -> Vec<(PathBuf, Source)> {
    let wow = "World of Warcraft";
    let mut out: Vec<(PathBuf, Source)> = vec![];
    if let Some(p) = &env.saved {
        out.push((p.clone(), Source::Saved));
    }
    match os {
        Os::Windows => {
            for r in &env.registry {
                out.push((r.clone(), Source::Registry));
                // InstallPath often names a flavour folder (…\World of Warcraft\_retail_\): also try its parent
                if r.file_name().map(|n| n.to_string_lossy().starts_with('_')).unwrap_or(false)
                    && let Some(p) = r.parent()
                {
                    out.push((p.to_path_buf(), Source::Registry));
                }
            }
            for pf in &env.program_files {
                out.push((pf.join(wow), Source::ProgramFiles));
            }
            for d in &env.drives {
                for sub in ["", "Games", "Program Files (x86)", "Program Files", "Blizzard"] {
                    out.push((d.join(sub).join(wow), Source::Drive));
                }
            }
        }
        Os::Mac => {
            out.push((Path::new("/Applications").join(wow), Source::Mac));
            out.push((env.home.join("Applications").join(wow), Source::Mac));
            for c in children(&env.home.join("Library/Application Support/CrossOver/Bottles")) {
                for pf in ["Program Files (x86)", "Program Files"] {
                    out.push((c.join("drive_c").join(pf).join(wow), Source::Crossover));
                }
            }
        }
        Os::Linux => {
            let mut drives: Vec<(PathBuf, Source)> = vec![];
            if let Some(w) = &env.wineprefix {
                drives.push((w.join("drive_c"), Source::Wine));
            }
            drives.push((env.home.join(".wine/drive_c"), Source::Wine));
            for (base, src) in [
                ("Games/Heroic/Prefixes/default", Source::Heroic),
                (".var/app/com.heroicgameslauncher.hgl/Games/Heroic/Prefixes/default", Source::Heroic),
                ("Games", Source::Wine), // Lutris, manual prefixes (e.g. ~/Games/battlenet)
                (".local/share/wineprefixes", Source::Wine),
                (".local/share/lutris/prefixes", Source::Lutris),
                (".var/app/net.lutris.Lutris/data/lutris/prefixes", Source::Lutris),
                (".local/share/bottles/bottles", Source::Bottles),
                (".var/app/com.usebottles.bottles/data/bottles/bottles", Source::Bottles),
                (".local/share/Steam/steamapps/compatdata", Source::Proton),
                (".steam/steam/steamapps/compatdata", Source::Proton),
                (".var/app/com.valvesoftware.Steam/data/Steam/steamapps/compatdata", Source::Proton),
            ] {
                for c in children(&env.home.join(base)) {
                    drives.push((c.join("drive_c"), src));
                    drives.push((c.join("pfx/drive_c"), src));
                }
            }
            for (d, src) in drives {
                out.push((d.join("Program Files (x86)").join(wow), src));
                out.push((d.join("Program Files").join(wow), src));
            }
        }
    }
    out
}

/// Every candidate that resolves to a flavour folder (see `resolve`), deduplicated by canonical path, the saved folder first.
pub fn find_all(os: Os, env: &Env) -> Vec<(PathBuf, Source)> {
    let mut seen: Vec<PathBuf> = vec![];
    let mut out = vec![];
    for (c, src) in candidates_src(os, env) {
        let Some(r) = resolve(&c) else { continue };
        let canon = std::fs::canonicalize(&r).unwrap_or_else(|_| r.clone());
        if !seen.contains(&canon) {
            seen.push(canon);
            out.push((r, src));
        }
    }
    out
}

/// The folder of another game version: the game names them all alike (`_retail_`, `_classic_era_`, `_ptr_`, ...), only `_forever_` and its test versions are ours.
pub fn other_flavour(p: &Path) -> bool {
    let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    n.len() > 2 && n.starts_with('_') && n.ends_with('_') && !n.starts_with("_forever")
}

/// A folder is "the flavour folder" when it has Interface/AddOns; accepts the flavour folder itself or the WoW root above it, never another game version's.
/// With a `_forever_` inside only that one counts: the root can have an Interface/AddOns of its own from old times, where no game looks any more.
pub fn resolve(p: &Path) -> Option<PathBuf> {
    let inside = p.join("_forever_");
    Some(if inside.is_dir() { inside } else { p.to_path_buf() }).filter(|c| !other_flavour(c) && c.join("Interface").join("AddOns").is_dir())
}

pub fn find(os: Os, env: &Env) -> Option<PathBuf> {
    find_all(os, env).into_iter().next().map(|c| c.0)
}

/// One thing wrong or worth knowing about a folder (UI Game folder screen).
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Problem {
    pub code: &'static str,
    pub level: &'static str, // "error" | "warn" | "info"
    pub text: String,
}

fn problem(code: &'static str, level: &'static str, text: &str) -> Problem {
    Problem { code, level, text: text.into() }
}

const OTHER_FLAVOURS: [&str; 3] = ["_retail_", "_classic_", "_classic_era_"];

/// The leading numbers of a version ("4.26.0-abc" -> [4, 26, 0]).
pub fn version_parts(v: &str) -> Vec<u64> {
    v.rsplit('/').next().unwrap_or(v).trim_start_matches('v').split(|c: char| !c.is_ascii_digit()).take_while(|x| !x.is_empty()).filter_map(|x| x.parse().ok()).take(3).collect()
}

/// `## Version:` of AddOns/TorporSim/TorporSim.toc
pub fn torporsim_version(flavour: &Path) -> Option<String> {
    let toc = std::fs::read_to_string(flavour.join("Interface/AddOns/TorporSim/TorporSim.toc")).ok()?;
    toc.lines().find_map(|l| l.strip_prefix("## Version:")).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Check a folder the player picked or typed: the resolved flavour folder (None when unusable) and what is wrong with it.
/// `guild_build` = the guild addon's build the site offers (for `old_torporsim`), when known.
pub fn validate(path: &Path, guild_build: Option<&str>) -> (Option<PathBuf>, Vec<Problem>) {
    validate_with(path, guild_build, true)
}

/// `validate`; `probe` = also try to create and delete a file in Interface/AddOns (the status poll skips that).
pub fn validate_with(path: &Path, guild_build: Option<&str>, probe: bool) -> (Option<PathBuf>, Vec<Problem>) {
    let mut out = vec![];
    if !path.is_dir() {
        return (None, vec![problem("missing", "error", "That folder does not exist.")]);
    }
    let Some(f) = resolve(path) else {
        if path.ends_with("_forever_") || path.join("_forever_").is_dir() {
            return (None, vec![problem("no_addons", "error", "The _forever_ folder has no Interface/AddOns yet: start the game once and log in, then come back.")]);
        }
        let other = [path.to_path_buf()].into_iter().chain(OTHER_FLAVOURS.iter().map(|o| path.join(o))).find_map(|c| {
            (other_flavour(&c) && c.join("Interface/AddOns").is_dir()).then(|| c.file_name().unwrap_or_default().to_string_lossy().to_string())
        });
        return (None, vec![match other {
            Some(n) => Problem { code: "wrong_flavour", level: "error", text: format!("This is a {n} install, not WoW: Forever.") },
            None => problem("no_addons", "error", "No Interface/AddOns here or in _forever_. Pick the World of Warcraft folder or its _forever_ folder."),
        }]);
    };
    let addons = f.join("Interface").join("AddOns");
    let probe_file = addons.join(format!(".torporsync-probe-{}", std::process::id()));
    if probe && std::fs::write(&probe_file, b"x").and_then(|_| std::fs::remove_file(&probe_file)).is_err() {
        let _ = std::fs::remove_file(&probe_file);
        out.push(problem("not_writable", "error", "TorporSync cannot write to Interface/AddOns (probe file create + delete failed)."));
    }
    if !f.join("WTF/Account").is_dir() {
        out.push(problem("no_wtf", "warn", "No WTF/Account yet: start the game once and log in, then come back."));
    }
    match torporsim_version(&f).or_else(|| addons.join("TorporSim").is_dir().then(String::new)) {
        None => out.push(problem("no_torporsim", "warn", "TorporSim is not installed here. \"Update guild addon now\" installs it.")),
        Some(have) => {
            if let Some(g) = guild_build.map(version_parts).filter(|g| !g.is_empty()) {
                let h = version_parts(&have);
                if !h.is_empty() && h < g {
                    out.push(Problem { code: "old_torporsim", level: "warn", text: format!("TorporSim {have} is older than the guild's {}.", guild_build.unwrap_or_default()) });
                }
            }
        }
    }
    let lossy = f.to_string_lossy();
    if lossy.contains("drive_c") || lossy.contains("compatdata") || lossy.contains("/pfx/") {
        out.push(problem("wine", "info", "Found inside a Wine/Proton prefix."));
    }
    (Some(f), out)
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

    #[test]
    fn the_forever_folder_wins_over_addons_left_beside_it() {
        // the game kept Interface/AddOns in the World of Warcraft folder itself until 2018, and an addon manager can leave one there
        let t = tempfile::tempdir().unwrap();
        let f = tree(t.path(), "World of Warcraft");
        let root = f.parent().unwrap();
        for d in ["Interface/AddOns/Old", "_retail_/Interface/AddOns", "_classic_era_/Interface/AddOns", "_ptr_/Interface/AddOns"] { fs::create_dir_all(root.join(d)).unwrap() }
        assert_eq!((resolve(root), resolve(&f), validate(root, None).0), (Some(f.clone()), Some(f.clone()), Some(f.clone())));
        assert_eq!(find(Os::Linux, &Env { saved: Some(root.into()), ..Default::default() }), Some(f.clone()), "the folder 0.6.4 saved then");
        for d in ["_retail_", "_classic_era_", "_ptr_"] { assert_eq!(resolve(&root.join(d)), None, "{d}") }
        // Forever is installed, but was never started: the old folder is no better then, and nobody is told that this is a _retail_ install
        fs::remove_dir_all(f.join("Interface")).unwrap();
        for p in [root, &f] {
            let (found, l) = validate(p, None);
            assert!(found.is_none() && l.len() == 1 && l[0].text.contains("start the game once"), "{}: {found:?} {l:?}", p.display());
        }
    }

    #[test]
    fn find_all_lists_every_install_once_with_its_source() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        // Linux: Heroic native + flatpak prefixes, Lutris, Proton, and the saved folder first; the same folder reached twice is listed once
        let heroic = tree(r, "h/Games/Heroic/Prefixes/default/WoW/drive_c/Program Files (x86)/World of Warcraft");
        let flat = tree(r, "h/.var/app/com.heroicgameslauncher.hgl/Games/Heroic/Prefixes/default/WoW2/pfx/drive_c/Program Files/World of Warcraft");
        let lutris = tree(r, "h/.local/share/lutris/prefixes/wow/drive_c/Program Files (x86)/World of Warcraft");
        let proton = tree(r, "h/.local/share/Steam/steamapps/compatdata/9/pfx/drive_c/Program Files (x86)/World of Warcraft");
        let env = Env { home: r.join("h"), saved: Some(lutris.clone()), ..Default::default() };
        let all = find_all(Os::Linux, &env);
        assert_eq!(all[0], (lutris.clone(), Source::Saved));
        let get = |p: &PathBuf| all.iter().find(|a| &a.0 == p).map(|a| a.1);
        assert_eq!(get(&heroic), Some(Source::Heroic));
        assert_eq!(get(&flat), Some(Source::Heroic));
        assert_eq!(get(&proton), Some(Source::Proton));
        assert_eq!(all.iter().filter(|a| a.0 == lutris).count(), 1, "deduplicated");
        assert_eq!(all.len(), 4);
        assert_eq!(find(Os::Linux, &env), Some(lutris), "find = first of find_all");
        // macOS: CrossOver bottles
        let cx = tree(r, "m/Library/Application Support/CrossOver/Bottles/WoW/drive_c/Program Files (x86)/World of Warcraft");
        assert_eq!(find_all(Os::Mac, &Env { home: r.join("m"), ..Default::default() }), vec![(cx, Source::Crossover)]);
        // Windows: drive letters x the five folder names
        let (d1, d2) = (r.join("D"), r.join("E"));
        let a = tree(&d1, "Games/World of Warcraft");
        let b = tree(&d2, "Blizzard/World of Warcraft");
        let c = tree(&d2, "World of Warcraft");
        let w = find_all(Os::Windows, &Env { drives: vec![d1, d2], ..Default::default() });
        assert_eq!(w, vec![(a, Source::Drive), (c, Source::Drive), (b, Source::Drive)]);
    }

    #[test]
    fn validate_reports_each_problem_code() {
        let t = tempfile::tempdir().unwrap();
        let r = t.path();
        let codes = |p: &Path, g: Option<&str>| -> Vec<&'static str> { validate(p, g).1.iter().map(|x| x.code).collect() };
        assert_eq!(codes(&r.join("nope"), None), ["missing"]);
        fs::create_dir_all(r.join("empty")).unwrap();
        assert_eq!(codes(&r.join("empty"), None), ["no_addons"]);
        for flavour in ["_retail_", "_classic_", "_classic_era_"] {
            let f = r.join(format!("w{flavour}")).join(flavour);
            fs::create_dir_all(f.join("Interface/AddOns")).unwrap();
            assert_eq!(codes(&f, None), ["wrong_flavour"], "the flavour folder itself");
            assert_eq!(codes(f.parent().unwrap(), None), ["wrong_flavour"], "its parent");
            assert!(validate(&f, None).1[0].text.contains(flavour));
        }
        let f = tree(r, "ok/World of Warcraft");
        let (res, pr) = validate(&f, None);
        assert_eq!(res, Some(f.clone()));
        assert_eq!(pr.iter().map(|x| x.code).collect::<Vec<_>>(), ["no_wtf", "no_torporsim"]);
        assert!(pr.iter().all(|x| x.level == "warn"));
        fs::create_dir_all(f.join("WTF/Account")).unwrap();
        fs::create_dir_all(f.join("Interface/AddOns/TorporSim")).unwrap();
        fs::write(f.join("Interface/AddOns/TorporSim/TorporSim.toc"), "## Title: x\n## Version: 4.25.0\n").unwrap();
        assert!(codes(&f, None).is_empty());
        assert_eq!(codes(&f, Some("abc123/4.26.0")), ["old_torporsim"], "older than the guild's build");
        assert!(codes(&f, Some("4.25.0")).is_empty() && codes(&f, Some("4.24.9")).is_empty());
        assert_eq!(torporsim_version(&f).as_deref(), Some("4.25.0"));
        // not writable: AddOns replaced by a read-only dir (Unix; root can write anywhere, so only check when the probe really fails)
        #[cfg(unix)]
        {
            let ro = tree(r, "ro/World of Warcraft");
            fs::create_dir_all(ro.join("WTF/Account")).unwrap();
            let a = ro.join("Interface/AddOns");
            fs::set_permissions(&a, std::os::unix::fs::PermissionsExt::from_mode(0o555)).unwrap();
            if fs::write(a.join("probe"), b"x").is_err() {
                assert!(codes(&ro, None).contains(&"not_writable"));
            }
            fs::set_permissions(&a, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        }
        // wine info
        let wine = tree(r, "wn/drive_c/Program Files/World of Warcraft");
        assert!(codes(&wine, None).contains(&"wine"));
    }
}
