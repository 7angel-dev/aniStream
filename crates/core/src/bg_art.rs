use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use directories::ProjectDirs;

use crate::error::{CoreError, Result};
use crate::torrent::sanitize_path_component;

/// Returns the default user background arts directory (`<data_local_dir>/arts`).
pub fn arts_dir() -> PathBuf {
    ProjectDirs::from("io", "anistream", "anistream")
        .map(|dirs| dirs.data_local_dir().join("arts"))
        .unwrap_or_else(|| std::env::temp_dir().join("anistream-arts"))
}

fn sanitize_art_stem(name: &str) -> String {
    let trimmed = name.trim();
    let without_ext = if trimmed.len() > 4
        && trimmed
            .as_bytes()
            .get(trimmed.len() - 4..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(b".txt"))
    {
        trimmed.get(..trimmed.len() - 4).unwrap_or(trimmed)
    } else {
        trimmed
    };
    sanitize_path_component(without_ext)
}

fn art_file_path(dir: &Path, name: &str) -> (String, PathBuf) {
    let safe_name = sanitize_art_stem(name);
    let path = dir.join(format!("{safe_name}.txt"));
    (safe_name, path)
}

/// Lists sorted art names (without `.txt` extension) found inside `dir`.
pub fn list_bg_arts(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_txt = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("txt"));
        if !is_txt {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            let trimmed = stem.trim();
            if !trimmed.is_empty() {
                names.push(trimmed.to_owned());
            }
        }
    }

    names.sort_by_key(|name| (name.to_ascii_lowercase(), name.clone()));
    names.dedup();
    names
}

/// Loads UTF-8 background art text from `<dir>/<sanitized_name>.txt`.
pub fn load_bg_art(dir: &Path, name: &str) -> Result<String> {
    let (_, safe_path) = art_file_path(dir, name);
    std::fs::read_to_string(&safe_path).map_err(CoreError::Io)
}

/// Saves UTF-8 background art text to `<dir>/<sanitized_name>.txt` and returns the sanitized stem.
pub fn save_bg_art(dir: &Path, name: &str, content: &str) -> Result<String> {
    std::fs::create_dir_all(dir).map_err(CoreError::Io)?;
    let (safe_name, path) = art_file_path(dir, name);
    let normalized = content.replace("\r\n", "\n");
    std::fs::write(&path, normalized.as_bytes()).map_err(CoreError::Io)?;
    Ok(safe_name)
}

/// Deletes `<dir>/<sanitized_name>.txt` (ignoring missing files cleanly).
pub fn delete_bg_art(dir: &Path, name: &str) -> Result<()> {
    let (_, path) = art_file_path(dir, name);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::Io(err)),
    }
}

/// Returns `true` when non-whitespace characters are predominantly Unicode Braille (`U+2800..=U+28FF`).
pub fn is_braille_art(text: &str) -> bool {
    let mut non_ws = 0usize;
    let mut braille = 0usize;

    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        non_ws += 1;
        if ('\u{2800}'..='\u{28FF}').contains(&ch) {
            braille += 1;
        }
    }

    non_ws > 0 && braille * 2 > non_ws
}

/// Decodes a Unicode Braille character (`U+2800..=U+28FF`) into a row-major `4x2` (`[row][col]`) dot mask.
///
/// Unicode Braille bit layout:
/// - bits `0..=2`: left column rows `0..=2` -> `(0, 0)`, `(0, 1)`, `(0, 2)`
/// - bits `3..=5`: right column rows `0..=2` -> `(1, 0)`, `(1, 1)`, `(1, 2)`
/// - bit `6`: left column row `3` -> `(0, 3)`
/// - bit `7`: right column row `3` -> `(1, 3)`
pub fn decode_braille_mask(ch: char) -> Option<[[bool; 2]; 4]> {
    let code = ch as u32;
    if !(0x2800..=0x28FF).contains(&code) {
        return None;
    }
    let bits = (code - 0x2800) as u8;
    Some([
        [(bits & (1 << 0)) != 0, (bits & (1 << 3)) != 0],
        [(bits & (1 << 1)) != 0, (bits & (1 << 4)) != 0],
        [(bits & (1 << 2)) != 0, (bits & (1 << 5)) != 0],
        [(bits & (1 << 6)) != 0, (bits & (1 << 7)) != 0],
    ])
}

