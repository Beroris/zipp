//! The engine: one background thread running a single-threaded async runtime, plus the disk
//! threads of transfers in progress and the discovery thread.
//!
//! When nothing is happening, every one of those threads is asleep in the OS: the runtime waits
//! on the listening socket, discovery waits on its multicast socket, and there are no timers.
//! Progress timers exist only while a transfer runs.
//!
//! The platform calls methods on [`Engine`] from any thread and receives [`Event`]s through its
//! [`Sink`], also on any thread; it's expected to hop to its UI thread itself.

use crate::code::{Claimed, Link, Purpose, SECRET_LEN, Tickets};
use crate::discovery::{Announce, DiscoEvent, Discovery, Seen};
use crate::identity::{DeviceId, Identity};
use crate::manifest::{self, Outgoing, Plan, PlanError};
use crate::pairing;
use crate::proto::{self, DeclineReason, DeviceKind, Entry, Hello, Msg, Offer};
use crate::resume;
use crate::share::Share;
use crate::store::{self, Direction, History, HistoryEntry, ReceiveMode, Settings, TrustStore, TrustedDevice};
use crate::tls;
use crate::transfer::{self, Failure, FileJob, Frame, Held, Out, Pool, Stats};
use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::time::timeout;

pub type TransferId = u64;

/// By sender, and the number it gave the transfer.
type Nudges = HashMap<(DeviceId, [u8; 16]), Arc<tokio::sync::Notify>>;

const HANDSHAKE: Duration = Duration::from_secs(10);
/// How long a check asked by hand waits for its answer.
const ASK_GIVE_UP: Duration = Duration::from_secs(60);
/// The number the receiver revealed for the code isn't the one it sealed.
const WRONG_SEAL: &str = "The other device's code didn't add up, so this was stopped. Something on this network may be in between";
const CONNECT: Duration = Duration::from_secs(4);
const NO_CHANNEL: &str = "Couldn't make a secure connection";
/// How long one of a device's addresses has to answer before the next is tried as well.
const CONNECT_NEXT: Duration = Duration::from_millis(250);
/// Trying again a send that may have got there: part of it had, and the files have changed (or
/// gone) since, so the rest of that copy can't follow. Nothing more was sent.
pub const CHANGED_SINCE: &str = "Only part of it got there, and the files have changed since. Send again sends them as they are now";
/// Asked whether a send got there: part of it had, and only part. Asking never sends anything,
/// so the rest follows only with Try again (the same send, which carries on from what's there).
pub const PART_THERE: &str = "Only part of it got there. Try again sends the rest";
/// Trying again a send that may have got there: the other device has no record of it, and
/// nothing of it waiting to be finished. Nothing was sent.
pub const NOT_THERE: &str = "The other device has no record of it arriving. Send again sends it";
/// Asking from History whether a send got there, with its files changed since: History keeps only
/// which files they were, so they can't be asked about. Nothing was sent.
pub const CANT_CHECK: &str = "Changed since it was sent, so it can't be checked. Send again sends it as it is now";
/// The same, with its files moved or deleted since: there's nothing to send again either.
pub const MOVED_SINCE: &str = "Moved or deleted since it was sent, so it can't be checked";
/// Asked whether a send got there: the other device can't say (it was sent longer ago than it
/// keeps a record of what arrived, or what it has of it is incomplete). Nothing was sent.
pub const FORGOTTEN: &str = "The other device can't tell whether it arrived. Send again sends it";

/// Whether sending a past send's files again makes it a new send (a new number) rather than the
/// same send tried again: it may have arrived, or asking found it isn't there, or only part is and
/// the files have changed, or they can't be asked about. Tried again, the same send carries on
/// from whatever got there, and is told if it all did.
pub fn sends_afresh(outcome: &str, unconfirmed: bool) -> bool {
    unconfirmed || [NOT_THERE, CHANGED_SINCE, CANT_CHECK, FORGOTTEN].contains(&outcome)
}

/// Asked whether a send got there, and no answer to be had: the other device wasn't reached, or
/// turned the question away for another reason (receiving turned off over there, say), or the
/// files couldn't be read to ask about. Still not known; why follows this.
pub const NOT_CHECKED: &str = "Not confirmed, so it may have arrived. Couldn't check: ";
fn not_checked(why: &str) -> String {
    format!("{NOT_CHECKED}{}. Check to find out", why.trim_end_matches('.'))
}
/// How long a request waits for the person to answer.
pub const DECISION: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_millis(250);
/// How often a running receive notes how much is on disk.
const CHECKPOINT: Duration = Duration::from_secs(3);
/// Partial items with no record are cleared at start once they are this old.
const ORPHAN_AGE: Duration = Duration::from_secs(24 * 3600);
/// An interrupted transfer started again within this long carries on without asking again.
const AUTO_RESUME_SECS: i64 = 10 * 60;
/// How long a transfer that arrived whole is remembered, for a sender that never heard so: Try
/// again on one that may have arrived finds out, rather than sending it a second time.
const RECEIVED_FOR_SECS: i64 = 7 * 24 * 60 * 60;
/// And how many are remembered at most, the oldest let go first. A sender asking about one
/// sent before the newest let go is told it can't be said (see [`Inner::on_record`]).
const RECEIPTS_KEPT: usize = 512;
/// How long after a send that may have arrived History offers to ask about it: well inside how
/// long the other device remembers what arrived.
pub const CHECKABLE_FOR_SECS: i64 = 6 * 24 * 60 * 60;
/// Pauses before each automatic reconnection after a send loses its connection mid-way: about a
/// minute in all, long enough for Wi-Fi to come back or a laptop to wake.
const RECONNECT_DELAYS: [Duration; 5] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20), Duration::from_secs(30)];
/// Requests that may wait for an answer at once; more are declined as busy.
const MAX_PENDING: usize = 4;
/// How long a request's place stays taken once its sender has gone without an answer, having been
/// told its code: someone in the middle looking for one that matches gets under a try a second,
/// each on screen, not hundreds. An honest sender stopping and starting again that often, four
/// times over, hears that this device is busy for those few seconds.
const PENDING_REST: Duration = Duration::from_secs(5);
/// Connections that may be mid-handshake at once.
const MAX_HANDSHAKES: usize = 16;
/// Kept free on the receiving disk beyond the transfer itself.
const SPACE_MARGIN: u64 = 64 << 20;
/// Downloads from a shared link that may run at once.
const MAX_DOWNLOADS: usize = 16;
/// How often a device added by address is checked to still be there: it doesn't announce
/// itself, so nothing else would say it left.
const MANUAL_CHECK: Duration = Duration::from_secs(20);

type Secret = [u8; SECRET_LEN];

#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
}

#[derive(Clone, Debug)]
pub struct Device {
    pub id: DeviceId,
    pub name: String,
    /// The name just as it gave it, to find it by: never to show (see
    /// [`proto::name_without_a_code`]).
    pub given: String,
    pub kind: DeviceKind,
    pub addrs: Vec<SocketAddr>,
    /// Seen on the network now (or reached by address this session).
    pub online: bool,
    /// Marked as one of this person's own devices: it sends without asking.
    pub trusted: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferState {
    Preparing,
    Connecting,
    /// Waiting for the receiver to accept (or, receiving, for you to).
    Waiting,
    Transferring,
    /// Sending, the connection dropped part-way, and it's trying again; the receiver keeps what
    /// it has, so the next attempt carries on from there.
    Reconnecting,
    Done,
    Failed(String),
    Cancelled {
        by_peer: bool,
    },
    Declined(DeclineReason),
}

impl TransferState {
    pub fn is_final(&self) -> bool {
        matches!(self, TransferState::Done | TransferState::Failed(_) | TransferState::Cancelled { .. } | TransferState::Declined(_))
    }
}

#[derive(Clone, Debug)]
pub struct TransferInfo {
    pub id: TransferId,
    pub direction: Direction,
    /// None until the other side is known (a manual address before connecting).
    pub peer: Option<Peer>,
    pub title: String,
    pub files: u64,
    pub total: u64,
    pub done: u64,
    pub files_done: u64,
    /// How many of the files are photos and how many videos, by their names.
    pub photos: u64,
    pub videos: u64,
    /// Bytes per second, smoothed.
    pub rate: f64,
    pub eta_secs: Option<u64>,
    pub state: TransferState,
    /// Where a received transfer was saved.
    pub saved_to: Vec<PathBuf>,
    /// What a sent transfer sent (the files and folders picked), so History can show where.
    pub sent_from: Vec<PathBuf>,
    /// Links and unreadable items left out of a send.
    pub skipped: usize,
    /// Everything has gone across, and the receiver is checking it and putting it in place:
    /// moments from done, and past cancelling (the files would be there anyway).
    pub finishing: bool,
    /// Sent: everything went across a minute ago and the receiver still hasn't said it's there.
    /// It can be given up on (cancelled) again, as not known to have arrived.
    pub stalled: bool,
    /// Sent: it ended having all gone across, with no word that it got there. It may well have:
    /// said more softly than a failure, and trying again finds out.
    pub unconfirmed: bool,
    /// The connection's 8-digit code ([`crate::pairing`]), shown while waiting for an answer: here
    /// once the other person is being asked. They check it matches before marking this device as
    /// one of their own.
    pub code: Option<String>,
    /// Sent: the other device's Zipp is too old to make that code, so none is coming. It may show
    /// one of its own, which proves nothing.
    pub no_code: bool,
    /// A web page sent to be opened, instead of files. Received and done: open it.
    pub link: Option<String>,
    /// Which files these are (sender, names, sizes and dates). Received, so a later transfer of
    /// the very same files can be told from different ones with the same name; sent, so History
    /// can ask later whether one that may have arrived did.
    pub fingerprint: String,
    /// Sent: the send's number, the same on every attempt and on Try again. Zeros receiving.
    pub number: [u8; 16],
    /// Sent: where the other device was last reached, so History can reach one added by its
    /// address again after a restart (and checks it's the same device).
    pub addr: Option<SocketAddr>,
    /// Sent: the line in History this send takes the place of (Try again, Check or Send again);
    /// over, its own.
    pub line: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct IncomingRequest {
    pub id: TransferId,
    pub peer: Peer,
    pub trusted: bool,
    pub title: String,
    pub files: u64,
    pub bytes: u64,
    /// Up to five top-level names, for the prompt.
    pub names: Vec<String>,
    /// Every top-level file and folder (up to [`MAX_ITEMS`]), as it will be saved, with what's
    /// in it: so each can be checked before saying yes.
    pub items: Vec<RequestItem>,
    /// How many top-level files and folders there are in all, listed or not.
    pub tops: usize,
    /// Bytes already here from an earlier, interrupted attempt; it carries on from there.
    pub resume_from: u64,
    /// The connection's 8-digit code ([`crate::pairing`]); the sender shows the same one. None if
    /// its Zipp is too old to make one: then it can't be marked as this person's own from here
    /// ([`Engine::accept_as_mine`] only accepts), though a Zipp code still adds it.
    pub code: Option<String>,
}

/// The most top-level items a request lists one by one; the title says how many there are in all.
pub const MAX_ITEMS: usize = 500;

/// One top-level file or folder in a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestItem {
    /// As it will be saved here: cleaned, and numbered if the name is taken.
    pub name: String,
    pub folder: bool,
    /// Files in it (1 for a file) and their size.
    pub files: u64,
    pub bytes: u64,
}

/// What's in each top-level item of an offer: the files under it and their size.
fn request_items(entries: &[proto::Entry], tops: &[manifest::Top]) -> Vec<RequestItem> {
    // Which top-level item each entry is under. A parent always comes before its children.
    let mut top_of = vec![usize::MAX; entries.len()];
    let mut sums = vec![(0u64, 0u64); entries.len()];
    for (i, e) in entries.iter().enumerate() {
        let top = if e.parent == proto::ROOT { i } else { top_of.get(e.parent as usize).copied().unwrap_or(usize::MAX) };
        top_of[i] = top;
        if e.kind == proto::EntryKind::File && top != usize::MAX {
            sums[top].0 += 1;
            sums[top].1 += e.size;
        }
    }
    tops.iter()
        .take(MAX_ITEMS)
        .map(|t| {
            let (files, bytes) = sums.get(t.entry as usize).copied().unwrap_or_default();
            RequestItem { name: t.name.clone(), folder: t.is_dir, files, bytes }
        })
        .collect()
}

/// Why Check or Send again on a line of History can't be done: see [`Engine::check_sent`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Something from that line, or that very send, is under way already.
    UnderWay,
    /// Sent longer ago than the other device keeps a record of what arrived.
    TooOld,
    /// Not something that can be asked about (its files changed since, or the other device
    /// couldn't say), or sent again from here (a web page, or something received).
    CantAsk,
    /// Which files they were wasn't kept (sent before Zipp noted it).
    NotKept,
}

/// What Try again on a finished transfer did: see [`Engine::try_again`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retried {
    /// Sent again, as this transfer.
    Started(TransferId),
    /// The same send was already under way (from its line in History, say): this one.
    Following(TransferId),
    /// Nothing is kept to send it again with.
    Gone,
}

/// The transfer under way for the same send as finished `id`: from the same line of History, or
/// with the same number.
fn following(transfers: &HashMap<TransferId, Ctl>, id: TransferId) -> Option<TransferId> {
    let c = transfers.get(&id)?;
    let n = match &c.retry {
        Some(Retry::Files(_, _, _, n)) => Some(*n),
        _ => None,
    };
    let line = c.from.line;
    transfers
        .iter()
        .find(|(k, x)| **k != id && !x.finished && ((line.is_some() && x.from.line == line) || matches!((&x.retry, n), (Some(Retry::Files(_, _, _, m)), Some(n)) if *m == n)))
        .map(|(k, _)| *k)
}

/// A list kept on disk: see [`Event::NotSaved`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedList {
    Devices,
    History,
}

#[derive(Clone, Debug)]
pub enum Event {
    /// The device list changed; call [`Engine::devices`].
    DevicesChanged,
    Transfer(TransferInfo),
    /// Someone wants to send; answer with [`Engine::respond`].
    Incoming(IncomingRequest),
    /// A request went away before it was answered (the sender cancelled or left).
    IncomingWithdrawn(TransferId),
    TrustChanged,
    HistoryChanged,
    /// Adding a device by address worked (it's now in the list) or didn't.
    Probed {
        address: String,
        result: Result<DeviceId, String>,
    },
    Listening {
        port: u16,
    },
    ListenFailed(String),
    /// Announcing and finding devices on the network couldn't start. Receiving still works from
    /// devices that know this one's address.
    DiscoveryFailed(String),
    /// A change took effect but couldn't be saved, so it won't last past a restart, or what was
    /// saved couldn't be read back: what to tell the person, as a sentence; and which list, when
    /// writing it again ([`Engine::save_devices`], [`Engine::save_history`]) could put it right.
    NotSaved(String, Option<SavedList>),
    /// Someone used a code this device showed. `Pair`: they are now one of this person's own
    /// devices, and this one theirs. `Once`: their transfer is coming in.
    CodeUsed {
        purpose: Purpose,
        peer: Peer,
        /// The code's secret, as in the [`Link`] [`Engine::show_code`] gave: which code it was,
        /// if another has been shown since.
        code: Secret,
    },
    /// Adding a device from its code worked (each is now one of the other's own) or didn't.
    /// `attempt` is what [`Engine::pair`] returned for it.
    Paired { attempt: u64, result: Result<Peer, String> },
    /// A download from the shared link finished; `count` so far. `token` says which link (its
    /// [`ShareInfo::token`]): one that has been replaced since may still finish one.
    Downloaded {
        token: String,
        count: u32,
    },
    /// Files of a transfer being received that are complete and checked, so they can be
    /// previewed. Until the transfer is done they're at their partial paths.
    Landed {
        id: TransferId,
        paths: Vec<PathBuf>,
    },
    /// A received transfer is done and its items moved into place: each `(from, to)` turns a
    /// partial top-level path, and everything under it, into its final one.
    Placed {
        id: TransferId,
        moves: Vec<(PathBuf, PathBuf)>,
    },
}

pub trait Sink: Send + Sync + 'static {
    fn event(&self, e: Event);
}

impl<F: Fn(Event) + Send + Sync + 'static> Sink for F {
    fn event(&self, e: Event) {
        self(e)
    }
}

#[derive(Clone, Debug)]
pub enum Target {
    Device(DeviceId),
    /// "host", "host:port", "192.168.1.20", "[fe80::1%3]:41820"…
    Address(String),
    /// A device known by its ID, at the addresses its Zipp code gave.
    Pinned {
        id: DeviceId,
        addrs: Vec<SocketAddr>,
    },
}

pub struct Config {
    pub identity: Identity,
    pub settings: Settings,
    /// Used when the settings don't name the device.
    pub default_name: String,
    pub kind: DeviceKind,
    /// Used when the settings don't name a download folder.
    pub default_download_dir: PathBuf,
    /// Where settings, trusted devices and history live.
    pub data_dir: PathBuf,
    /// False in tests: no mDNS.
    pub discovery: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Answer {
    Decline,
    Accept,
    /// Accept, and from now on accept from this device without asking.
    AcceptMine,
}

struct Ctl {
    cancel: watch::Sender<bool>,
    decide: Option<oneshot::Sender<Answer>>,
    /// Received: says the request is the one in front ([`Engine::asking`]).
    shown: Option<oneshot::Sender<()>>,
    retry: Option<Retry>,
    /// Over: kept only so it can be sent again, until [`Engine::forget_transfer`].
    finished: bool,
    /// What a send sent (or asks about), once it knows: kept after it ends only while it's
    /// unconfirmed, for Try again to ask about.
    sent: Option<Arc<Vec<Entry>>>,
    /// Asked about from History, which keeps only which files they were (their fingerprint):
    /// for Try again to ask again, should the files not be readable this time.
    recorded: Option<String>,
    /// What it carries on from: see [`Origin`]. Over, `line` is its own line in History.
    from: Origin,
    /// Ended not knowing whether it got there: Try again checks for those same files.
    unconfirmed: bool,
}

/// A transfer received lately, or being put in place now. Those received whole are kept on
/// disk as well, so a sender trying again after this device restarted is still told.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Receipt {
    from: DeviceId,
    number: [u8; 16],
    /// Which files (see [`resume::fingerprint`]): sent again by hand with the same number after
    /// they changed, they're new files.
    fingerprint: String,
    when: i64,
    /// There whole; until then, being put in place.
    done: bool,
}

/// receipts.json: what arrived whole lately, and since when nothing older is on record (see
/// [`Inner::on_record`]), kept so it outlasts a restart: a file that couldn't be read, then
/// written afresh, still leaves this device unable to say what came before. Files from before
/// that was kept are the bare list.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum ReceiptsFile {
    Kept {
        #[serde(default)]
        forgot: i64,
        receipts: Vec<Receipt>,
    },
    Bare(Vec<Receipt>),
}

impl Default for ReceiptsFile {
    fn default() -> Self {
        ReceiptsFile::Bare(Vec::new())
    }
}

#[derive(serde::Serialize)]
struct ReceiptsOut<'a> {
    forgot: i64,
    receipts: Vec<&'a Receipt>,
}

/// Receipts of what was received whole lately, from disk; since when nothing older is on record;
/// and whether the file was there but couldn't be read.
fn load_receipts(dir: &Path) -> (std::collections::VecDeque<Receipt>, i64, bool) {
    let (file, lost): (ReceiptsFile, bool) = store::load_checked(&dir.join("receipts.json"));
    let (mut r, forgot): (std::collections::VecDeque<Receipt>, i64) = match file {
        ReceiptsFile::Kept { forgot, receipts } => (receipts.into(), forgot),
        ReceiptsFile::Bare(receipts) => (receipts.into(), 0),
    };
    let now = store::now_secs();
    r.retain(|x| x.done && now.saturating_sub(x.when) <= RECEIVED_FOR_SECS);
    (r, forgot, lost)
}

/// Whether one is on record, leaving the receipts as they are: there whole (true), or in hand
/// (false). `now` in seconds.
fn seen_in(r: &std::collections::VecDeque<Receipt>, from: &DeviceId, number: &[u8; 16], fingerprint: &str, now: i64) -> Option<bool> {
    r.iter().find(|x| x.from == *from && x.number == *number && x.fingerprint == fingerprint && (!x.done || now.saturating_sub(x.when) <= RECEIVED_FOR_SECS)).map(|x| x.done)
}

/// The receipts kept: see [`Inner::claim_receipt`]. `forgot`: the newest let go to make room,
/// kept up to date.
fn claim_in(r: &mut std::collections::VecDeque<Receipt>, forgot: &mut i64, from: DeviceId, number: [u8; 16], fingerprint: &str, now: i64) -> Option<bool> {
    r.retain(|x| !x.done || now.saturating_sub(x.when) <= RECEIVED_FOR_SECS);
    if let Some(seen) = seen_in(r, &from, &number, fingerprint, now) {
        return Some(seen);
    }
    // The oldest goes, so every one let go is older than every one kept.
    if r.iter().filter(|x| x.done).count() >= RECEIPTS_KEPT
        && let Some((k, when)) = r.iter().enumerate().filter(|(_, x)| x.done).min_by_key(|(_, x)| x.when).map(|(k, x)| (k, x.when))
    {
        r.remove(k);
        *forgot = (*forgot).max(when);
    }
    r.push_back(Receipt { from, number, fingerprint: fingerprint.to_owned(), when: now, done: false });
    None
}

