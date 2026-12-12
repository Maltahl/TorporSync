//! The question channel: decode the strip of black/white cells the addon draws (addon/TorporSim/Strip.lua, format in
//! docs/plans/2026-12-07-sync-protocol.md section 6) out of a game screenshot.
//! Grid: 160 columns, row 0 and the last row white, every content row `W B W B <152 data bits> B W B W`; data = VERSION(1) LEN(2 BE)
//! CRC32(4 BE) PAYLOAD, MSB first, black = 1. The cell size is not sent: it is searched (width/160, then whole pixels 3..=64).
use image::GrayImage;
use std::{collections::HashSet, fs, path::Path, time::{Duration, SystemTime}};

pub const COLS: usize = 160;
const BPR: usize = (COLS - 8) / 8; // data bytes per row
const VERSION: u8 = 1;

pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for b in data {
        c ^= *b as u32;
        for _ in 0..8 {
            c = if c & 1 == 1 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

struct Grid<'a> {
    img: &'a GrayImage,
    cell: f64,
}

impl Grid<'_> {
    /// brightness at the centre of a cell: mean of 3x3 samples a quarter cell apart
    fn at(&self, col: usize, row: usize) -> Option<f64> {
        let (cx, cy) = ((col as f64 + 0.5) * self.cell, (row as f64 + 0.5) * self.cell);
        let q = (self.cell / 4.0).floor().max(0.0);
        let (mut sum, mut n) = (0.0, 0.0);
        for dy in [-q, 0.0, q] {
            for dx in [-q, 0.0, q] {
                let (x, y) = ((cx + dx).floor(), (cy + dy).floor());
                if x < 0.0 || y < 0.0 || x >= self.img.width() as f64 || y >= self.img.height() as f64 {
                    return None;
                }
                sum += self.img.get_pixel(x as u32, y as u32).0[0] as f64;
                n += 1.0;
            }
        }
        Some(sum / n)
    }
}

fn decode_cell(img: &GrayImage, cell: f64) -> Option<Vec<u8>> {
    let g = Grid { img, cell };
    // threshold from the first content row's finders: B at 1,3,156,158 and W at 0,2,157,159
    let mean = |cols: [usize; 4]| -> Option<f64> { cols.iter().map(|c| g.at(*c, 1)).sum::<Option<f64>>().map(|s| s / 4.0) };
    let (dark, light) = (mean([1, 3, COLS - 4, COLS - 2])?, mean([0, 2, COLS - 3, COLS - 1])?);
    if light - dark < 100.0 {
        return None;
    }
    let thr = (dark + light) / 2.0;
    let bit = |col: usize, row: usize| g.at(col, row).map(|v| v < thr);
    let row_bytes = |row: usize| -> Option<Vec<u8>> {
        for (c, want) in [(0, false), (1, true), (2, false), (3, true), (COLS - 4, true), (COLS - 3, false), (COLS - 2, true), (COLS - 1, false)] {
            if bit(c, row)? != want {
                return None;
            }
        }
        let mut out = vec![0u8; BPR];
        for k in 0..BPR * 8 {
            if bit(4 + k, row)? {
                out[k / 8] |= 0x80 >> (k % 8);
            }
        }
        Some(out)
    };
    for c in 0..COLS {
        if bit(c, 0)? {
            return None; // top quiet row
        }
    }
    let first = row_bytes(1)?;
    if first[0] != VERSION {
        return None;
    }
    let len = u16::from_be_bytes([first[1], first[2]]) as usize;
    let want = u32::from_be_bytes([first[3], first[4], first[5], first[6]]);
    let rows = (7 + len).div_ceil(BPR);
    let mut bytes = first;
    for r in 2..=rows {
        bytes.extend(row_bytes(r)?);
    }
    let payload = bytes[7..7 + len].to_vec();
    (crc32(&payload) == want).then_some(payload)
}

/// The payload of the strip in this screenshot, or None when there is no valid strip (wrong layout, damaged, CRC mismatch).
pub fn decode(img: &GrayImage) -> Option<Vec<u8>> {
    let fit = img.width() as f64 / COLS as f64;
    std::iter::once(fit).chain((3..=64).map(|c| c as f64)).filter(|c| *c >= 3.0 && c * COLS as f64 <= img.width() as f64 + 0.5).find_map(|c| decode_cell(img, c))
}

/// `sid|qid|json` -> (sid, qid, json). sid and qid are 4..12 alphanumerics, the json is the snapshot.
pub fn parse_question(payload: &[u8]) -> Option<(String, String, String)> {
    let s = std::str::from_utf8(payload).ok()?;
    let mut f = s.splitn(3, '|');
    let (sid, qid, json) = (f.next()?, f.next()?, f.next()?);
    let token = |t: &str| (4..=12).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric());
    (token(sid) && token(qid) && !json.is_empty()).then(|| (sid.into(), qid.into(), json.into()))
}

