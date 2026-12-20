//! TorporSync updates itself, only when the player presses the button (or runs `torporsync update`): the site's feed
//! (`GET /api/sync/torporsync/latest`) names the asset, GitHub serves it, and the two sources must agree on size and sha256.
//! A failure leaves the running binary alone and says why.
use crate::api::Api;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{io::Read, path::{Path, PathBuf}, time::Duration};

pub const MAX_BYTES: u64 = 64 << 20;
const REDIRECT_HOSTS: [&str; 3] = ["github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com"];

#[derive(Deserialize, Debug, Clone, PartialEq, Default)]
pub struct Asset {
    pub url: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct Release {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub assets: std::collections::HashMap<String, Asset>,
}

/// "linux-x86_64" | "windows-x86_64" | "macos-universal": the feed key for this build
pub fn asset_key() -> Option<&'static str> {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("linux-x86_64")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Some("windows-x86_64")
    } else if cfg!(target_os = "macos") {
        Some("macos-universal")
    } else {
        None
    }
}

/// true when `latest` is a higher x.y.z than `current` (anything that is not x.y.z is never newer)
pub fn newer(latest: &str, current: &str) -> bool {
    let p = |v: &str| -> Option<Vec<u64>> {
        let n: Vec<u64> = v.trim_start_matches('v').split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
        (n.len() == 3).then_some(n)
    };
    matches!((p(latest), p(current)), (Some(a), Some(b)) if a > b)
}

/// The asset URL must be a GitHub release download.
pub fn url_ok(url: &str) -> bool {
    url.starts_with("https://github.com/Maltahl/TorporSync/releases/download/") && !url.contains(['@', '\\', ' ']) && !url.contains("..")
}

pub fn redirect_host_ok(host: &str) -> bool {
    REDIRECT_HOSTS.contains(&host)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Size and sha256 of the downloaded bytes against what the site said.
pub fn verify(bytes: &[u8], a: &Asset) -> Result<()> {
    if bytes.len() as u64 != a.size {
        bail!("the download is {} bytes, the site says {}", bytes.len(), a.size);
    }
    if !hex(&Sha256::digest(bytes)).eq_ignore_ascii_case(&a.sha256) {
        bail!("the download does not match the checksum the site gave");
    }
    Ok(())
}

pub fn fetch_release(api: &Api) -> Result<Release> {
    api.torporsync_latest().and_then(|v| serde_json::from_value(v).context("the site's update answer"))
}

/// What the update screen shows: (latest, notes, the asset for this OS when it can be installed, why not)
pub fn plan(rel: &Release, current: &str) -> (Option<String>, Result<Asset, String>) {
    let Some(v) = rel.version.clone() else { return (None, Err("The site has no TorporSync release listed yet.".into())) };
    if !newer(&v, current) {
        return (Some(v), Err("You have the newest TorporSync.".into()));
    }
    let Some(key) = asset_key() else { return (Some(v), Err("No download for this computer.".into())) };
    match rel.assets.get(key) {
        Some(a) if url_ok(&a.url) && a.size > 0 && a.size <= MAX_BYTES => (Some(v), Ok(a.clone())),
        Some(_) => (Some(v), Err("The site's download entry for this computer looks wrong.".into())),
        None => (Some(v), Err("No download for this computer in that release.".into())),
    }
}

pub fn download(a: &Asset) -> Result<Vec<u8>> {
    if !url_ok(&a.url) || a.size > MAX_BYTES {
        bail!("refusing this download address");
    }
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .user_agent(concat!("torporsync/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(|at| {
            if at.previous().len() > 4 {
                at.error("too many redirects")
            } else if at.url().scheme() == "https" && at.url().host_str().is_some_and(redirect_host_ok) {
                at.follow()
            } else {
                at.error("redirect to a host that is not GitHub")
            }
        }))
        .build()?;
    let r = http.get(&a.url).send().context("download")?;
    if !r.status().is_success() {
        bail!("download answered HTTP {}", r.status().as_u16());
    }
    let mut buf = vec![];
    r.take(MAX_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_BYTES {
        bail!("the download is larger than 64 MiB");
    }
    verify(&buf, a)?;
    Ok(buf)
}

/// Swap the verified bytes in for `exe`. Unix: the new file replaces it. Windows: the running exe is renamed to `.old` first
/// (the next start deletes it). Returns the path that has to be started next.
pub fn install(bytes: &[u8], exe: &Path) -> Result<PathBuf> {
    let new = crate::fsx::sibling(exe, ".new");
    std::fs::write(&new, bytes).context("write the new file next to TorporSync")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
        if let Err(e) = std::fs::rename(&new, exe) {
            let _ = std::fs::remove_file(&new);
            return Err(e).context("replace TorporSync");
        }
    }
    #[cfg(not(unix))]
    {
        let old = crate::fsx::sibling(exe, ".old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old).context("move the running TorporSync aside")?;
        if let Err(e) = std::fs::rename(&new, exe) {
            let _ = std::fs::rename(&old, exe);
            let _ = std::fs::remove_file(&new);
            return Err(e).context("put the new TorporSync in place");
        }
    }
    Ok(exe.to_path_buf())
}

/// Start the new binary with the same arguments. Unix replaces this process; Windows spawns and exits.
pub fn restart(exe: &Path) -> ! {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        let e = std::os::unix::process::CommandExt::exec(std::process::Command::new(exe).args(&args));
        eprintln!("could not restart TorporSync: {e}");
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new(exe).args(&args).spawn();
        std::process::exit(0);
    }
}