fn done_in(r: &mut std::collections::VecDeque<Receipt>, from: &DeviceId, number: &[u8; 16], fingerprint: &str, now: i64) {
    if let Some(x) = r.iter_mut().find(|x| x.from == *from && x.number == *number && x.fingerprint == fingerprint) {
        x.done = true;
        x.when = now;
    }
}

/// Lets go of one in hand; one there whole stays.
fn drop_in(r: &mut std::collections::VecDeque<Receipt>, from: &DeviceId, number: &[u8; 16], fingerprint: &str) {
    r.retain(|x| x.done || x.from != *from || x.number != *number || x.fingerprint != fingerprint);
}

/// What Try again on a send that may have got there asks about: what it sent, or (from History,
/// which keeps only that) which files they were, which they must still be.
#[derive(Clone)]
enum Check {
    Sent(Arc<Vec<Entry>>),
    Recorded(String),
}

/// A send's number as History keeps it.
pub fn hex16(n: &[u8; 16]) -> String {
    n.iter().map(|b| format!("{b:02x}")).collect()
}

/// Where a past send went, to reach it again from History: the device by its ID, first where
/// it was reached then (it may have been added by its address, which discovery won't find).
fn history_target(e: &HistoryEntry) -> Target {
    match e.addr {
        Some(a) => Target::Pinned { id: e.peer, addrs: vec![a] },
        None => Target::Device(e.peer),
    }
}

/// What a send carries on from (Try again, or a line in History).
#[derive(Clone, Debug, Default)]
struct Origin {
    /// Who it's to, as History knew them: so it has a line in History even if it never reaches
    /// them.
    peer: Option<Peer>,
    /// The line in History it takes the place of (see [`store::History::push`]).
    line: Option<u64>,
    /// When the send was made, in seconds: a check says how long ago (see [`Msg::Check`]). A
    /// new send's is when it starts.
    since: Option<i64>,
    /// Only asks whether it got there (Check, or Try again on one that may have arrived).
    asks: bool,
}

impl Origin {
    /// From a line in History: `same`, the same send (asked about, or the rest of it sent).
    fn history(e: &HistoryEntry, same: bool) -> Origin {
        Origin { peer: Some(Peer { id: e.peer, name: e.peer_name.clone(), kind: DeviceKind::Unknown }), line: Some(e.id), since: same.then_some(e.when), asks: false }
    }
}

fn unhex16(s: &str) -> Option<[u8; 16]> {
    let mut n = [0u8; 16];
    if s.len() != 32 || !s.is_ascii() {
        return None;
    }
    for (k, b) in n.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[k * 2..k * 2 + 2], 16).ok()?;
    }
    Some(n)
}

/// What a sent transfer was, so it can be sent again. Files keep their transfer's number: if
/// they got there after all (only the "complete" was lost), the receiver says so rather than
/// saving them twice.
#[derive(Clone)]
enum Retry {
    Files(Target, Vec<PathBuf>, Option<Secret>, [u8; 16]),
    Link(Target, String),
}

struct Inner {
    identity: Identity,
    server_cfg: Arc<rustls::ServerConfig>,
    sink: Box<dyn Sink>,
    settings: Mutex<Settings>,
    /// Settings still to be written, and whether a writer is at it.
    settings_out: Mutex<SettingsOut>,
    default_name: String,
    kind: DeviceKind,
    default_download_dir: PathBuf,
    data_dir: PathBuf,
    port: AtomicU16,
    /// Set when quitting, so requests still waiting are turned away as "closing".
    closing: Arc<AtomicBool>,
    trust: Mutex<TrustStore>,
    history: Mutex<History>,
    /// Taken for each write of those lists: see [`Inner::persist_history`].
    trust_write: Mutex<()>,
    history_write: Mutex<()>,
    /// Interrupted transfers kept for another attempt.
    partials: Mutex<resume::Store>,
    /// Partial paths of transfers being received (keys from [`resume::path_key`]). Files are
    /// only created when their data starts, so without this two transfers of the same name at
    /// once would both plan "x.bin.zipp-part".
    reserved: Mutex<HashSet<String>>,
    /// Devices discovery can see right now.
    seen: Mutex<HashMap<DeviceId, Seen>>,
    /// Devices reached by address this session.
    manual: Mutex<HashMap<DeviceId, Seen>>,
    /// Those of them that didn't answer when last tried, and a nudge to try them again now.
    manual_away: Mutex<HashSet<DeviceId>>,
    manual_check: tokio::sync::Notify,
    /// The latest adding by address and pairing: one started earlier, or cancelled, counts for
    /// nothing when it finishes.
    /// Locked while an adding by address is taken up, so cancelling can't slip in half way.
    probe_turn: Mutex<u64>,
    pair_turn: AtomicU64,
    /// Saving history failed and that was said: said once, until a save works again.
    history_unsaved: AtomicBool,
    transfers: Mutex<HashMap<TransferId, Ctl>>,
    /// Transfers received whole lately, or being put in place right now, by sender and the
    /// sender's number for it: a sender that never heard "complete" (the line dropped just then)
    /// offers the same transfer again, and is told it's there instead of it being saved twice.
    received: Mutex<std::collections::VecDeque<Receipt>>,
    /// When the newest of those let go to make room for more got here (seconds; 0 if none).
    forgot: std::sync::atomic::AtomicI64,
    /// Told whenever one of those is put in place, or wasn't after all.
    receipts: tokio::sync::Notify,
    /// Receives with data on its way in, each with a nudge that its sender is back on another
    /// connection (see [`transfer::receive_files`]).
    replaced: Mutex<Nudges>,
    pending: AtomicUsize,
    next: AtomicU64,
    pool: Arc<Pool>,
    discovery: Mutex<Option<Discovery>>,
    /// Whether to look for other devices at all.
    discover: bool,
    /// The tasks accepting connections, one per listening socket.
    accepting: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Held while the listening sockets are being replaced.
    relisten: tokio::sync::Mutex<()>,
    handshakes: Arc<Semaphore>,
    /// Zipp codes on show.
    tickets: Mutex<Tickets>,
    /// What's shared as a link, if anything.
    share: Mutex<Option<Arc<Share>>>,
    /// Link downloads at once.
    downloads: Arc<Semaphore>,
}

/// Settings waiting to be written: only the newest counts. One writer at a time, off the
/// thread that changed them, so a busy disk or a scanner holding the file can't stall it.
#[derive(Default)]
struct SettingsOut {
    pending: Option<Settings>,
    /// Nobody needs telling if what's waiting isn't written (only where the window was).
    quiet: bool,
    writing: bool,
    writer: Option<std::thread::JoinHandle<()>>,
}

/// What's shared as a link.
#[derive(Clone, Debug)]
pub struct ShareInfo {
    pub url: String,
    /// Which link this is, the same on every network: see [`Event::Downloaded`].
    pub token: String,
    pub title: String,
    pub files: usize,
    pub bytes: u64,
    /// Links and unreadable files inside folders that weren't shared.
    pub skipped: usize,
    /// Where previews of its photos and videos go, for the page.
    pub previews: crate::share::Previews,
}

/// This device's addresses on the local network, the one the default route uses first.
fn lan_ips() -> Vec<std::net::IpAddr> {
    lan_addrs().into_iter().map(|(ip, _)| ip).collect()
}

/// Each of this device's addresses on the local network with the name of the network it's on
/// ("Wi-Fi", "Ethernet"), best first for someone nearby: an ordinary home or office network
/// before a VPN's or a virtual machine's, which nobody else in the room is on, and of those
/// first the one the default route uses.
fn lan_addrs() -> Vec<(std::net::IpAddr, String)> {
    use std::net::IpAddr;
    let primary = std::net::UdpSocket::bind("0.0.0.0:0").ok().and_then(|s| {
        s.connect("192.0.2.1:9").ok()?;
        Some(s.local_addr().ok()?.ip())
    });
    let primary = primary.filter(|ip| !ip.is_unspecified() && !ip.is_loopback());
    let mut out: Vec<(IpAddr, String)> = Vec::new();
    for a in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = a.ip();
        let usable = match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
            IpAddr::V6(_) => false,
        };
        if usable && !out.iter().any(|(i, _)| *i == ip) {
            out.push((ip, a.name.clone()));
        }
    }
    if let Some(p) = primary
        && !out.iter().any(|(i, _)| *i == p)
    {
        out.push((p, String::new()));
    }
    out.sort_by_key(|(ip, name)| (elsewhere(ip, name), !matches!(ip, IpAddr::V4(v4) if v4.is_private()), Some(*ip) != primary));
    out.truncate(4);
    out
}

/// A network others nearby aren't on: a VPN (Tailscale's 100.64.0.0/10 among them) or a
/// virtual machine's.
fn elsewhere(ip: &std::net::IpAddr, name: &str) -> bool {
    let n = name.to_lowercase();
    let cgnat = matches!(ip, std::net::IpAddr::V4(v4) if v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64);
    const NAMES: [&str; 14] = ["vpn", "tailscale", "zerotier", "wireguard", "nordlynx", "mullvad", "hamachi", "tap-", "tun", "ppp", "vethernet", "virtualbox", "vmware", "docker"];
    cgnat || n.starts_with("wg") || n.starts_with("utun") || NAMES.iter().any(|k| n.contains(k))
}

/// A shared link at one address.
fn share_link(ip: std::net::IpAddr, port: u16, token: &str) -> String {
    let host = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
    format!("http://{host}:{port}/{token}")
}

/// An address a shared link can be opened at: the link there, and the network it's on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareAddress {
    pub url: String,
    /// "Wi-Fi · 192.168.1.20", or just the address when the network has no name.
    pub network: String,
}

pub struct Engine {
    inner: Arc<Inner>,
    rt: tokio::runtime::Handle,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn bind(port: u16) -> io::Result<(std::net::TcpListener, Option<std::net::TcpListener>)> {
    let want = if port == 0 { crate::DEFAULT_PORT } else { port };
    let v4 = std::net::TcpListener::bind(("0.0.0.0", want)).or_else(|_| std::net::TcpListener::bind(("0.0.0.0", 0)))?;
    let actual = v4.local_addr()?.port();
    // Windows sockets are IPv6-only by default, so IPv6 gets its own listener on the same port.
    let v6 = std::net::TcpListener::bind(("::", actual)).ok();
    v4.set_nonblocking(true)?;
    if let Some(l) = &v6 {
        l.set_nonblocking(true)?;
    }
    Ok((v4, v6))
}

impl Engine {
    pub fn start(cfg: Config, sink: impl Sink) -> io::Result<Engine> {
        let server_cfg = tls::server_config(&cfg.identity).map_err(io::Error::other)?;
        // Losing the list would quietly make every one of your devices a stranger again: a damaged
        // one is kept aside, and the person told.
        let (trust, trust_lost) = match store::load_kept::<TrustStore>(&cfg.data_dir.join("trusted.json")) {
            Ok(t) => (t, None),
            Err(why) => (TrustStore::default(), Some(why)),
        };
        // Kept aside too if it can't be read, rather than written over with a new list.
        let (mut history, history_lost) = match store::load_kept::<History>(&cfg.data_dir.join("history.json")) {
            Ok(h) => (h, None),
            Err(why) => (History::default(), Some(why)),
        };
        if !cfg.settings.keep_history {
            history.entries.clear();
        }
        history.number();
        let (received, kept_forgot, receipts_lost) = load_receipts(&cfg.data_dir);
        let partials_path = cfg.data_dir.join("partials.json");
        let (mut partials, partials_lost): (resume::Store, bool) = store::load_checked(&partials_path);
        // As many as are kept: older ones may have been let go to make room. And if what arrived,
        // or what was being put in place, couldn't be read, nothing from before now is on
        // record: asked about it, this device can't tell, rather than saying it never came.
        let forgot = kept_forgot.max(if receipts_lost || partials_lost {
            store::now_secs()
        } else if received.len() >= RECEIPTS_KEPT {
            received.iter().map(|x| x.when).min().unwrap_or(0)
        } else {
            0
        });
        // Kept at once, so it isn't lost if this run ends before anything arrives.
        if forgot > kept_forgot {
            let whole: Vec<&Receipt> = received.iter().collect();
            let _ = store::save(&cfg.data_dir.join("receipts.json"), &ReceiptsOut { forgot, receipts: whole });
        }
        let expired = partials.expire(store::now_secs());
        if !expired.is_empty() {
            expired.iter().for_each(resume::discard);
            let _ = store::save(&partials_path, &partials);
        }
        let inner = Arc::new(Inner {
            identity: cfg.identity,
            server_cfg,
            sink: Box::new(sink),
            settings: Mutex::new(cfg.settings),
            settings_out: Mutex::new(SettingsOut::default()),
            default_name: cfg.default_name,
            kind: cfg.kind,
            default_download_dir: cfg.default_download_dir,
            data_dir: cfg.data_dir,
            port: AtomicU16::new(0),
            closing: Arc::new(AtomicBool::new(false)),
            trust: Mutex::new(trust),
            history: Mutex::new(history),
            trust_write: Mutex::new(()),
            history_write: Mutex::new(()),
            partials: Mutex::new(partials),
            reserved: Mutex::new(HashSet::new()),
            seen: Mutex::new(HashMap::new()),
            manual: Mutex::new(HashMap::new()),
            manual_away: Mutex::new(HashSet::new()),
            manual_check: tokio::sync::Notify::new(),
            probe_turn: Mutex::new(0),
            pair_turn: AtomicU64::new(0),
            history_unsaved: AtomicBool::new(false),
            transfers: Mutex::new(HashMap::new()),
            received: Mutex::new(received),
            forgot: std::sync::atomic::AtomicI64::new(forgot),
            receipts: tokio::sync::Notify::new(),
            replaced: Mutex::new(HashMap::new()),
            pending: AtomicUsize::new(0),
            next: AtomicU64::new(1),
            pool: Arc::new(Pool::default()),
            discovery: Mutex::new(None),
            discover: cfg.discovery,
            accepting: Mutex::new(Vec::new()),
            relisten: tokio::sync::Mutex::new(()),
            handshakes: Arc::new(Semaphore::new(MAX_HANDSHAKES)),
            tickets: Mutex::new(Tickets::default()),
            share: Mutex::new(None),
            downloads: Arc::new(Semaphore::new(MAX_DOWNLOADS)),
        });

        // Partial items nothing will ever pick up (their record was lost), out of the way.
        {
            let (dir, known) = (inner.download_dir(), inner.partials.lock().unwrap().clone());
            let _ = std::thread::Builder::new().name("zipp-sweep".into()).spawn(move || resume::sweep(&dir, &known, ORPHAN_AGE));
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .max_blocking_threads(8)
            // Blocking-pool threads exit after this long unused, so idle leaves none behind.
            .thread_keep_alive(Duration::from_secs(5))
            .build()?;
        let handle = rt.handle().clone();
        let listeners = bind(inner.settings.lock().unwrap().port);
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let inner2 = inner.clone();
        let thread = std::thread::Builder::new().name("send-engine".into()).spawn(move || {
            rt.block_on(async move {
                tokio::spawn(watch_manual(inner2.clone()));
                serve_on(&inner2, listeners);
                let _ = stop_rx.await;
            });
            rt.shutdown_timeout(Duration::from_secs(2));
        })?;

        let engine = Engine { inner, rt: handle, stop: Some(stop_tx), thread: Some(thread) };
        // Wait (briefly) for the port so discovery announces the right one.
        let t0 = Instant::now();
        while engine.inner.port.load(Ordering::Relaxed) == 0 && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(2));
        }
        if engine.inner.discover {
            start_discovery(&engine.inner);
        }
        if let Some(why) = trust_lost {
            engine.inner.sink.event(Event::NotSaved(format!("The list of your devices couldn't be read ({why}). They'll ask before sending until you make them yours again."), None));
        }
        if let Some(why) = history_lost
            && engine.inner.settings.lock().unwrap().keep_history
        {
            engine.inner.sink.event(Event::NotSaved(format!("History couldn't be read ({why}), so it starts empty. Its file was kept, not deleted."), None));
        }
        Ok(engine)
    }

    /// Call when the app comes back from the background. iOS takes back a suspended app's
    /// sockets, which then never accept again, so this listens afresh on the same port and
    /// restarts discovery. Connections already open carry on.
    pub fn wake(&self) {
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            let _one_at_a_time = inner.relisten.lock().await;
            let old = std::mem::take(&mut *inner.accepting.lock().unwrap());
            for h in &old {
                h.abort();
            }
            // Wait until each old socket is closed, so its port is free again.
            for h in old {
                let _ = h.await;
            }
            serve_on(&inner, bind(inner.port.load(Ordering::Relaxed)));
            if inner.discover {
                let inner = inner.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let old = inner.discovery.lock().unwrap().take();
                    if let Some(d) = old {
                        d.shutdown();
                    }
                    // Whatever left meanwhile said goodbye to a socket that was gone.
                    inner.seen.lock().unwrap().clear();
                    inner.sink.event(Event::DevicesChanged);
                    start_discovery(&inner);
                })
                .await;
            }
        });
    }
}

/// Accepts connections on freshly bound sockets. Runs on the engine's runtime.
fn serve_on(inner: &Arc<Inner>, listeners: io::Result<(std::net::TcpListener, Option<std::net::TcpListener>)>) {
    match listeners {
        Ok((v4, v6)) => {
            let port = v4.local_addr().map(|a| a.port()).unwrap_or(0);
            inner.port.store(port, Ordering::Relaxed);
            for l in std::iter::once(v4).chain(v6) {
                match TcpListener::from_std(l) {
                    Ok(l) => inner.accepting.lock().unwrap().push(tokio::spawn(accept_loop(inner.clone(), l))),
                    Err(e) => inner.sink.event(Event::ListenFailed(crate::plain_error(&e))),
                }
            }
            inner.sink.event(Event::Listening { port });
        }
        Err(e) => inner.sink.event(Event::ListenFailed(crate::plain_error(&e))),
    }
}

fn start_discovery(inner: &Arc<Inner>) {
    let weak = Arc::downgrade(inner);
    let d = Discovery::start(inner.identity.id, move |ev| {
        let Some(inner) = weak.upgrade() else { return };
        match ev {
            DiscoEvent::Found(seen) => {
                let changed = inner.seen.lock().unwrap().insert(seen.id, seen.clone()).as_ref() != Some(&seen);
                if changed {
                    inner.sink.event(Event::DevicesChanged);
                }
            }
            DiscoEvent::Lost(id) => {
                if inner.seen.lock().unwrap().remove(&id).is_some() {
                    inner.sink.event(Event::DevicesChanged);
                }
            }
        }
    });
    match d {
        Ok(d) => {
            *inner.discovery.lock().unwrap() = Some(d);
            inner.announce();
        }
        Err(e) => inner.sink.event(Event::DiscoveryFailed(e)),
    }
}

impl Engine {
    pub fn id(&self) -> DeviceId {
        self.inner.identity.id
    }

    pub fn port(&self) -> u16 {
        self.inner.port.load(Ordering::Relaxed)
    }

    pub fn name(&self) -> String {
        self.inner.name()
    }

    /// What kind of device this is.
    pub fn kind(&self) -> DeviceKind {
        self.inner.kind
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings.lock().unwrap().clone()
    }

    pub fn download_dir(&self) -> PathBuf {
        self.inner.download_dir()
    }

    /// Applies and saves new settings, returning once they're written. A new port takes effect at
    /// the next start. An error means they apply now but weren't saved (or history that was
    /// turned off couldn't be deleted).
    pub fn update_settings(&self, s: Settings) -> Result<(), String> {
        let (old, s) = self.apply_settings(s);
        // Anything still waiting is older than this: it goes, and this is written after any write
        // already under way.
        let writer = {
            let mut out = self.inner.settings_out.lock().unwrap();
            out.pending = None;
            out.writer.take()
        };
        if let Some(w) = writer {
            let _ = w.join();
        }
        let saved = store::save(&self.inner.data_dir.join("settings.json"), &s).map_err(|e| crate::plain_error(&e));
        self.history_turned_off(&old, &s)?;
        saved
    }

    /// Applies new settings at once and writes them in the background, for an interface that
    /// mustn't wait on the disk; history turned off is deleted in the background too. If either
    /// can't be done, [`Event::NotSaved`] says so.
    pub fn change_settings(&self, s: Settings) {
        let (old, s) = self.apply_settings(s);
        write_settings_soon(&self.inner, s.clone(), false);
        if !s.keep_history && old.keep_history {
            // Gone from the list at once; the file follows. New entries aren't kept meanwhile
            // (`record` checks under the same lock).
            self.inner.history.lock().unwrap().entries.clear();
            self.inner.sink.event(Event::HistoryChanged);
            let inner = self.inner.clone();
            let clear = move || {
                if let Err(e) = inner.drop_old_history() {
                    inner.sink.event(Event::NotSaved(format!("History is off, but what was kept couldn't be deleted ({e}). It may come back when Zipp restarts."), None));
                }
            };
            // No thread to be had: done here instead.
            if std::thread::Builder::new().name("zipp-history".into()).spawn(clear.clone()).is_err() {
                clear();
            }
        }
    }

    /// Like [`Self::change_settings`], for a change too small to mention if it isn't written
    /// (where the window was).
    pub fn change_settings_quietly(&self, s: Settings) {
        let (_, s) = self.apply_settings(s);
        write_settings_soon(&self.inner, s, true);
    }