/// `(ib, ts, reads)` of the snapshot JSON: the first inbox slot the addon has never read this session, the game's time() when it was
/// taken, and the addon's read schedule `rs` ("2,4,7"; empty when absent or invalid: the old inbox::READS).
pub fn parse_schedule(json: &str) -> Option<(u8, u64, Vec<u64>)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let reads = v.get("rs").and_then(|r| r.as_str()).and_then(crate::inbox::parse_reads).unwrap_or_default();
    Some((u8::try_from(v.get("ib")?.as_u64()?).ok()?, v.get("ts")?.as_u64()?, reads))
}

fn is_shot(name: &str) -> bool {
    name.starts_with("WoWScrnShot_") && matches!(name.rsplit_once('.').map(|e| e.1.to_ascii_lowercase()).as_deref(), Some("jpg" | "jpeg" | "png" | "tga"))
}

/// Names in the Screenshots folder that look like game screenshots.
pub fn list(dir: &Path) -> HashSet<String> {
    fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| e.file_name().into_string().ok()).filter(|n| is_shot(n)).collect()
}

const MAX_FILE: u64 = 100 << 20;
/// Decode a screenshot with hard limits (8192 x 8192 px, 400 MiB of memory, 100 MiB file): a hostile or broken file errors, never OOMs.
fn open_capped(path: &Path) -> image::ImageResult<image::DynamicImage> {
    if fs::metadata(path)?.len() > MAX_FILE {
        return Err(image::ImageError::IoError(std::io::Error::other("file too big")));
    }
    let mut r = image::ImageReader::open(path)?.with_guessed_format()?;
    let mut l = image::Limits::default();
    (l.max_image_width, l.max_image_height, l.max_alloc) = (Some(8192), Some(8192), Some(400 << 20));
    r.limits(l);
    r.decode()
}

