//! Picking up interrupted transfers where they stopped.
//!
//! When a connection drops part-way, the receiver keeps what it has written (still under the
//! partial names) and remembers it here: which device sent it, which files (a fingerprint of the
//! offer), where each one went and how many bytes of each are on disk. If the same device later
//! offers the same files, the receiver answers with those byte counts and the sender carries on
//! from there.
//!
//! Nothing here is trusted blindly: both sides hash the part already transferred from their own
//! copy, so the SHA-256 checked at the end still covers every byte, and a damaged partial file
//! fails that check instead of producing a damaged result.

use crate::identity::DeviceId;
use crate::manifest::Plan;
use crate::proto::{Entry, EntryKind};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// How long kept partial data waits for its sender to come back.
pub const KEEP_SECS: i64 = 7 * 24 * 3600;
/// Interrupted transfers remembered at once; the oldest goes first.
pub const MAX_KEPT: usize = 16;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Partial {
    pub peer: DeviceId,
    pub fingerprint: String,
    /// [`shape`] of the offer, to spot the same files sent again after they changed.
    #[serde(default)]
    pub shape: String,
    pub plan: Plan,
    /// Bytes on disk for each entry (0 for folders and files not started).
    pub held: Vec<u64>,
    /// When it was interrupted, or started (Unix seconds).
    pub when: i64,
    /// Being written right now. Never saved: after a crash, a record of a running transfer is
    /// simply an interrupted one.
    #[serde(skip)]
    pub active: bool,
}

impl Partial {
    pub fn held_bytes(&self) -> u64 {
        self.held.iter().sum()
    }