    /// Puts new settings in place; returns the old ones and the new, as they are now.
    fn apply_settings(&self, mut s: Settings) -> (Settings, Settings) {
        s.clamp();
        let old = std::mem::replace(&mut *self.inner.settings.lock().unwrap(), s.clone());
        if old.device_name != s.device_name || old.visible != s.visible || old.receive_mode != s.receive_mode {
            self.inner.announce();
        }
        // Receiving from nobody: a receive-once code on show, or one being used, lets nothing in.
        if s.receive_mode == ReceiveMode::Off {
            self.inner.tickets.lock().unwrap().forget(Purpose::Once);
        }
        // Narrowed to your own devices, or nobody: requests still waiting are from other devices
        // (yours never ask), so they're turned down now rather than left to be accepted.
        if s.receive_mode != old.receive_mode && s.receive_mode != ReceiveMode::Everyone {
            let waiting: Vec<_> = self.inner.transfers.lock().unwrap().values_mut().filter_map(|c| c.decide.take()).collect();
            for d in waiting {
                let _ = d.send(Answer::Decline);
            }
        }
        (old, s)
    }

    /// History was just turned off: what's kept goes.
    fn history_turned_off(&self, old: &Settings, s: &Settings) -> Result<(), String> {
        if !s.keep_history && old.keep_history { self.clear_history() } else { Ok(()) }
    }

    /// Everything worth listing: devices seen now, devices added by address, and trusted ones
    /// (offline ones last).
    pub fn devices(&self) -> Vec<Device> {
        let trust = self.inner.trust.lock().unwrap().clone();
        let away = self.inner.manual_away.lock().unwrap().clone();
        let mut map: HashMap<DeviceId, Device> = HashMap::new();
        // Seen by discovery, a device is there; one added by address is unless it stopped answering.
        let mut add = |s: &Seen, online: bool| {
            let t = trust.get(&s.id);
            let d = map.entry(s.id).or_insert_with(|| Device {
                id: s.id,
                name: t.map(|t| t.name.clone()).unwrap_or_else(|| proto::name_without_a_code(&s.name)),
                given: t.map_or(&s.name, |t| &t.name).clone(),
                kind: s.kind,
                addrs: Vec::new(),
                online,
                trusted: t.is_some(),
            });
            // One of our own devices' name comes from its own Hello, which it proved with its key;
            // the advertisement's name is shown only for devices we don't know.
            for a in &s.addrs {
                if !d.addrs.contains(a) {
                    d.addrs.push(*a);
                }
            }
        };
        for s in self.inner.seen.lock().unwrap().values() {
            add(s, true);
        }
        for s in self.inner.manual.lock().unwrap().values() {
            add(s, !away.contains(&s.id));
        }
        for t in &trust.devices {
            map.entry(t.id).or_insert_with(|| Device { id: t.id, name: t.name.clone(), given: t.name.clone(), kind: t.kind, addrs: t.last_addr.into_iter().collect(), online: false, trusted: true });
        }
        let mut v: Vec<Device> = map.into_values().collect();
        v.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then(a.id.cmp(&b.id)));
        v
    }

    pub fn refresh(&self) {
        if let Some(d) = self.inner.discovery.lock().unwrap().as_ref() {
            d.refresh();
        }
    }

    /// The address other devices can reach this one at, for typing into "Add by address":
    /// the IPv4 address of the adapter the default route goes through, with the port when it
    /// isn't the usual one. None when there's no network.
    pub fn local_address(&self) -> Option<String> {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        // Connecting a UDP socket only picks a route; nothing is sent. 192.0.2.1 is reserved
        // for documentation, so this never reveals anything about where the user goes.
        s.connect("192.0.2.1:9").ok()?;
        let ip = s.local_addr().ok()?.ip();
        if ip.is_unspecified() || ip.is_loopback() {
            return None;
        }
        let port = self.port();
        Some(if port == crate::DEFAULT_PORT || port == 0 { ip.to_string() } else { format!("{ip}:{port}") })
    }

    /// The network changed (a new adapter or Wi-Fi network, or waking from sleep): announce
    /// this device again and ask who's there, rather than waiting for the next periodic check.
    pub fn network_changed(&self) {
        self.inner.announce();
        self.refresh();
        self.inner.manual_check.notify_one();
    }

    /// Sends files and folders. Returns at once; progress arrives as [`Event::Transfer`].
    pub fn send(&self, to: Target, paths: Vec<PathBuf>) -> TransferId {
        self.send_with(to, paths, None, new_number(), None, Origin::default())
    }

    /// Sends to the device whose receive-once code was read: it takes these without asking,
    /// whatever it's set to receive.
    pub fn send_invited(&self, link: &Link, paths: Vec<PathBuf>) -> TransferId {
        self.send_with(Target::Pinned { id: link.id, addrs: link.addrs.clone() }, paths, Some(link.secret), new_number(), None, Origin::default())
    }

    /// Asks whether a send History says may have arrived got there, as Try again on it would
    /// have (after Zipp restarted, say), by the files where they were, which must be unchanged.
    /// What became of it takes its place in History. None if it isn't one that can be asked about.
    pub fn check_sent(&self, e: &HistoryEntry) -> Result<TransferId, Refused> {
        if self.under_way_from(e.id).is_some() {
            return Err(Refused::UnderWay);
        }
        if e.direction != Direction::Sent || !e.unconfirmed || e.link.is_some() || e.outcome == CANT_CHECK || e.outcome == FORGOTTEN {
            return Err(Refused::CantAsk);
        }
        let (s, number) = e.sent_as.as_ref().and_then(|s| Some((s, unhex16(&s.number)?))).ok_or(Refused::NotKept)?;
        if self.inner.checking(&number) {
            return Err(Refused::UnderWay);
        }
        if store::now_secs() - e.when > CHECKABLE_FOR_SECS {
            return Err(Refused::TooOld);
        }
        // By name in that folder; any from another by its whole path, which a join leaves as is.
        let paths: Vec<PathBuf> = e.saved_to.as_ref().map(|folder| e.items.iter().map(|n| folder.join(n)).collect()).unwrap_or_default();
        if paths.is_empty() {
            return Err(Refused::NotKept);
        }
        Ok(self.send_with(history_target(e), paths, None, number, Some(Check::Recorded(s.fingerprint.clone())), Origin::history(e, true)))
    }

    /// Sends again what a past send from History sent, from where it was: as the same send, tried
    /// again, so it carries on from whatever got there; or, as [`sends_afresh`] says, as a new
    /// send. What becomes of it takes the place of that line.
    pub fn send_again(&self, e: &HistoryEntry) -> Result<TransferId, Refused> {
        if self.under_way_from(e.id).is_some() {
            return Err(Refused::UnderWay);
        }
        if e.direction != Direction::Sent || e.link.is_some() {
            return Err(Refused::CantAsk);
        }
        let paths: Vec<PathBuf> = e.saved_to.as_ref().map(|folder| e.items.iter().map(|n| folder.join(n)).collect()).unwrap_or_default();
        if paths.is_empty() {
            return Err(Refused::NotKept);
        }
        let same = !sends_afresh(&e.outcome, e.unconfirmed);
        let number = match e.sent_as.as_ref().and_then(|s| unhex16(&s.number)) {
            Some(n) if same => n,
            _ => new_number(),
        };
        // The same send, already being asked about or sent another way (Try again in Transfers).
        if same && self.inner.checking(&number) {
            return Err(Refused::UnderWay);
        }
        Ok(self.send_with(history_target(e), paths, None, number, None, Origin::history(e, same)))
    }

    /// What's under way from that line of History (Check or Send again there, or Try again in
    /// Transfers on the send it was), if anything: till it's over, nothing else starts from it.
    pub fn under_way_from(&self, line: u64) -> Option<TransferId> {
        self.inner.transfers.lock().unwrap().iter().find(|(_, x)| !x.finished && x.from.line == Some(line)).map(|(k, _)| *k)
    }

    /// The line of History a transfer takes the place of, or has (once it's over), if any.
    pub fn line_of(&self, id: TransferId) -> Option<u64> {
        self.inner.transfers.lock().unwrap().get(&id).and_then(|c| c.from.line)
    }

    /// `check`: trying again a send that may have got there.
    fn send_with(&self, to: Target, paths: Vec<PathBuf>, claim: Option<Secret>, number: [u8; 16], check: Option<Check>, from: Origin) -> TransferId {
        let id = self.inner.next_id();
        let (cancel, cancel_rx) = watch::channel(false);
        let retry = Some(Retry::Files(to.clone(), paths.clone(), claim, number));
        let recorded = match &check {
            Some(Check::Recorded(f)) => Some(f.clone()),
            _ => None,
        };
        let from = Origin { since: Some(from.since.unwrap_or_else(store::now_secs)), asks: check.is_some(), ..from };
        self.inner.transfers.lock().unwrap().insert(id, Ctl { cancel, decide: None, shown: None, retry, finished: false, sent: None, recorded, unconfirmed: false, from: from.clone() });
        self.rt.spawn(send_task(self.inner.clone(), id, to, paths, claim, number, check, from, cancel_rx));
        id
    }

    /// Sends a web page for the other device to open. It must be one of this person's own
    /// devices: others turn links down. Progress arrives as [`Event::Transfer`], with
    /// [`TransferInfo::link`] set.
    pub fn send_link(&self, to: Target, url: String) -> TransferId {
        let id = self.inner.next_id();
        let (cancel, cancel_rx) = watch::channel(false);
        self.inner.transfers.lock().unwrap().insert(id, Ctl { cancel, decide: None, shown: None, retry: Some(Retry::Link(to.clone(), url.clone())), finished: false, sent: None, recorded: None, unconfirmed: false, from: Origin::default() });
        self.rt.spawn(link_task(self.inner.clone(), id, to, url, cancel_rx));
        id
    }

    /// Sends the same thing again after a failure.
    /// A finished transfer is off the interface's list: what it kept to be sent again (the paths
    /// it sent) goes too. One still going is left alone.
    pub fn forget_transfer(&self, id: TransferId) {
        let mut transfers = self.inner.transfers.lock().unwrap();
        if transfers.get(&id).is_some_and(|c| c.finished) {
            transfers.remove(&id);
        }
    }

    /// Tries a finished transfer again: see [`Self::try_again`]. The new one, if it started.
    pub fn retry(&self, id: TransferId) -> Option<TransferId> {
        match self.try_again(id) {
            Retried::Started(new) => Some(new),
            _ => None,
        }
    }

    /// Tries a finished transfer again, unless the same send is already under way (from its line
    /// in History, say), which is then the one to follow: decided in one look, so one can't
    /// finish in between and the other start.
    pub fn try_again(&self, id: TransferId) -> Retried {
        let (retry, check, from) = {
            let transfers = self.inner.transfers.lock().unwrap();
            let Some(c) = transfers.get(&id) else { return Retried::Gone };
            // Once is enough.
            if let Some(k) = following(&transfers, id) {
                return Retried::Following(k);
            }
            let Some(retry) = c.retry.clone() else { return Retried::Gone };
            let check = c.sent.clone().map(Check::Sent).or_else(|| c.recorded.clone().map(Check::Recorded));
            // The same send, taking the place of its line in History.
            (retry, check.filter(|_| c.unconfirmed), c.from.clone())
        };
        Retried::Started(match retry {
            Retry::Files(to, paths, claim, number) => self.send_with(to, paths, claim, number, check, from),
            Retry::Link(to, url) => self.send_link(to, url),
        })
    }

    /// A Zipp code for this device to show (as a QR code), replacing any of the same kind. It
    /// works until the returned time, or until it's used.
    pub fn show_code(&self, purpose: Purpose) -> (Link, Instant) {
        let (secret, expires) = self.inner.tickets.lock().unwrap().issue(purpose);
        (Link { purpose, id: self.id(), secret, addrs: self.code_addresses(), name: self.name() }, expires)
    }

    /// Where a code made now would say this device is, in order: none off every network, when
    /// a code would lead nowhere.
    pub fn code_addresses(&self) -> Vec<SocketAddr> {
        let port = self.port();
        lan_ips().into_iter().map(|ip| SocketAddr::new(ip, port)).collect()
    }

    /// The code is off the screen: nobody can use it now.
    pub fn hide_code(&self, purpose: Purpose) {
        self.inner.tickets.lock().unwrap().withdraw(purpose);
    }

    /// Uses another device's pairing code: each becomes one of the other's own devices. The
    /// answer arrives as [`Event::Paired`], with the number returned here, so an interface can
    /// tell it from the answer to an earlier attempt.
    pub fn pair(&self, link: Link) -> u64 {
        let inner = self.inner.clone();
        let turn = inner.pair_turn.fetch_add(1, Ordering::Relaxed) + 1;
        self.rt.spawn(async move {
            let result = pair_with(&inner, &link, turn).await;
            // Once the code reached the other device the two are each other's, cancelled or
            // not, and the person hears so; a failure only matters to a dialog still waiting.
            if result.is_ok() || inner.pair_turn.load(Ordering::Relaxed) == turn {
                inner.sink.event(Event::Paired { attempt: turn, result });
            }
        });
        turn
    }

    /// Stops a [`Self::pair`] still connecting: the code isn't sent, neither device becomes the
    /// other's, and no [`Event::Paired`] comes. Once the code has gone, the other device has
    /// already taken this one as its own, so the pairing finishes (and says so) to match.
    pub fn cancel_pair(&self) {
        self.inner.pair_turn.fetch_add(1, Ordering::Relaxed);
    }

    /// Shares files as a link any browser on the network can open, in place of anything shared
    /// before. Walks folders, so it can take a moment for big ones: an app with a window to keep
    /// drawing walks them on another thread with [`Share::build`] and hands the result to
    /// [`Engine::share_built`].
    pub fn share(&self, paths: &[PathBuf]) -> Result<ShareInfo, String> {
        self.share_built(Share::build(paths, self.name()).map_err(|e| crate::plain_error(&e))?)
    }

    /// Shares what [`Share::build`] made.
    pub fn share_built(&self, s: Share) -> Result<ShareInfo, String> {
        let s = Arc::new(s);
        let ip = lan_ips().into_iter().next().ok_or("This device isn't on a network")?;
        let info =
            ShareInfo { url: share_link(ip, self.port(), &s.token), token: s.token.clone(), title: s.title.clone(), files: s.files(), bytes: s.bytes, skipped: s.skipped, previews: crate::share::Previews::of(&s) };
        let _guard = self.rt.enter();
        s.prepare();
        let old = self.inner.share.lock().unwrap().replace(s);
        if let Some(old) = old {
            old.stop();
        }
        Ok(info)
    }

    /// Where the link shared as `url` can be opened now the network changed: the same link while
    /// its address is still this device's, the same files at the address it has now if not, and
    /// `None` with no network (or nothing shared).
    pub fn share_url_now(&self, url: &str) -> Option<String> {
        let token = self.inner.share.lock().unwrap().as_ref()?.token.clone();
        let ips = lan_ips();
        let host = url.strip_prefix("http://").and_then(|r| r.split('/').next()).and_then(|h| h.rsplit_once(':')).map(|(h, _)| h.trim_start_matches('[').trim_end_matches(']'));
        if host.and_then(|h| h.parse::<std::net::IpAddr>().ok()).is_some_and(|ip| ips.contains(&ip)) {
            return Some(url.to_owned());
        }
        let ip = ips.into_iter().next()?;
        Some(share_link(ip, self.port(), &token))
    }

    /// Every address what's shared can be opened at, best first, for picking another when the
    /// first is on a network the other device isn't (a VPN, say). Empty with nothing shared.
    pub fn share_addresses(&self) -> Vec<ShareAddress> {
        let Some(token) = self.inner.share.lock().unwrap().as_ref().map(|s| s.token.clone()) else { return Vec::new() };
        let port = self.port();
        lan_addrs()
            .into_iter()
            .map(|(ip, name)| ShareAddress { url: share_link(ip, port, &token), network: if name.is_empty() { ip.to_string() } else { format!("{name} · {ip}") } })
            .collect()
    }

    /// The link stops working. Downloads already under way are cut off.
    pub fn stop_sharing(&self) {
        // Taken out first, so no new request can find it, then stopped for the ones running.
        let share = self.inner.share.lock().unwrap().take();
        if let Some(s) = share {
            s.stop();
        }
    }

    /// Accepts or declines an incoming request.
    pub fn respond(&self, id: TransferId, accept: bool) {
        self.answer(id, if accept { Answer::Accept } else { Answer::Decline });
    }

    /// The person is being asked about this request now: it's the one in front. Only then does the
    /// sender get the code it's compared by, so trying for one that matches can't go on behind
    /// another request, unseen. Once is enough; more does nothing.
    pub fn asking(&self, id: TransferId) {
        if let Some(tx) = self.inner.transfers.lock().unwrap().get_mut(&id).and_then(|c| c.shown.take()) {
            let _ = tx.send(());
        }
    }

    /// Accepts an incoming request and marks the sender as one of this person's own devices, so
    /// from now on it sends without asking. The person should first check that the sender shows
    /// the same [`IncomingRequest::code`]: that proves nothing sits in between. Without one, or
    /// with [`Engine::asking`] never said, it's accepted this once and no more.
    pub fn accept_as_mine(&self, id: TransferId) {
        self.answer(id, Answer::AcceptMine);
    }

    fn answer(&self, id: TransferId, a: Answer) {
        if let Some(tx) = self.inner.transfers.lock().unwrap().get_mut(&id).and_then(|c| c.decide.take()) {
            let _ = tx.send(a);
        }
    }

    pub fn cancel(&self, id: TransferId) {
        let mut t = self.inner.transfers.lock().unwrap();
        if let Some(c) = t.get_mut(&id) {
            if let Some(tx) = c.decide.take() {
                let _ = tx.send(Answer::Decline);
            }
            let _ = c.cancel.send(true);
        }
    }

    /// Cancels every running transfer (for quitting).
    pub fn cancel_all(&self) {
        self.inner.closing.store(true, Ordering::Relaxed);
        let ids: Vec<TransferId> = self.inner.transfers.lock().unwrap().keys().copied().collect();
        for id in ids {
            self.cancel(id);
        }
    }

    /// Transfers not yet finished.
    pub fn active_count(&self) -> usize {
        self.inner.transfers.lock().unwrap().values().filter(|c| !c.cancel.is_closed()).count()
    }

    /// Connects to an address to learn which device is there, and lists it.
    pub fn probe(&self, address: String) {
        let inner = self.inner.clone();
        let turn = {
            let mut t = inner.probe_turn.lock().unwrap();
            *t += 1;
            *t
        };
        self.rt.spawn(async move {
            let found = async {
                let mut c = connect_unlisted(&inner, &Target::Address(address.clone())).await?;
                let _ = c.out.w.shutdown_ok().await;
                Ok::<_, String>((c.peer, c.name, c.addr))
            }
            .await;
            // Cancelled, or another started: a device found here isn't added after all. Only the
            // current attempt lists what it found, so a stale one can't undo a later one.
            let current = inner.probe_turn.lock().unwrap();
            if *current != turn {
                return;
            }
            let result = found.map(|(peer, name, reach)| {
                reached(&inner, &peer, reach);
                list_manual(&inner, &peer, name, reach);
                peer.id
            });
            inner.sink.event(Event::Probed { address, result });
            drop(current);
        });
    }

    /// Stops a [`Self::probe`] still under way: the device isn't added, and no [`Event::Probed`]
    /// comes.
    pub fn cancel_probe(&self) {
        *self.inner.probe_turn.lock().unwrap() += 1;
    }

    pub fn trusted(&self) -> Vec<TrustedDevice> {
        self.inner.trust.lock().unwrap().devices.clone()
    }

    /// Stops treating a device as one of this person's own. It can still ask to send, like any
    /// other device. An error means it's done for now but couldn't be saved, so it would be one of
    /// theirs again the next time Zipp starts.
    pub fn forget(&self, id: DeviceId) -> Result<(), String> {
        if self.unlist(id).is_none() {
            return Ok(());
        }
        self.inner.persist_trust().map_err(|e| crate::plain_error(&e))
    }

    /// [`Self::forget`], for an interface that mustn't wait on the disk: done at once, and
    /// written in the background. If it can't be, [`Event::NotSaved`] says so.
    pub fn forget_soon(&self, id: DeviceId) {
        let Some(name) = self.unlist(id) else { return };
        let name = if name.is_empty() { "That device".to_owned() } else { name };
        self.save_soon(SavedList::Devices, move |why| format!("{name} is removed for now, but your device list couldn't be saved ({why}), so it will be back when Zipp restarts."));
    }

    /// Takes a device off this person's list (not the file): its name, if it was on it.
    fn unlist(&self, id: DeviceId) -> Option<String> {
        self.inner.tickets.lock().unwrap().unspend(id);
        let name = {
            let mut t = self.inner.trust.lock().unwrap();
            let name = t.devices.iter().find(|d| d.id == id).map(|d| d.name.clone())?;
            t.remove(&id);
            name
        };
        self.inner.sink.event(Event::TrustChanged);
        self.inner.sink.event(Event::DevicesChanged);
        Some(name)
    }

    /// Writes a list in the background, as it is by then; `failed`, given why, is what
    /// [`Event::NotSaved`] says if it can't be.
    fn save_soon(&self, list: SavedList, failed: impl FnOnce(String) -> String + Send + 'static) {
        let inner = self.inner.clone();
        self.rt.spawn_blocking(move || {
            if let Err(why) = inner.persist(list) {
                inner.sink.event(Event::NotSaved(failed(why), Some(list)));
            }
        });
    }

    /// Writes those lists again in the background, after changes that couldn't be (another app
    /// had the file): `done` is told how each went, off the interface's thread.
    pub fn save_lists_soon(&self, lists: Vec<SavedList>, done: impl FnOnce(Vec<(SavedList, Result<(), String>)>) + Send + 'static) {
        let inner = self.inner.clone();
        self.rt.spawn_blocking(move || done(lists.into_iter().map(|l| (l, inner.persist(l))).collect()));
    }

    /// Tries again to save the list of this person's own devices, after a change that couldn't
    /// be (another app had the file).
    pub fn save_devices(&self) -> Result<(), String> {
        self.inner.persist(SavedList::Devices)
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        self.inner.history.lock().unwrap().entries.clone()
    }

    /// Takes one past transfer off the list (the first just like `entry`). An error means it's
    /// gone for now but the file kept it, so it would come back the next time Zipp starts.
    pub fn forget_history(&self, entry: &HistoryEntry) -> Result<(), String> {
        if !self.unrecord(entry) {
            return Ok(());
        }
        self.inner.persist(SavedList::History)
    }

    /// [`Self::forget_history`], for an interface that mustn't wait on the disk: done at once,
    /// and written in the background. If it can't be, [`Event::NotSaved`] says so.
    pub fn forget_history_soon(&self, entry: &HistoryEntry) {
        if self.unrecord(entry) {
            self.save_soon(SavedList::History, |why| format!("It's off the list for now, but History couldn't be saved ({why}), so it will be back when Zipp restarts."));
        }
    }

    /// Takes one past transfer off the list (not the file): whether it was on it.
    fn unrecord(&self, entry: &HistoryEntry) -> bool {
        {
            let mut h = self.inner.history.lock().unwrap();
            let Some(i) = h.entries.iter().position(|e| e == entry) else { return false };
            h.entries.remove(i);
        }
        self.inner.sink.event(Event::HistoryChanged);
        true
    }

    /// [`Self::clear_history`], for an interface that mustn't wait on the disk.
    pub fn clear_history_soon(&self) {
        self.inner.history.lock().unwrap().entries.clear();
        self.inner.sink.event(Event::HistoryChanged);
        self.save_soon(SavedList::History, |why| format!("History is cleared for now, but that couldn't be saved ({why}), so it will be back when Zipp restarts."));
    }

    /// Forgets every past transfer. An error means the list is empty for now but the file kept
    /// it, so it would come back the next time Zipp starts.
    pub fn clear_history(&self) -> Result<(), String> {
        self.inner.clear_history()
    }

    /// Writes History as it is now, after a change that couldn't be (another app had the file).
    pub fn save_history(&self) -> Result<(), String> {
        self.inner.persist(SavedList::History)
    }

    /// Stops everything: cancels transfers (telling the other devices), says goodbye on the
    /// network and ends the engine thread.
    pub fn shutdown(mut self) {
        self.stop_now();
    }

    fn stop_now(&mut self) {
        self.cancel_all();
        if let Some(d) = self.inner.discovery.lock().unwrap().take() {
            d.shutdown();
        }
        // Give cancelled transfers a moment to tell the other side.
        let t0 = Instant::now();
        while self.active_count() > 0 && t0.elapsed() < Duration::from_millis(500) {
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // Settings still being written are finished first.
        let writer = self.inner.settings_out.lock().unwrap().writer.take();
        if let Some(w) = writer {
            let _ = w.join();
        }
    }
}

