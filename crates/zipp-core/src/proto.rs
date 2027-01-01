//! The messages two devices exchange inside the TLS session.
//!
//! ```text
//! sender (TLS client)                     receiver (TLS server)
//!   Hello                  ───────────▶
//!                          ◀───────────   Hello, Seal
//!   Nonce                  ───────────▶
//!   Offer                  ───────────▶   (user approves, or one of their own devices is accepted)
//!                          ◀───────────   Reveal (only if the user is asked, once they are)
//!                          ◀───────────   Accept | Decline
//!   FileStart, Data…, FileEnd  (per file, in entry order)
//!                          ◀───────────   Progress (bytes safely written, a few times a second)
//!   Done                   ───────────▶   (receiver verifies, renames into place)
//!                          ◀───────────   Complete
//! ```
//! `Seal`, `Nonce` and `Reveal` make the code people compare ([`crate::pairing`]). Under the older
//! protocol name ([`crate::ALPN_OLD`]) there are none.
//!
//! Either side may send `Cancel` or `Abort` at any time and then close the connection.

use crate::wire::{Dec, Enc, WireError};

pub mod kind {
    pub const HELLO: u8 = 1;
    pub const OFFER: u8 = 2;
    pub const ACCEPT: u8 = 3;
    pub const DECLINE: u8 = 4;
    pub const FILE_START: u8 = 5;
    pub const DATA: u8 = 6;
    pub const FILE_END: u8 = 7;
    pub const DONE: u8 = 8;
    pub const COMPLETE: u8 = 9;
    pub const CANCEL: u8 = 10;
    pub const ABORT: u8 = 11;
    pub const PROGRESS: u8 = 12;
    pub const PAIR_REQUEST: u8 = 13;
    pub const PAIR_ACCEPT: u8 = 14;
    pub const PAIR_DECLINE: u8 = 15;
    pub const CLAIM: u8 = 16;
    pub const LINK: u8 = 17;
    pub const CHECK: u8 = 18;
    pub const SEAL: u8 = 19;
    pub const NONCE: u8 = 20;
    pub const REVEAL: u8 = 21;
}

/// Longest web address a device may send to be opened.
pub const MAX_LINK: usize = 4096;

/// What a link sent to a device that isn't the sender's own is told: links open by themselves,
/// so only your own devices may send them.
pub const LINK_NOT_MINE: &str = "Links open only on your own devices. Add this one first, with a Zipp code";

/// A web address fit to hand to the system to open: http or https only (never `file:`,
/// `javascript:` or an app's own scheme, which could start a program), with a host, and no
/// spaces or control characters. None if it isn't one.
pub fn clean_link(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.len() > MAX_LINK || s.chars().any(|c| c.is_whitespace() || c.is_control() || is_bidi_control(c)) {
        return None;
    }
    let rest = ["https://", "http://"].iter().find_map(|p| s.get(..p.len()).filter(|h| h.eq_ignore_ascii_case(p)).map(|_| &s[p.len()..]))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.is_empty() || host.starts_with(':') || host.contains(['\\', '"', '<', '>', '`']) {
        return None;
    }
    Some(s.to_owned())
}

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A link as a short title: its host and path, without the scheme, "www." or a trailing slash.
pub fn link_title(url: &str) -> String {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let rest = rest.split(['?', '#']).next().unwrap_or(rest).trim_end_matches('/');
    if rest.chars().count() > 80 { format!("{}…", rest.chars().take(79).collect::<String>()) } else { rest.to_owned() }
}

/// Largest control message other than an offer.
pub const MAX_CONTROL: u32 = 64 * 1024;
/// Largest offer. About 150,000 files with typical names; the offer arrives before the user
/// has approved anything, so it stays modest.
pub const MAX_OFFER: u32 = 16 * 1024 * 1024;
/// Largest data frame. Senders use [`DATA_CHUNK`].
pub const MAX_DATA: u32 = 1024 * 1024;
pub const DATA_CHUNK: usize = 256 * 1024;
pub const MAX_ENTRIES: usize = 1_000_000;
/// One path component, in UTF-8 bytes. Windows allows 255 UTF-16 units, which is at most
/// 765 UTF-8 bytes; other systems' names are shortened on arrival.
pub const MAX_NAME: usize = 1024;
pub const MAX_DEVICE_NAME: usize = 256;
/// Parent value for a top-level entry.
pub const ROOT: u32 = u32::MAX;

