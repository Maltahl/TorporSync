//! Optional spoken answers. The game caches a sound file after its first play, so 60 pre-shipped silent oggs
//! (TorporSim/Voice/slot01..60.ogg) are overwritten one by one: a slot that was handed out is never written again this
//! session (kept across sessions: the client caches a played sound, so a /reload must not reuse a slot; text only once all 60 are used, until a day after the last one). Needs `piper` + a voice model (config `piper_model`) and `ffmpeg`;
//! without them answers are text only.
use crate::{config::{Config, State}, fsx};
use anyhow::{Context, Result, bail};
use std::{fs, io::Write, path::{Path, PathBuf}, process::{Command, Stdio}};

pub const SLOTS: u8 = 60;

pub fn slot_file(addons: &Path, n: u8) -> PathBuf {
    addons.join("TorporSim").join("Voice").join(format!("slot{n:02}.ogg"))
}

/// The next slot never handed out, marked as used (released again with `release` when nothing was written). Once all are used they come back a day after
/// the last one: the game it was played in is closed by then, and with it the client's copy of the sound.
pub fn reserve(st: &mut State) -> Option<u8> {
    let now = crate::ratings::now_secs() as u64;
    if st.voice_used.len() >= SLOTS as usize && now.saturating_sub(st.voice_last) > 24 * 3600 { st.voice_used.clear() }
    let n = (1..=SLOTS).find(|n| !st.voice_used.contains(n))?;
    st.voice_used.push(n);
    st.voice_last = now;
    Some(n)
}
pub fn release(st: &mut State, n: u8) {
    st.voice_used.retain(|x| *x != n);
}

/// Answer text as spoken: no colour codes or hyperlinks, at most 600 characters.
pub fn spoken(text: &str) -> String {
    let mut s = String::new();
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if c == '|' {
            match it.next() {
                Some('c') => {
                    for _ in 0..8 {
                        it.next();
                    }
                }
                Some('H') => {
                    while let Some(d) = it.next() {
                        if d == '|' && it.next_if_eq(&'h').is_some() {
                            break;
                        }
                    }
                }
                Some('|') => s.push('|'),
                _ => {}
            }
        } else {
            s.push(c);
        }
    }
    s.chars().take(600).collect()
}

/// Make `n`'s ogg from `text`. `synth(text, out)` writes the ogg to `out` (real: `piper_ogg`); it is renamed over the slot file.
pub fn write_slot(addons: &Path, n: u8, text: &str, synth: &dyn Fn(&str, &Path) -> Result<()>) -> Result<()> {
    let dest = slot_file(addons, n);
    let Some(dir) = dest.parent().filter(|d| d.is_dir()) else { bail!("the TorporSim addon has no Voice folder") };
    let tmp = dir.join(format!("slot{n:02}.new"));
    synth(&spoken(text), &tmp)?;
    let bytes = fs::read(&tmp)?;
    let _ = fs::remove_file(&tmp);
    if bytes.len() < 4 || &bytes[..4] != b"OggS" {
        bail!("the synthesised file is not an ogg");
    }
    fsx::write_atomic(&dest, &bytes)
}

fn on_path(bin: &str) -> bool {
    Command::new(bin).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok() || Command::new(bin).arg("--help").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

/// Is voice set up: a model path in the config and piper + ffmpeg found?
pub fn configured(cfg: &Config) -> bool {
    cfg.piper_model.as_ref().is_some_and(|m| m.is_file()) && on_path(cfg.piper.as_deref().unwrap_or("piper")) && on_path("ffmpeg")
}

/// Piper -> wav -> ffmpeg -> ogg (vorbis, mono).
pub fn piper_ogg(cfg: &Config, work: &Path, text: &str, out: &Path) -> Result<()> {
    let model = cfg.piper_model.as_ref().context("no piper_model in the config")?;
    fs::create_dir_all(work)?;
    let wav = work.join("voice.wav");
    let mut p = Command::new(cfg.piper.as_deref().unwrap_or("piper")).arg("--model").arg(model).arg("--output_file").arg(&wav).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().context("piper did not start")?;
    p.stdin.take().context("no stdin")?.write_all(text.as_bytes())?;
    if !p.wait()?.success() {
        bail!("piper failed");
    }
    let st = Command::new("ffmpeg").args(["-y", "-loglevel", "error", "-i"]).arg(&wav).args(["-ac", "1", "-c:a", "libvorbis", "-q:a", "3", "-f", "ogg"]).arg(out).status().context("ffmpeg did not start")?;
    let _ = fs::remove_file(&wav);
    if !st.success() {
        bail!("ffmpeg failed");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_are_handed_out_once_and_released_on_failure() {
        let mut st = State::default();
        for i in 1..=SLOTS {
            assert_eq!(reserve(&mut st), Some(i));
        }
        assert_eq!(reserve(&mut st), None, "61st this session");
        release(&mut st, 7);
        assert_eq!(reserve(&mut st), Some(7));
        let mut s2 = State { voice_used: vec![1, 2, 4], ..Default::default() };
        assert_eq!(reserve(&mut s2), Some(3), "a gap is reused only if it was never handed out");
        assert_eq!(reserve(&mut s2), Some(5));
    }

    #[test]
    fn used_slots_come_back_a_day_after_the_last_one() {
        let mut st = State { voice_used: (1..=SLOTS).collect(), voice_last: crate::ratings::now_secs() as u64 - 3600, ..Default::default() };
        assert_eq!(reserve(&mut st), None, "the game may still hold the played sounds");
        st.voice_last -= 24 * 3600;
        assert_eq!(reserve(&mut st), Some(1), "John was silent for good after 60 answers");
        assert_eq!(reserve(&mut st), Some(2));
        let mut old = State { voice_used: (1..=SLOTS).collect(), ..Default::default() }; // up to 0.6.4 no time was kept
        assert_eq!(reserve(&mut old), Some(1));
    }

    #[test]
    fn write_slot_replaces_the_placeholder_and_rejects_non_ogg() {
        let t = tempfile::tempdir().unwrap();
        let v = t.path().join("TorporSim/Voice");
        fs::create_dir_all(&v).unwrap();
        fs::write(v.join("slot02.ogg"), b"OggS-silent").unwrap();
        let ok = |_: &str, out: &Path| -> Result<()> { fs::write(out, b"OggS-spoken")?; Ok(()) };
        write_slot(t.path(), 2, "|cffff0000Hi|r there", &ok).unwrap();
        assert_eq!(fs::read(v.join("slot02.ogg")).unwrap(), b"OggS-spoken");
        assert!(!v.join("slot02.new").exists());
        let bad = |_: &str, out: &Path| -> Result<()> { fs::write(out, b"RIFF....")?; Ok(()) };
        assert!(write_slot(t.path(), 3, "x", &bad).is_err());
        assert_eq!(fs::read(v.join("slot02.ogg")).unwrap(), b"OggS-spoken");
        let seen = std::sync::Mutex::new(String::new());
        let spy = |text: &str, out: &Path| -> Result<()> { *seen.lock().unwrap() = text.into(); fs::write(out, b"OggS")?; Ok(()) };
        write_slot(t.path(), 4, "Go to |Hitem:1:0|h[Linen]|h now |cff00ff00ok|r a||b", &spy).unwrap();
        assert_eq!(*seen.lock().unwrap(), "Go to [Linen] now ok a|b");
        assert!(write_slot(&t.path().join("nope"), 1, "x", &ok).is_err(), "no addon: error, nothing written");
    }
}
