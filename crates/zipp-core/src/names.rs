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
//! - names longer than the file system takes (255 UTF-16 units, or 255 bytes on Linux) are
//!   shortened, keeping the extension.
//!
//! Apart from that last one the same rules apply on every platform, so a folder received on one
//! OS can be sent on to any other.

use std::collections::{HashMap, HashSet};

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
    // Cut before the checks below, since what's left can be empty, a device's name, or end like a
    // partial item, which would be taken for an abandoned one later and deleted.
    let mut s = shorten(&s, MAX_NAME);
    if s.is_empty() {
        s = "_".to_owned();
    }
    if is_reserved_device(&s) {
        s = shorten(&format!("_{s}"), MAX_NAME);
    }
    Ok(if s.to_ascii_lowercase().ends_with(PARTIAL_SUFFIX) { fit(&s, "_", MAX_NAME) } else { s })
}

/// The longest name a folder takes, counted by [`name_len`].
const MAX_NAME: usize = 255;

/// How much of [`MAX_NAME`] a name uses. Linux counts bytes, so 90 Chinese characters are already
/// too many there; Windows and Apple's systems count UTF-16 units.
fn name_len(s: &str) -> usize {
    if BYTES { s.len() } else { s.chars().map(char::len_utf16).sum() }
}
const BYTES: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// Cuts a name to `max`, keeping an extension of up to 16 characters.
fn shorten(s: &str, max: usize) -> String {
    if name_len(s) <= max {
        return s.to_owned();
    }
    let (stem, ext) = split_ext(s);
    if ext.chars().count() <= 16 { fit(stem, ext, max) } else { fit(s, "", max) }
}

/// `stem` and `end` as one name of at most `max`, cutting only the stem.
fn fit(stem: &str, end: &str, max: usize) -> String {
    let budget = max.saturating_sub(name_len(end));
    if name_len(stem) <= budget {
        return format!("{stem}{end}");
    }
    let mut cut = 0;
    let mut used = 0;
    for (at, c) in stem.char_indices() {
        used += if BYTES { c.len_utf8() } else { c.len_utf16() };
        if used > budget {
            break;
        }
        cut = at + c.len_utf8();
    }
    format!("{}{end}", stem[..cut].trim_end_matches([' ', '.']))
}