    /// The same transfer from the same device, written to the same place.
    fn same(&self, other: &Partial) -> bool {
        self.peer == other.peer && self.fingerprint == other.fingerprint && self.plan.tops == other.plan.tops
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Store {
    pub items: Vec<Partial>,
}

/// Identifies an offer's contents, so the same files sent again can be recognised. The
/// transfer's random ID is left out on purpose: a retry gets a new one.
pub fn fingerprint(peer: &DeviceId, entries: &[Entry]) -> String {
    digest(peer, entries, true)
}

/// Like [`fingerprint`], but of the names and layout only: the same files, perhaps changed
/// since.
pub fn shape(peer: &DeviceId, entries: &[Entry]) -> String {
    digest(peer, entries, false)
}

fn digest(peer: &DeviceId, entries: &[Entry], contents: bool) -> String {
    let mut h = ring::digest::Context::new(&ring::digest::SHA256);
    h.update(&[contents as u8]);
    h.update(&peer.0);
    h.update(&(entries.len() as u64).to_le_bytes());
    for e in entries {
        h.update(&e.parent.to_le_bytes());
        h.update(&(e.name.len() as u64).to_le_bytes());
        h.update(e.name.as_bytes());
        h.update(&[if e.kind == EntryKind::Dir { 1 } else { 0 }]);
        if !contents {
            continue;
        }
        h.update(&e.size.to_le_bytes());
        match e.modified {
            Some(ms) => {
                h.update(&[1]);
                h.update(&ms.to_le_bytes());
            }
            None => h.update(&[0]),
        }
    }
    crate::base32::encode(h.finish().as_ref())
}

/// A path as a key for comparing: Windows file names ignore case.
pub fn path_key(p: &Path) -> String {
    p.to_string_lossy().to_lowercase()
}

/// Whether the partial data on disk still matches what was recorded: every top-level item is
/// where it was left, and every file that has data holds at least that many bytes.
pub fn still_there(p: &Partial, entries: &[Entry], dest: &Path) -> bool {
    if p.plan.dest != dest || p.plan.paths.len() != entries.len() || p.held.len() != entries.len() {
        return false;
    }
    for t in &p.plan.tops {
        // A top-level file that hadn't started yet was never created; it starts from 0.
        if !t.is_dir && p.held.get(t.entry as usize) == Some(&0) {
            continue;
        }
        match t.partial.symlink_metadata() {
            Ok(m) if m.is_dir() == t.is_dir && !m.file_type().is_symlink() => {}
            _ => return false,
        }
    }
    for (k, e) in entries.iter().enumerate() {
        let held = p.held[k];
        if held == 0 {
            continue;
        }
        if e.kind != EntryKind::File || held > e.size {
            return false;
        }
        match p.plan.paths[k].symlink_metadata() {
            Ok(m) if m.is_file() && m.len() >= held => {}
            _ => return false,
        }
    }
    true
}

/// Files flushed per checkpoint at most, so a transfer of many small files doesn't spend its
/// time flushing; the rest are counted at a later checkpoint.
const MAX_FLUSH: usize = 16;

/// How much of a running transfer is safe on disk: what would survive a power cut, not just
/// what's in Windows' cache. Files that grew since `durable` (up to [`MAX_FLUSH`] of them) are
/// flushed and counted at what `now` says; the others keep their `durable` count. Run on its
/// own thread, beside the one writing.
pub fn flush(paths: &[std::path::PathBuf], durable: &[u64], now: &[u64]) -> Vec<u64> {
    let mut out = durable.to_vec();
    let grew = (0..now.len().min(durable.len()).min(paths.len())).filter(|&k| now[k] > durable[k]);
    for k in grew.take(MAX_FLUSH) {
        // Flushing through a handle of our own reaches the data written through the writer's.
        if std::fs::OpenOptions::new().write(true).open(&paths[k]).and_then(|f| f.sync_data()).is_ok() {
            out[k] = now[k];
        }
    }
    out
}

/// Deletes a kept transfer's partial data. Only paths that still carry the partial suffix are
/// touched, so nothing that was finished, renamed or replaced in the meantime is lost.
pub fn discard(p: &Partial) {
    discard_plan(&p.plan);
}

/// [`discard`], for a plan alone.
pub fn discard_plan(plan: &Plan) {
    for t in &plan.tops {
        let is_partial = t.partial.file_name().is_some_and(|n| n.to_string_lossy().ends_with(crate::names::PARTIAL_SUFFIX));
        if !is_partial {
            continue;
        }
        let _ = if t.is_dir { std::fs::remove_dir_all(&t.partial) } else { std::fs::remove_file(&t.partial) };
    }
}

impl Store {
    /// Marks the record for this peer and offer as in use, if there is one that isn't already,
    /// and returns a copy. It stays on record (and on disk) meanwhile, so a crash while the
    /// person decides doesn't lose it; [`release`](Store::release) puts it back unchanged.
    pub fn claim(&mut self, peer: &DeviceId, fingerprint: &str) -> Option<Partial> {
        let p = self.items.iter_mut().find(|p| !p.active && p.peer == *peer && p.fingerprint == fingerprint)?;
        p.active = true;
        Some(p.clone())
    }

    /// Hands back a claimed record, still dated from when it was interrupted: offering it
    /// again doesn't make it any newer.
    pub fn release(&mut self, p: &Partial) {
        if let Some(x) = self.items.iter_mut().find(|x| x.same(p)) {
            x.active = false;
        }
    }

    /// The partial paths of every record, lowercased (Windows names ignore case).
    pub fn partial_paths(&self) -> impl Iterator<Item = String> + '_ {
        self.items.iter().flat_map(|p| p.plan.tops.iter().map(|t| path_key(&t.partial)))
    }

    /// Takes out records from this peer of the same files as they were before they changed:
    /// their data is out of date, and in the way of the new copy's names.
    pub fn take_outdated(&mut self, peer: &DeviceId, shape: &str) -> Vec<Partial> {
        let (old, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.items).into_iter().partition(|p| !p.active && p.peer == *peer && !p.shape.is_empty() && p.shape == shape);
        self.items = keep;
        old
    }

    /// Remembers a transfer (running, or interrupted), replacing an older record of the same
    /// one. Returns records pushed out to make room, whose data the caller should discard.
    pub fn put(&mut self, p: Partial) -> Vec<Partial> {
        self.items.retain(|x| !x.same(&p));
        self.items.push(p);
        let mut gone = Vec::new();
        while self.items.len() > MAX_KEPT {
            // The oldest that isn't being written right now.
            let Some(i) = self.items.iter().position(|x| !x.active) else { break };
            gone.push(self.items.remove(i));
        }
        gone
    }

    /// Updates how much of a running transfer is on disk. Returns whether anything changed.
    pub fn checkpoint(&mut self, p: &Partial, held: &[u64], now: i64) -> bool {
        match self.items.iter_mut().find(|x| x.same(p)) {
            Some(x) if x.held != held => {
                x.held = held.to_vec();
                x.when = now;
                true
            }
            _ => false,
        }
    }

    /// Forgets a transfer (it finished, or its data is gone). Returns whether it was there.
    pub fn remove(&mut self, p: &Partial) -> bool {
        let before = self.items.len();
        self.items.retain(|x| !x.same(p));
        self.items.len() != before
    }

    /// Removes records older than [`KEEP_SECS`] and returns them.
    pub fn expire(&mut self, now: i64) -> Vec<Partial> {
        let (old, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.items).into_iter().partition(|p| !p.active && now - p.when > KEEP_SECS);
        self.items = keep;
        old
    }
}

/// Deletes partial items in `dir` that no record refers to and that haven't changed for
/// `min_age`. They're left by a transfer whose record never got written (a crash at just the
/// wrong moment, or an older version), so nothing could ever pick them up.
pub fn sweep(dir: &Path, store: &Store, min_age: std::time::Duration) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let known: std::collections::HashSet<String> = store.partial_paths().collect();
    for e in rd.flatten() {
        let path = e.path();
        if !e.file_name().to_string_lossy().ends_with(crate::names::PARTIAL_SUFFIX) || known.contains(&path_key(&path)) {
            continue;
        }
        let Ok(m) = path.symlink_metadata() else { continue };
        let old = m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age >= min_age);
        if !old || m.file_type().is_symlink() {
            continue;
        }
        let _ = if m.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::ROOT;

    fn entry(name: &str, size: u64, modified: Option<i64>) -> Entry {
        Entry { parent: ROOT, name: name.into(), kind: EntryKind::File, size, modified }
    }