/// First thing at start: delete the `.old` a Windows update left.
pub fn cleanup() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(crate::fsx::sibling(&exe, ".old"));
    }
}

/// Download, verify, swap. Returns the exe to restart.
pub fn update_now(api: &Api, current: &str) -> Result<PathBuf> {
    let rel = fetch_release(api)?;
    let (_, a) = plan(&rel, current);
    let a = a.map_err(anyhow::Error::msg)?;
    let bytes = download(&a)?;
    install(&bytes, &std::env::current_exe()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn semver_compare() {
        assert!(newer("0.6.4", "0.6.3") && newer("0.10.0", "0.9.9") && newer("1.0.0", "0.99.99") && newer("v0.6.4", "0.6.3"));
        assert!(!newer("0.6.3", "0.6.3") && !newer("0.6.2", "0.6.3") && !newer("0.6", "0.5.0") && !newer("x", "0.1.0") && !newer("0.7.0-rc1", "0.6.0"));
    }
    #[test]
    fn urls_and_redirect_hosts() {
        assert!(url_ok("https://github.com/Maltahl/TorporSync/releases/download/v0.6.4/torporsync-linux-x86_64"));
        for bad in ["https://github.com/evil/TorporSync/releases/download/v1/x", "https://github.com/Maltahl/other/releases/download/v1/x", "http://github.com/a/b/releases/download/v/x", "https://github.com.evil.example/a/releases/download/v/x", "https://github.com/a/b/archive/x.zip", "https://evil.example/releases/download/x", "https://github.com/a/../b/releases/download/x", "https://x@github.com/a/releases/download/x"] {
            assert!(!url_ok(bad), "{bad}");
        }
        assert!(redirect_host_ok("github.com") && redirect_host_ok("objects.githubusercontent.com"));
        assert!(!redirect_host_ok("evil.example") && !redirect_host_ok("githubusercontent.com.evil.example"));
    }
    #[test]
    fn size_and_sha_must_agree() {
        let b = b"binary";
        let good = Asset { url: String::new(), sha256: hex(&Sha256::digest(b)), size: 6 };
        assert!(verify(b, &good).is_ok());
        assert!(verify(b, &Asset { size: 7, ..good.clone() }).is_err());
        assert!(verify(b, &Asset { sha256: "0".repeat(64), ..good }).is_err());
    }
    #[test]
    fn plan_reasons() {
        let mut rel = Release::default();
        assert!(plan(&rel, "0.6.3").1.is_err() && plan(&rel, "0.6.3").0.is_none());
        rel.version = Some("0.6.3".into());
        assert_eq!(plan(&rel, "0.6.3").1.unwrap_err(), "You have the newest TorporSync.");
        rel.version = Some("0.6.4".into());
        assert!(plan(&rel, "0.6.3").1.is_err(), "no asset yet");
        if let Some(k) = asset_key() {
            rel.assets.insert(k.into(), Asset { url: "https://github.com/Maltahl/TorporSync/releases/download/v/x".into(), sha256: "a".repeat(64), size: 10 });
            assert!(plan(&rel, "0.6.3").1.is_ok());
            rel.assets.insert(k.into(), Asset { url: "https://evil.example/x".into(), sha256: "a".repeat(64), size: 10 });
            assert!(plan(&rel, "0.6.3").1.is_err());
        }
    }
    #[cfg(unix)]
    #[test]
    fn install_swaps_the_file_and_leaves_no_new_file() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("torporsync");
        std::fs::write(&exe, b"old").unwrap();
        install(b"new", &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!crate::fsx::sibling(&exe, ".new").exists());
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&exe).unwrap().permissions()) & 0o777, 0o755);
    }
}
