//! What's being sent, from both ends.
//!
//! [`Outgoing::build`] walks what the user picked into offer entries. Inside a folder,
//! symbolic links and junctions are skipped, never followed: following them could loop forever
//! or send files from outside the folder the user chose. A link the user picked directly is
//! followed, since they picked it.
//!
//! [`Plan::new`] checks an incoming offer and decides where each entry goes. Each top-level item
//! first arrives under a temporary name ending in [`names::PARTIAL_SUFFIX`] and is renamed into
//! place only after every file has been verified. Nested names come from the offer (cleaned and
//! de-duplicated) and live inside a folder this transfer created, so they can't collide with,
//! or write through, anything that was already on disk.

use crate::names::{self, NameSet};
use crate::proto::{Entry, EntryKind, MAX_ENTRIES, Offer, ROOT};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};

pub struct Outgoing {
    pub entries: Vec<Entry>,
    /// The file to read, for each `File` entry (None for folders).
    pub sources: Vec<Option<PathBuf>>,
    /// Links and unreadable items that were left out.
    pub skipped: Vec<PathBuf>,
    /// Some of what was left out couldn't be read (no permission, say), rather than being a
    /// link: it may be readable another time.
    pub unreadable: bool,
}

fn modified_ms(meta: &std::fs::Metadata) -> Option<i64> {
    let t = meta.modified().ok()?;
    let d = t.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(d.as_millis()).ok()
}

fn display_name(path: &Path) -> String {
    match path.file_name() {
        Some(n) => n.to_string_lossy().into_owned(),
        // A drive root such as "D:\".
        None => path.to_string_lossy().trim_end_matches(['\\', '/']).replace(':', "") + " drive",
    }
}

impl Outgoing {
    pub fn build(paths: &[PathBuf]) -> io::Result<Outgoing> {
        let mut out = Outgoing { entries: Vec::new(), sources: Vec::new(), skipped: Vec::new(), unreadable: false };
        for path in paths {
            // Picked directly: follow a link to what it points at.
            let meta = std::fs::metadata(path)?;
            out.add(ROOT, path, &meta)?;
        }
        if out.entries.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "nothing to send"));
        }
        Ok(out)
    }

    fn push(&mut self, entry: Entry, source: Option<PathBuf>) -> io::Result<u32> {
        if self.entries.len() >= MAX_ENTRIES {
            return Err(io::Error::other(format!("more than {MAX_ENTRIES} files and folders")));
        }
        self.entries.push(entry);
        self.sources.push(source);
        Ok((self.entries.len() - 1) as u32)
    }

    fn add(&mut self, parent: u32, path: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
        let name = display_name(path);
        if meta.is_file() {
            let e = Entry { parent, name, kind: EntryKind::File, size: meta.len(), modified: modified_ms(meta) };
            self.push(e, Some(path.to_path_buf()))?;
            return Ok(());
        }
        if !meta.is_dir() {
            self.skipped.push(path.to_path_buf());
            return Ok(());
        }
        // Folders are walked with an explicit stack, parents always before their children.
        let top = self.push(Entry { parent, name, kind: EntryKind::Dir, size: 0, modified: modified_ms(meta) }, None)?;
        let mut stack = vec![(top, path.to_path_buf())];
        while let Some((index, dir)) = stack.pop() {
            let mut children: Vec<_> = match std::fs::read_dir(&dir) {
                // One that couldn't be read is left out, and what was picked isn't all known.
                Ok(rd) => rd.filter_map(|e| e.map_err(|_| self.unreadable = true).ok()).collect(),
                Err(_) => {
                    self.skipped.push(dir);
                    self.unreadable = true;
                    continue;
                }
            };
            children.sort_by_key(|e| e.file_name());
            let mut subdirs = Vec::new();
            for child in children {
                let child_path = child.path();
                // file_type() doesn't follow links; on Windows it reports junctions as links too.
                let Ok(ft) = child.file_type() else {
                    self.skipped.push(child_path);
                    self.unreadable = true;
                    continue;
                };
                if ft.is_symlink() {
                    self.skipped.push(child_path);
                    continue;
                }
                let Ok(m) = child.metadata() else {
                    self.skipped.push(child_path);
                    self.unreadable = true;
                    continue;
                };
                let name = child.file_name().to_string_lossy().into_owned();
                if ft.is_dir() {
                    let i = self.push(Entry { parent: index, name, kind: EntryKind::Dir, size: 0, modified: modified_ms(&m) }, None)?;
                    subdirs.push((i, child_path));
                } else if ft.is_file() {
                    let e = Entry { parent: index, name, kind: EntryKind::File, size: m.len(), modified: modified_ms(&m) };
                    self.push(e, Some(child_path))?;
                } else {
                    self.skipped.push(child_path);
                }
            }
            // Reverse so the stack pops them in name order.
            stack.extend(subdirs.into_iter().rev());
        }
        Ok(())
    }

    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).fold(0u64, u64::saturating_add)
    }
}