/// Writes settings in the background: the newest waiting, until none are left.
fn write_settings_soon(inner: &Arc<Inner>, s: Settings, quiet: bool) {
    let mut out = inner.settings_out.lock().unwrap();
    // Quiet only if everything this write stands for is.
    out.quiet = quiet && (out.pending.is_none() || out.quiet);
    out.pending = Some(s);
    if out.writing {
        return;
    }
    out.writing = true;
    let me = inner.clone();
    match std::thread::Builder::new().name("zipp-settings".into()).spawn(move || write_settings(&me)) {
        Ok(w) => out.writer = Some(w),
        Err(_) => {
            // No thread to be had: written here instead.
            drop(out);
            write_settings(inner);
        }
    }
}

fn write_settings(inner: &Inner) {
    loop {
        let (s, quiet) = {
            let mut out = inner.settings_out.lock().unwrap();
            match out.pending.take() {
                Some(s) => (s, out.quiet),
                None => {
                    out.writing = false;
                    return;
                }
            }
        };
        if let Err(e) = store::save(&inner.data_dir.join("settings.json"), &s)
            && !quiet
        {
            inner.sink.event(Event::NotSaved(
                format!("Changed for now, but your settings couldn't be saved ({}), so it will go back when Zipp restarts.", crate::plain_error(&e)),
                None,
            ));
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.stop.is_some() {
            self.stop_now();
        }
    }
}

trait ShutdownOk {
    async fn shutdown_ok(&mut self) -> io::Result<()>;
}

impl<W: tokio::io::AsyncWrite + Unpin> ShutdownOk for W {
    async fn shutdown_ok(&mut self) -> io::Result<()> {
        tokio::io::AsyncWriteExt::shutdown(self).await
    }
}

impl Inner {
    fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    fn name(&self) -> String {
        self.settings.lock().unwrap().device_name.clone().unwrap_or_else(|| crate::proto::clean_device_name(&self.default_name))
    }

    fn download_dir(&self) -> PathBuf {
        self.settings.lock().unwrap().download_dir.clone().unwrap_or_else(|| self.default_download_dir.clone())
    }

    fn hello(&self) -> Hello {
        Hello { version: crate::PROTOCOL_VERSION, name: self.name(), kind: self.kind, port: self.port.load(Ordering::Relaxed) }
    }

    fn announce(&self) {
        let d = self.discovery.lock().unwrap();
        let Some(d) = d.as_ref() else { return };
        let s = self.settings.lock().unwrap().clone();
        if s.visible && s.receive_mode != ReceiveMode::Off {
            let _ = d.announce(&Announce { id: self.identity.id, name: self.name(), kind: self.kind, port: self.port.load(Ordering::Relaxed) });
        } else {
            d.withdraw();
        }
    }

    /// Takes a device as one of this person's own: from now on it sends without asking.
    fn make_mine(&self, peer: &Peer, addr: SocketAddr) {
        self.trust.lock().unwrap().upsert(TrustedDevice { id: peer.id, name: peer.name.clone(), kind: peer.kind, paired_at: store::now_secs(), last_addr: Some(addr) });
        // If it can't be saved it's still theirs until Zipp restarts; it will ask again after.
        let saved = self.persist_trust();
        self.sink.event(Event::TrustChanged);
        self.sink.event(Event::DevicesChanged);
        if let Err(e) = saved {
            self.sink.event(Event::NotSaved(
                format!("{} is one of your devices for now, but the list couldn't be saved ({}), so it will ask again after Zipp restarts.", peer.name, crate::plain_error(&e)),
                Some(SavedList::Devices),
            ));
        }
    }

    fn save_trust(&self) {
        let _ = self.persist_trust();
    }

    /// Writes the list of this person's own devices as it is now. Writes go one at a time, each
    /// with the list as it is when its turn comes, so the file always ends up with the latest
    /// whatever order they started in; and the list isn't held while the disk is slow, so
    /// nothing waits on it to read it.
    fn persist_trust(&self) -> std::io::Result<()> {
        let _turn = self.trust_write.lock().unwrap();
        let t = self.trust.lock().unwrap().clone();
        store::save(&self.data_dir.join("trusted.json"), &t)
    }

    /// The same for History. Clearing it or turning it off can't be undone by a write that
    /// started just before: the one after the change always comes last, with the change.
    fn persist_history(&self) -> Result<(), String> {
        let saved = {
            let _turn = self.history_write.lock().unwrap();
            let h = self.history.lock().unwrap().clone();
            self.write_history(&h)
        };
        // Kept now: a later failure is news again.
        if saved.is_ok() {
            self.history_unsaved.store(false, Ordering::Relaxed);
        }
        saved
    }

    /// Either list: see above.
    fn persist(&self, list: SavedList) -> Result<(), String> {
        match list {
            SavedList::Devices => self.persist_trust().map_err(|e| crate::plain_error(&e)),
            SavedList::History => self.persist_history(),
        }
    }

    /// Keeps (or puts back) an interrupted transfer for another attempt.
    fn keep_partial(&self, p: resume::Partial) {
        let gone = {
            let mut s = self.partials.lock().unwrap();
            let gone = s.put(p);
            let gone = self.let_go(&mut s, gone);
            let _ = store::save(&self.data_dir.join("partials.json"), &*s);
            gone
        };
        gone.iter().for_each(resume::discard);
    }

    /// Records let go (to make room, or out of date), with the list in hand. One of something
    /// being put in place stands in for a record of it arriving that couldn't be written: it
    /// goes only once it's on disk, with the receipts, that nothing from before now is on
    /// record, so asked about it this device can't tell, rather than saying it never came. If
    /// that can't be written it stays, over the limit. What's let go after all.
    fn let_go(&self, s: &mut resume::Store, gone: Vec<resume::Partial>) -> Vec<resume::Partial> {
        if !gone.iter().any(|p| p.placing) {
            return gone;
        }
        let kept = {
            let r = self.received.lock().unwrap();
            let forgot = cutoff_after(self.forgot.load(Ordering::Relaxed), store::now_secs());
            // A check waits for the list held here, so it hears this before it could miss the note.
            self.forgot.store(forgot, Ordering::Relaxed);
            let whole: Vec<&Receipt> = r.iter().filter(|x| x.done).collect();
            store::save(&self.data_dir.join("receipts.json"), &ReceiptsOut { forgot, receipts: whole }).is_ok()
        };
        if kept {
            return gone;
        }
        let (stay, go): (Vec<_>, Vec<_>) = gone.into_iter().partition(|p| p.placing);
        s.items.splice(0..0, stay);
        go
    }

    /// Notes how much of a running transfer is on disk, so a crash or a flat battery doesn't
    /// lose track of it.
    fn checkpoint_partial(&self, p: &resume::Partial, held: &[u64]) {
        let mut s = self.partials.lock().unwrap();
        if s.checkpoint(p, held, store::now_secs()) {
            let _ = store::save(&self.data_dir.join("partials.json"), &*s);
        }
    }

    /// A running transfer has all arrived and is being put in place: noted on disk first, so if
    /// this device stops before it's recorded as there, asking about it gets "can't tell", not
    /// "not here".
    /// Whether that's on disk: if not, nothing is put in place (what arrived is kept instead).
    fn placing_partial(&self, p: &resume::Partial) -> bool {
        let mut s = self.partials.lock().unwrap();
        s.placing(p);
        store::save(&self.data_dir.join("partials.json"), &*s).is_ok()
    }

    /// A transfer finished, or its data was deleted: nothing left to pick up.
    fn forget_partial(&self, p: &resume::Partial) {
        let mut s = self.partials.lock().unwrap();
        if s.remove(p) {
            let _ = store::save(&self.data_dir.join("partials.json"), &*s);
        }
    }

    /// Empties history, the file too (see [`Self::persist_history`]).
    fn clear_history(&self) -> Result<(), String> {
        self.history.lock().unwrap().entries.clear();
        self.sink.event(Event::HistoryChanged);
        self.persist_history()
    }

    /// History was turned off, and its list emptied then: the file is brought in line with the
    /// list as it is now. Anything in it was recorded since, with history turned back on, and
    /// stays; what was kept before goes.
    fn drop_old_history(&self) -> Result<(), String> {
        self.persist_history()
    }

    /// Writes history out: an empty one deletes the file.
    fn write_history(&self, h: &History) -> Result<(), String> {
        let path = self.data_dir.join("history.json");
        if !h.entries.is_empty() {
            return store::save(&path, h).map_err(|e| crate::plain_error(&e));
        }
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                // Can't delete it: empty it instead, so nothing comes back at the next start.
                store::save(&path, h).map_err(|_| crate::plain_error(&e))
            }
            _ => Ok(()),
        }
    }

    /// Adds what became of a transfer to History, in the place of `line` (see
    /// [`store::History::push`]). Its line's number, if History is kept.
    /// `asks`: only asked whether `line`'s send arrived, so if that line has gone (cleared,
    /// say), the answer doesn't put it back.
    fn record(&self, e: HistoryEntry, line: Option<u64>, asks: bool) -> Option<u64> {
        let id = {
            // Checked and added under the one lock, so nothing is added once history is off, or
            // once the line asked about has gone, however close the two come.
            let mut h = self.history.lock().unwrap();
            if !self.settings.lock().unwrap().keep_history {
                return None;
            }
            if asks && line.is_some_and(|l| !h.entries.iter().any(|e| e.id == l)) {
                return None;
            }
            h.push(e, line)
        };
        self.sink.event(Event::HistoryChanged);
        self.history_saved(self.persist_history());
        Some(id)
    }

    /// Remembers where one of our own devices was reached, so it can be found without discovery.
    fn note_address(&self, peer: &Peer, addr: SocketAddr) {
        let changed = {
            let mut t = self.trust.lock().unwrap();
            match t.get_mut(&peer.id) {
                Some(d) if d.last_addr != Some(addr) || d.name != peer.name => {
                    d.last_addr = Some(addr);
                    d.name = peer.name.clone();
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.save_trust();
        }
    }

    /// Takes those files, sent with that number, in hand for this attempt, in one step: `None`
    /// if it's this attempt's now, or what another has of it: there whole (`Some(true)`) or
    /// still being received (`Some(false)`). Ones there whole are kept an hour, the last 64 of
    /// them (a sender tries again within minutes); ones in hand until their attempt ends.
    fn claim_receipt(&self, from: DeviceId, number: [u8; 16], fingerprint: &str) -> Option<bool> {
        let mut r = self.received.lock().unwrap();
        let mut forgot = self.forgot.load(Ordering::Relaxed);
        let seen = claim_in(&mut r, &mut forgot, from, number, fingerprint, store::now_secs());
        self.forgot.store(forgot, Ordering::Relaxed);
        seen
    }

    /// The same, only looking: what's on record stays as it is.
    fn seen_receipt(&self, from: &DeviceId, number: &[u8; 16], fingerprint: &str) -> Option<bool> {
        seen_in(&self.received.lock().unwrap(), from, number, fingerprint, store::now_secs())
    }

    /// Whether a send made `age` seconds ago would be on record here, had it arrived whole: not
    /// if that's longer ago than what arrived is remembered, or than the newest let go to make
    /// room.
    fn on_record(&self, age: u64) -> bool {
        on_record_in(age, self.forgot.load(Ordering::Relaxed), store::now_secs())
    }

    /// The transfer in hand got there whole. Whether that's on disk too.
    fn receipt_done(&self, from: &DeviceId, number: &[u8; 16], fingerprint: &str) -> bool {
        let saved = {
            let mut r = self.received.lock().unwrap();
            done_in(&mut r, from, number, fingerprint, store::now_secs());
            let whole: Vec<&Receipt> = r.iter().filter(|x| x.done).collect();
            store::save(&self.data_dir.join("receipts.json"), &ReceiptsOut { forgot: self.forgot.load(Ordering::Relaxed), receipts: whole }).is_ok()
        };
        self.receipts.notify_waiters();
        saved
    }

    /// One in hand that didn't get there after all: let go, for a sender waiting to try again.
    fn drop_receipt(&self, from: &DeviceId, number: &[u8; 16], fingerprint: &str) {
        drop_in(&mut self.received.lock().unwrap(), from, number, fingerprint);
        self.receipts.notify_waiters();
    }

    /// Whether a send with this number is under way: asked about, or tried again.
    fn checking(&self, number: &[u8; 16]) -> bool {
        self.transfers.lock().unwrap().values().any(|c| !c.finished && matches!(&c.retry, Some(Retry::Files(_, _, _, n)) if n == number))
    }

    /// A send that may have arrived can't be asked about from History now (its files changed or
    /// went): its line says so, and stops offering to.
    fn cant_check(&self, line: Option<u64>, why: &str) {
        {
            let mut h = self.history.lock().unwrap();
            let Some(e) = h.entries.iter_mut().find(|e| e.unconfirmed && Some(e.id) == line) else { return };
            e.outcome = why.to_owned();
        }
        self.sink.event(Event::HistoryChanged);
        self.history_saved(self.persist_history());
    }

    /// History changed by itself (a transfer ended) and was written, or wasn't: listed, but not
    /// kept, is said once rather than at every transfer.
    fn history_saved(&self, saved: Result<(), String>) {
        if let Err(e) = saved
            && !self.history_unsaved.swap(true, Ordering::Relaxed)
        {
            self.sink.event(Event::NotSaved(format!("The latest in History couldn't be saved ({e}), so it will be gone when Zipp restarts."), Some(SavedList::History)));
        }
    }

    /// Over. One that can be sent again and didn't get there keeps what it was (the files it
    /// sent, or the link) until the interface lets it go; anything else is let go now.
    fn finish(&self, id: TransferId, ok: bool, unconfirmed: bool) {
        let mut transfers = self.transfers.lock().unwrap();
        let keep = !ok && transfers.get(&id).is_some_and(|c| c.retry.is_some());
        if !keep {
            transfers.remove(&id);
            return;
        }
        if let Some(c) = transfers.get_mut(&id) {
            // Marked finished by dropping the cancel receiver side: replacing the sender closes it.
            let (tx, _) = watch::channel(true);
            c.cancel = tx;
            c.decide = None;
            c.finished = true;
            c.unconfirmed = unconfirmed;
            if !unconfirmed {
                c.sent = None;
            }
        }
    }
}

type TlsStream<S> = tokio_rustls::TlsStream<S>;
type Writer = tokio::io::WriteHalf<TlsStream<TcpStream>>;

/// An authenticated connection after the Hello exchange.
struct Conn {
    peer: Peer,
    /// Its name just as it gave it: `peer` has it as shown before it's this person's own.
    name: String,
    addr: SocketAddr,
    check: CheckCode,
    /// Its socket, open for as long as `out` is.
    line: Line,
    out: Out<Writer>,
    incoming: mpsc::Receiver<io::Result<Frame>>,
}

/// How far the code people compare has got on a connection ([`pairing`]).
enum CheckCode {
    /// The other device's Zipp is too old to make one.
    None,
    /// Sending: known once the receiver reveals the number it sealed.
    Sealed { session: pairing::Session, nonce: pairing::Nonce, seal: [u8; 32] },
    /// Receiving: known, but the sender isn't told `nonce` until the request is on screen.
    Ready { code: String, nonce: pairing::Nonce },
}

async fn expect_hello(incoming: &mut mpsc::Receiver<io::Result<Frame>>) -> Result<Hello, String> {
    match timeout(HANDSHAKE, incoming.recv()).await {
        Ok(Some(Ok(Frame::Msg(Msg::Hello(h))))) if h.version == crate::PROTOCOL_VERSION => Ok(h),
        Ok(Some(Ok(Frame::Msg(Msg::Hello(h))))) => Err(format!("The other device uses a different version of Zipp (protocol {})", h.version)),
        Ok(Some(Err(e))) => Err(format!("The connection was lost: {}", crate::plain_error(&e))),
        Err(_) => Err("The other device didn't answer".into()),
        _ => Err("The other device sent something unexpected".into()),
    }
}

/// The next message, which must come soon and be the one `want` takes.
async fn next_of<T>(incoming: &mut mpsc::Receiver<io::Result<Frame>>, want: impl FnOnce(Msg) -> Option<T>) -> Result<T, String> {
    match timeout(HANDSHAKE, incoming.recv()).await {
        Ok(Some(Ok(Frame::Msg(m)))) => want(m).ok_or_else(|| "The other device sent something unexpected".into()),
        Ok(Some(Err(e))) => Err(format!("The connection was lost: {}", crate::plain_error(&e))),
        Err(_) => Err("The other device didn't answer".into()),
        _ => Err("The other device sent something unexpected".into()),
    }
}

fn split(inner: &Inner, tls: TlsStream<TcpStream>) -> (Out<Writer>, mpsc::Receiver<io::Result<Frame>>) {
    let (r, w) = tokio::io::split(tls);
    (Out::new(w), transfer::spawn_reader(r, inner.pool.clone()))
}

fn tune(tcp: &TcpStream) {
    let _ = tcp.set_nodelay(true);
    // A connection can die without a word (Wi-Fi drops, a laptop sleeps). A receiver waiting
    // for data never writes, so without keepalive it would wait forever, holding the
    // transfer's partial data so the sender's reconnect can't pick it up. With it, the
    // connection is found dead within about a minute.
    let ka = socket2::TcpKeepalive::new().with_time(Duration::from_secs(15)).with_interval(Duration::from_secs(5));
    #[cfg(any(windows, target_os = "linux", target_os = "macos", target_os = "android", target_os = "ios"))]
    let ka = ka.with_retries(6);
    let _ = socket2::SockRef::from(tcp).set_tcp_keepalive(&ka);
}

/// Resolves a target to addresses to try, and the ID we expect to find there.
async fn resolve(inner: &Inner, to: &Target) -> Result<(Vec<SocketAddr>, Option<DeviceId>), String> {
    match to {
        Target::Device(id) => {
            let mut addrs = Vec::new();
            if let Some(s) = inner.seen.lock().unwrap().get(id) {
                addrs.extend(s.addrs.iter().copied());
            }
            if let Some(s) = inner.manual.lock().unwrap().get(id) {
                addrs.extend(s.addrs.iter().copied());
            }
            if let Some(a) = inner.trust.lock().unwrap().get(id).and_then(|t| t.last_addr) {
                addrs.push(a);
            }
            addrs.dedup();
            if addrs.is_empty() {
                return Err("This device isn't on the network right now".into());
            }
            Ok((addrs, Some(*id)))
        }
        Target::Pinned { id, addrs: given } => {
            // Where the code said first, then wherever else it's been seen.
            let mut addrs = given.clone();
            if let Some(s) = inner.seen.lock().unwrap().get(id) {
                addrs.extend(s.addrs.iter().copied());
            }
            if let Some(a) = inner.trust.lock().unwrap().get(id).and_then(|t| t.last_addr) {
                addrs.push(a);
            }
            let mut unique = Vec::new();
            for a in addrs {
                if !unique.contains(&a) {
                    unique.push(a);
                }
            }
            if unique.is_empty() {
                return Err("This device isn't on the network right now".into());
            }
            Ok((unique, Some(*id)))
        }
        Target::Address(text) => {
            let text = text.trim();
            let with_port = if text.parse::<SocketAddr>().is_ok() {
                text.to_owned()
            } else if text.parse::<std::net::IpAddr>().is_ok() {
                if text.contains(':') { format!("[{text}]:{}", crate::DEFAULT_PORT) } else { format!("{text}:{}", crate::DEFAULT_PORT) }
            } else if text.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok()) {
                text.to_owned()
            } else {
                format!("{text}:{}", crate::DEFAULT_PORT)
            };
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host(with_port).await.map_err(|e| format!("Couldn't find {text}: {}", crate::plain_error(&e)))?.collect();
            if addrs.is_empty() {
                return Err(format!("Couldn't find {text}"));
            }
            Ok((addrs, None))
        }
    }
}

