//! Settings, trusted devices and history, as small JSON files.
//!
//! Every field has a default and unknown fields are ignored, so a damaged or older file never
//! stops the app; at worst a setting falls back to its default. Files are written to a
//! temporary name and then renamed over the old one, so a crash mid-write can't leave half a
//! file.

use crate::identity::DeviceId;
use crate::proto::DeviceKind;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

pub fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

pub fn load<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => T::default(),
    }
}

/// Like [`load`], tried again for a moment if the file is busy, and saying whether it was there
/// but couldn't be read or understood (true), so what it would have said isn't taken as nothing.
/// Unlike [`load_kept`], the next save may replace it.
pub fn load_checked<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> (T, bool) {
    let mut tries = 0u32;
    loop {
        match std::fs::read(path) {
            Ok(bytes) => return serde_json::from_slice(&bytes).map_or_else(|_| (T::default(), true), |v| (v, false)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (T::default(), false),
            Err(_) if tries < 8 => {
                std::thread::sleep(std::time::Duration::from_millis(25u64 << tries.min(4)));
                tries += 1;
            }
            Err(_) => return (T::default(), true),
        }
    }
}

/// Files that were there at start but couldn't be read: they're left as they are, so what's in
/// them isn't replaced by the defaults Zipp started with instead.
static HELD: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Like [`load`], for a file that matters: one that's there but can't be read or understood is
/// an error, in words, rather than the defaults.
/// - Busy for a moment (a virus scanner at sign-in): it's tried again for a second or so.
/// - Damaged: it's moved aside to "<name>.damaged-<time>.json", so a save can't lose it.
/// - Still unreadable: [`save`] leaves it alone until Zipp starts again.
pub fn load_kept<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T, String> {
    let mut tries = 0u32;
    let bytes = loop {
        match std::fs::read(path) {
            Ok(b) => break b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
            Err(_) if tries < 8 => {
                std::thread::sleep(std::time::Duration::from_millis(25u64 << tries.min(4)));
                tries += 1;
            }
            Err(e) => {
                HELD.lock().unwrap().push(path.to_owned());
                return Err(crate::plain_error(&e));
            }
        }
    };
    serde_json::from_slice(&bytes).map_err(|_| {
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
        let aside = path.with_file_name(format!("{stem}.damaged-{}.json", now_secs()));
        // Moved rather than copied: nothing is written over it, whatever happens next.
        if std::fs::rename(path, &aside).is_err() && std::fs::write(&aside, &bytes).is_err() {
            HELD.lock().unwrap().push(path.to_owned());
        }
        "it's damaged".to_owned()
    })
}

/// The settings, kept safe: if their file is there but can't be read, Zipp starts with receiving
/// off rather than on for everyone (the default), and says so in the message that comes back.
pub fn load_settings(path: &Path) -> (Settings, Option<String>) {
    match load_kept::<Settings>(path) {
        Ok(s) => (s, None),
        Err(why) => (
            Settings { receive_mode: ReceiveMode::Off, ..Settings::default() },
            Some(format!("Zipp's settings couldn't be read ({why}), so it started with receiving off. Choose who can send in Settings.")),
        ),
    }
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    use std::io::Write;
    if HELD.lock().unwrap().iter().any(|p| p == path) {
        return Err(std::io::Error::other("the file there couldn't be read when Zipp started, so it's left as it was"));
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // A temporary name of its own, so two saves of the same file at once can't mix.
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("{n}.tmp"));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&serde_json::to_vec_pretty(value)?)?;
        // On the disk before it takes the real name: after a power cut the file is the old
        // version or the new one, never an empty one (which would forget your devices).
        f.sync_all()?;
        drop(f);
        // Windows refuses a rename onto a file that another rename (or a virus scanner) has
        // open for a moment. That usually clears within milliseconds, but a busy scanner can
        // take longer: wait a little more each time, up to about a second and a half.
        let mut tries = 0u32;
        loop {
            match std::fs::rename(&tmp, path) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 20 => {
                    std::thread::sleep(std::time::Duration::from_millis((5u64 << tries.min(5)).min(100)));
                    tries += 1;
                }
                r => return r,
            }
        }
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReceiveMode {
    /// Any nearby device may ask; you approve each transfer, except from your own devices.
    #[default]
    Everyone,
    /// Only devices marked as your own may send.
    #[serde(alias = "PairedOnly")]
    MineOnly,
    /// Not receiving at all.
    Off,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// None means "use the computer's name".
    pub device_name: Option<String>,
    /// None means the user's Downloads folder.
    pub download_dir: Option<PathBuf>,
    pub receive_mode: ReceiveMode,
    /// Announce this device on the network. Hidden devices can still receive from devices that
    /// know their address (your own devices remember it).
    pub visible: bool,
    pub keep_history: bool,
    pub notifications: bool,
    /// On a computer: a card in the corner of the screen with a preview of what arrived.
    pub previews: bool,
    /// Keep receiving in the tray after the window closes.
    pub close_to_tray: bool,
    pub launch_at_login: bool,
    /// Open the folder once a transfer has arrived.
    pub open_when_received: bool,
    /// TCP port to listen on. 0 means the default, falling back to any free port.
    pub port: u16,
    /// On a computer: where the window was last, to open it there again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowPlace>,
}

