use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::{io::Write, path::PathBuf};
use torporsync::{api::Api, backup, config::Dirs, discover, inbox, run::{self, Step}};

#[derive(Parser)]
#[command(version, about = "TorporSync: keeps TorporSim and aggro.torpor.dk in sync (reads TorporSim's own files and the question screenshots only)")]
struct Cli {
    /// WoW folder (the install root or the _forever_ folder); remembered
    #[arg(long, global = true)]
    wow: Option<PathBuf>,
    /// Old console-only flow: no window (headless boxes, scripts); with `run`, no window server either
    #[arg(long, global = true)]
    no_ui: bool,
    /// No command = do everything: find WoW, set up, link when needed, then run
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Link this computer to your aggro.torpor.dk account
    Link,
    /// Open the TorporSync window (starts it when it is not running yet)
    Ui {
        /// Print `UI <url>` instead of opening a browser (tests, headless boxes)
        #[arg(long)]
        no_browser: bool,
        /// Start the window server, fetch its pages over loopback and exit 0 (CI smoke check)
        #[arg(long)]
        headless_check: bool,
        /// Make a launcher (Start menu / applications menu / ~/Applications) that opens the window, then exit
        #[arg(long)]
        shortcut: bool,
    },
    /// Download and install the newest TorporSync (asks the site, checks size and sha256)
    Update,
    /// Sync up/down and bridge John until stopped
    Run,
    /// Lay down the inbox addons (TorporSim_Inbox01..60)
    Install,
    /// Show what is set up
    Status,
    /// Forget the token (and revoke it on the site)
    Unlink,
    /// Back up addon settings (TorporSim + addons you name) while WoW is closed; keeps the last 10, on this computer only
    Backup {
        /// Also back up these addons from now on (their SavedVariables file name, e.g. Bagnon)
        addons: Vec<String>,
        /// Stop backing up these addons
        #[arg(long)]
        forget: Vec<String>,
    },
    /// One immediate up/down sync (the same pass the running daemon does on its ticks)
    Sync {
        /// Sync now instead of waiting for the next scheduled tick (the default)
        #[arg(long)]
        now: bool,
    },
    /// List the backups, or put backup N back (asks first; WoW must be closed)
    Restore {
        /// The number from the list (1 = newest)
        n: Option<usize>,
    },
}