/// Connects, does the TLS handshake (pinning the expected ID) and exchanges Hellos. A device
/// reached by address is listed from then on.
async fn connect(inner: &Arc<Inner>, to: &Target) -> Result<Conn, String> {
    let c = connect_unlisted(inner, to).await?;
    reached(inner, &c.peer, c.addr);
    if matches!(to, Target::Address(_)) {
        list_manual(inner, &c.peer, c.name.clone(), c.addr);
    }
    Ok(c)
}

/// A device answered at `addr`: one of our own is remembered there, and one added by address
/// is back.
fn reached(inner: &Inner, peer: &Peer, addr: SocketAddr) {
    inner.note_address(peer, addr);
    if inner.manual_away.lock().unwrap().remove(&peer.id) {
        inner.sink.event(Event::DevicesChanged);
    }
}

/// Lists a device reached by its address, and starts checking it's still there. `name` is the one
/// it gave, as for a device that was discovered.
fn list_manual(inner: &Inner, peer: &Peer, name: String, reach: SocketAddr) {
    inner.manual.lock().unwrap().insert(peer.id, Seen { id: peer.id, name, kind: peer.kind, addrs: vec![reach] });
    inner.manual_check.notify_one();
    inner.sink.event(Event::DevicesChanged);
}

/// Tries a device's addresses in order, each getting a short head start on the next, so one that
/// goes nowhere (a VPN's or a virtual network's) doesn't hold up one that works. Who answers is
/// checked afterwards, the same way whichever address it was.
struct Dial {
    left: std::collections::VecDeque<SocketAddr>,
    connector: tokio_rustls::TlsConnector,
    tries: tokio::task::JoinSet<(SocketAddr, Result<tokio_rustls::client::TlsStream<TcpStream>, NoLine>)>,
}

/// Why an address gave no connection: it couldn't be reached, or the handshake failed. None is
/// for silence.
enum NoLine {
    Tcp(Option<io::Error>),
    Tls(Option<io::Error>),
}

impl Dial {
    fn new(addrs: Vec<SocketAddr>, connector: tokio_rustls::TlsConnector) -> Dial {
        let mut left = std::collections::VecDeque::with_capacity(addrs.len());
        for a in addrs {
            if !left.contains(&a) {
                left.push_back(a);
            }
        }
        Dial { left, connector, tries: tokio::task::JoinSet::new() }
    }

    /// The next address to be through its handshake, or to fail; None once all have.
    async fn next(&mut self) -> Option<(SocketAddr, Result<tokio_rustls::client::TlsStream<TcpStream>, NoLine>)> {
        loop {
            if self.tries.is_empty() && !self.try_another() {
                return None;
            }
            tokio::select! {
                biased;
                r = self.tries.join_next() => if let Some(Ok(r)) = r {
                    return Some(r);
                },
                _ = tokio::time::sleep(CONNECT_NEXT), if !self.left.is_empty() => {
                    self.try_another();
                }
            }
        }
    }

    fn try_another(&mut self) -> bool {
        let Some(addr) = self.left.pop_front() else { return false };
        let connector = self.connector.clone();
        self.tries.spawn(async move {
            let tcp = match timeout(CONNECT, TcpStream::connect(addr)).await {
                Ok(Ok(t)) => t,
                r => return (addr, Err(NoLine::Tcp(r.ok().and_then(Result::err)))),
            };
            tune(&tcp);
            // Here too, so something that takes the connection and then says nothing (a VPN, a
            // proxy) doesn't hold up the others.
            let r = timeout(HANDSHAKE, connector.connect(tls::server_name(), tcp)).await;
            (addr, r.map_err(|_| NoLine::Tls(None)).and_then(|r| r.map_err(|e| NoLine::Tls(Some(e)))))
        });
        true
    }
}

/// Resolves once a connection being sent on has died without a word: for half a minute the
/// system has had to repeat itself and heard nothing at all back. Linux itself goes on for a
/// quarter of an hour, and keepalive doesn't run while data waits to be confirmed. A receiver
/// that's only slow still answers, so it's never taken for gone. Elsewhere the system gives up
/// soon enough by itself.
///
/// The socket is shut by then: what's still queued on it can't be written, and closing it nicely
/// would otherwise wait for that.
async fn line_dead(tcp: Line) {
    #[cfg(target_os = "linux")]
    {
        let every = Duration::from_secs(5);
        let mut silent = 0;
        while silent < 6 {
            tokio::time::sleep(every).await;
            let mut t: libc::tcp_info = unsafe { std::mem::zeroed() };
            let mut len = size_of::<libc::tcp_info>() as libc::socklen_t;
            let r = unsafe { libc::getsockopt(tcp, libc::IPPROTO_TCP, libc::TCP_INFO, (&raw mut t).cast(), &mut len) };
            let repeating = t.tcpi_retransmits > 0 || t.tcpi_probes > 0;
            silent = if r == 0 && repeating && u128::from(t.tcpi_last_ack_recv) >= every.as_millis() { silent + 1 } else { 0 };
        }
        hang_up(tcp);
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tcp;
        std::future::pending::<()>().await;
    }
}

/// A connection's socket, for [`line_dead`]: only good while the connection it came from is.
#[cfg(target_os = "linux")]
type Line = std::os::fd::RawFd;
#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy)]
struct Line;

/// Shuts a connection both ways at once: whatever waits to read or write on it fails.
#[cfg(target_os = "linux")]
fn hang_up(tcp: Line) {
    unsafe { libc::shutdown(tcp, libc::SHUT_RDWR) };
}

fn line(tcp: &TcpStream) -> Line {
    #[cfg(target_os = "linux")]
    return std::os::fd::AsRawFd::as_raw_fd(tcp);
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tcp;
        Line
    }
}

/// [`connect`], changing nothing about the device it reaches: adding one by address does that only
/// if the attempt is still the current one when it's through.
async fn connect_unlisted(inner: &Arc<Inner>, to: &Target) -> Result<Conn, String> {
    let (addrs, expect) = resolve(inner, to).await?;
    let cfg = tls::client_config(&inner.identity, expect).map_err(|e| e.to_string())?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let mut last = String::from("Couldn't connect");
    // Silence says the least, so it never takes the place of a real answer from another address.
    let mut answered = false;
    let mut unreachable = false;
    let mut dial = Dial::new(addrs, connector);
    while let Some((addr, tls)) = dial.next().await {
        let tls = match tls {
            Ok(t) => t,
            // The device is there but nothing listens: Zipp isn't running on it, or (on a phone)
            // isn't on screen.
            Err(NoLine::Tcp(Some(e))) if e.kind() == io::ErrorKind::ConnectionRefused => {
                last = format!("Zipp isn't open on the other device ({addr}). A phone receives only while Zipp is on screen.");
                answered = true;
                continue;
            }
            Err(NoLine::Tcp(_) | NoLine::Tls(None)) if answered => continue,
            Err(NoLine::Tcp(Some(e))) => {
                // Known at once, such as this device having no way there, it says more than silence.
                let silent = e.kind() == io::ErrorKind::TimedOut;
                if !(silent && unreachable) {
                    last = format!("Couldn't reach {}: {}", addr.ip(), crate::plain_error(&e));
                }
                unreachable |= !silent;
                continue;
            }
            Err(NoLine::Tcp(None) | NoLine::Tls(None)) if unreachable => continue,
            Err(NoLine::Tcp(None)) => {
                last = format!("{addr} didn't answer");
                continue;
            }
            Err(NoLine::Tls(Some(e))) => {
                answered = true;
                last = if e.to_string().contains("ApplicationVerificationFailure") {
                    format!("The device at {addr} isn't the one expected. It may be a different device using the same address.")
                } else {
                    format!("Secure connection to {addr} failed: {e}")
                };
                continue;
            }
            Err(NoLine::Tls(None)) => {
                last = format!("{addr} didn't complete the secure handshake");
                continue;
            }
        };
        answered = true;
        let (tcp, conn) = tls.get_ref();
        let line = line(tcp);
        let Some(peer_id) = tls::peer_id(conn) else { continue };
        if peer_id == inner.identity.id {
            last = "That address is this device".into();
            continue;
        }
        let session = match tls::makes_codes(conn) {
            true => Some(pairing::Session { channel: tls::channel(&**conn).ok_or(NO_CHANNEL)?, sender: inner.identity.id, receiver: peer_id }),
            false => None,
        };
        let (mut out, mut incoming) = split(inner, TlsStream::Client(tls));
        out.send(&Msg::Hello(inner.hello())).await.map_err(|e| e.to_string())?;
        let hello = expect_hello(&mut incoming).await?;
        let check = match session {
            None => CheckCode::None,
            Some(session) => {
                let nonce = pairing::nonce().ok_or(NO_CHANNEL)?;
                // Its number is sealed before it's told this one: never the other way round.
                let seal = next_of(&mut incoming, |m| if let Msg::Seal(s) = m { Some(s) } else { None }).await?;
                out.send(&Msg::Nonce(nonce)).await.map_err(|e| e.to_string())?;
                CheckCode::Sealed { session, nonce, seal }
            }
        };
        let peer = inner.shown(peer_id, &hello);
        let reach = SocketAddr::new(addr.ip(), addr.port());
        return Ok(Conn { peer, name: hello.name, addr: reach, check, line, out, incoming });
    }
    // One added by address that can't be reached now: see whether it's still there at all.
    if let Some(id) = expect
        && inner.manual.lock().unwrap().contains_key(&id)
    {
        inner.manual_check.notify_one();
    }
    Err(last)
}

/// Devices added by address don't announce themselves, so every so often (and when the network
/// changes) each is checked with a bare connection to its port: one that doesn't answer is shown
/// as not on the network, at the address it was last seen at. Sleeps while there are none.
async fn watch_manual(inner: Arc<Inner>) {
    loop {
        let check: Vec<(DeviceId, Vec<SocketAddr>)> = {
            let seen = inner.seen.lock().unwrap();
            inner.manual.lock().unwrap().values().filter(|s| !seen.contains_key(&s.id)).map(|s| (s.id, s.addrs.clone())).collect()
        };
        if check.is_empty() {
            inner.manual_check.notified().await;
            continue;
        }
        let mut changed = false;
        for (id, addrs) in check {
            let mut there = false;
            for a in addrs.iter().take(3) {
                if matches!(timeout(CONNECT, TcpStream::connect(a)).await, Ok(Ok(_))) {
                    there = true;
                    break;
                }
            }
            let mut away = inner.manual_away.lock().unwrap();
            changed |= if there { away.remove(&id) } else { away.insert(id) };
        }
        if changed {
            inner.sink.event(Event::DevicesChanged);
        }
        tokio::select! {
            _ = tokio::time::sleep(MANUAL_CHECK) => {}
            _ = inner.manual_check.notified() => {}
        }
    }
}

async fn accept_loop(inner: Arc<Inner>, listener: TcpListener) {
    loop {
        let (tcp, addr) = match listener.accept().await {
            Ok(x) => x,
            Err(_) => {
                // Out of sockets or similar: back off instead of spinning.
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        let Ok(permit) = inner.handshakes.clone().try_acquire_owned() else {
            continue; // too many at once: drop it
        };
        let inner = inner.clone();
        tokio::spawn(async move {
            tune(&tcp);
            // A browser opening a shared link: anything but a TLS handshake (whose first byte is
            // 0x16) is taken as HTTP.
            let mut first = [0u8; 1];
            match timeout(HANDSHAKE, tcp.peek(&mut first)).await {
                Ok(Ok(1)) if first[0] != 0x16 => {
                    drop(permit);
                    let Ok(_slot) = inner.downloads.clone().try_acquire_owned() else { return };
                    let share = inner.share.lock().unwrap().clone();
                    let token = share.as_ref().map(|s| s.token.clone()).unwrap_or_default();
                    let sink = inner.clone();
                    crate::share::serve(tcp, share, move |count| sink.sink.event(Event::Downloaded { token: token.clone(), count })).await;
                    return;
                }
                Ok(Ok(1)) => {}
                _ => return,
            }
            let conn = async {
                let acceptor = tokio_rustls::TlsAcceptor::from(inner.server_cfg.clone());
                let tls = timeout(HANDSHAKE, acceptor.accept(tcp)).await.ok()?.ok()?;
                let (tcp, c) = tls.get_ref();
                let line = line(tcp);
                let peer_id = tls::peer_id(c)?;
                let session = match tls::makes_codes(c) {
                    true => Some(pairing::Session { channel: tls::channel(&**c)?, sender: peer_id, receiver: inner.identity.id }),
                    false => None,
                };
                let (mut out, mut incoming) = split(&inner, TlsStream::Server(tls));
                let hello = expect_hello(&mut incoming).await.ok()?;
                out.send(&Msg::Hello(inner.hello())).await.ok()?;
                let check = match session {
                    None => CheckCode::None,
                    Some(session) => {
                        let nonce = pairing::nonce()?;
                        out.send(&Msg::Seal(session.seal(&nonce))).await.ok()?;
                        let theirs = next_of(&mut incoming, |m| if let Msg::Nonce(n) = m { Some(n) } else { None }).await.ok()?;
                        CheckCode::Ready { code: session.code(&theirs, &nonce), nonce }
                    }
                };
                let peer = inner.shown(peer_id, &hello);
                Some(Conn { peer, name: hello.name, addr: SocketAddr::new(addr.ip(), hello.port), check, line, out, incoming })
            }
            .await;
            if let Some(c) = conn {
                serve(inner, c, permit).await;
            }
        });
    }
}

/// `permit` is the connection's place among those mid-handshake, held until it says what it
/// wants: a connection that never does can't pile up with others like it.
async fn serve(inner: Arc<Inner>, mut c: Conn, permit: tokio::sync::OwnedSemaphorePermit) {
    if inner.trust.lock().unwrap().get(&c.peer.id).is_some() {
        inner.note_address(&c.peer, c.addr);
    }
    // Senders say what they want as soon as they've said hello.
    let first = match timeout(HANDSHAKE, c.incoming.recv()).await {
        Ok(Some(Ok(Frame::Msg(m)))) => m,
        _ => return, // a probe, or nothing useful
    };
    // A "receive once" code comes straight before what's sent with it: the place is held until
    // that's here too.
    let once = matches!(&first, Msg::Claim { purpose, .. } if Purpose::from_code(*purpose) == Some(Purpose::Once));
    let mut permit = Some(permit);
    if !once {
        permit.take();
    }
    match first {
        Msg::Offer(o) => receive(inner, c, o, None, None).await,
        Msg::Check { offer, rest, age } => receive(inner, c, offer, None, Some((rest, age))).await,
        Msg::Link { url } => receive_link(inner, c, url).await,
        Msg::Claim { purpose, secret } => {
            let purpose = Purpose::from_code(purpose);
            let claimed = match purpose {
                Some(Purpose::Pair) => inner.tickets.lock().unwrap().claim(Purpose::Pair, &secret, c.peer.id, [0; 16]),
                // Looked at with what's sent with it, below.
                _ => Claimed::No,
            };
            match purpose {
                // Asked again by the same device (its yes was lost on the way): the same yes.
                Some(Purpose::Pair) if claimed != Claimed::No => {
                    c.peer.name = c.name.clone();
                    inner.make_mine(&c.peer, c.addr);
                    if claimed == Claimed::Fresh
                        && let Ok(code) = Secret::try_from(secret.as_slice())
                    {
                        inner.sink.event(Event::CodeUsed { purpose: Purpose::Pair, peer: c.peer.clone(), code });
                    }
                    let _ = c.out.send(&Msg::PairAccept).await;
                    let _ = c.out.w.shutdown_ok().await;
                }
                Some(Purpose::Once) => {
                    let (offer, check) = match timeout(HANDSHAKE, c.incoming.recv()).await {
                        Ok(Some(Ok(Frame::Msg(Msg::Offer(o))))) => (o, None),
                        Ok(Some(Ok(Frame::Msg(Msg::Check { offer, rest, age })))) => (offer, Some((rest, age))),
                        _ => return,
                    };
                    drop(permit);
                    // Good for the one send it came with: the same send reconnecting carries
                    // on, another one from the same device is asked about.
                    let claimed = inner.tickets.lock().unwrap().claim(Purpose::Once, &secret, c.peer.id, offer.transfer);
                    if claimed == Claimed::Fresh
                        && let Ok(code) = Secret::try_from(secret.as_slice())
                    {
                        inner.sink.event(Event::CodeUsed { purpose: Purpose::Once, peer: c.peer.clone(), code });
                    }
                    // A code that's expired or used only loses its pass: the offer is asked about
                    // like any other.
                    let pass = (claimed != Claimed::No).then(|| Secret::try_from(secret.as_slice()).ok()).flatten();
                    receive(inner, c, offer, pass, check).await;
                }
                _ => {
                    let _ = c.out.send(&Msg::PairDecline).await;
                }
            }
        }
        // Older versions paired separately; now a device becomes one of your own when it sends.
        Msg::PairRequest => {
            let _ = c.out.send(&Msg::PairDecline).await;
        }
        _ => {}
    }
}

/// Reads another device's pairing code: connects to exactly that device, shows it the code's
/// secret, and on its yes takes it as one of this person's own.
async fn pair_with(inner: &Arc<Inner>, link: &Link, turn: u64) -> Result<Peer, String> {
    if link.id == inner.identity.id {
        return Err("That's this device's own code".into());
    }
    let mut c = connect(inner, &Target::Pinned { id: link.id, addrs: link.addrs.clone() }).await?;
    // Cancelled while connecting: the code isn't used, so neither device becomes the other's.
    if inner.pair_turn.load(Ordering::Relaxed) != turn {
        let _ = c.out.w.shutdown_ok().await;
        return Err("Cancelled".into());
    }
    // The code has gone: from here on the other device may already have taken this one as its
    // own. If its yes doesn't arrive, ask once more with the same code, which still answers this
    // device for a minute, so both end up agreeing.
    let target = Target::Pinned { id: link.id, addrs: vec![c.addr] };
    for attempt in 0..2 {
        if attempt > 0 {
            match connect(inner, &target).await {
                Ok(again) => c = again,
                Err(_) => break,
            }
        }
        if c.out.send(&Msg::Claim { purpose: Purpose::Pair.code(), secret: link.secret.to_vec() }).await.is_err() {
            continue;
        }
        let answer = timeout(HANDSHAKE, c.incoming.recv()).await;
        let _ = c.out.w.shutdown_ok().await;
        match answer {
            Ok(Some(Ok(Frame::Msg(Msg::PairAccept)))) => {
                c.peer.name = c.name.clone();
                inner.make_mine(&c.peer, c.addr);
                return Ok(c.peer);
            }
            Ok(Some(Ok(Frame::Msg(Msg::PairDecline)))) => return Err("That code has expired or was already used. Show a new one and scan it again".into()),
            _ => {}
        }
    }
    Err(format!("{} didn't answer. It may have added this device anyway: check its list, and if this one isn't there, show a new code and scan it again", c.peer.name))
}

fn info(id: TransferId, direction: Direction, peer: Option<Peer>, title: String, files: u64, total: u64, state: TransferState) -> TransferInfo {
    TransferInfo {
        id,
        direction,
        peer,
        title,
        files,
        total,
        done: 0,
        files_done: 0,
        photos: 0,
        videos: 0,
        rate: 0.0,
        eta_secs: None,
        state,
        saved_to: Vec::new(),
        sent_from: Vec::new(),
        skipped: 0,
        finishing: false,
        stalled: false,
        unconfirmed: false,
        code: None,
        no_code: false,
        link: None,
        fingerprint: String::new(),
        number: [0; 16],
        addr: None,
        line: None,
    }
}

/// A transfer being received, in hand for one attempt: let go when the attempt ends, however it
/// ends (one there whole stays, marked so).
struct InHand {
    inner: Arc<Inner>,
    from: DeviceId,
    number: [u8; 16],
    fingerprint: String,
}

impl Drop for InHand {
    fn drop(&mut self) {
        self.inner.drop_receipt(&self.from, &self.number, &self.fingerprint);
    }
}

/// A new transfer's number, which every attempt at it carries.
fn new_number() -> [u8; 16] {
    let mut number = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut number);
    number
}

/// Reports progress four times a second while a transfer runs.
fn spawn_ticker(inner: Arc<Inner>, base: TransferInfo, stats: Arc<Stats>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = (Instant::now(), stats.bytes.load(Ordering::Relaxed));
        let mut rate = 0.0f64;
        let mut iv = tokio::time::interval(TICK);
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        iv.tick().await;
        loop {
            iv.tick().await;
            let now = Instant::now();
            let bytes = stats.bytes.load(Ordering::Relaxed);
            let dt = now.duration_since(last.0).as_secs_f64().max(1e-3);
            let inst = bytes.saturating_sub(last.1) as f64 / dt;
            // Smoothed over about two seconds; the first reading is taken as is.
            rate = if rate == 0.0 { inst } else { rate * 0.85 + inst * 0.15 };
            last = (now, bytes);
            let mut i = base.clone();
            i.done = bytes.min(i.total);
            i.files_done = stats.files.load(Ordering::Relaxed);
            i.finishing = stats.finishing.load(Ordering::Relaxed);
            i.stalled = stats.stalled.load(Ordering::Relaxed);
            i.rate = if i.finishing { 0.0 } else { rate };
            i.eta_secs = (i.rate > 1.0).then(|| (i.total.saturating_sub(i.done) as f64 / rate).ceil() as u64);
            inner.sink.event(Event::Transfer(i));
        }
    })
}