/// Where a window was: its top-left corner on the screen (in pixels), its size (in the
/// system's scaled points, so it suits a screen with a different scale) and whether it filled
/// the screen. While maximised, the corner and size are where it goes back to.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowPlace {
    pub x: i32,
    pub y: i32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device_name: None,
            download_dir: None,
            receive_mode: ReceiveMode::Everyone,
            visible: true,
            keep_history: true,
            notifications: true,
            previews: true,
            close_to_tray: true,
            launch_at_login: false,
            open_when_received: false,
            port: 0,
            window: None,
        }
    }
}

impl Settings {
    pub fn clamp(&mut self) {
        if let Some(n) = &self.device_name {
            self.device_name = crate::proto::clean_device_name_opt(n);
        }
        if let Some(d) = &self.download_dir
            && !d.is_absolute()
        {
            self.download_dir = None;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrustedDevice {
    pub id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    /// When it was marked as one of this person's own devices.
    #[serde(default)]
    pub paired_at: i64,
    /// Where it was last reached, so it can be found when discovery can't see it.
    #[serde(default)]
    pub last_addr: Option<SocketAddr>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TrustStore {
    #[serde(default)]
    pub devices: Vec<TrustedDevice>,
}

impl TrustStore {
    pub fn get(&self, id: &DeviceId) -> Option<&TrustedDevice> {
        self.devices.iter().find(|d| d.id == *id)
    }
    pub fn get_mut(&mut self, id: &DeviceId) -> Option<&mut TrustedDevice> {
        self.devices.iter_mut().find(|d| d.id == *id)
    }
    pub fn upsert(&mut self, dev: TrustedDevice) {
        match self.get_mut(&dev.id) {
            Some(d) => {
                d.name = dev.name;
                d.kind = dev.kind;
                d.last_addr = dev.last_addr.or(d.last_addr);
            }
            None => self.devices.push(dev),
        }
    }
    pub fn remove(&mut self, id: &DeviceId) -> bool {
        let before = self.devices.len();
        self.devices.retain(|d| d.id != *id);
        before != self.devices.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Sent,
    Received,
}

/// One past transfer. It keeps the title ("Photos and 2 more"), not the list of files, so
/// history doesn't become a record of everything that passed through.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Which entry this is, for as long as it's kept: two can share the rest (the same file to
    /// the same device in the same second). Given by [`History::push`]; 0 until then.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub id: u64,
    pub when: i64,
    pub direction: Direction,
    pub peer_name: String,
    pub peer: DeviceId,
    pub title: String,
    pub files: u64,
    /// How much went: all of it once done.
    pub bytes: u64,
    /// One that didn't all get there: how big all of it was, which `bytes` isn't (only what
    /// went). None for one done, and for one kept from before this was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offered: Option<u64>,
    /// "Done", "Cancelled", "Declined", or what went wrong.
    pub outcome: String,
    pub ok: bool,
    /// Where a received transfer was saved, or where what a sent one sent was.
    #[serde(default)]
    pub saved_to: Option<PathBuf>,
    /// The names of what it saved there, or sent from there (top-level files and folders), for
    /// opening them, or showing them in their folder, later.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<String>,
    /// A web page sent or received to be opened, instead of files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Sent: how many links or unreadable files inside folders were left out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub skipped: u64,
    /// Sent: it all went across, but no word came back that it got there (see
    /// [`crate::engine::TransferInfo::unconfirmed`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unconfirmed: bool,
    /// Sent files: which send it was, so one that may have arrived can be asked about later, and
    /// the answer takes its place here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_as: Option<SentAs>,
    /// Sent: where the other device was reached, so one added by its address can be reached
    /// again after a restart (it's checked to be the same device).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<SocketAddr>,
}

/// A send, as the other device knows it: its number, the same on every attempt and on Try again,
/// and which files they were (see [`crate::resume::fingerprint`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SentAs {
    /// In hex.
    pub number: String,
    pub fingerprint: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

pub const HISTORY_LIMIT: usize = 200;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct History {
    #[serde(default)]
    pub entries: Vec<HistoryEntry>,
    /// The next entry's number. Kept when entries are cleared, so a number is never used for two
    /// entries: an interface still holding what it knew of an old one can't pin it on a new one.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub next: u64,
}

impl History {
    /// Adds what became of a transfer, and returns the number of its line. `line`: the line of
    /// a send this one carries on (Try again, Check or Send again), which it takes the place of,
    /// so there's one line for each send:
    /// - the same send, asked about and still not known (stopped, or no answer): that line stays
    ///   as it was;
    /// - the same send, now known: in that line's place, dated when it was sent;
    /// - sent again as a new send: that line goes, and this one is the latest.
    pub fn push(&mut self, mut e: HistoryEntry, line: Option<u64>) -> u64 {
        if e.id == 0 {
            e.id = self.next_id();
        }
        // Never given again, even if the line it takes the place of below is removed.
        self.next = self.next.max(e.id + 1);
        if let Some(k) = line.and_then(|l| self.entries.iter().position(|o| o.id == l && !o.ok)) {
            let old = &mut self.entries[k];
            let same = old.sent_as.is_some() && old.sent_as.as_ref().map(|s| &s.number) == e.sent_as.as_ref().map(|s| &s.number);
            if same && old.unconfirmed && e.unconfirmed && !e.ok {
                old.outcome = e.outcome;
                old.addr = e.addr.or(old.addr);
                return old.id;
            }
            if same {
                (e.id, e.when, e.addr) = (old.id, old.when, e.addr.or(old.addr));
                *old = e;
                return old.id;
            }
            // A new send to the same device that couldn't reach it: where it was reached before is
            // still the way back to it (one added by its address, which discovery won't find).
            if old.peer == e.peer && e.addr.is_none() {
                e.addr = old.addr;
            }
            self.entries.remove(k);
        }
        let id = e.id;
        self.entries.insert(0, e);
        self.entries.truncate(HISTORY_LIMIT);
        id
    }

    /// Numbers entries kept from before each had a number, oldest first.
    pub fn number(&mut self) {
        let first = self.next_id();
        for (id, e) in (first..).zip(self.entries.iter_mut().rev().filter(|e| e.id == 0)) {
            e.id = id;
        }
        self.next = self.next_id();
    }

    fn next_id(&self) -> u64 {
        (self.entries.iter().map(|e| e.id).max().unwrap_or(0) + 1).max(self.next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn damaged_settings_start_with_receiving_off() {
        let dir = std::env::temp_dir().join(format!("zipp-kept-{}", std::process::id()));
        let p = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(&p);
        // None yet: the defaults, and nothing to say.
        let (s, said) = load_settings(&p);
        assert_eq!(s, Settings::default());
        assert!(said.is_none());
        // Damaged: nobody can send until the person chooses, they're told, and the file is kept.
        std::fs::write(&p, b"{ not json").unwrap();
        let (s, said) = load_settings(&p);
        assert_eq!(s.receive_mode, ReceiveMode::Off);
        assert!(said.is_some_and(|t| t.contains("receiving off")));
        let aside: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("settings.damaged-")).collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read(aside[0].path()).unwrap(), b"{ not json");
        // Moved aside, so the next save starts a new file rather than writing over it.
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_files_fall_back_to_defaults() {
        let dir = std::env::temp_dir().join(format!("zipp-store-{}", std::process::id()));
        let p = dir.join("settings.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, b"{ not json").unwrap();
        assert_eq!(load::<Settings>(&p), Settings::default());
        std::fs::write(&p, br#"{"visible": false, "from_the_future": 3}"#).unwrap();
        let s: Settings = load(&p);
        assert!(!s.visible);
        assert!(s.keep_history);
        let mut s = Settings { device_name: Some("  \u{202e}  ".into()), download_dir: Some("relative".into()), ..Default::default() };
        s.clamp();
        assert_eq!(s.device_name, None);
        assert_eq!(s.download_dir, None);
        save(&p, &s).unwrap();
        assert_eq!(load::<Settings>(&p), s);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saves_at_the_same_moment_never_mix() {
        let dir = std::env::temp_dir().join(format!("zipp-store-race-{}", std::process::id()));
        let p = dir.join("trusted.json");
        std::thread::scope(|s| {
            for k in 0..8 {
                let p = &p;
                s.spawn(move || {
                    for _ in 0..25 {
                        let name = format!("device {k} {}", "x".repeat(k * 200));
                        save(p, &Settings { device_name: Some(name), ..Default::default() }).unwrap();
                    }
                });
            }
        });
        let raw = std::fs::read(&p).unwrap();
        let s: Settings = serde_json::from_slice(&raw).expect("a whole file, from one save");
        assert!(s.device_name.unwrap().starts_with("device "));
        let leftovers = std::fs::read_dir(&dir).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count();
        assert_eq!(leftovers, 0, "temporary files cleaned up");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_became_of_a_send_takes_its_place() {
        let entry = |number: &str, unconfirmed: bool, ok: bool| HistoryEntry {
            id: 0,
            when: 1,
            direction: Direction::Sent,
            peer_name: "Desk PC".into(),
            peer: DeviceId([1; 32]),
            title: "a.txt".into(),
            files: 1,
            bytes: 1,
            offered: None,
            outcome: String::new(),
            ok,
            saved_to: None,
            items: Vec::new(),
            link: None,
            skipped: 0,
            unconfirmed,
            sent_as: Some(SentAs { number: number.into(), fingerprint: "f".into() }),
            addr: None,
        };
        let mut h = History::default();
        let first = h.push(entry("01", true, false), None);
        h.push(entry("02", true, false), None);
        let found = h.push(HistoryEntry { when: 9, ..entry("01", false, true) }, Some(first));
        assert_eq!(h.entries.len(), 2);
        // In its place, as the same line, dated when it was sent.
        assert!(found == first && h.entries[1].id == first && h.entries[1].ok && h.entries[1].when == 1 && h.entries[0].sent_as.as_ref().unwrap().number == "02");
        // One known to have got there stays, whatever comes after.
        h.push(entry("01", false, false), Some(first));
        assert_eq!(h.entries.len(), 3);
        // One that failed (not just unsure) and then got there on Try again: one line.
        let mut h = History::default();
        let line = h.push(entry("05", false, false), None);
        h.push(HistoryEntry { when: 9, ..entry("05", false, true) }, Some(line));
        assert_eq!(h.entries.len(), 1);
        assert!(h.entries[0].ok && h.entries[0].when == 1);
        // Asked about and still not known (stopped while it read the files, say): the line stays
        // as it was, but where the device was reached.
        let mut h = History::default();
        let at: SocketAddr = "192.168.1.9:53317".parse().unwrap();
        let line = h.push(HistoryEntry { title: "a.txt and 2 more".into(), files: 3, addr: Some(at), ..entry("06", true, false) }, None);
        h.push(HistoryEntry { title: "a.txt".into(), files: 0, outcome: "stopped".into(), ..entry("06", true, false) }, Some(line));
        assert_eq!(h.entries.len(), 1);
        assert!(h.entries[0].title == "a.txt and 2 more" && h.entries[0].files == 3 && h.entries[0].addr == Some(at) && h.entries[0].outcome == "stopped");
        // Asked again, and answered: still dated when it was sent, and still reached where it was.
        let mut asked = h.clone();
        asked.push(HistoryEntry { when: 50, ..entry("06", false, true) }, Some(line));
        assert!(asked.entries.len() == 1 && asked.entries[0].when == 1 && asked.entries[0].addr == Some(at) && asked.entries[0].ok);
        // Sent again as a new send: the old line goes, the new one is the latest.
        h.push(entry("07", false, true), None);
        h.push(HistoryEntry { when: 9, ..entry("08", false, true) }, Some(line));
        assert_eq!(h.entries.len(), 2);
        assert!(h.entries[0].when == 9 && h.entries[1].sent_as.as_ref().unwrap().number == "07");
        // The number a line taking another's place was given isn't given again.
        let mut h = History::default();
        let line = h.push(entry("03", true, false), None);
        h.push(HistoryEntry { when: 9, ..entry("03", false, true) }, Some(line));
        h.entries.clear();
        h.push(entry("04", false, true), None);
        assert!(h.entries[0].id > line + 1);
    }

    #[test]
    fn a_record_that_cant_be_read_is_said_to_be_lost() {
        let dir = std::env::temp_dir().join(format!("zipp-checked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("receipts.json");
        let _ = std::fs::remove_file(&path);
        // None yet: nothing lost.
        let (v, lost): (Vec<u32>, bool) = load_checked(&path);
        assert!(v.is_empty() && !lost);
        std::fs::write(&path, b"[1, 2").unwrap();
        let (v, lost): (Vec<u32>, bool) = load_checked(&path);
        assert!(v.is_empty() && lost);
        std::fs::write(&path, b"[1, 2]").unwrap();
        let (v, lost): (Vec<u32>, bool) = load_checked(&path);
        assert_eq!((v, lost), (vec![1, 2], false));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn history_is_capped() {
        let mut h = History::default();
        for i in 0..250 {
            h.push(HistoryEntry {
                id: 0,
                when: i,
                direction: Direction::Sent,
                peer_name: "x".into(),
                peer: DeviceId([0; 32]),
                title: "t".into(),
                files: 1,
                bytes: 1,
                offered: None,
                outcome: "Done".into(),
                ok: true,
                saved_to: None,
                items: Vec::new(),
                link: None,
                skipped: 0,
                unconfirmed: false,
                sent_as: None,
                addr: None,
            }, None);
        }
        assert_eq!(h.entries.len(), HISTORY_LIMIT);
        assert_eq!(h.entries[0].when, 249);
        // Each its own number, the newest the highest.
        assert_eq!(h.entries[0].id, 250);
        let mut ids: Vec<u64> = h.entries.iter().map(|e| e.id).collect();
        ids.dedup();
        assert_eq!(ids.len(), HISTORY_LIMIT);
        // Cleared, the numbers go on: a new entry isn't taken for an old one.
        let mut cleared = h.clone();
        cleared.entries.clear();
        cleared.push(cleared.entries.first().cloned().unwrap_or_else(|| HistoryEntry { id: 0, ..h.entries[0].clone() }), None);
        assert_eq!(cleared.entries[0].id, 251);
        // Ones kept from before numbering (a file with no count) get theirs, oldest first.
        for e in &mut h.entries {
            e.id = 0;
        }
        h.next = 0;
        h.number();
        assert_eq!(h.entries.last().unwrap().id, 1);
        assert_eq!(h.entries[0].id, HISTORY_LIMIT as u64);
        assert_eq!(h.next, HISTORY_LIMIT as u64 + 1);
    }
}