    #[test]
    fn fingerprints_tell_offers_apart() {
        let a = DeviceId([1; 32]);
        let b = DeviceId([2; 32]);
        let x = vec![entry("x.bin", 10, Some(5))];
        assert_eq!(fingerprint(&a, &x), fingerprint(&a, &x));
        assert_ne!(fingerprint(&a, &x), fingerprint(&b, &x), "another device");
        assert_ne!(fingerprint(&a, &x), fingerprint(&a, &[entry("x.bin", 11, Some(5))]), "another size");
        assert_ne!(fingerprint(&a, &x), fingerprint(&a, &[entry("x.bin", 10, Some(6))]), "changed since");
        assert_ne!(fingerprint(&a, &x), fingerprint(&a, &[entry("x.bin", 10, None)]));
        // The shape ignores changes to the contents, but not to the names.
        assert_eq!(shape(&a, &x), shape(&a, &[entry("x.bin", 11, Some(6))]));
        assert_ne!(shape(&a, &x), shape(&a, &[entry("y.bin", 10, Some(5))]));
        assert_ne!(shape(&a, &x), fingerprint(&a, &x));
    }

    fn partial(peer: u8, fp: &str, when: i64) -> Partial {
        let plan = Plan { dest: "C:\\d".into(), paths: vec![], tops: vec![], total_bytes: 0, file_count: 0 };
        Partial { peer: DeviceId([peer; 32]), fingerprint: fp.into(), shape: String::new(), plan, held: vec![], when, active: false }
    }

    #[test]
    fn the_store_keeps_one_per_offer_and_forgets_old_ones() {
        let mut s = Store::default();
        assert!(s.put(partial(1, "a", 100)).is_empty());
        assert!(s.put(partial(1, "a", 200)).is_empty());
        assert_eq!(s.items.len(), 1);
        assert_eq!(s.items[0].when, 200);
        for k in 0..MAX_KEPT as u8 {
            s.put(partial(2, &k.to_string(), 300));
        }
        assert_eq!(s.items.len(), MAX_KEPT);
        assert!(s.claim(&DeviceId([1; 32]), "a").is_none(), "the oldest made room");
        assert!(s.claim(&DeviceId([2; 32]), "3").is_some());
        let old = s.expire(300 + KEEP_SECS + 1);
        assert_eq!(old.len(), MAX_KEPT - 1);
        assert_eq!(s.items.len(), 1, "only the one in use is left");
    }

    #[test]
    fn a_claimed_record_stays_on_record_and_keeps_its_date() {
        let mut s = Store::default();
        s.put(partial(1, "a", 100));
        let p = s.claim(&DeviceId([1; 32]), "a").unwrap();
        assert_eq!(s.items.len(), 1, "still there, in case of a crash");
        assert!(s.claim(&DeviceId([1; 32]), "a").is_none(), "not twice at once");
        assert!(s.expire(100 + KEEP_SECS + 1).is_empty(), "not expired while in use");
        s.release(&p);
        assert_eq!(s.items[0].when, 100, "offering it again doesn't freshen it");
        assert!(s.claim(&DeviceId([1; 32]), "a").is_some());
    }

    #[test]
    fn a_running_transfer_is_never_handed_out_or_pushed_out() {
        let mut s = Store::default();
        let running = Partial { active: true, ..partial(1, "a", 100) };
        s.put(running.clone());
        assert!(s.claim(&DeviceId([1; 32]), "a").is_none(), "in use");
        for k in 0..MAX_KEPT as u8 + 3 {
            s.put(partial(2, &k.to_string(), 200));
        }
        assert!(s.items.iter().any(|p| p.active), "not pushed out");
        assert!(s.expire(100 + KEEP_SECS + 1).iter().all(|p| !p.active));
        assert!(s.checkpoint(&running, &[5], 300));
        assert!(!s.checkpoint(&running, &[5], 400), "unchanged");
        assert!(s.remove(&running));
        assert!(!s.remove(&running));
    }

    #[test]
    fn the_sweep_removes_only_unrecorded_partials() {
        let dir = std::env::temp_dir().join(format!("zipp-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder.zipp-part")).unwrap();
        for f in ["orphan.bin.zipp-part", "kept.bin.zipp-part", "finished.bin"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let top = crate::manifest::Top { entry: 0, partial: dir.join("kept.bin.zipp-part"), name: "kept.bin".into(), is_dir: false };
        let plan = Plan { dest: dir.clone(), paths: vec![top.partial.clone()], tops: vec![top], total_bytes: 1, file_count: 1 };
        let store = Store { items: vec![Partial { plan, ..partial(1, "a", 0) }] };
        sweep(&dir, &store, std::time::Duration::ZERO);
        let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["finished.bin", "kept.bin.zipp-part"]);
        // Recent ones are left alone: another copy of the app might be writing them.
        std::fs::write(dir.join("new.bin.zipp-part"), b"x").unwrap();
        sweep(&dir, &store, std::time::Duration::from_secs(3600));
        assert!(dir.join("new.bin.zipp-part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