fn outcome_text(state: &TransferState) -> (String, bool) {
    match state {
        TransferState::Done => ("Done".into(), true),
        TransferState::Failed(why) => (why.clone(), false),
        TransferState::Cancelled { by_peer: true } => ("Cancelled by the other device".into(), false),
        TransferState::Cancelled { by_peer: false } => ("Cancelled".into(), false),
        TransferState::Declined(r) => (decline_text(*r).into(), false),
        _ => (String::new(), false),
    }
}

pub fn decline_text(r: DeclineReason) -> &'static str {
    match r {
        DeclineReason::Declined => "Declined",
        DeclineReason::NotPaired => "The other device only accepts files from its owner's devices. To add this one, set it to receive from everyone, then send again",
        DeclineReason::Busy => "The other device is busy with other requests",
        DeclineReason::NoSpace => "Not enough free space on the other device",
        DeclineReason::Timeout => "Nobody answered in time",
        DeclineReason::Invalid => "The other device couldn't read the request",
        DeclineReason::Closing => "Zipp was closed on the other device",
        DeclineReason::CantSave => "The other device can't save files right now: its download folder isn't available",
        DeclineReason::NotHere => NOT_THERE,
        DeclineReason::Partly => CHANGED_SINCE,
        DeclineReason::Forgotten => FORGOTTEN,
    }
}

fn state_of(f: Failure) -> TransferState {
    match f {
        Failure::Cancelled { by_peer } => TransferState::Cancelled { by_peer },
        other => TransferState::Failed(other.to_string()),
    }
}

/// Final event plus history.
fn conclude(inner: &Inner, mut i: TransferInfo, state: TransferState, stats: Option<&Stats>) {
    if let Some(s) = stats {
        i.done = s.bytes.load(Ordering::Relaxed).min(i.total);
        i.files_done = s.files.load(Ordering::Relaxed);
    }
    if state == TransferState::Done {
        i.done = i.total;
        i.files_done = i.files;
    }
    i.state = state;
    i.rate = 0.0;
    i.eta_secs = None;
    i.finishing = false;
    i.stalled = false;
    let (outcome, ok) = outcome_text(&i.state);
    // Asked from History about files that have changed or gone since: nothing happened to
    // record (its line says so: see `Inner::cant_check`).
    let sent_nothing = matches!(&i.state, TransferState::Failed(why) if why == CANT_CHECK || why == MOVED_SINCE);
    // Where it was saved (received), or what it sent (sent): History can show either in its folder.
    let place = if i.direction == Direction::Sent { &i.sent_from } else { &i.saved_to };
    // The line in History of the send this carries on (Try again, or from History): this takes
    // its place. Stopped before anything went, that line stays as it was.
    let (line, asks) = inner.transfers.lock().unwrap().get(&i.id).map(|c| (c.from.line, c.from.asks)).unwrap_or_default();
    // Only asked about, from a line taken off History since (cleared, say), the answer doesn't
    // put it back: see `Inner::record`.
    let untouched = line.is_some() && i.state == (TransferState::Cancelled { by_peer: false }) && i.done == 0;
    let recorded = match i.peer.as_ref().filter(|_| !sent_nothing && !untouched) {
        Some(p) => inner.record(HistoryEntry {
            id: 0,
            when: store::now_secs(),
            direction: i.direction,
            peer_name: p.name.clone(),
            peer: p.id,
            title: i.title.clone(),
            files: i.files,
            bytes: if ok { i.total } else { i.done },
            offered: (!ok).then_some(i.total),
            outcome,
            ok,
            saved_to: place.first().and_then(|p| p.parent().map(|d| d.to_path_buf())),
            // By name in that folder; any from another folder (sent together from a search, say)
            // by its whole path, which a join with the folder leaves as it is.
            items: place
                .iter()
                .filter_map(|p| if p.parent() == place.first().and_then(|f| f.parent()) { p.file_name().map(|n| n.to_string_lossy().into_owned()) } else { Some(p.to_string_lossy().into_owned()) })
                .collect(),
            link: i.link.clone(),
            skipped: i.skipped as u64,
            unconfirmed: i.unconfirmed,
            addr: i.addr.filter(|_| i.direction == Direction::Sent),
            sent_as: (i.direction == Direction::Sent && !i.fingerprint.is_empty()).then(|| store::SentAs { number: hex16(&i.number), fingerprint: i.fingerprint.clone() }),
        }, line, asks),
        None => None,
    };
    // Its own line now, for its Try again to take the place of.
    if let Some(n) = recorded {
        if let Some(c) = inner.transfers.lock().unwrap().get_mut(&i.id) {
            c.from.line = Some(n);
        }
        i.line = Some(n);
    }
    inner.finish(i.id, ok, i.unconfirmed);
    inner.sink.event(Event::Transfer(i));
}

#[allow(clippy::too_many_arguments)]
async fn send_task(inner: Arc<Inner>, id: TransferId, mut to: Target, paths: Vec<PathBuf>, claim: Option<Secret>, number: [u8; 16], check: Option<Check>, from: Origin, mut cancel: watch::Receiver<bool>) {
    // Known from History if not from the network, so even one that can't be reached has a
    // line in History.
    let known_peer = match &to {
        Target::Device(d) | Target::Pinned { id: d, .. } => inner.devices_peer(d),
        Target::Address(_) => None,
    }
    .or(from.peer);
    let title0 = paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut i = info(id, Direction::Sent, known_peer, title0, 0, 0, TransferState::Preparing);
    i.sent_from = paths.clone();
    i.line = from.line;
    // Which send it is, from the start: a line in History can tell a check from a new send.
    i.number = number;
    let since = from.since.unwrap_or_else(store::now_secs);
    // Asking whether it got there, from the start: stopping it is Stop waiting.
    i.stalled = check.is_some();
    inner.sink.event(Event::Transfer(i.clone()));

    let fp = |e: &[Entry]| resume::fingerprint(&inner.identity.id, e);
    // What a check asks about, as History knows it: one stopped before it has asked leaves
    // History's line just as it was.
    let asked = match &check {
        Some(Check::Sent(c)) => Some(fp(c)),
        Some(Check::Recorded(f)) => Some(f.clone()),
        None => None,
    };
    let stopped = |mut i: TransferInfo| match &asked {
        Some(f) => {
            i.number = number;
            i.fingerprint = f.clone();
            stopped_asking(&inner, i)
        }
        None => conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None),
    };

    // Walk folders off the async thread, without waiting for it if stopped meanwhile. Whether
    // what was picked is gone (rather than out of reach for now: a drive away, no permission).
    let walk = tokio::task::spawn_blocking(move || Outgoing::build(&paths));
    let built = tokio::select! {
        r = walk => match r {
            Ok(Ok(o)) => Ok(o),
            Ok(Err(e)) => Err((format!("Couldn't read what you picked: {}", crate::plain_error(&e)), matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput))),
            Err(e) => Err((e.to_string(), false)),
        },
        _ = cancel.changed() => return stopped(i),
    };
    if *cancel.borrow() {
        return stopped(i);
    }
    // Tried again to find out whether it got there: it asks about what was sent then, whatever
    // the files are now (moved, changed or gone).
    let as_sent = |c: &Arc<Vec<Entry>>| Outgoing { entries: c.to_vec(), sources: vec![None; c.len()], skipped: Vec::new(), unreadable: false };
    let (outgoing, stale) = match (built, &check) {
        (Ok(o), Some(Check::Sent(c))) if fp(&o.entries) != fp(c) => (as_sent(c), true),
        (Err(_), Some(Check::Sent(c))) => (as_sent(c), true),
        // Some of it couldn't be read just now: it may be the same as ever. Still not known, and
        // still to be asked about.
        (Ok(o), Some(Check::Recorded(f))) if fp(&o.entries) != *f && o.unreadable => {
            i.number = number;
            i.fingerprint = f.clone();
            i.unconfirmed = true;
            return conclude(&inner, i, TransferState::Failed(not_checked("Some of it can't be read right now")), None);
        }
        // From History, which keeps only which files they were: they can't be asked about.
        (Ok(o), Some(Check::Recorded(f))) if fp(&o.entries) != *f => {
            fresh_number(&inner, id);
            inner.cant_check(from.line, CANT_CHECK);
            return conclude(&inner, i, TransferState::Failed(CANT_CHECK.to_owned()), None);
        }
        // Gone: nothing to send again either.
        (Err((_, true)), Some(Check::Recorded(_))) => {
            if let Some(c) = inner.transfers.lock().unwrap().get_mut(&id) {
                c.retry = None;
            }
            inner.cant_check(from.line, MOVED_SINCE);
            return conclude(&inner, i, TransferState::Failed(MOVED_SINCE.to_owned()), None);
        }
        // Out of reach for now: still not known, and still to be asked about once they're back.
        (Err((why, false)), Some(Check::Recorded(f))) => {
            i.number = number;
            i.fingerprint = f.clone();
            i.unconfirmed = true;
            return conclude(&inner, i, TransferState::Failed(not_checked(&why)), None);
        }
        (Ok(o), _) => (o, false),
        (Err((why, _)), None) => return conclude(&inner, i, TransferState::Failed(why), None),
    };
    i.title = manifest::title(&outgoing.entries);
    (i.photos, i.videos) = media_counts(&outgoing.entries);
    i.files = outgoing.entries.iter().filter(|e| e.kind == crate::proto::EntryKind::File).count() as u64;
    i.total = outgoing.total_bytes();
    i.skipped = outgoing.skipped.len();
    // Which send this is, for History; and what a Try again would ask about, should this end
    // not knowing.
    i.number = number;
    i.fingerprint = fp(&outgoing.entries);
    if let Some(c) = inner.transfers.lock().unwrap().get_mut(&id) {
        c.sent = Some(match &check {
            Some(Check::Sent(c)) => c.clone(),
            _ => Arc::new(outgoing.entries.clone()),
        });
    }
    // Stopped before it asked: no more known than before.
    if *cancel.borrow() {
        return stopped(i);
    }

    // One number for every attempt, automatic or Try again, so a receiver that already has it
    // all can say so. Sending again (Send again, or sending what's staged afresh) is a new one.
    let mut retries = 0;
    // The last attempt that got going had sent everything: it may well be there. So had the send
    // this one tries again to check on: not reaching the other device doesn't change that.
    let mut all_sent = check.is_some();
    i.stalled = all_sent;
    loop {
        // Once it has all gone across, reaching it again only asks whether it's there: what
        // arrived and was put in place, but went unrecorded over there (it restarted, say),
        // mustn't be taken as nothing and saved twice.
        let ask = all_sent;
        // Asked by hand (Check, or Try again on one that may have arrived), it only asks: any
        // rest follows with Send again. Reaching it again by itself mid-send, what's left follows.
        let rest = !stale && check.is_none();
        let (why, stats) = match send_attempt(&inner, &mut i, &to, &outgoing, number, claim, (ask, rest, since), stale, &mut cancel).await {
            // Stopped while reaching it again, after it had all gone across: it may be there.
            // Stopped while asking by hand: History's line stays as it was, reason and all.
            Attempt::Over(TransferState::Cancelled { by_peer: false }, None) if all_sent && check.is_some() => return stopped_asking(&inner, i),
            Attempt::Over(TransferState::Cancelled { by_peer: false }, None) if all_sent => return unconfirmed(&inner, i),
            // Asked, and nothing more was sent: this one's own Try again sends them as they are
            // now, as a new send; or, only part of it there, the rest of this one.
            Attempt::Over(TransferState::Failed(why), None) if why == NOT_THERE || why == CHANGED_SINCE || why == PART_THERE || why == FORGOTTEN => {
                if why != PART_THERE {
                    fresh_number(&inner, id);
                }
                return conclude(&inner, i, TransferState::Failed(why), None);
            }
            // Asked, and turned away for another reason (receiving off over there, say): still
            // not known, and still to be asked about.
            Attempt::Over(TransferState::Declined(r), None) if ask => {
                i.unconfirmed = true;
                return conclude(&inner, i, TransferState::Failed(not_checked(decline_text(r))), None);
            }
            Attempt::Over(state, stats) => return conclude(&inner, i, state, stats.as_deref()),
            Attempt::Lost { why, stats } => (why, stats),
        };
        if let Some(s) = &stats {
            all_sent = s.finishing.load(Ordering::Relaxed) || s.stalled.load(Ordering::Relaxed);
        }
        // A first attempt that never got going is just a failure (a wrong address, a device
        // that's off). Once the other side has accepted and data is flowing (`stats` exists
        // from then on), a dead line is worth riding out: Wi-Fi roaming, a router restarting,
        // the other laptop waking up.
        let started = retries > 0 || stats.is_some();
        // Whoever accepted at a typed address is who the rest goes to, not whoever has that address
        // next: the person checked who it was once.
        if stats.is_some()
            && matches!(to, Target::Address(_))
            && let Some(p) = &i.peer
        {
            to = Target::Device(p.id);
        }
        if !started || retries >= RECONNECT_DELAYS.len() || inner.closing.load(Ordering::Relaxed) {
            if all_sent {
                // Asked by hand, and the other device never reached to ask: why is said, so the
                // line doesn't just go back to how it was.
                if !started {
                    i.unconfirmed = true;
                    return conclude(&inner, i, TransferState::Failed(not_checked(&why)), None);
                }
                return unconfirmed(&inner, i);
            }
            let state = TransferState::Failed(if started { format!("{why}. Retrying picks up where it stopped") } else { why });
            return conclude(&inner, i, state, stats.as_deref());
        }
        if let Some(s) = &stats {
            i.done = s.bytes.load(Ordering::Relaxed).min(i.total);
            i.files_done = s.files.load(Ordering::Relaxed);
        }
        i.state = TransferState::Reconnecting;
        i.rate = 0.0;
        i.eta_secs = None;
        // All of it went across: still only waiting to hear, so stopping is "Stop waiting".
        i.finishing = false;
        i.stalled = all_sent;
        inner.sink.event(Event::Transfer(i.clone()));
        tokio::select! {
            _ = tokio::time::sleep(RECONNECT_DELAYS[retries]) => {}
            _ = cancel.changed() => return if all_sent && check.is_some() { stopped_asking(&inner, i) } else if all_sent { unconfirmed(&inner, i) } else { conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None) },
        }
        retries += 1;
    }
}

/// Asked whether it got there and found out, with nothing more sent: this one's own Try again is
/// Send again, the files as they are now, as a new send (with nothing to ask about).
fn fresh_number(inner: &Inner, id: TransferId) {
    if let Some(c) = inner.transfers.lock().unwrap().get_mut(&id)
        && let Some(Retry::Files(_, _, _, n)) = &mut c.retry
    {
        *n = new_number();
        (c.sent, c.recorded, c.from.since) = (None, None, None);
    }
}

/// Asking whether a send got there, stopped by hand: still not known, and its line in History
/// stays as it was (see `conclude`).
fn stopped_asking(inner: &Inner, mut i: TransferInfo) {
    i.unconfirmed = true;
    conclude(inner, i, TransferState::Cancelled { by_peer: false }, None);
}

/// A send that went across whole, never confirmed: see [`TransferInfo::unconfirmed`].
fn unconfirmed(inner: &Inner, mut i: TransferInfo) {
    i.unconfirmed = true;
    conclude(inner, i, TransferState::Failed(transfer::UNCONFIRMED.to_owned()), None);
}

/// How one attempt at a send ended.
enum Attempt {
    /// For good, one way or another.
    Over(TransferState, Option<Arc<Stats>>),
    /// The network let it down; another attempt may get through.
    Lost { why: String, stats: Option<Arc<Stats>> },
}

/// Connects, offers, waits for an answer and sends: one attempt. `ask`: only asks whether it
/// got there (a [`Msg::Check`]), sending what's left only if part of it is there and `rest`
/// may follow; `since`, when the send was made. `stale`: changed since, so `outgoing` has no
/// files to read.
#[allow(clippy::too_many_arguments)]
async fn send_attempt(inner: &Arc<Inner>, i: &mut TransferInfo, to: &Target, outgoing: &Outgoing, transfer: [u8; 16], claim: Option<Secret>, (ask, rest, since): (bool, bool, i64), stale: bool, cancel: &mut watch::Receiver<bool>) -> Attempt {
    // Reaching it again after the line dropped: still reconnecting, with what got across, until
    // it answers.
    let again = i.state == TransferState::Reconnecting;
    if !again {
        i.state = TransferState::Connecting;
        inner.sink.event(Event::Transfer(i.clone()));
    }
    let mut c = tokio::select! {
        c = connect(inner, to) => match c {
            Ok(c) => c,
            Err(e) => return Attempt::Lost { why: e, stats: None },
        },
        _ = cancel.changed() => return Attempt::Over(TransferState::Cancelled { by_peer: false }, None),
    };
    i.peer = Some(c.peer.clone());
    // Not known until the other person is asked; never the last attempt's.
    i.code = None;
    i.no_code = matches!(c.check, CheckCode::None);
    i.addr = Some(c.addr);

    // The receive-once code read off the other device, first: it lets this in without asking.
    if let Some(secret) = claim
        && let Err(e) = c.out.send(&Msg::Claim { purpose: Purpose::Once.code(), secret: secret.to_vec() }).await
    {
        return Attempt::Lost { why: transfer::connection_lost(&e), stats: None };
    }
    let offer = Offer { transfer, entries: outgoing.entries.clone() };
    // Changed since, the rest of it can't follow: asked only whether it's there.
    let age = store::now_secs().saturating_sub(since).max(0) as u64;
    if let Err(e) = c.out.send(&if ask { Msg::Check { offer: offer.clone(), rest, age } } else { Msg::Offer(offer.clone()) }).await {
        return Attempt::Lost { why: transfer::connection_lost(&e), stats: None };
    }
    if !again {
        i.state = TransferState::Waiting;
        inner.sink.event(Event::Transfer(i.clone()));
    }

    // Asking only whether what all went across before is there: an answer as long in coming as
    // the last word of a send would be is no answer.
    let checking = i.stalled;
    // Asked by hand, an answer is quick: one that doesn't come in a minute isn't coming, and
    // that's said, rather than waited on as long as the last word of a send.
    let by_hand = ask && !rest;
    let answer = loop {
        let answer = tokio::select! {
            biased;
            _ = cancel.changed() => {
                let _ = c.out.send(&Msg::Cancel).await;
                return Attempt::Over(TransferState::Cancelled { by_peer: false }, None);
            }
            a = c.incoming.recv() => a,
            _ = tokio::time::sleep(if by_hand { ASK_GIVE_UP } else { transfer::FINISH_GIVE_UP }), if checking => {
                let _ = c.out.send(&Msg::Cancel).await;
                i.unconfirmed = true;
                return Attempt::Over(TransferState::Failed(if by_hand { not_checked("The other device didn't answer") } else { transfer::UNCONFIRMED.to_owned() }), None);
            }
        };
        // The other person is being asked: the code they see. Told once, and only the number that
        // was sealed (a second is unexpected, below).
        match (answer, std::mem::replace(&mut c.check, CheckCode::None)) {
            (Some(Ok(Frame::Msg(Msg::Reveal(theirs)))), CheckCode::Sealed { session, nonce, seal }) => {
                if session.seal(&theirs) != seal {
                    let _ = c.out.send(&Msg::Cancel).await;
                    return Attempt::Over(TransferState::Failed(WRONG_SEAL.to_owned()), None);
                }
                i.code = Some(session.code(&nonce, &theirs));
                // Asked about again after the line dropped: it waits for an answer like any other.
                i.state = TransferState::Waiting;
                inner.sink.event(Event::Transfer(i.clone()));
            }
            (answer, _) => break answer,
        }
    };
    let resume = match answer {
        // Part of it is there, but what's here now isn't what was sent: the rest can't follow.
        // (Not a Cancel, which would throw away what's there: the connection just ends.)
        Some(Ok(Frame::Msg(Msg::Accept { .. }))) if ask && !rest => return Attempt::Over(TransferState::Failed(if stale { CHANGED_SINCE } else { PART_THERE }.to_owned()), None),
        Some(Ok(Frame::Msg(Msg::Decline(DeclineReason::Partly)))) if ask => return Attempt::Over(TransferState::Failed(if stale { CHANGED_SINCE } else { PART_THERE }.to_owned()), None),
        Some(Ok(Frame::Msg(Msg::Accept { resume }))) => resume,
        Some(Ok(Frame::Msg(Msg::Decline(DeclineReason::NotHere)))) if ask => return Attempt::Over(TransferState::Failed(NOT_THERE.to_owned()), None),
        // Too long ago for it to say: still not known.
        Some(Ok(Frame::Msg(Msg::Decline(DeclineReason::Forgotten)))) if ask => {
            i.unconfirmed = true;
            return Attempt::Over(TransferState::Failed(FORGOTTEN.to_owned()), None);
        }
        Some(Ok(Frame::Msg(Msg::Decline(r)))) => return Attempt::Over(TransferState::Declined(r), None),
        Some(Ok(Frame::Msg(Msg::Cancel))) => return Attempt::Over(TransferState::Cancelled { by_peer: true }, None),
        // An earlier attempt got there whole; only its "complete" was lost on the way.
        Some(Ok(Frame::Msg(Msg::Complete))) => return Attempt::Over(TransferState::Done, None),
        Some(Err(e)) => return Attempt::Lost { why: transfer::connection_lost(&e), stats: None },
        None => return Attempt::Lost { why: "Connection lost".into(), stats: None },
        Some(Ok(_)) => return Attempt::Over(TransferState::Failed("The other device sent something unexpected".into()), None),
    };

    // Files the receiver already holds part of, from an earlier attempt, carry on from there.
    let mut offsets = vec![0u64; offer.entries.len()];
    for (index, held) in resume {
        match offer.entries.get(index as usize) {
            Some(e) if e.kind == crate::proto::EntryKind::File && held <= e.size => offsets[index as usize] = held,
            _ => {
                let _ = c.out.send(&Msg::Abort { reason: crate::proto::AbortReason::Protocol, detail: "bad resume point".into() }).await;
                return Attempt::Over(TransferState::Failed("The other device sent something unexpected".into()), None);
            }
        }
    }
    let jobs: Vec<FileJob> = offer
        .entries
        .iter()
        .enumerate()
        .filter_map(|(k, e)| {
            let path = outgoing.sources[k].clone()?;
            Some(FileJob { index: k as u32, path, size: e.size, offset: offsets[k] })
        })
        .collect();
    i.state = TransferState::Transferring;
    i.stalled = false;
    i.done = offsets.iter().sum::<u64>().min(i.total);
    inner.sink.event(Event::Transfer(i.clone()));
    let stats = Arc::new(Stats::default());
    stats.bytes.store(offsets.iter().sum(), Ordering::Relaxed);
    let ticker = spawn_ticker(inner.clone(), i.clone(), stats.clone());
    let r = tokio::select! {
        r = transfer::send_files(&mut c.out, &mut c.incoming, jobs, &stats, inner.pool.clone(), &inner.closing, cancel) => r.map_err(|f| inner.told(&c.peer.id, f)),
        _ = line_dead(c.line) => Err(Failure::Connection(io::ErrorKind::TimedOut.into())),
    };
    ticker.abort();
    // Not for long: a line that has gone would keep this waiting to say goodbye, and trying again
    // waits for it.
    let goodbye = if matches!(r, Err(Failure::Connection(_))) { Duration::from_secs(1) } else { HANDSHAKE };
    let _ = timeout(goodbye, c.out.w.shutdown_ok()).await;
    let moved = stats.bytes.load(Ordering::Relaxed) > 0;
    match r {
        Ok(()) => Attempt::Over(TransferState::Done, Some(stats)),
        Err(f @ Failure::Connection(_)) => Attempt::Lost { why: f.to_string(), stats: Some(stats) },
        // Zipp was closed over there: no use calling back now, but the receiver kept what it got.
        Err(f @ Failure::PeerAborted(crate::proto::AbortReason::Closing, _)) if moved => {
            Attempt::Over(TransferState::Failed(format!("{f}. Retrying picks up where it stopped")), Some(stats))
        }
        Err(f) => {
            // Zipp quit once all of it had gone across: it may well be there, whether the
            // receiver was still saying it's saving or had gone quiet.
            let all_sent = stats.finishing.load(Ordering::Relaxed) || stats.stalled.load(Ordering::Relaxed);
            let across = matches!(f, Failure::Cancelled { by_peer: false }) && all_sent;
            i.unconfirmed = matches!(f, Failure::Unconfirmed) || across;
            Attempt::Over(if across { TransferState::Failed(transfer::UNCONFIRMED.to_owned()) } else { state_of(f) }, Some(stats))
        }
    }
}

