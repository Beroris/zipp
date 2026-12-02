//! Turning names that arrive from the network into safe local names.
//!
//! Every name is a single component. "." and ".." are refused outright, since only an
//! attacker sends them. Everything else is repaired rather than refused, because a Mac or Linux
//! sender can legitimately use characters Windows can't store:
//! - characters Windows forbids (`<>:"/\|?*` and control characters) become `_`;
//! - bidirectional-override and zero-width characters are removed, so "photo<U+202E>gnp.exe" can't
//!   pose as a PNG;
//! - leading spaces and trailing spaces and dots are removed, since Windows drops them silently;
//! - device names (CON, NUL, COM1…) get a `_` prefix;
//! - names longer than 255 UTF-16 units are shortened, keeping the extension.
//!
//! The same rules apply on every platform, so a folder received on one OS can be sent on to any
//! other.

use std::collections::HashSet;

/// Suffix of a file or folder that is still arriving. Incoming names that end with it get an
/// extra `_`, so a real file can never be mistaken for one in progress.
pub const PARTIAL_SUFFIX: &str = ".zipp-part";

#[derive(Debug, PartialEq, Eq)]
pub enum NameError {
    Empty,
    DotOrDotDot,
}

fn is_invisible_or_override(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}' | '\u{061c}')
}

fn is_reserved_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" => true,
        s if s.len() == 4 && (s.starts_with("COM") || s.starts_with("LPT")) => s.as_bytes()[3].is_ascii_digit(),
        // COM¹, LPT² and so on are reserved too.
        s if s.starts_with("COM") || s.starts_with("LPT") => matches!(&s[3..], "\u{b9}" | "\u{b2}" | "\u{b3}"),
        _ => false,
    }
}

pub fn sanitize(raw: &str) -> Result<String, NameError> {
    if raw.is_empty() {
        return Err(NameError::Empty);
    }
    if raw == "." || raw == ".." {
        return Err(NameError::DotOrDotDot);
    }
    let mut s: String = raw
        .chars()
        .filter(|c| !is_invisible_or_override(*c))
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = s.trim_start_matches(' ').trim_end_matches([' ', '.']);
    if trimmed.len() != s.len() {
        s = trimmed.to_owned();
    }
    if s.is_empty() {
        s = "_".to_owned();
    }
    if is_reserved_device(&s) {
        s.insert(0, '_');
    }
    if s.to_ascii_lowercase().ends_with(PARTIAL_SUFFIX) {
        s.push('_');
    }
    Ok(shorten(&s, 255))
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// Cuts a name to `max` UTF-16 units, keeping an extension of up to 16 characters.
fn shorten(s: &str, max: usize) -> String {
    if utf16_len(s) <= max {
        return s.to_owned();
    }
    let (stem, ext) = split_ext(s);
    let ext = if ext.chars().count() <= 16 { ext } else { "" };
    let budget = max - utf16_len(ext);
    let mut out = String::new();
    let mut used = 0;
    for c in stem.chars() {
        if used + c.len_utf16() > budget {
            break;
        }
        used += c.len_utf16();
        out.push(c);
    }
    let out = out.trim_end_matches([' ', '.']).to_owned();
    out + ext
}

/// "report.pdf" → ("report", ".pdf"). A leading dot isn't an extension: ".env" → (".env", "").
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// What a file is, by its extension, for counting and previews.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
    Photo,
    Video,
}

pub fn media_kind(name: &str) -> Option<Media> {
    const PHOTOS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "heic", "heif", "avif", "bmp", "tif", "tiff", "dng"];
    const VIDEOS: &[&str] = &["mov", "mp4", "m4v", "avi", "mkv", "webm", "3gp", "wmv"];
    let (_, ext) = split_ext(name);
    let ext = ext.trim_start_matches('.');
    if PHOTOS.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
        Some(Media::Photo)
    } else if VIDEOS.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
        Some(Media::Video)
    } else {
        None
    }
}