/// What a top-level item is called while it arrives: `name`, or its `n`th "name (n)", and the
/// suffix. All of that has to fit, so the longest names lose a little of their end until they're
/// put in place; never the number, or counting up wouldn't reach a new name.
pub fn partial_name(name: &str, n: u32, is_dir: bool) -> String {
    if n < 2 {
        let partial = fit(name, PARTIAL_SUFFIX, MAX_NAME);
        // Cut here, a name can still end up a device's.
        return if is_reserved_device(&partial) { fit(&format!("_{name}"), PARTIAL_SUFFIX, MAX_NAME) } else { partial };
    }
    numbered_within(name, n, is_dir, MAX_NAME - PARTIAL_SUFFIX.len()) + PARTIAL_SUFFIX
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

/// "report.pdf", 2 → "report (2).pdf"; folders never get an extension split. The number always
/// stays, however long the name, so counting up always reaches a new name.
pub fn numbered(name: &str, n: u32, is_dir: bool) -> String {
    numbered_within(name, n, is_dir, MAX_NAME)
}

fn numbered_within(name: &str, n: u32, is_dir: bool, max: usize) -> String {
    let (stem, ext) = if is_dir { (name, "") } else { split_ext(name) };
    if ext.chars().count() <= 16 { fit(stem, &format!(" ({n}){ext}"), max) } else { fit(name, &format!(" ({n})"), max) }
}

/// Names already used in one folder, compared the way Windows and macOS compare them (case
/// insensitively), so "A.txt" and "a.txt" in one offer don't land on the same file.
///
/// It keeps the number to try next, so an offer of thousands of files with one name doesn't
/// count up from 2 for every one of them. Long names that differ only where they'd be cut to
/// make room for a number would try the same ones, so they share theirs.
#[derive(Default)]
pub struct NameSet {
    used: HashSet<String>,
    next: HashMap<String, u32>,
}

impl NameSet {
    /// Marks `name` taken, unless it is already.
    pub fn take(&mut self, name: &str) -> bool {
        self.used.insert(name.to_lowercase())
    }

    /// The next number to try for a `name` that's taken.
    pub fn next_number(&mut self, name: &str, is_dir: bool) -> u32 {
        let n = self.next.entry(partial_name(name, u32::MAX, is_dir).to_lowercase()).or_insert(2);
        *n += 1;
        *n - 1
    }

    /// Returns `name`, or the first free "name (n)" if it's taken, and marks it taken.
    pub fn claim(&mut self, name: &str, is_dir: bool) -> String {
        if self.take(name) {
            return name.to_owned();
        }
        loop {
            let candidate = numbered(name, self.next_number(name, is_dir), is_dir);
            if self.take(&candidate) {
                return candidate;
            }
        }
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
        assert!(name_len(&s) <= 255);
        assert!(s.ends_with(".jpeg"));
        let emoji = "🎉".repeat(300);
        let s = sanitize(&emoji).unwrap();
        assert!(name_len(&s) <= 255);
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

    #[test]
    fn a_number_survives_the_longest_names() {
        for name in ["x".repeat(255), format!("{}.jpeg", "x".repeat(250)), format!("a.{}", "x".repeat(253)), "東".repeat(255)] {
            let name = sanitize(&name).unwrap();
            let two = numbered(&name, 2, false);
            assert!(two.contains(" (2)") && name_len(&two) <= 255, "{two}");
            // Used to count up for ever, as every number was cut off again.
            let mut set = NameSet::default();
            assert_eq!(set.claim(&name, false), name);
            assert_eq!(set.claim(&name, false), two);
            let partials: HashSet<String> = [1, 2, 3, 10, u32::MAX].iter().map(|n| partial_name(&name, *n, false)).collect();
            assert_eq!(partials.len(), 5, "{partials:?}");
            assert!(partials.iter().all(|p| name_len(p) <= 255 && p.ends_with(PARTIAL_SUFFIX)));
        }
        assert_eq!(partial_name("report.pdf", 1, false), "report.pdf.zipp-part");
        assert_eq!(partial_name("report.pdf", 2, false), "report (2).pdf.zipp-part");
        assert_eq!(partial_name("v1.2", 2, true), "v1.2 (2).zipp-part");
    }

    #[test]
    fn a_name_cut_short_never_ends_like_a_partial_one() {
        for name in [format!("{}.zipp-part{}", "x".repeat(245), "z".repeat(10)), format!("{}.zipp-part", "x".repeat(245)), format!("{}.zipp-part", "x".repeat(300)), "a.ZIPP-part".into()] {
            let clean = sanitize(&name).unwrap();
            assert!(!clean.to_ascii_lowercase().ends_with(PARTIAL_SUFFIX) && name_len(&clean) <= 255, "{clean}");
        }
    }

    #[test]
    fn a_name_cut_short_is_never_empty_or_a_device() {
        assert_eq!(sanitize(&format!("CON{}x", " ".repeat(300))).unwrap(), "_CON");
        assert_eq!(sanitize(&format!("{}{}", ".".repeat(260), "a".repeat(20))).unwrap(), "_");
        let nul = sanitize(&format!("nul.{}", "a".repeat(251))).unwrap();
        assert!(nul.starts_with("_nul.") && name_len(&nul) <= 255, "{nul}");
        // Short enough to keep, but not with the suffix it has while it arrives.
        let con = format!("CON{}x", " ".repeat(246));
        assert_eq!(sanitize(&con).unwrap(), con);
        assert_eq!(partial_name(&con, 1, false), format!("_CON{PARTIAL_SUFFIX}"));
    }

    #[test]
    fn long_names_that_differ_only_at_the_end_are_numbered_quickly() {
        let mut set = NameSet::default();
        let t0 = std::time::Instant::now();
        // Each is its own name, twice: the second needs a number, and all are cut to the same.
        for i in 0..20_000 {
            let name = format!("{}{i:05}", "x".repeat(250));
            assert_eq!(set.claim(&name, false), name);
            assert!(name_len(&set.claim(&name, false)) <= 255);
        }
        assert!(t0.elapsed().as_secs() < 5, "{:?}", t0.elapsed());
    }

    #[test]
    fn a_name_used_thousands_of_times_is_numbered_quickly() {
        let mut set = NameSet::default();
        let t0 = std::time::Instant::now();
        let last = (0..50_000).map(|_| set.claim("a.txt", false)).last().unwrap();
        assert_eq!(last, "a (50000).txt");
        assert!(t0.elapsed().as_secs() < 5, "{:?}", t0.elapsed());
    }
}