/// Returns the `(col, row)` coordinates (`col in 0..2`, `row in 0..4`) of active dots in `ch`.
pub fn decode_braille_dots(ch: char) -> Option<Vec<(u8, u8)>> {
    let mask = decode_braille_mask(ch)?;
    let mut dots = Vec::new();
    for (row, cols) in mask.iter().enumerate() {
        for (col, &active) in cols.iter().enumerate() {
            if active {
                dots.push((col as u8, row as u8));
            }
        }
    }
    Some(dots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_arts_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "anistream-bg-art-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    #[test]
    fn decodes_braille_dot_masks_and_positions() {
        assert_eq!(decode_braille_dots('\u{2800}'), Some(vec![]));
        assert_eq!(decode_braille_mask('\u{2800}'), Some([[false; 2]; 4]));

        let full = decode_braille_dots('\u{28FF}').expect("U+28FF is valid braille");
        assert_eq!(full.len(), 8);
        assert_eq!(
            full,
            vec![
                (0, 0),
                (1, 0),
                (0, 1),
                (1, 1),
                (0, 2),
                (1, 2),
                (0, 3),
                (1, 3),
            ]
        );
        assert_eq!(decode_braille_mask('\u{28FF}'), Some([[true; 2]; 4]));

        // Bit 6 = 0x40 -> bottom-left dot (0, 3)
        let dot7 = '\u{2840}';
        assert_eq!(decode_braille_dots(dot7), Some(vec![(0, 3)]));

        // Bit 7 = 0x80 -> bottom-right dot (1, 3)
        let dot8 = '\u{2880}';
        assert_eq!(decode_braille_dots(dot8), Some(vec![(1, 3)]));

        assert_eq!(decode_braille_dots('A'), None);
    }

    #[test]
    fn distinguishes_braille_art_from_ascii_art() {
        let braille = "⠀⢀⣴⣾⣿⣿⣷⣦⡀⠀\n⠀⣿⣿⣿⣿⣿⣿⣿⠀\n⠀⠙⢿⣿⣿⣿⣿⡿⠋⠀";
        assert!(is_braille_art(braille));

        let ascii = "  /\\_/\\\n ( o.o )\n  > ^ <";
        assert!(!is_braille_art(ascii));

        assert!(!is_braille_art("   \n\t  "));
    }

    #[test]
    fn saves_lists_loads_and_deletes_txt_arts_in_temp_dir() {
        let dir = temp_arts_dir("crud");

        let saved_a = save_bg_art(&dir, "Frieren: Staff?", "line1\r\nline2").unwrap();
        assert_eq!(saved_a, "Frieren_ Staff_");
        let saved_b = save_bg_art(&dir, "alpha.txt", "⣀⣤⣶").unwrap();
        assert_eq!(saved_b, "alpha");
        let saved_c = save_bg_art(&dir, "\u{0424}_\u{0440}", "ascii").unwrap();
        assert_eq!(saved_c, "\u{0424}_\u{0440}");
        delete_bg_art(&dir, &saved_c).unwrap();

        // Non-.txt files must be ignored by list_bg_arts.
        std::fs::write(dir.join("ignore.md"), "ignored").unwrap();

        let list = list_bg_arts(&dir);
        assert_eq!(list, vec!["alpha".to_owned(), "Frieren_ Staff_".to_owned()]);

        assert_eq!(load_bg_art(&dir, "Frieren_ Staff_").unwrap(), "line1\nline2");
        assert_eq!(load_bg_art(&dir, "alpha").unwrap(), "⣀⣤⣶");

        delete_bg_art(&dir, "alpha").unwrap();
        assert_eq!(list_bg_arts(&dir), vec!["Frieren_ Staff_".to_owned()]);
        // Idempotent delete on missing art.
        delete_bg_art(&dir, "alpha").unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