/// A short title for a set of entries: "Photos", "report.pdf", "Photos and 2 more".
/// Names are cleaned the way a receiver would clean them, so a title never shows invisible or
/// direction-changing characters.
pub fn title(entries: &[Entry]) -> String {
    let tops: Vec<String> = entries.iter().filter(|e| e.parent == ROOT).map(|e| names::sanitize(&e.name).unwrap_or_else(|_| "_".into())).collect();
    title_of(&tops)
}

pub fn title_of(tops: &[String]) -> String {
    match tops {
        [] => "Nothing".to_owned(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} and {} more", rest.len()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PlanError {
    /// The offer is malformed: a bad parent, a "..", an impossible size. Only a broken or
    /// hostile sender produces one.
    Invalid(String),
    /// A path would be longer than the file system allows.
    TooDeep,
    /// The download folder can't be made or used.
    Folder(String),
}

/// Where one top-level item is being written, and where it goes when it's complete.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Top {
    pub entry: u32,
    pub partial: PathBuf,
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Plan {
    pub dest: PathBuf,
    /// Local path for every entry, under its top-level item's partial name.
    pub paths: Vec<PathBuf>,
    pub tops: Vec<Top>,
    pub total_bytes: u64,
    pub file_count: usize,
}

/// Longest path, in UTF-16 units, that Windows accepts through the `\\?\` prefix.
const MAX_PATH_UNITS: usize = 32_000;
const MAX_DEPTH: usize = 512;

impl Plan {
    /// Validates an offer and places it in `dest`. Top-level names avoid whatever already
    /// exists in `dest`, both under their final names and their partial names.
    pub fn new(offer: &Offer, dest: &Path) -> Result<Plan, PlanError> {
        Plan::new_avoiding(offer, dest, &|_| false)
    }

    /// [`Plan::new`], also steering clear of partial paths that `taken` says are spoken for:
    /// ones another transfer has planned but not created yet.
    pub fn new_avoiding(offer: &Offer, dest: &Path, taken: &dyn Fn(&Path) -> bool) -> Result<Plan, PlanError> {
        let entries = &offer.entries;
        if entries.is_empty() {
            return Err(PlanError::Invalid("empty offer".into()));
        }
        let mut paths: Vec<PathBuf> = Vec::with_capacity(entries.len());
        let mut depth: Vec<u16> = Vec::with_capacity(entries.len());
        let mut sets: HashMap<u32, NameSet> = HashMap::new();
        let mut tops = Vec::new();
        let mut total: u64 = 0;
        let mut files = 0usize;
        let dest_units = dest.as_os_str().len();

        for (i, e) in entries.iter().enumerate() {
            let clean = names::sanitize(&e.name).map_err(|err| PlanError::Invalid(format!("entry {i}: {err:?}")))?;
            if e.kind == EntryKind::File {
                total = total.checked_add(e.size).ok_or_else(|| PlanError::Invalid("sizes overflow".into()))?;
                files += 1;
            }
            let is_dir = e.kind == EntryKind::Dir;
            if e.parent == ROOT {
                let (name, partial) = free_top_name(dest, &clean, is_dir, sets.entry(ROOT).or_default(), taken);
                let partial_path = dest.join(&partial);
                tops.push(Top { entry: i as u32, partial: partial_path.clone(), name, is_dir });
                paths.push(partial_path);
                depth.push(1);
            } else {
                let p = e.parent as usize;
                if p >= i {
                    return Err(PlanError::Invalid(format!("entry {i} names a later parent")));
                }
                if entries[p].kind != EntryKind::Dir {
                    return Err(PlanError::Invalid(format!("entry {i}'s parent is a file")));
                }
                let d = depth[p] + 1;
                if d as usize > MAX_DEPTH {
                    return Err(PlanError::TooDeep);
                }
                let name = sets.entry(e.parent).or_default().claim(&clean, is_dir);
                let path = paths[p].join(&name);
                if path.as_os_str().len() + 8 > MAX_PATH_UNITS.max(dest_units) {
                    return Err(PlanError::TooDeep);
                }
                paths.push(path);
                depth.push(d);
            }
        }
        Ok(Plan { dest: dest.to_path_buf(), paths, tops, total_bytes: total, file_count: files })
    }
}

/// Picks a top-level name that's free in `dest` and in this offer, together with its partial
/// name: "Photos" + "Photos.zipp-part", or "Photos (2)" + "Photos (2).zipp-part".
fn free_top_name(dest: &Path, clean: &str, is_dir: bool, set: &mut NameSet, taken: &dyn Fn(&Path) -> bool) -> (String, String) {
    let mut candidate = clean.to_owned();
    let mut n = 1;
    loop {
        let partial = names::partial_name(clean, n, is_dir);
        // The partial name is spoken for as well: two of the longest names can share one. No
        // cleaned name ends like a partial one, so the two kinds never meet.
        if set.take(&candidate) && !taken(&dest.join(&partial)) && dest.join(&candidate).symlink_metadata().is_err() && dest.join(&partial).symlink_metadata().is_err() && set.take(&partial) {
            return (candidate, partial);
        }
        n = set.next_number(clean, is_dir);
        candidate = names::numbered(clean, n, is_dir);
    }
}

/// Moves a finished top-level item from its partial name to its final name. If something took
/// the final name while the transfer ran, the next free "name (n)" is used instead. Returns the
/// path it ended up at.
///
/// Another app looking at what just arrived (Explorer making thumbnails, the search indexer, a
/// sync app) can hold a file for a moment, which Windows refuses a rename for: tried again a
/// few times over about two seconds before giving up.
pub fn finish_top(top: &Top, dest: &Path) -> io::Result<PathBuf> {
    let mut waits = 0;
    let mut n = 1;
    while n < 10_000 {
        let name = if n == 1 { top.name.clone() } else { names::numbered(&top.name, n, top.is_dir) };
        let target = dest.join(&name);
        match crate::fsx::rename_no_replace(&top.partial, &target) {
            Ok(()) => return Ok(target),
            Err(_) if target.symlink_metadata().is_ok() => n += 1,
            Err(e) if held_by_another_app(&e) && waits < 8 => {
                waits += 1;
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("no free name for the received item"))
}

/// Windows' refusals while another app has a file open: access denied (a folder with an open
/// file in it), a sharing violation and a lock violation.
fn held_by_another_app(e: &io::Error) -> bool {
    cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("zipp-manifest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn e(parent: u32, name: &str, dir: bool, size: u64) -> Entry {
        Entry { parent, name: name.into(), kind: if dir { EntryKind::Dir } else { EntryKind::File }, size, modified: None }
    }

    fn offer(entries: Vec<Entry>) -> Offer {
        Offer { transfer: [0; 16], entries }
    }

    #[test]
    fn walk_keeps_structure_and_order() {
        let root = tmp("walk");
        let src = root.join("Album");
        std::fs::create_dir_all(src.join("b/deep")).unwrap();
        std::fs::create_dir_all(src.join("a")).unwrap();
        std::fs::create_dir_all(src.join("empty")).unwrap();
        std::fs::write(src.join("b/deep/x.txt"), b"xx").unwrap();
        std::fs::write(src.join("a/y.txt"), b"y").unwrap();
        std::fs::write(src.join("z.bin"), b"").unwrap();
        let out = Outgoing::build(std::slice::from_ref(&src)).unwrap();
        let names: Vec<_> = out.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["Album", "a", "b", "empty", "z.bin", "y.txt", "deep", "x.txt"]);
        for (i, e) in out.entries.iter().enumerate() {
            assert!(e.parent == ROOT || (e.parent as usize) < i);
        }
        assert_eq!(out.total_bytes(), 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn links_inside_folders_are_skipped() {
        let root = tmp("links");
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("real.txt"), b"r").unwrap();
        // A junction back to its own parent would loop forever if followed. mklink /J needs no
        // admin rights.
        let status = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(src.join("loop")).arg(&root).output().unwrap();
        assert!(status.status.success());
        let out = Outgoing::build(std::slice::from_ref(&src)).unwrap();
        assert_eq!(out.entries.len(), 2);
        assert_eq!(out.skipped.len(), 1);
        std::fs::remove_dir(src.join("loop")).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plan_places_and_dedupes() {
        let dest = tmp("plan");
        std::fs::write(dest.join("report.pdf"), b"existing").unwrap();
        let o = offer(vec![
            e(ROOT, "report.pdf", false, 5),
            e(ROOT, "Photos", true, 0),
            e(1, "A.jpg", false, 1),
            e(1, "a.jpg", false, 2),
            e(1, "sub", true, 0),
            e(4, "..\\..\\evil", false, 3),
        ]);
        let plan = Plan::new(&o, &dest).unwrap();
        assert_eq!(plan.tops[0].name, "report (2).pdf");
        assert_eq!(plan.tops[1].name, "Photos");
        assert_eq!(plan.paths[2], dest.join("Photos.zipp-part").join("A.jpg"));
        assert_eq!(plan.paths[3], dest.join("Photos.zipp-part").join("a (2).jpg"));
        assert_eq!(plan.paths[5], dest.join("Photos.zipp-part").join("sub").join(".._.._evil"));
        for p in &plan.paths {
            assert!(p.starts_with(&dest));
        }
        assert_eq!(plan.total_bytes, 11);
        assert_eq!(plan.file_count, 4);
        std::fs::remove_dir_all(&dest).unwrap();
    }

    #[test]
    fn same_and_longest_names_in_one_offer_each_get_a_place() {
        let dest = tmp("long");
        let long = "x".repeat(255);
        // Alike up to where the partial suffix cuts them.
        let twin = format!("{}y", "x".repeat(254));
        let o = offer(vec![e(ROOT, "a.txt", false, 1), e(ROOT, "a.txt", false, 1), e(ROOT, "A.txt", false, 1), e(ROOT, &long, false, 1), e(ROOT, &long, false, 1), e(ROOT, &twin, false, 1)]);
        let plan = Plan::new(&o, &dest).unwrap();
        let names: Vec<_> = plan.tops.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names[..3], ["a.txt", "a (2).txt", "A (3).txt"]);
        let mut partials: Vec<_> = plan.tops.iter().map(|t| &t.partial).collect();
        partials.sort();
        partials.dedup();
        assert_eq!(partials.len(), 6);
        // The file system takes every one, and they can all be put in place.
        for t in &plan.tops {
            std::fs::File::create_new(&t.partial).unwrap();
        }
        for t in &plan.tops {
            assert_eq!(finish_top(t, &dest).unwrap(), dest.join(&t.name));
        }
        std::fs::remove_dir_all(&dest).unwrap();
    }

    #[test]
    fn plan_refuses_malformed_trees() {
        let dest = tmp("bad");
        let bad = [
            vec![],
            vec![e(ROOT, "..", true, 0)],
            vec![e(ROOT, "", false, 0)],
            vec![e(0, "self", true, 0)],
            vec![e(1, "fwd", false, 0), e(ROOT, "d", true, 0)],
            vec![e(ROOT, "f", false, 1), e(0, "child-of-file", false, 1)],
            vec![e(ROOT, "a", false, u64::MAX), e(ROOT, "b", false, 1)],
        ];
        for entries in bad {
            assert!(matches!(Plan::new(&offer(entries.clone()), &dest), Err(PlanError::Invalid(_))), "{entries:?}");
        }
        let mut deep = vec![e(ROOT, "d", true, 0)];
        for i in 0..600 {
            deep.push(e(i, "d", true, 0));
        }
        assert_eq!(Plan::new(&offer(deep), &dest).unwrap_err(), PlanError::TooDeep);
        std::fs::remove_dir_all(&dest).unwrap();
    }

    #[test]
    fn finishing_never_overwrites() {
        let dest = tmp("finish");
        let o = offer(vec![e(ROOT, "a.txt", false, 1)]);
        let plan = Plan::new(&o, &dest).unwrap();
        std::fs::write(&plan.tops[0].partial, b"new").unwrap();
        // Something takes the name while the transfer runs.
        std::fs::write(dest.join("a.txt"), b"old").unwrap();
        let landed = finish_top(&plan.tops[0], &dest).unwrap();
        assert_eq!(landed, dest.join("a (2).txt"));
        assert_eq!(std::fs::read(dest.join("a.txt")).unwrap(), b"old");
        std::fs::remove_dir_all(&dest).unwrap();
    }

    /// Another app holding what just arrived for a moment (a thumbnailer, say) doesn't lose it.
    #[cfg(windows)]
    #[test]
    fn a_file_held_for_a_moment_is_still_put_in_place() {
        use std::os::windows::fs::OpenOptionsExt;
        let dest = tmp("held");
        let partial = dest.join("photo.jpg.zipp-part");
        std::fs::write(&partial, b"x").unwrap();
        // Opened sharing nothing, as an app reading it might: Windows refuses to rename it.
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&partial).unwrap();
        let let_go = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(held);
        });
        let top = Top { entry: 0, partial, name: "photo.jpg".into(), is_dir: false };
        assert_eq!(finish_top(&top, &dest).unwrap(), dest.join("photo.jpg"));
        let_go.join().unwrap();
        std::fs::remove_dir_all(&dest).unwrap();
    }
}