pub fn max_len(kind: u8) -> u32 {
    match kind {
        kind::OFFER | kind::CHECK => MAX_OFFER,
        kind::DATA => MAX_DATA,
        _ => MAX_CONTROL,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeviceKind {
    Desktop,
    Laptop,
    Phone,
    Tablet,
    Unknown,
}

impl DeviceKind {
    pub fn code(self) -> u8 {
        match self {
            DeviceKind::Desktop => 1,
            DeviceKind::Laptop => 2,
            DeviceKind::Phone => 3,
            DeviceKind::Tablet => 4,
            DeviceKind::Unknown => 0,
        }
    }
    pub fn from_code(c: u8) -> DeviceKind {
        match c {
            1 => DeviceKind::Desktop,
            2 => DeviceKind::Laptop,
            3 => DeviceKind::Phone,
            4 => DeviceKind::Tablet,
            _ => DeviceKind::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hello {
    pub version: u16,
    pub name: String,
    pub kind: DeviceKind,
    /// The port this device receives on, so the other side can remember how to reach it.
    pub port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File,
}

/// One file or folder. Entries form a tree: `parent` is the index of an earlier folder entry,
/// or [`ROOT`]. A name is one path component, never a path, so an entry can't point outside
/// the folder it lands in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub parent: u32,
    pub name: String,
    pub kind: EntryKind,
    pub size: u64,
    /// Last modified, Unix milliseconds, if the sender knows it.
    pub modified: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    /// Random per transfer. With the sender's ID it keys a resumable partial download.
    pub transfer: [u8; 16],
    pub entries: Vec<Entry>,
}

impl Offer {
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().filter(|e| e.kind == EntryKind::File).map(|e| e.size).fold(0u64, u64::saturating_add)
    }
    pub fn file_count(&self) -> usize {
        self.entries.iter().filter(|e| e.kind == EntryKind::File).count()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeclineReason {
    /// The person said no.
    Declined,
    /// The receiver only takes files from its owner's own devices.
    NotPaired,
    /// Too many requests waiting already.
    Busy,
    /// Not enough free space.
    NoSpace,
    /// Nobody answered in time.
    Timeout,
    /// The offer didn't pass validation.
    Invalid,
    /// The receiver is shutting down (the app was closed while the request waited).
    Closing,
    /// The receiver can't write to its download folder (a drive was unplugged, say).
    CantSave,
    /// Asked whether a send got here ([`Msg::Check`]): it didn't, as far as the receiver knows,
    /// and nothing of it is waiting to be finished.
    NotHere,
    /// Asked whether a send got here, without the rest of it to follow: part of it is here,
    /// waiting to be finished, and is kept.
    Partly,
    /// Asked whether a send got here: the receiver can't say. It doesn't keep records that far
    /// back (or let some that old go to make room), or what it had waiting of it has gone from
    /// the disk (deleted, or put in place just as it stopped, before that was recorded).
    Forgotten,
}

impl DeclineReason {
    fn code(self) -> u8 {
        match self {
            DeclineReason::Declined => 1,
            DeclineReason::NotPaired => 2,
            DeclineReason::Busy => 3,
            DeclineReason::NoSpace => 4,
            DeclineReason::Timeout => 5,
            DeclineReason::Invalid => 6,
            DeclineReason::Closing => 7,
            DeclineReason::CantSave => 8,
            DeclineReason::NotHere => 9,
            DeclineReason::Partly => 10,
            DeclineReason::Forgotten => 11,
        }
    }
    fn from_code(c: u8) -> DeclineReason {
        match c {
            2 => DeclineReason::NotPaired,
            3 => DeclineReason::Busy,
            4 => DeclineReason::NoSpace,
            5 => DeclineReason::Timeout,
            6 => DeclineReason::Invalid,
            7 => DeclineReason::Closing,
            8 => DeclineReason::CantSave,
            9 => DeclineReason::NotHere,
            10 => DeclineReason::Partly,
            11 => DeclineReason::Forgotten,
            _ => DeclineReason::Declined,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbortReason {
    DiskFull,
    WriteFailed,
    ReadFailed,
    IntegrityFailed,
    Protocol,
    Other,
    /// The app on that side is quitting (or Windows is shutting down). Not the same as
    /// cancelling: the receiver keeps what arrived so the transfer can carry on later.
    Closing,
}

impl AbortReason {
    fn code(self) -> u8 {
        match self {
            AbortReason::DiskFull => 1,
            AbortReason::WriteFailed => 2,
            AbortReason::ReadFailed => 3,
            AbortReason::IntegrityFailed => 4,
            AbortReason::Protocol => 5,
            AbortReason::Other => 6,
            AbortReason::Closing => 7,
        }
    }
    fn from_code(c: u8) -> AbortReason {
        match c {
            1 => AbortReason::DiskFull,
            2 => AbortReason::WriteFailed,
            3 => AbortReason::ReadFailed,
            4 => AbortReason::IntegrityFailed,
            5 => AbortReason::Protocol,
            7 => AbortReason::Closing,
            _ => AbortReason::Other,
        }
    }
}

/// Every message except `Data`, whose payload is the raw bytes and is handled without copies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Hello(Hello),
    Offer(Offer),
    /// Asks only whether an earlier send got here: the same files under the same number. Answered
    /// with `Complete` if it did; if part of that very send is waiting to be finished, `Accept`
    /// (and the rest of it follows) when `rest`, or else `Decline(Partly)`; otherwise
    /// `Decline(NotHere)`, or `Decline(Forgotten)` if it was sent longer ago than the receiver
    /// keeps a record of. Nobody is asked about it unless the rest follows, and nothing is saved
    /// twice. Versions before it close the connection, which leaves the sender not knowing.
    Check {
        offer: Offer,
        rest: bool,
        /// How long ago it was sent, in seconds (an age, not a time: the clocks may differ).
        age: u64,
    },
    /// `resume` lists files the receiver already holds part of: (entry index, bytes held).
    Accept {
        resume: Vec<(u32, u64)>,
    },
    Decline(DeclineReason),
    FileStart {
        index: u32,
        offset: u64,
    },
    /// SHA-256 of the whole file, from byte 0.
    FileEnd {
        sha256: [u8; 32],
    },
    Done,
    Complete,
    Cancel,
    Abort {
        reason: AbortReason,
        detail: String,
    },
    Progress {
        bytes: u64,
    },
    // Pairing as a step of its own, from older versions. Still understood, to say no to it.
    PairRequest,
    PairAccept,
    PairDecline,
    /// Sent first by a device that read this one's Zipp code ([`crate::code`]): the code's
    /// secret, showing it saw the screen. A pairing claim is answered with `PairAccept` or
    /// `PairDecline`; a receive-once claim is followed by an `Offer`.
    Claim {
        purpose: u8,
        secret: Vec<u8>,
    },
    /// A web page for the receiver to open, sent in place of an offer. Answered with `Accept`
    /// once it's opened, or `Decline`. Taken only from the receiver's own devices.
    Link {
        url: String,
    },
    /// The three steps of the code people compare: see [`crate::pairing`].
    Seal([u8; 32]),
    Nonce([u8; 32]),
    Reveal([u8; 32]),
}

impl Msg {
    pub fn kind(&self) -> u8 {
        match self {
            Msg::Hello(_) => kind::HELLO,
            Msg::Offer(_) => kind::OFFER,
            Msg::Check { .. } => kind::CHECK,
            Msg::Accept { .. } => kind::ACCEPT,
            Msg::Decline(_) => kind::DECLINE,
            Msg::FileStart { .. } => kind::FILE_START,
            Msg::FileEnd { .. } => kind::FILE_END,
            Msg::Done => kind::DONE,
            Msg::Complete => kind::COMPLETE,
            Msg::Cancel => kind::CANCEL,
            Msg::Abort { .. } => kind::ABORT,
            Msg::Progress { .. } => kind::PROGRESS,
            Msg::PairRequest => kind::PAIR_REQUEST,
            Msg::PairAccept => kind::PAIR_ACCEPT,
            Msg::PairDecline => kind::PAIR_DECLINE,
            Msg::Claim { .. } => kind::CLAIM,
            Msg::Link { .. } => kind::LINK,
            Msg::Seal(_) => kind::SEAL,
            Msg::Nonce(_) => kind::NONCE,
            Msg::Reveal(_) => kind::REVEAL,
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut e = Enc(out);
        match self {
            Msg::Hello(h) => {
                e.u16(h.version).str(&h.name).u8(h.kind.code()).u16(h.port);
            }
            Msg::Offer(o) | Msg::Check { offer: o, .. } => {
                e.raw(&o.transfer).u32(o.entries.len() as u32);
                for en in &o.entries {
                    let flags = match en.kind {
                        EntryKind::Dir => 0,
                        EntryKind::File => 1,
                    } | if en.modified.is_some() { 2 } else { 0 };
                    e.u32(en.parent).u8(flags).str(&en.name);
                    if en.kind == EntryKind::File {
                        e.u64(en.size);
                    }
                    if let Some(m) = en.modified {
                        e.i64(m);
                    }
                }
                if let Msg::Check { rest, age, .. } = self {
                    e.u8(*rest as u8).u64(*age);
                }
            }
            Msg::Accept { resume } => {
                e.u32(resume.len() as u32);
                for (i, off) in resume {
                    e.u32(*i).u64(*off);
                }
            }
            Msg::Decline(r) => {
                e.u8(r.code());
            }
            Msg::FileStart { index, offset } => {
                e.u32(*index).u64(*offset);
            }
            Msg::FileEnd { sha256 } => {
                e.raw(sha256);
            }
            Msg::Abort { reason, detail } => {
                let detail = truncate_utf8(detail, 1024);
                e.u8(reason.code()).str(detail);
            }
            Msg::Progress { bytes } => {
                e.u64(*bytes);
            }
            Msg::Claim { purpose, secret } => {
                e.u8(*purpose).bytes(secret);
            }
            Msg::Link { url } => {
                e.str(truncate_utf8(url, MAX_LINK));
            }
            Msg::Seal(n) | Msg::Nonce(n) | Msg::Reveal(n) => {
                e.raw(n);
            }
            Msg::Done | Msg::Complete | Msg::Cancel | Msg::PairRequest | Msg::PairAccept | Msg::PairDecline => {}
        }
    }

    /// Decodes a non-`Data` payload. The caller has already checked `payload.len()` against
    /// [`max_len`].
    pub fn decode(kind: u8, payload: &[u8]) -> Result<Msg, WireError> {
        let mut d = Dec::new(payload);
        let m = match kind {
            kind::HELLO => {
                let version = d.u16()?;
                let name = clean_device_name(d.str(MAX_DEVICE_NAME)?);
                let kind = DeviceKind::from_code(d.u8()?);
                let port = d.u16()?;
                Msg::Hello(Hello { version, name, kind, port })
            }
            kind::OFFER | kind::CHECK => {
                let transfer = d.array::<16>()?;
                let n = d.u32()? as usize;
                // Each entry takes at least 9 bytes, which bounds n by the payload size too.
                if n > MAX_ENTRIES || n > d.remaining() / 9 {
                    return Err(WireError::BadValue("entry count"));
                }
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    let parent = d.u32()?;
                    let flags = d.u8()?;
                    if flags & !3 != 0 {
                        return Err(WireError::BadValue("entry flags"));
                    }
                    let name = d.str(MAX_NAME)?.to_owned();
                    let kind = if flags & 1 != 0 { EntryKind::File } else { EntryKind::Dir };
                    let size = if kind == EntryKind::File { d.u64()? } else { 0 };
                    let modified = if flags & 2 != 0 { Some(d.i64()?) } else { None };
                    entries.push(Entry { parent, name, kind, size, modified });
                }
                let offer = Offer { transfer, entries };
                if kind == kind::CHECK {
                    let rest = match d.u8()? {
                        0 => false,
                        1 => true,
                        _ => return Err(WireError::BadValue("check")),
                    };
                    Msg::Check { offer, rest, age: d.u64()? }
                } else {
                    Msg::Offer(offer)
                }
            }
            kind::ACCEPT => {
                let n = d.u32()? as usize;
                if n > d.remaining() / 12 {
                    return Err(WireError::BadValue("resume count"));
                }
                let mut resume = Vec::with_capacity(n);
                for _ in 0..n {
                    resume.push((d.u32()?, d.u64()?));
                }
                Msg::Accept { resume }
            }
            kind::DECLINE => Msg::Decline(DeclineReason::from_code(d.u8()?)),
            kind::FILE_START => Msg::FileStart { index: d.u32()?, offset: d.u64()? },
            kind::FILE_END => Msg::FileEnd { sha256: d.array::<32>()? },
            kind::DONE => Msg::Done,
            kind::COMPLETE => Msg::Complete,
            kind::CANCEL => Msg::Cancel,
            kind::ABORT => {
                let reason = AbortReason::from_code(d.u8()?);
                let detail = d.str(1024)?.chars().filter(|c| !c.is_control()).collect();
                Msg::Abort { reason, detail }
            }
            kind::PROGRESS => Msg::Progress { bytes: d.u64()? },
            kind::PAIR_REQUEST => Msg::PairRequest,
            kind::PAIR_ACCEPT => Msg::PairAccept,
            kind::PAIR_DECLINE => Msg::PairDecline,
            kind::CLAIM => Msg::Claim { purpose: d.u8()?, secret: d.bytes(64)?.to_vec() },
            kind::LINK => Msg::Link { url: clean_link(d.str(MAX_LINK)?).ok_or(WireError::BadValue("link"))? },
            kind::SEAL => Msg::Seal(d.array::<32>()?),
            kind::NONCE => Msg::Nonce(d.array::<32>()?),
            kind::REVEAL => Msg::Reveal(d.array::<32>()?),
            other => return Err(WireError::UnknownType(other)),
        };
        d.finish()?;
        Ok(m)
    }
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A device name as shown to the user: no control or bidi-override characters (which could
/// make "Alice<U+202E>fdp.exe" read differently), trimmed, at most 64 characters.
pub fn clean_device_name(raw: &str) -> String {
    clean_device_name_opt(raw).unwrap_or_else(|| "Unnamed device".to_owned())
}

/// The name of a device that isn't this person's own, as it's shown: with more than five digits in
/// it, in any script, all but the last three become "#". Somebody in the middle picks their own name, and could put
/// the code the other person sees in it, for this one to read where the code should be.
pub fn name_without_a_code(name: &str) -> String {
    let digits = name.chars().filter(|c| c.is_numeric()).count();
    let mut hide = if digits > 5 { digits - 3 } else { 0 };
    let hidden = |c: char| {
        let now = hide > 0 && c.is_numeric();
        hide -= usize::from(now);
        if now { '#' } else { c }
    };
    name.chars().map(hidden).collect()
}

/// Like [`clean_device_name`], but None when nothing visible is left.
pub fn clean_device_name_opt(raw: &str) -> Option<String> {
    let s: String =
        raw.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')).take(64).collect();
    let s = s.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_addresses_count_as_links() {
        assert_eq!(clean_link(" https://example.com/a?b=c#d ").as_deref(), Some("https://example.com/a?b=c#d"));
        assert!(clean_link("HTTP://example.com").is_some());
        assert!(clean_link("http://user@host:8080/x").is_some());
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "zipp://add?d=x",
            "ms-settings:privacy",
            "https://",
            "https:///path",
            "https://:80/",
            "https://exa mple.com",
            "https://example.com/\u{202E}gpj.exe",
            "https://example.com/a\nb",
            "example.com",
        ] {
            assert!(clean_link(bad).is_none(), "{bad}");
        }
        assert!(clean_link(&format!("https://e.com/{}", "a".repeat(MAX_LINK))).is_none());
    }

    #[test]
    fn a_link_title_is_its_host_and_path() {
        assert_eq!(link_title("https://www.example.com/"), "example.com");
        assert_eq!(link_title("https://news.site/a/b?utm=1#top"), "news.site/a/b");
    }

    #[test]
    fn a_link_survives_the_wire_and_a_bad_one_doesnt() {
        let mut buf = Vec::new();
        Msg::Link { url: "https://example.com/x".into() }.encode(&mut buf);
        assert!(matches!(Msg::decode(kind::LINK, &buf), Ok(Msg::Link { url }) if url == "https://example.com/x"));
        let mut bad = Vec::new();
        Msg::Link { url: "file:///etc/passwd".into() }.encode(&mut bad);
        assert!(Msg::decode(kind::LINK, &bad).is_err());
    }

    fn round_trip(m: Msg) {
        let mut buf = Vec::new();
        m.encode(&mut buf);
        assert!(buf.len() as u32 <= max_len(m.kind()));
        assert_eq!(Msg::decode(m.kind(), &buf).unwrap(), m);
    }

    #[test]
    fn every_message_round_trips() {
        round_trip(Msg::Hello(Hello { version: 1, name: "Desk".into(), kind: DeviceKind::Laptop, port: 41820 }));
        round_trip(Msg::Offer(Offer {
            transfer: [9; 16],
            entries: vec![
                Entry { parent: ROOT, name: "Photos".into(), kind: EntryKind::Dir, size: 0, modified: None },
                Entry { parent: 0, name: "a.jpg".into(), kind: EntryKind::File, size: 1 << 33, modified: Some(1_700_000_000_000) },
                Entry { parent: ROOT, name: "empty.txt".into(), kind: EntryKind::File, size: 0, modified: None },
            ],
        }));
        round_trip(Msg::Accept { resume: vec![(1, 4096), (7, 1 << 40)] });
        for rest in [false, true] {
            round_trip(Msg::Check { offer: Offer { transfer: [3; 16], entries: vec![Entry { parent: ROOT, name: "a.txt".into(), kind: EntryKind::File, size: 5, modified: Some(1) }] }, rest, age: 86_400 });
        }
        round_trip(Msg::Decline(DeclineReason::Partly));
        round_trip(Msg::Decline(DeclineReason::NotPaired));
        round_trip(Msg::Decline(DeclineReason::NotHere));
        round_trip(Msg::Decline(DeclineReason::Forgotten));
        round_trip(Msg::FileStart { index: 3, offset: 99 });
        round_trip(Msg::FileEnd { sha256: [7; 32] });
        round_trip(Msg::Abort { reason: AbortReason::DiskFull, detail: "no space".into() });
        round_trip(Msg::Progress { bytes: 12345 });
        round_trip(Msg::Claim { purpose: 2, secret: vec![5; 10] });
        round_trip(Msg::Seal([1; 32]));
        round_trip(Msg::Nonce([2; 32]));
        round_trip(Msg::Reveal([3; 32]));
        for m in [Msg::Done, Msg::Complete, Msg::Cancel, Msg::PairRequest, Msg::PairAccept, Msg::PairDecline] {
            round_trip(m);
        }
    }

    #[test]
    fn malformed_offers_are_refused() {
        // Claims a million entries in a few bytes.
        let mut buf = vec![0u8; 16];
        Enc(&mut buf).u32(1_000_000);
        assert!(Msg::decode(kind::OFFER, &buf).is_err());
        // Unknown flag bits.
        let mut buf = vec![0u8; 16];
        Enc(&mut buf).u32(1).u32(ROOT).u8(0x80).str("x");
        assert!(Msg::decode(kind::OFFER, &buf).is_err());
        // Trailing garbage.
        let mut buf = Vec::new();
        Msg::Done.encode(&mut buf);
        buf.push(0);
        assert!(Msg::decode(kind::DONE, &buf).is_err());
        assert!(Msg::decode(200, &[]).is_err());
    }

    #[test]
    fn random_bytes_never_panic() {
        // A small deterministic fuzz: every type, many lengths, pseudo-random content.
        let mut x: u64 = 0x9e3779b97f4a7c15;
        for kind in 0..=23u8 {
            for len in 0..200usize {
                let bytes: Vec<u8> = (0..len)
                    .map(|_| {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        x as u8
                    })
                    .collect();
                let _ = Msg::decode(kind, &bytes);
            }
        }
    }

    #[test]
    fn a_strangers_name_cant_hold_a_code() {
        for fine in ["Alex's iPhone 15 Pro", "DESKTOP-4F7K2A9", "Bob"] {
            assert_eq!(name_without_a_code(fine), fine);
        }
        assert_eq!(name_without_a_code("Bob's PC · Code 4829 1307"), "Bob's PC · Code #### #307");
        assert_eq!(name_without_a_code("Bob 482 913"), "Bob ### 913");
        assert_eq!(name_without_a_code("Bob ٤٨٢٩①③⓪⑦"), "Bob #####③⓪⑦");
    }

    #[test]
    fn device_names_are_cleaned() {
        assert_eq!(clean_device_name("  Alice\u{202e}gpj.exe \n"), "Alicegpj.exe");
        assert_eq!(clean_device_name("\u{0}\u{1}"), "Unnamed device");
        assert_eq!(clean_device_name(&"x".repeat(500)).chars().count(), 64);
    }
}