/// Sends a web page to be opened over there: one connection, one message, one answer.
async fn link_task(inner: Arc<Inner>, id: TransferId, to: Target, url: String, mut cancel: watch::Receiver<bool>) {
    let known_peer = match &to {
        Target::Device(d) | Target::Pinned { id: d, .. } => inner.devices_peer(d),
        Target::Address(_) => None,
    };
    let mut i = info(id, Direction::Sent, known_peer, crate::proto::link_title(&url), 0, 0, TransferState::Connecting);
    i.link = Some(url.clone());
    inner.sink.event(Event::Transfer(i.clone()));
    let Some(url) = crate::proto::clean_link(&url) else {
        return conclude(&inner, i, TransferState::Failed("That isn't a web address Zipp can send".into()), None);
    };
    let mut c = tokio::select! {
        c = connect(&inner, &to) => match c {
            Ok(c) => c,
            Err(e) => return conclude(&inner, i, TransferState::Failed(e), None),
        },
        _ = cancel.changed() => return conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None),
    };
    i.peer = Some(c.peer.clone());
    if let Err(e) = c.out.send(&Msg::Link { url }).await {
        return conclude(&inner, i, TransferState::Failed(transfer::connection_lost(&e)), None);
    }
    i.state = TransferState::Waiting;
    inner.sink.event(Event::Transfer(i.clone()));
    let answer = tokio::select! {
        biased;
        _ = cancel.changed() => {
            let _ = c.out.send(&Msg::Cancel).await;
            return conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None);
        }
        a = timeout(HANDSHAKE, c.incoming.recv()) => a,
    };
    let _ = c.out.w.shutdown_ok().await;
    let state = match answer {
        Ok(Some(Ok(Frame::Msg(Msg::Accept { .. })))) => TransferState::Done,
        Ok(Some(Ok(Frame::Msg(Msg::Decline(DeclineReason::NotPaired))))) => TransferState::Failed(crate::proto::LINK_NOT_MINE.into()),
        Ok(Some(Ok(Frame::Msg(Msg::Decline(r))))) => TransferState::Declined(r),
        Ok(Some(Ok(_))) => TransferState::Failed("The other device sent something unexpected".into()),
        // Versions before links drop the connection at a message they don't know.
        Ok(_) => TransferState::Failed("The other device couldn't open it. It may need a newer version of Zipp".into()),
        Err(_) => TransferState::Failed("The other device didn't answer".into()),
    };
    conclude(&inner, i, state, None)
}

/// A web page to open, from another device. Only this person's own devices may send one: a
/// link opens by itself, and asking a stranger "open this?" would only invite tricks.
async fn receive_link(inner: Arc<Inner>, mut c: Conn, url: String) {
    let mode = inner.settings.lock().unwrap().receive_mode;
    let mine = inner.trust.lock().unwrap().get(&c.peer.id).is_some();
    if mode == ReceiveMode::Off {
        let _ = c.out.send(&Msg::Decline(DeclineReason::Declined)).await;
        return;
    }
    if !mine {
        let _ = c.out.send(&Msg::Decline(DeclineReason::NotPaired)).await;
        return;
    }
    let mut i = info(inner.next_id(), Direction::Received, Some(c.peer.clone()), crate::proto::link_title(&url), 0, 0, TransferState::Waiting);
    i.link = Some(url);
    let _ = c.out.send(&Msg::Accept { resume: Vec::new() }).await;
    let _ = c.out.w.shutdown_ok().await;
    // The platform opens it when it sees this one done.
    conclude(&inner, i, TransferState::Done, None);
}

impl Inner {
    fn devices_peer(&self, id: &DeviceId) -> Option<Peer> {
        if let Some(t) = self.trust.lock().unwrap().get(id) {
            return Some(Peer { id: *id, name: t.name.clone(), kind: t.kind });
        }
        let seen = self.seen.lock().unwrap();
        let manual = self.manual.lock().unwrap();
        seen.get(id).or_else(|| manual.get(id)).map(|s| Peer { id: s.id, name: proto::name_without_a_code(&s.name), kind: s.kind })
    }

    /// What the other device said went wrong, without its own words unless it's this person's: like
    /// its name, they could hold a code it wants read.
    fn told(&self, from: &DeviceId, f: Failure) -> Failure {
        match f {
            Failure::PeerAborted(why, _) if self.trust.lock().unwrap().get(from).is_none() => Failure::PeerAborted(why, String::new()),
            f => f,
        }
    }

    /// A device as shown, from the name it gave.
    fn shown(&self, id: DeviceId, hello: &Hello) -> Peer {
        let own = self.trust.lock().unwrap().get(&id).is_some();
        Peer { id, name: if own { hello.name.clone() } else { proto::name_without_a_code(&hello.name) }, kind: hello.kind }
    }
}