/// "report.pdf", 2 → "report (2).pdf"; folders never get an extension split.
pub fn numbered(name: &str, n: u32, is_dir: bool) -> String {
    let (stem, ext) = if is_dir { (name, "") } else { split_ext(name) };
    shorten(&format!("{stem} ({n}){ext}"), 255)
}

/// Names already used in one folder, compared the way Windows and macOS compare them (case
/// insensitively), so "A.txt" and "a.txt" in one offer don't land on the same file.
#[derive(Default)]
pub struct NameSet {
    used: HashSet<String>,
}

impl NameSet {
    /// Returns `name`, or the first free "name (n)" if it's taken, and marks it taken.
    pub fn claim(&mut self, name: &str, is_dir: bool) -> String {
        if self.used.insert(name.to_lowercase()) {
            return name.to_owned();
        }
        for n in 2.. {
            let candidate = numbered(name, n, is_dir);
            if self.used.insert(candidate.to_lowercase()) {
                return candidate;
            }
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_names_are_refused() {
        assert_eq!(sanitize(""), Err(NameError::Empty));
        assert_eq!(sanitize("."), Err(NameError::DotOrDotDot));
        assert_eq!(sanitize(".."), Err(NameError::DotOrDotDot));
    }

    #[test]
    fn traversal_and_separators_cannot_survive() {
        for evil in ["../x", "..\\x", "a/b", "C:\\Windows", "\\\\server\\share", "x:stream", "/etc/passwd"] {
            let s = sanitize(evil).unwrap();
            assert!(!s.contains(['/', '\\', ':']), "{evil} -> {s}");
            assert_ne!(s, "..");
        }
        assert_eq!(sanitize("...").unwrap(), "_");
        assert_eq!(sanitize(". .").unwrap(), "_");
    }

    #[test]
    fn windows_rules() {
        assert_eq!(sanitize("CON").unwrap(), "_CON");
        assert_eq!(sanitize("nul.txt").unwrap(), "_nul.txt");
        assert_eq!(sanitize("com1.log").unwrap(), "_com1.log");
        assert_eq!(sanitize("COM\u{b9}").unwrap(), "_COM\u{b9}");
        assert_eq!(sanitize("console.txt").unwrap(), "console.txt");
        assert_eq!(sanitize("what?.txt").unwrap(), "what_.txt");
        assert_eq!(sanitize("trailing. . ").unwrap(), "trailing");
        assert_eq!(sanitize("tab\there").unwrap(), "tab_here");
    }

    #[test]
    fn disguises_are_removed() {
        assert_eq!(sanitize("photo\u{202e}gnp.exe").unwrap(), "photognp.exe");
        assert_eq!(sanitize("a\u{200b}b").unwrap(), "ab");
        assert_eq!(sanitize("movie.mkv.zipp-part").unwrap(), "movie.mkv.zipp-part_");
    }

    #[test]
    fn unicode_is_kept() {
        assert_eq!(sanitize("Résumé — 東京 🎉.pdf").unwrap(), "Résumé — 東京 🎉.pdf");
    }

    #[test]
    fn long_names_keep_their_extension() {
        let long = format!("{}.jpeg", "é".repeat(400));
        let s = sanitize(&long).unwrap();
        assert!(utf16_len(&s) <= 255);
        assert!(s.ends_with(".jpeg"));
        let emoji = "🎉".repeat(300);
        let s = sanitize(&emoji).unwrap();
        assert!(utf16_len(&s) <= 255);
        assert!(s.chars().all(|c| c == '🎉'), "never splits a surrogate pair");
    }

    #[test]
    fn numbering() {
        assert_eq!(numbered("report.pdf", 2, false), "report (2).pdf");
        assert_eq!(numbered(".env", 3, false), ".env (3)");
        assert_eq!(numbered("v1.2", 2, true), "v1.2 (2)");
        let mut set = NameSet::default();
        assert_eq!(set.claim("A.txt", false), "A.txt");
        assert_eq!(set.claim("a.txt", false), "a (2).txt");
        assert_eq!(set.claim("a.TXT", false), "a (3).TXT");
    }
}