fn wow(dirs: &Dirs, arg: &Option<PathBuf>) -> Result<PathBuf> {
    let saved = dirs.load().wow;
    let found = match arg {
        Some(p) => Some(discover::resolve(p).ok_or_else(|| anyhow::anyhow!("{} has no _forever_/Interface/AddOns", p.display()))?),
        None => saved.as_deref().and_then(discover::resolve).or_else(|| discover::find(discover::this_os(), &discover::Env::system())),
    };
    let Some(f) = found else { bail!("WoW: Forever not found; pass --wow <folder>") };
    if saved.as_ref() != Some(&f) {
        dirs.update_config(|c| c.wow = Some(f.clone()))?;
    }
    Ok(f)
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn read_line() -> String {
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().trim_matches('"').trim().to_string()
}

fn pause(msg: &str) {
    println!("{msg}");
    let _ = std::io::stdout().flush();
    read_line();
}

/// Double-click flow: WoW folder (asked for in plain words only when not found), addons, link when needed, run.
fn guided(dirs: &Dirs, arg: &Option<PathBuf>) -> Result<()> {
    let mut found = wow(dirs, arg).ok();
    for _ in 0..3 {
        if found.is_some() {
            break;
        }
        println!("I could not find World of Warcraft: Forever on this computer.");
        println!("Please type or paste the folder it is installed in (for example C:\\Games\\World of Warcraft) and press Enter:");
        let typed = read_line();
        if typed.is_empty() {
            break;
        }
        found = wow(dirs, &Some(PathBuf::from(typed))).ok();
        if found.is_none() {
            println!("That folder does not look right (I need the one that has the _forever_ folder inside).");
        }
    }
    let plan = run::plan(found.is_some(), dirs.token_get().is_some());
    let Some(w) = found else { bail!("WoW: Forever was not found. Start TorporSync again and type the folder where the game is installed.") };
    for step in plan {
        match step {
            Step::Install => {
                inbox::install(&run::addons(&w))?;
                println!("Found the game in {}. The John addons are ready.", w.display());
            }
            Step::Link => {
                println!("Your web browser opens now. Log in to aggro.torpor.dk if it asks, and press Confirm. This window waits for you.");
                run::link(dirs, &Api::new(&dirs.api(), None), run::open_browser, run::LINK_POLL)?;
                println!("Linked!");
            }
            Step::Run => {
                println!("TorporSync is running. Leave this window open while you play. Close it when you're done.");
                run::run(dirs.clone(), w.clone())?;
            }
            Step::AskWow => {}
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let dirs = Dirs::system()?;
    let Some(cmd) = cli.cmd else {
        if !cli.no_ui {
            // double-click: the window; the console keeps one line per step
            if let Err(e) = torporsync::ui::run_ui(dirs.clone(), cli.wow.clone(), torporsync::ui::Opts { no_browser: false, headless_check: false }) {
                println!("\nSomething did not work: {e}");
                println!("The log is {}", dirs.data.join("torporsync.log").display());
            }
            pause("\nPress Enter to close this window.");
            return Ok(());
        }
        if let Err(e) = guided(&dirs, &cli.wow) {
            println!("\nSomething did not work: {e}");
            println!("What to do: check your internet connection and that the game is installed, then start TorporSync again. The log is {}", dirs.data.join("torporsync.log").display());
        }
        pause("\nPress Enter to close this window.");
        return Ok(());
    };
    match cmd {
        Cmd::Link => {
            run::link(&dirs, &Api::new(&dirs.api(), None), run::open_browser, run::LINK_POLL)?;
            if torporsync::ui::live_instance(&dirs).is_some() { println!("TorporSync is running with the old link: close it and start it again.") }
            Ok(())
        }
        Cmd::Ui { no_browser, headless_check, shortcut } => {
            if shortcut {
                println!("Shortcut made: {}", torporsync::shortcut::create()?.display());
                return Ok(());
            }
            torporsync::ui::run_ui(dirs.clone(), cli.wow.clone(), torporsync::ui::Opts { no_browser, headless_check })
        }
        Cmd::Update => {
            let Some(t) = dirs.token_get() else { bail!("not linked: run `torporsync link` first") };
            let api = Api::new(&dirs.api(), Some(t));
            let rel = torporsync::selfupdate::fetch_release(&api)?;
            match torporsync::selfupdate::plan(&rel, env!("CARGO_PKG_VERSION")) {
                (_, Err(why)) => println!("{why}"),
                (Some(v), Ok(a)) => {
                    println!("Downloading TorporSync {v} ...");
                    let exe = torporsync::selfupdate::install(&torporsync::selfupdate::download(&a)?, &std::env::current_exe()?)?;
                    println!("Updated to {v}.");
                    let _ = exe;
                }
                _ => {}
            }
            Ok(())
        }
        Cmd::Run => {
            let w = wow(&dirs, &cli.wow)?;
            if let Some(info) = torporsync::ui::live_instance(&dirs) {
                println!("TorporSync is already running (window on port {}); not starting a second one.", info.port);
                return Ok(());
            }
            if !cli.no_ui && let Err(e) = torporsync::ui::spawn_for_run(&dirs) {
                println!("(the window server did not start: {e})");
            }
            run::run(dirs.clone(), w)
        }
        Cmd::Sync { now } => {
            if !now { println!("No --now given: syncing now anyway."); }
            run::sync_once(&dirs, &wow(&dirs, &cli.wow)?)
        }
        Cmd::Install => {
            let w = wow(&dirs, &cli.wow)?;
            inbox::install(&run::addons(&w))?;
            println!("Installed {} inbox addons in {}", inbox::SLOTS, run::addons(&w).display());
            Ok(())
        }
        Cmd::Status => {
            let cfg = dirs.load();
            let st = dirs.load_state();
            println!("WoW folder : {}", wow(&dirs, &cli.wow).map(|p| p.display().to_string()).unwrap_or("not found (use --wow)".into()));
            println!("Site       : {}", dirs.api());
            println!("Linked     : {}", if dirs.token_get().is_some() { "yes" } else { "no (torporsync link)" });
            println!("Guild build: {}", cfg.guild_build.as_deref().unwrap_or("none yet"));
            println!("Session    : {} ({}/{} inboxes used)", st.session.as_deref().unwrap_or("none"), st.used_slots.len(), inbox::SLOTS);
            println!("Voice      : {}", if torporsync::voice::configured(&cfg) { "on (piper + ffmpeg)" } else { "off (see README: piper_model)" });
            println!("Phone     : {}", if cfg.ntfy_topic.is_some() || cfg.discord_webhook.is_some() { "target set (alerts also need /tsimphone on in the game)" } else { "off (see README: ntfy_topic / discord_webhook)" });
            println!("Backups    : {} ({})", backup::list(&dirs.backups()).len(), backup::picked(&cfg.backup_addons).join(", "));
            println!("Log        : {}", dirs.data.join("torporsync.log").display());
            Ok(())
        }
        Cmd::Unlink => {
            if dirs.token_get().is_some() && let Err(e) = Api::new(&dirs.api(), dirs.token_get()).unlink() {
                println!("Could not revoke on the site ({e}); revoke it under #/me.");
            }
            dirs.token_clear();
            println!("Unlinked.");
            Ok(())
        }
        Cmd::Backup { addons, forget } => {
            let w = wow(&dirs, &cli.wow)?;
            if let Some(bad) = addons.iter().find(|a| !backup::valid_name(a)) {
                bail!("{bad:?} is not an addon name (use the file name in WTF/Account/<account>/SavedVariables without .lua)");
            }
            let cfg = dirs.update_config(|c| {
                c.backup_addons.retain(|a| !forget.contains(a));
                c.backup_addons = backup::picked(&[std::mem::take(&mut c.backup_addons), addons].concat()).split_off(1);
            })?;
            let picked = backup::picked(&cfg.backup_addons);
            match backup::snapshot(&w, &dirs.backups(), &picked, now(), backup::game_running()?)? {
                Some(id) => println!("Backed up {} ({}). Restore with: torporsync restore", picked.join(", "), backup::when(&id)),
                None => println!("Nothing new to back up ({}): the newest backup already holds these files.", picked.join(", ")),
            }
            Ok(())
        }
        Cmd::Restore { n } => {
            let w = wow(&dirs, &cli.wow)?;
            let root = dirs.backups();
            let l = backup::list(&root);
            let Some(n) = n else {
                if l.is_empty() {
                    println!("No backups yet: torporsync backup (with the game closed).");
                }
                for (i, (id, k)) in l.iter().enumerate() {
                    println!("{:>2}  {}  {k} files", i + 1, backup::when(id));
                }
                return Ok(());
            };
            let Some((id, _)) = n.checked_sub(1).and_then(|i| l.get(i)) else { bail!("no backup {n}: torporsync restore lists them") };
            if backup::game_running()? {
                bail!("close World of Warcraft first, then restore");
            }
            println!("Backup {n} ({}) puts back:", backup::when(id));
            for f in backup::contents(&root, id)? {
                println!("  WTF/{}", f.display());
            }
            println!("Your current files are backed up first. Type yes and press Enter to restore:");
            if read_line() != "yes" {
                println!("Nothing changed.");
                return Ok(());
            }
            let k = backup::restore(&w, &root, id, now(), backup::game_running()?)?;
            println!("Restored {k} files. Start the game to use them.");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn sync_now_parses() {
        let c = Cli::parse_from(["torporsync", "sync", "--now"]);
        assert!(matches!(c.cmd, Some(Cmd::Sync { now: true })));
        let c = Cli::parse_from(["torporsync", "sync"]);
        assert!(matches!(c.cmd, Some(Cmd::Sync { now: false })));
    }
}