/// Look at screenshots not seen yet. A file with a valid strip is handed to `on` (decoded payload) and deleted; every other file
/// is left alone and never looked at again. A file that does not decode yet and is younger than 3 s may be half written: retried.
pub fn scan(dir: &Path, seen: &mut HashSet<String>, mut on: impl FnMut(Vec<u8>)) {
    for name in list(dir) {
        if seen.contains(&name) {
            continue;
        }
        let path = dir.join(&name);
        let young = fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_none_or(|a| a < Duration::from_secs(3));
        let img = match open_capped(&path) {
            Ok(i) => i.to_luma8(),
            Err(_) if young => continue,
            Err(_) => {
                seen.insert(name);
                continue;
            }
        };
        if let Some(p) = decode(&img) {
            seen.insert(name);
            on(p);
            let _ = fs::remove_file(&path);
        } else if !young {
            seen.insert(name); // a young file without a strip may be a half written one that decodes leniently: look again
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ExtendedColorType, ImageEncoder, codecs::jpeg::JpegEncoder};

    fn fixture(n: &str) -> String {
        fs::read_to_string(format!("{}/fixtures/{n}.txt", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// matrix (rows of 0/1, as the Lua encoder writes it) at the top left of a `w` x `h` screenshot with a busy "game scene" around it
    fn render(matrix: &str, cell: u32, w: u32, h: u32) -> GrayImage {
        let mut img = GrayImage::from_fn(w, h, |x, y| image::Luma([((x * 7 + y * 13) % 200 + 20) as u8]));
        for (r, line) in matrix.lines().enumerate() {
            for (c, ch) in line.bytes().enumerate() {
                for dy in 0..cell {
                    for dx in 0..cell {
                        img.put_pixel(c as u32 * cell + dx, r as u32 * cell + dy, image::Luma([if ch == b'1' { 0 } else { 255 }]));
                    }
                }
            }
        }
        img
    }

    fn jpeg(img: &GrayImage, q: u8) -> GrayImage {
        let mut buf = vec![];
        JpegEncoder::new_with_quality(&mut buf, q).write_image(img.as_raw(), img.width(), img.height(), ExtendedColorType::L8).unwrap();
        image::load_from_memory(&buf).unwrap().to_luma8()
    }

    #[test]
    fn crc_matches_the_lua_side() {
        assert_eq!(crc32(b"hello"), 0x3610a686); // strip_test.lua checks the same value
    }

    #[test]
    fn golden_lua_strip_survives_png_and_jpeg() {
        let (matrix, payload) = (fixture("strip_matrix"), fixture("strip_payload"));
        for (cell, w, h) in [(12, 1920, 1080), (8, 1280, 720), (16, 2560, 1440), (6, 1024, 768)] {
            let img = render(&matrix, cell, w, h);
            assert_eq!(decode(&img).as_deref(), Some(payload.as_bytes()), "lossless, cell {cell}");
            for q in [75, 95] {
                assert_eq!(decode(&jpeg(&img, q)).as_deref(), Some(payload.as_bytes()), "jpeg q{q}, cell {cell}");
            }
        }
        // the cell the addon picks for a width that does not divide by 160 (1366 -> 8 px, strip narrower than the screen)
        assert_eq!(decode(&jpeg(&render(&matrix, 8, 1366, 768), 75)).as_deref(), Some(payload.as_bytes()));
        let (sid, qid, json) = parse_question(payload.as_bytes()).unwrap();
        assert_eq!((sid.as_str(), qid.as_str()), ("sess1234", "q0001"));
        assert!(json.starts_with("{\"q\":\"where do I get linen cloth, Björn?"));
    }

    #[test]
    fn damaged_or_foreign_images_are_rejected() {
        let (matrix, payload) = (fixture("strip_matrix"), fixture("strip_payload"));
        // flip one data cell: CRC mismatch
        let mut rows: Vec<String> = matrix.lines().map(String::from).collect();
        let flipped = if rows[3].as_bytes()[20] == b'1' { '0' } else { '1' };
        rows[3].replace_range(20..21, &flipped.to_string());
        assert_eq!(decode(&render(&rows.join("\n"), 12, 1920, 1080)), None);
        // finder damaged
        let mut rows: Vec<String> = matrix.lines().map(String::from).collect();
        rows[2].replace_range(1..2, "0");
        assert_eq!(decode(&render(&rows.join("\n"), 12, 1920, 1080)), None);
        // a screenshot without a strip, and a blank one
        assert_eq!(decode(&render("", 12, 1920, 1080)), None);
        assert_eq!(decode(&GrayImage::from_pixel(1920, 1080, image::Luma([255]))), None);
        assert_eq!(decode(&GrayImage::from_pixel(100, 50, image::Luma([0]))), None);
        // an intact strip decodes (control)
        assert!(decode(&render(&matrix, 12, 1920, 1080)).is_some_and(|p| p == payload.as_bytes()));
        assert_eq!(parse_schedule(r#"{"q":"x","ib":3,"ts":1700000000}"#), Some((3, 1700000000, vec![])));
        assert_eq!(parse_schedule(r#"{"ib":3,"ts":5,"rs":"2,4,7"}"#), Some((3, 5, vec![2, 4, 7])));
        assert_eq!(parse_schedule(r#"{"ib":3,"ts":5,"rs":"2,2,7"}"#), Some((3, 5, vec![])), "invalid rs: old schedule");
        assert_eq!(parse_schedule(r#"{"q":"x","ib":3}"#), None);
        assert_eq!(parse_schedule(r#"{"ib":999,"ts":1}"#), None);
        assert!(parse_question(b"abc|q0001|{}").is_none() && parse_question(b"sess1234|q0001|").is_none() && parse_question(b"sess1234|q 01|{}").is_none());
    }

    #[test]
    fn scan_takes_only_files_with_a_strip_and_deletes_them() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        let (matrix, payload) = (fixture("strip_matrix"), fixture("strip_payload"));
        let mut buf = vec![];
        let strip = jpeg(&render(&matrix, 12, 1920, 1080), 75);
        JpegEncoder::new_with_quality(&mut buf, 75).write_image(strip.as_raw(), 1920, 1080, ExtendedColorType::L8).unwrap();
        fs::write(d.join("WoWScrnShot_120726_183000.jpg"), &buf).unwrap();
        let plain = render("", 12, 640, 480);
        plain.save(d.join("WoWScrnShot_120726_183100.png")).unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        fs::File::options().write(true).open(d.join("WoWScrnShot_120726_183100.png")).unwrap().set_modified(old).unwrap();
        fs::write(d.join("WoWScrnShot_120726_183200.jpg"), b"not an image").unwrap();
        fs::write(d.join("notes.jpg"), &buf).unwrap(); // not a game screenshot name
        let mut seen = HashSet::new();
        let mut got = vec![];
        scan(d, &mut seen, |p| got.push(p));
        assert_eq!(got, vec![payload.as_bytes().to_vec()]);
        assert!(!d.join("WoWScrnShot_120726_183000.jpg").exists(), "the strip file is deleted");
        for kept in ["WoWScrnShot_120726_183100.png", "notes.jpg"] {
            assert!(d.join(kept).exists(), "{kept} untouched");
        }
        assert!(d.join("WoWScrnShot_120726_183200.jpg").exists());
        // the undecodable file is young: tried again later, not marked seen
        assert!(!seen.contains("WoWScrnShot_120726_183200.jpg") && seen.contains("WoWScrnShot_120726_183100.png"));
        // a young file that decodes but has no strip yet is looked at again; a huge image is refused, not decoded
        let fresh = d.join("WoWScrnShot_120726_183300.png");
        plain.save(&fresh).unwrap();
        scan(d, &mut seen, |_| {});
        assert!(!seen.contains("WoWScrnShot_120726_183300.png") && fresh.exists());
        let huge = d.join("huge.png");
        image::GrayImage::new(9000, 10).save(&huge).unwrap();
        assert!(open_capped(&huge).is_err());
        let mut again = 0;
        scan(d, &mut seen, |_| again += 1);
        assert_eq!(again, 0);
    }
}
