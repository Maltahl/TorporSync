//! `torporsync ui --shortcut`: a launcher that opens the TorporSync window. Made locally, so no OS quarantine flag is on it.
//! Linux: a .desktop entry. Windows: a Start menu .lnk (PowerShell + WScript.Shell). macOS: ~/Applications/TorporSync.app.
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

fn home() -> Result<PathBuf> {
    dirs::home_dir().context("no home folder")
}

/// Where the launcher goes on this OS.
pub fn target() -> Result<PathBuf> {
    if cfg!(windows) {
        Ok(dirs::data_dir().context("no AppData")?.join("Microsoft/Windows/Start Menu/Programs/TorporSync.lnk"))
    } else if cfg!(target_os = "macos") {
        Ok(home()?.join("Applications/TorporSync.app"))
    } else {
        Ok(dirs::data_dir().context("no data dir")?.join("applications/torporsync.desktop"))
    }
}

pub fn exists() -> bool {
    target().is_ok_and(|t| t.exists())
}

fn quote_exec(p: &str) -> String {
    format!("\"{}\"", p.replace('\\', "\\\\").replace('"', "\\\"").replace('$', "\\$").replace('`', "\\`"))
}

pub fn desktop_entry(exe: &Path) -> String {
    format!("[Desktop Entry]\nType=Application\nName=TorporSync\nComment=Keeps TorporSim and aggro.torpor.dk in sync\nExec={} ui\nTerminal=false\nCategories=Game;Utility;\n", quote_exec(&exe.to_string_lossy().replace('%', "%%")))
}

/// `'` doubled, so the path is one PowerShell string whatever it holds
pub fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

pub fn ps_script(exe: &Path, lnk: &Path) -> String {
    format!("$s=(New-Object -ComObject WScript.Shell).CreateShortcut({}); $s.TargetPath={}; $s.Arguments='ui'; $s.Description='TorporSync'; $s.Save()", ps_quote(&lnk.to_string_lossy()), ps_quote(&exe.to_string_lossy()))
}

pub fn mac_script(exe: &Path) -> String {
    format!("#!/bin/sh\nexec '{}' ui\n", exe.to_string_lossy().replace('\'', "'\\''"))
}

const PLIST: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\"><dict><key>CFBundleName</key><string>TorporSync</string><key>CFBundleExecutable</key><string>TorporSync</string><key>CFBundleIdentifier</key><string>dk.torpor.torporsync.launcher</string><key>CFBundlePackageType</key><string>APPL</string></dict></plist>\n";

/// Make the launcher for `exe` at `to`; returns what was made.
pub fn create_at(exe: &Path, to: &Path) -> Result<PathBuf> {
    if !exe.is_absolute() {
        bail!("the TorporSync path is not absolute");
    }
    if cfg!(windows) {
        std::fs::create_dir_all(to.parent().context("no parent")?)?;
        let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command"]).arg(ps_script(exe, to)).output().context("run PowerShell")?;
        if !out.status.success() {
            bail!("PowerShell could not make the shortcut: {}", String::from_utf8_lossy(&out.stderr).chars().take(200).collect::<String>());
        }
    } else if cfg!(target_os = "macos") {
        let bin = to.join("Contents/MacOS");
        std::fs::create_dir_all(&bin)?;
        std::fs::write(to.join("Contents/Info.plist"), PLIST)?;
        let sh = bin.join("TorporSync");
        std::fs::write(&sh, mac_script(exe))?;
        #[cfg(unix)]
        std::fs::set_permissions(&sh, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    } else {
        std::fs::create_dir_all(to.parent().context("no parent")?)?;
        std::fs::write(to, desktop_entry(exe))?;
        #[cfg(unix)]
        std::fs::set_permissions(to, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    }
    Ok(to.to_path_buf())
}

pub fn create() -> Result<PathBuf> {
    create_at(&std::env::current_exe()?, &target()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_entry_quotes_the_path() {
        let e = desktop_entry(Path::new("/home/a b/\"x\"/torporsync"));
        assert!(e.contains("Exec=\"/home/a b/\\\"x\\\"/torporsync\" ui\n") && e.contains("Terminal=false"), "{e}");
        assert!(desktop_entry(Path::new("/a%b")).contains("/a%%b"));
    }
    #[test]
    fn powershell_path_is_one_string() {
        assert_eq!(ps_quote("C:\\Users\\O'Neil\\t.exe"), "'C:\\Users\\O''Neil\\t.exe'");
        assert!(ps_script(Path::new("C:\\a'; calc; '\\t.exe"), Path::new("C:\\l.lnk")).contains("'C:\\a''; calc; ''\\t.exe'"));
    }
    #[test]
    fn mac_script_execs_the_exe_with_ui() {
        assert_eq!(mac_script(Path::new("/Users/o'k/ts")), "#!/bin/sh\nexec '/Users/o'\\''k/ts' ui\n");
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_entry_is_written() {
        let t = tempfile::tempdir().unwrap();
        let to = t.path().join("applications/torporsync.desktop");
        create_at(Path::new("/opt/ts/torporsync"), &to).unwrap();
        assert!(std::fs::read_to_string(&to).unwrap().contains("Exec=\"/opt/ts/torporsync\" ui"));
        assert!(create_at(Path::new("relative/ts"), &to).is_err());
    }
}