/// Decrements the pending-request count when dropped.
struct PendingSlot(Arc<Inner>);
impl Drop for PendingSlot {
    fn drop(&mut self) {
        self.0.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Partial paths a transfer has spoken for, given back when it ends however it ends.
struct Reservation {
    inner: Arc<Inner>,
    keys: Vec<String>,
}
impl Drop for Reservation {
    fn drop(&mut self) {
        let mut r = self.inner.reserved.lock().unwrap();
        for k in &self.keys {
            r.remove(k);
        }
    }
}

/// Whether who may send still lets this one in: checked again when it's answered, as the
/// setting may have changed while it was being asked about or got ready.
/// `coded`: let in by a Receive once code (now, or when it started what it's carrying on).
fn allowed_now(inner: &Inner, trusted: &Option<TrustedDevice>, coded: bool) -> bool {
    match inner.settings.lock().unwrap().receive_mode {
        ReceiveMode::Off => false,
        ReceiveMode::MineOnly => trusted.is_some() || coded,
        ReceiveMode::Everyone => true,
    }
}

/// Whether a send made `age` seconds ago would be on record, had it arrived whole, with nothing
/// on record from before `forgot`: not if that's longer ago than what arrived is remembered,
/// or than `forgot`.
fn on_record_in(age: u64, forgot: i64, now: i64) -> bool {
    // A receipt is dated when it got here whole, which may be a little before the sender dated
    // its send.
    const LEEWAY: i64 = 60 * 60;
    let age = age.min(RECEIVED_FOR_SECS as u64) as i64;
    age + LEEWAY <= RECEIVED_FOR_SECS && now - age - LEEWAY > forgot
}

/// Nothing on record from before `now` (see [`Inner::let_go`]): the cutoff, which never moves
/// back.
fn cutoff_after(forgot: i64, now: i64) -> i64 {
    forgot.max(now)
}

/// What a check finds of a send with nothing of it on record as there whole (see [`Msg::Check`]).
/// None: part of it is here, and the rest is to follow.
async fn check_answer(inner: &Inner, from: &DeviceId, fingerprint: &str, offer: &Offer, rest: bool, age: u64) -> Option<DeclineReason> {
    // On record, and on the disk too (it may have been deleted since).
    let Some(p) = inner.partials.lock().unwrap().held(from, fingerprint, &offer.transfer) else {
        // Never got here, unless that was longer ago than what arrived is remembered.
        return Some(if inner.on_record(age) { DeclineReason::NotHere } else { DeclineReason::Forgotten });
    };
    // It was being put in place, and wasn't recorded as there: some or all of it may be.
    if p.placing {
        return Some(DeclineReason::Forgotten);
    }
    let (entries, dest) = (offer.entries.clone(), inner.download_dir());
    let there = tokio::task::spawn_blocking(move || resume::still_there(&p, &entries, &dest)).await.unwrap_or(false);
    if !there {
        // Gone from where it was waiting: deleted, or put in place just as this device stopped,
        // before it was recorded as there. Which can't be said.
        Some(DeclineReason::Forgotten)
    } else {
        (!rest).then_some(DeclineReason::Partly)
    }
}

/// The room a transfer's kept data already has on the disk: for each file, what it takes or what
/// arrived of it, whichever is more, and never more than the file needs.
fn room_held(plan: &Plan, held: &[u64], entries: &[Entry]) -> u64 {
    let files = plan.paths.iter().zip(held).zip(entries).filter(|(_, e)| e.kind == proto::EntryKind::File);
    files.map(|((path, &held), e)| crate::fsx::room_taken(path).max(held).min(e.size)).sum()
}

/// `pass`: the secret of a receive-once code this device showed and the sender read, which lets it
/// in without asking.
/// `check`: only asked whether it's here ([`Msg::Check`]): whether the rest may follow, and
/// how long ago it was sent.
async fn receive(inner: Arc<Inner>, mut c: Conn, offer: Offer, pass: Option<Secret>, check: Option<(bool, u64)>) {
    let fingerprint = resume::fingerprint(&c.peer.id, &offer.entries);
    // Already here whole: the sender is trying again because it never heard so. Still in the
    // hands of the attempt before (its connection not yet found dead, or its last files being
    // put in place): wait to see whether it gets there, then pick up from what it left.
    // Otherwise it's this attempt's, until it ends however it ends (the guard lets it go).
    let _in_hand = loop {
        let changed = inner.receipts.notified();
        // Only asked whether it's here: looking leaves what's on record as it was.
        let seen = match check {
            Some(_) => inner.seen_receipt(&c.peer.id, &offer.transfer, &fingerprint),
            None => inner.claim_receipt(c.peer.id, offer.transfer, &fingerprint),
        };
        match seen {
            Some(true) => {
                let _ = c.out.send(&Msg::Complete).await;
                let _ = c.out.w.shutdown_ok().await;
                return;
            }
            Some(false) => {
                // The sender only comes back once it has given up on the connection before. If
                // that one has gone quiet here too, it stops now and leaves what it has to this
                // one, not when it's found dead most of a minute later. (Only asking changes
                // nothing.)
                if check.is_none_or(|(rest, _)| rest)
                    && let Some(n) = inner.replaced.lock().unwrap().get(&(c.peer.id, offer.transfer))
                {
                    n.notify_waiters();
                }
                tokio::select! {
                    _ = timeout(Duration::from_secs(1), changed) => {}
                    // This sender gave up meanwhile (gone, or withdrew): nothing to wait for.
                    _ = c.incoming.recv() => return,
                }
            }
            None => {
                // Only asked whether it got here: it didn't, and none of that send is waiting to
                // be finished; or part of it is, and the rest isn't to follow. Said so without
                // asking anyone, and nothing is saved or thrown away.
                if let Some((rest, age)) = check {
                    if let Some(r) = check_answer(&inner, &c.peer.id, &fingerprint, &offer, rest, age).await {
                        let _ = c.out.send(&Msg::Decline(r)).await;
                        let _ = c.out.w.shutdown_ok().await;
                        return;
                    }
                    // Part of it is here, and the rest is to follow: this attempt's to finish,
                    // unless another took it in hand meanwhile.
                    if inner.claim_receipt(c.peer.id, offer.transfer, &fingerprint).is_some() {
                        continue;
                    }
                }
                break InHand { inner: inner.clone(), from: c.peer.id, number: offer.transfer, fingerprint: fingerprint.clone() };
            }
        }
    };
    let mode = inner.settings.lock().unwrap().receive_mode;
    let trusted = inner.trust.lock().unwrap().get(&c.peer.id).cloned();
    let decline = |r| Msg::Decline(r);
    // Receiving from nobody means nobody, code or not.
    if mode == ReceiveMode::Off {
        let _ = c.out.send(&decline(DeclineReason::Declined)).await;
        return;
    }
    // A send a code let in, carrying on with what it left here after the code went (this device
    // restarted, say): still that send, so still let in.
    let coded = pass.is_some()
        || inner.partials.lock().unwrap().bound_to(&c.peer.id, &fingerprint, &offer.transfer).is_some_and(|w| store::now_secs() - w <= AUTO_RESUME_SECS);
    if mode == ReceiveMode::MineOnly && trusted.is_none() && !coded {
        let _ = c.out.send(&decline(DeclineReason::NotPaired)).await;
        return;
    }
    let dest = inner.download_dir();
    let id = inner.next_id();
    let mut i = info(id, Direction::Received, Some(c.peer.clone()), manifest::title(&offer.entries), offer.file_count() as u64, offer.total_bytes(), TransferState::Waiting);
    (i.photos, i.videos) = media_counts(&offer.entries);

    // The same files from the same device, interrupted earlier: carry on from what's on disk.
    // The same names with different contents: they changed since, so what's kept is out of date.
    i.fingerprint = fingerprint.clone();
    let shape = resume::shape(&c.peer.id, &offer.entries);
    let kept = inner.partials.lock().unwrap().claim(&c.peer.id, &fingerprint, &offer.transfer);
    // Kept from a send a Receive once code let in: it stays that send's, code or not (it may
    // reconnect after the code is put away).
    let kept_code = kept.as_ref().and_then(|p| p.by_code);
    // When it was last written to, for picking up again without asking (below).
    let kept_when = kept.as_ref().map(|p| p.when);
    // A request that will be asked about takes one of the few places to wait before any work
    // is done for it, so a flood of them is turned away as busy rather than planned on disk.
    // Kept from a send a Receive once code let in is only claimed by that same send.
    let may_resume = kept.as_ref().is_some_and(|p| p.held_bytes() > 0 && store::now_secs() - p.when <= AUTO_RESUME_SECS);
    let asks = trusted.is_none() && pass.is_none() && !may_resume;
    // Only asked whether it got here: nobody is asked about taking the rest. Part of it is here.
    if asks && check.is_some() {
        if let Some(p) = &kept {
            inner.partials.lock().unwrap().release(p);
        }
        let _ = c.out.send(&decline(DeclineReason::Partly)).await;
        let _ = c.out.w.shutdown_ok().await;
        return;
    }
    if asks && inner.pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING {
        inner.pending.fetch_sub(1, Ordering::Relaxed);
        if let Some(p) = &kept {
            inner.partials.lock().unwrap().release(p);
        }
        let _ = c.out.send(&decline(DeclineReason::Busy)).await;
        return;
    }
    let mut slot = asks.then(|| PendingSlot(inner.clone()));
    let o = offer.clone();
    let d = dest.clone();
    let inn = inner.clone();
    let (from, fp, sh) = (c.peer.id, fingerprint.clone(), shape.clone());
    let plan = tokio::task::spawn_blocking(move || {
        // Out of date: let go here, off the network's threads, as letting go of one being put
        // in place writes the receipts first.
        let outdated = {
            let mut s = inn.partials.lock().unwrap();
            let old = s.take_outdated(&from, &sh, &fp, &o.transfer);
            if old.is_empty() {
                old
            } else {
                let old = inn.let_go(&mut s, old);
                // Written while it's held, as every write of it is, so an older copy can never
                // land after a newer one (a transfer noted as being put in place, say).
                let _ = store::save(&inn.data_dir.join("partials.json"), &*s);
                old
            }
        };
        outdated.iter().for_each(resume::discard);
        let reserve = |plan: &Plan| {
            let keys: Vec<String> = plan.tops.iter().map(|t| resume::path_key(&t.partial)).collect();
            inn.reserved.lock().unwrap().extend(keys.iter().cloned());
            Reservation { inner: inn.clone(), keys }
        };
        if let Some(p) = kept {
            // With nothing written yet (a record checkpointed just after it started), there's
            // nothing to pick up: clear it away and start clean.
            if p.held_bytes() > 0 && resume::still_there(&p, &o.entries, &d) {
                let r = reserve(&p.plan);
                return Ok((p.plan, p.held, r));
            }
            resume::discard(&p);
            inn.forget_partial(&p);
        }
        std::fs::create_dir_all(&d).map_err(|e| PlanError::Folder(crate::plain_error(&e)))?;
        // Clear of names other transfers have planned but not written yet, and of kept data
        // whose files hadn't started (they're created when they do).
        let recorded: HashSet<String> = inn.partials.lock().unwrap().partial_paths().collect();
        let mut reserved = inn.reserved.lock().unwrap();
        let plan = Plan::new_avoiding(&o, &d, &|p| {
            let k = resume::path_key(p);
            reserved.contains(&k) || recorded.contains(&k)
        })?;
        let keys: Vec<String> = plan.tops.iter().map(|t| resume::path_key(&t.partial)).collect();
        reserved.extend(keys.iter().cloned());
        drop(reserved);
        let held = vec![0; o.entries.len()];
        Ok((plan, held, Reservation { inner: inn.clone(), keys }))
    })
    .await;
    let (plan, held, _reserved) = match plan {
        Ok(Ok((p, h, r))) => (Arc::new(p), h, r),
        Ok(Err(PlanError::TooDeep)) => {
            let _ = c.out.send(&decline(DeclineReason::Invalid)).await;
            return conclude(&inner, i, TransferState::Failed("The folders are nested too deeply to save here".into()), None);
        }
        Ok(Err(PlanError::Folder(_))) => {
            // Said here rather than nowhere: otherwise files just never arrive.
            let _ = c.out.send(&decline(DeclineReason::CantSave)).await;
            return conclude(&inner, i, TransferState::Failed(format!("Couldn't save to {}. Choose another download folder in Settings", dest.display())), None);
        }
        _ => {
            let _ = c.out.send(&decline(DeclineReason::Invalid)).await;
            return;
        }
    };
    let resume_from: u64 = held.iter().sum();
    // Only asked whether it got here, and what was on record of it isn't on disk after all: it
    // can't be said (see `check_answer`), rather than started afresh.
    if check.is_some() && resume_from == 0 {
        let _ = c.out.send(&decline(DeclineReason::Forgotten)).await;
        let _ = c.out.w.shutdown_ok().await;
        return;
    }
    let record = |held: Vec<u64>, active: bool| resume::Partial {
        peer: c.peer.id,
        fingerprint: fingerprint.clone(),
        shape: shape.clone(),
        plan: (*plan).clone(),
        held,
        when: store::now_secs(),
        by_code: pass.is_some().then_some(offer.transfer).or(kept_code),
        number: Some(offer.transfer),
        placing: false,
        active,
    };
    // Hands the kept data back, as it was, when this attempt ends before anything is written.
    let shelve = |inner: &Inner| {
        if resume_from > 0 {
            inner.partials.lock().unwrap().release(&record(held.clone(), false));
        }
    };
    let mut needed = plan.total_bytes.saturating_sub(resume_from).saturating_add(SPACE_MARGIN);
    let free = crate::fsx::free_space(&dest);
    if resume_from > 0 && free.is_some_and(|f| f < needed) {
        // Files begun last time took their whole room then, not just what arrived of them.
        let (p, h, o) = (plan.clone(), held.clone(), offer.clone());
        let have = tokio::task::spawn_blocking(move || room_held(&p, &h, &o.entries)).await.unwrap_or(resume_from);
        needed = plan.total_bytes.saturating_sub(have).saturating_add(SPACE_MARGIN);
    }
    if let Some(free) = free
        && free < needed
    {
        shelve(&inner);
        let _ = c.out.send(&decline(DeclineReason::NoSpace)).await;
        return conclude(&inner, i, TransferState::Failed(format!("{} tried to send {}, but there isn't enough free space: free up {} and have it sent again", c.peer.name, human_bytes(plan.total_bytes), human_bytes(needed - free))), None);
    }
    i.title = manifest::title_of(&plan.tops.iter().map(|t| t.name.clone()).collect::<Vec<_>>());

    let (cancel_tx, mut cancel) = watch::channel(false);
    let (decide_tx, mut decide_rx) = oneshot::channel();
    let (shown_tx, mut shown_rx) = oneshot::channel();
    // Accepted without asking: from one of this person's own devices, or carrying on with files
    // this device already said yes to from this same device, interrupted a few minutes ago.
    let resumes_recent = resume_from > 0 && kept_when.is_some_and(|w| store::now_secs() - w <= AUTO_RESUME_SECS);
    // As it is now: a device taken off this person's list while this got ready is asked about
    // (or turned away) like any other.
    let trusted = inner.trust.lock().unwrap().get(&c.peer.id).cloned();
    let auto = trusted.is_some() || resumes_recent || pass.is_some();
    // Usually taken above; not when it looked like a resume that then didn't find its files.
    if !auto && slot.is_none() {
        if inner.pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING {
            inner.pending.fetch_sub(1, Ordering::Relaxed);
            shelve(&inner);
            let _ = c.out.send(&decline(DeclineReason::Busy)).await;
            return;
        }
        slot = Some(PendingSlot(inner.clone()));
    }
    let mut _slot = slot;
    // One that will ask is checked against who may send with the list held: narrowing that turns
    // down what's waiting in it (apply_settings), so either this sees the new setting or that
    // sees this. Otherwise a request got ready while it changed would be asked about anyway.
    let allowed = {
        let mut transfers = inner.transfers.lock().unwrap();
        let allowed = auto || allowed_now(&inner, &trusted, coded);
        if allowed {
            transfers.insert(id, Ctl { cancel: cancel_tx, decide: Some(decide_tx), shown: Some(shown_tx), retry: None, finished: false, sent: None, recorded: None, unconfirmed: false, from: Origin::default() });
        }
        allowed
    };
    if !allowed {
        drop(_slot);
        shelve(&inner);
        let _ = c.out.send(&decline(DeclineReason::Declined)).await;
        return conclude(&inner, i, TransferState::Declined(DeclineReason::Declined), None);
    }
    inner.sink.event(Event::Transfer(i.clone()));

    let accepted = if auto {
        true
    } else {
        // The names things will be saved under: cleaned, and numbered if taken.
        let names = plan.tops.iter().take(5).map(|t| t.name.clone()).collect();
        let (code, reveal) = match &c.check {
            CheckCode::Ready { code, nonce } => (Some(code.clone()), Some(*nonce)),
            _ => (None, None),
        };
        // Still to be told to the sender; and whether it has been.
        let (mut reveal, mut revealed) = (reveal, false);
        inner.sink.event(Event::Incoming(IncomingRequest {
            id,
            peer: c.peer.clone(),
            trusted: trusted.is_some(),
            title: i.title.clone(),
            files: plan.file_count as u64,
            bytes: plan.total_bytes,
            resume_from,
            names,
            items: request_items(&offer.entries, &plan.tops),
            tops: plan.tops.len(),
            code,
        }));
        let too_long = tokio::time::sleep(DECISION);
        tokio::pin!(too_long);
        let decision = loop {
            break tokio::select! {
                biased;
                // On screen here: only now does the sender learn what makes the code. Gone
                // already, and it's said below.
                shown = &mut shown_rx, if reveal.is_some() => {
                    if let (Ok(()), Some(nonce)) = (shown, reveal.take()) {
                        revealed = true;
                        let _ = c.out.send(&Msg::Reveal(nonce)).await;
                    }
                    continue;
                }
                d = &mut decide_rx => d.unwrap_or(Answer::Decline),
                _ = &mut too_long => {
                    inner.sink.event(Event::IncomingWithdrawn(id));
                    shelve(&inner);
                    let _ = c.out.send(&decline(DeclineReason::Timeout)).await;
                    return conclude(&inner, i, TransferState::Declined(DeclineReason::Timeout), None);
                }
                m = c.incoming.recv() => {
                    // The sender gave up (or broke the protocol) before we answered.
                    inner.sink.event(Event::IncomingWithdrawn(id));
                    shelve(&inner);
                    if revealed && let Some(slot) = _slot.take() {
                        tokio::spawn(async move {
                            tokio::time::sleep(PENDING_REST).await;
                            drop(slot);
                        });
                    }
                    let by_peer = matches!(m, Some(Ok(Frame::Msg(Msg::Cancel))));
                    return conclude(&inner, i, if by_peer { TransferState::Cancelled { by_peer: true } } else { TransferState::Failed("The sender disconnected".into()) }, None);
                }
            };
        };
        // Who may send changed while it waited: as if it had come in now.
        if decision == Answer::AcceptMine && revealed && allowed_now(&inner, &trusted, coded) {
            c.peer.name = c.name.clone();
            inner.make_mine(&c.peer, c.addr);
        }
        decision != Answer::Decline
    };
    // Also when taken without asking: receiving may have been turned off while it got ready.
    let accepted = accepted && allowed_now(&inner, &trusted, coded);
    drop(_slot);
    if !accepted {
        if inner.closing.load(Ordering::Relaxed) {
            shelve(&inner);
            let _ = c.out.send(&decline(DeclineReason::Closing)).await;
            return conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None);
        }
        if resume_from > 0 {
            // Turned down: what was kept from last time isn't wanted either. Waited for, so
            // the names stay reserved until the files are gone.
            let (p, inn) = (record(held.clone(), false), inner.clone());
            let _ = tokio::task::spawn_blocking(move || {
                resume::discard(&p);
                inn.forget_partial(&p);
            })
            .await;
        }
        let _ = c.out.send(&decline(DeclineReason::Declined)).await;
        return conclude(&inner, i, TransferState::Declined(DeclineReason::Declined), None);
    }
    let resume: Vec<(u32, u64)> = held.iter().enumerate().filter(|(_, n)| **n > 0).map(|(k, n)| (k as u32, *n)).collect();
    if let Err(e) = c.out.send(&Msg::Accept { resume }).await {
        shelve(&inner);
        return conclude(&inner, i, TransferState::Failed(transfer::connection_lost(&e)), None);
    }
    i.state = TransferState::Transferring;
    i.done = resume_from.min(i.total);
    inner.sink.event(Event::Transfer(i.clone()));
    let stats = Arc::new(Stats::default());
    stats.bytes.store(resume_from, Ordering::Relaxed);
    let held = Arc::new(Held::new(&held, inner.closing.clone()));
    // On record from the start, and kept up to date, so even if this app dies part-way (a crash,
    // a flat battery) the next attempt can pick up from what reached the disk.
    let running = record(held.snapshot(), true);
    inner.keep_partial(running.clone());
    let checkpoints = {
        let (inner, held, running, plan) = (inner.clone(), held.clone(), running.clone(), plan.clone());
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(CHECKPOINT);
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            iv.tick().await;
            // Only what's been flushed counts: after a power cut, data still in Windows' cache
            // is gone, and resuming past it would fail the final check.
            let mut durable = running.held.clone();
            loop {
                iv.tick().await;
                let (plan, before, now) = (plan.clone(), durable.clone(), held.snapshot());
                let Ok(after) = tokio::task::spawn_blocking(move || resume::flush(&plan.paths, &before, &now)).await else { break };
                if after != durable {
                    inner.checkpoint_partial(&running, &after);
                    durable = after;
                }
            }
        })
    };
    let ticker = spawn_ticker(inner.clone(), i.clone(), stats.clone());
    // Files that have arrived whole, for previews, at the same pace as progress.
    let report_landed = {
        let (inner, stats, plan, id) = (inner.clone(), stats.clone(), plan.clone(), i.id);
        move |place: &dyn Fn(&Path) -> PathBuf| {
            let new = std::mem::take(&mut *stats.landed.lock().unwrap());
            if !new.is_empty() {
                let paths = new.iter().filter_map(|&k| plan.paths.get(k as usize)).map(|p| place(p)).collect();
                inner.sink.event(Event::Landed { id, paths });
            }
        }
    };
    let lander = {
        let report = report_landed.clone();
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(TICK);
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                iv.tick().await;
                report(&|p| p.to_path_buf());
            }
        })
    };
    // There whole is said before the sender is told so (see `receive_files`); and before its
    // files are put in place, that they're being put in place, on disk.
    let (from, number) = (c.peer.id, offer.transfer);
    let unrecorded = AtomicBool::new(false);
    let mark = |done: bool| {
        if !done {
            return inner.placing_partial(&running);
        }
        if !inner.receipt_done(&from, &number, &fingerprint) {
            unrecorded.store(true, Ordering::Relaxed);
        }
        true
    };
    let replaced = Arc::new(tokio::sync::Notify::new());
    inner.replaced.lock().unwrap().insert((from, number), replaced.clone());
    let r = transfer::receive_files(&mut c.out, &mut c.incoming, plan.clone(), offer.entries, stats.clone(), inner.pool.clone(), held.clone(), &mut cancel, &replaced, &mark).await.map_err(|f| inner.told(&c.peer.id, f));
    // Only its own: the same number with other files (they changed since) is another receive.
    {
        let mut all = inner.replaced.lock().unwrap();
        if all.get(&(from, number)).is_some_and(|n| Arc::ptr_eq(n, &replaced)) {
            all.remove(&(from, number));
        }
    }
    ticker.abort();
    lander.abort();
    checkpoints.abort();
    // There, but the record of it couldn't be written: the note that it was being put in place
    // stays instead, so after a restart asking about it gets "can't tell", not "not here".
    if r.is_ok() && unrecorded.load(Ordering::Relaxed) {
        inner.partials.lock().unwrap().release(&running);
    } else {
        inner.forget_partial(&running);
    }
    let state = match r {
        Ok(saved) => {
            let moves: Vec<(PathBuf, PathBuf)> = plan.tops.iter().map(|t| t.partial.clone()).zip(saved.iter().cloned()).collect();
            // The last few, already at their final paths.
            report_landed(&|p| moved(p, &moves));
            inner.sink.event(Event::Placed { id: i.id, moves });
            i.saved_to = saved;
            TransferState::Done
        }
        Err(f) if transfer::keeps_partials(&f, &held) => {
            inner.keep_partial(record(held.snapshot(), false));
            let why = if matches!(f, Failure::Cancelled { .. }) { "Stopped when Zipp closed".to_string() } else { f.to_string() };
            TransferState::Failed(format!("{why}. What arrived is kept for the next try"))
        }
        Err(f) => state_of(f),
    };
    // Not here after all: a sender waiting to try again goes ahead now, and finds what was kept
    // for it (kept just above, so not before). The guard would too, but only once this returns.
    if state != TransferState::Done {
        inner.drop_receipt(&from, &number, &fingerprint);
    }
    let _ = c.out.w.shutdown_ok().await;
    if state == TransferState::Done
        && let Some(s) = pass
    {
        inner.tickets.lock().unwrap().spend(&s);
    }
    conclude(&inner, i, state, Some(&stats));
}

/// How many files in `entries` are photos, and how many videos.
fn media_counts(entries: &[crate::proto::Entry]) -> (u64, u64) {
    use crate::names::{Media, media_kind};
    let files = entries.iter().filter(|e| e.kind == crate::proto::EntryKind::File);
    files.fold((0, 0), |(p, v), e| match media_kind(&e.name) {
        Some(Media::Photo) => (p + 1, v),
        Some(Media::Video) => (p, v + 1),
        None => (p, v),
    })
}

/// Where `path`, under one of the partial top-level items in `moves`, ended up.
pub fn moved(path: &Path, moves: &[(PathBuf, PathBuf)]) -> PathBuf {
    for (from, to) in moves {
        if let Ok(rest) = path.strip_prefix(from) {
            return if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) };
        }
    }
    path.to_path_buf()
}

pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["bytes", "KB", "MB", "GB", "TB"];
    if b < 1000 {
        return format!("{b} {}", if b == 1 { "byte" } else { "bytes" });
    }
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else if v >= 10.0 {
        format!("{v:.1} {}", UNITS[u])
    } else {
        format!("{v:.2} {}", UNITS[u])
    }
}

#[cfg(test)]
mod tests {
    use super::{RECEIPTS_KEPT, RECEIVED_FOR_SECS, Receipt, ReceiptsOut, claim_in, cutoff_after, done_in, drop_in, elsewhere, human_bytes, load_receipts, on_record_in, seen_in};
    use crate::identity::DeviceId;
    use crate::store;
    use std::collections::VecDeque;

    /// What `line_dead` ends with: a send stuck on a full line has to come unstuck, or it would
    /// wait a quarter of an hour to say goodbye before trying again.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hanging_up_frees_a_send_stuck_on_a_full_line() {
        use tokio::io::AsyncWriteExt;
        let there = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut tcp = tokio::net::TcpStream::connect(there.local_addr().unwrap()).await.unwrap();
        let _never_reads = there.accept().await.unwrap();
        let line = super::line(&tcp);
        let data = vec![0u8; 1 << 20];
        let soon = std::time::Duration::from_millis(300);
        while tokio::time::timeout(soon, tcp.write_all(&data)).await.is_ok() {}
        super::hang_up(line);
        assert!(tokio::time::timeout(soon, tcp.write_all(&data)).await.expect("still stuck").is_err());
    }

    #[test]
    fn letting_go_of_what_was_being_put_in_place_says_it_cant_tell() {
        let now = 1_000_000_000;
        // Sent ten minutes ago: on record, so a check without a receipt would hear "not here".
        assert!(on_record_in(600, 0, now));
        // The note that it was being put in place was let go just now: it can't be told.
        let forgot = cutoff_after(0, now);
        assert!(!on_record_in(600, forgot, now));
        // One sent after that is on record again, and the cutoff never moves back.
        assert!(on_record_in(600, forgot, now + 2 * 60 * 60));
        assert_eq!(cutoff_after(forgot, now - 5), forgot);
    }

    #[test]
    fn what_isnt_on_record_outlasts_a_restart() {
        let dir = std::env::temp_dir().join(format!("zipp-receipts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("receipts.json");
        let now = store::now_secs();
        let r = Receipt { from: DeviceId([3; 32]), number: [7; 16], fingerprint: "f".into(), when: now, done: true };
        // As kept before the cutoff was: the bare list.
        store::save(&path, &vec![&r]).unwrap();
        let (got, forgot, lost) = load_receipts(&dir);
        assert!(got.len() == 1 && forgot == 0 && !lost);
        // Kept with it now, and read back.
        store::save(&path, &ReceiptsOut { forgot: now - 5, receipts: vec![&r] }).unwrap();
        let (got, forgot, lost) = load_receipts(&dir);
        assert!(got.len() == 1 && forgot == now - 5 && !lost);
        // Damaged: said so.
        std::fs::write(&path, b"{").unwrap();
        let (got, _, lost) = load_receipts(&dir);
        assert!(got.is_empty() && lost);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_receive_in_hand_is_claimed_once_and_kept_until_it_ends() {
        let (from, other) = (DeviceId([1; 32]), DeviceId([2; 32]));
        let (number, fp) = ([7; 16], "abc");
        let mut r = VecDeque::new();
        let f = &mut 0;
        // Only looking: nothing's taken in hand.
        assert_eq!(seen_in(&r, &from, &number, fp, 0), None);
        // Taken in hand; a second attempt meanwhile is told it's being received.
        assert_eq!(claim_in(&mut r, f, from, number, fp, 0), None);
        assert_eq!(claim_in(&mut r, f, from, number, fp, 1), Some(false));
        // Other files, another number or another sender are their own.
        assert_eq!(claim_in(&mut r, f, from, number, "changed", 1), None);
        assert_eq!(claim_in(&mut r, f, from, [8; 16], fp, 1), None);
        assert_eq!(claim_in(&mut r, f, other, number, fp, 1), None);
        // Still in hand however long it takes: only ones there whole expire.
        assert_eq!(claim_in(&mut r, f, from, number, fp, 10 * RECEIVED_FOR_SECS), Some(false));
        // Didn't get there: let go, so trying again takes it in hand afresh.
        drop_in(&mut r, &from, &number, fp);
        assert_eq!(claim_in(&mut r, f, from, number, fp, 10 * RECEIVED_FOR_SECS), None);
        // Got there: said so for an hour, and letting go of it then changes nothing.
        let t = 10 * RECEIVED_FOR_SECS;
        done_in(&mut r, &from, &number, fp, t);
        drop_in(&mut r, &from, &number, fp);
        assert_eq!(claim_in(&mut r, f, from, number, fp, t + RECEIVED_FOR_SECS), Some(true));
        assert_eq!(claim_in(&mut r, f, from, number, fp, t + RECEIVED_FOR_SECS + 1), None);
    }

    #[test]
    fn only_finished_receipts_make_way_for_new_ones() {
        let from = DeviceId([1; 32]);
        let mut r = VecDeque::new();
        let f = &mut 0;
        assert_eq!(claim_in(&mut r, f, from, [0; 16], "held", 0), None);
        let numbered = |n: u16| {
            let mut number = [0u8; 16];
            number[..2].copy_from_slice(&n.to_le_bytes());
            number
        };
        // Two taken in hand in one order and finished in the other.
        claim_in(&mut r, f, from, numbered(1), "f", 0);
        claim_in(&mut r, f, from, numbered(2), "f", 0);
        done_in(&mut r, &from, &numbered(2), "f", 1);
        done_in(&mut r, &from, &numbered(1), "f", 2);
        let last = RECEIPTS_KEPT as u16 + 40;
        for n in 3..=last {
            let t = i64::from(n);
            assert_eq!(claim_in(&mut r, f, from, numbered(n), "f", t), None);
            done_in(&mut r, &from, &numbered(n), "f", t);
            // The first to make way is the first finished, not the first taken in hand.
            if usize::from(n) == RECEIPTS_KEPT + 1 {
                assert_eq!(seen_in(&r, &from, &numbered(2), "f", t), None);
                assert_eq!(seen_in(&r, &from, &numbered(1), "f", t), Some(true));
                assert_eq!(*f, 1);
            }
        }
        // The one in hand is still there; of the finished ones, the newest RECEIPTS_KEPT, and
        // when the newest let go got here is noted.
        let t = i64::from(last);
        assert_eq!(claim_in(&mut r, f, from, [0; 16], "held", t), Some(false));
        assert_eq!(r.iter().filter(|x| x.done).count(), RECEIPTS_KEPT);
        assert_eq!(seen_in(&r, &from, &numbered(41), "f", t), Some(true));
        assert_eq!(seen_in(&r, &from, &numbered(40), "f", t), None);
        assert_eq!(*f, 40);
    }

    #[test]
    fn vpns_and_virtual_machines_are_told_apart() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(elsewhere(&ip("100.101.2.3"), "Tailscale"));
        assert!(elsewhere(&ip("100.64.0.1"), ""));
        assert!(elsewhere(&ip("172.24.0.1"), "vEthernet (WSL)"));
        assert!(elsewhere(&ip("10.5.0.2"), "wg0"));
        assert!(elsewhere(&ip("10.8.0.2"), "OpenVPN Data Channel Offload"));
        assert!(!elsewhere(&ip("192.168.1.20"), "Wi-Fi"));
        assert!(!elsewhere(&ip("10.0.0.7"), "Ethernet"));
        assert!(!elsewhere(&ip("100.128.0.1"), "Ethernet"));
    }

    #[test]
    fn bytes_read_well() {
        assert_eq!(human_bytes(0), "0 bytes");
        assert_eq!(human_bytes(1), "1 byte");
        assert_eq!(human_bytes(1500), "1.50 KB");
        assert_eq!(human_bytes(10_000_000_000), "10.0 GB");
        assert_eq!(human_bytes(123_456_789), "123 MB");
    }
}
