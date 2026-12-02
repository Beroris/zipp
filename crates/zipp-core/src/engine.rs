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
use crate::proto::{DeclineReason, DeviceKind, Hello, Msg, Offer};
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

const HANDSHAKE: Duration = Duration::from_secs(10);
const CONNECT: Duration = Duration::from_secs(4);
/// How long a request waits for the person to answer.
const DECISION: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_millis(250);
/// How often a running receive notes how much is on disk.
const CHECKPOINT: Duration = Duration::from_secs(3);
/// Partial items with no record are cleared at start once they are this old.
const ORPHAN_AGE: Duration = Duration::from_secs(24 * 3600);
/// An interrupted transfer started again within this long carries on without asking again.
const AUTO_RESUME_SECS: i64 = 10 * 60;
/// Pauses before each automatic reconnection after a send loses its connection mid-way: about a
/// minute in all, long enough for Wi-Fi to come back or a laptop to wake.
const RECONNECT_DELAYS: [Duration; 5] = [Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20), Duration::from_secs(30)];
/// Requests that may wait for an answer at once; more are declined as busy.
const MAX_PENDING: usize = 4;
/// Connections that may be mid-handshake at once.
const MAX_HANDSHAKES: usize = 16;
/// Kept free on the receiving disk beyond the transfer itself.
const SPACE_MARGIN: u64 = 64 << 20;
/// Downloads from a shared link that may run at once.
const MAX_DOWNLOADS: usize = 16;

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
    /// Links and unreadable items left out of a send.
    pub skipped: usize,
    /// The connection's 6-digit code, shown while waiting for an answer. The receiver checks it
    /// matches before marking the sender as one of its own devices.
    pub code: Option<String>,
    /// A web page sent to be opened, instead of files. Received and done: open it.
    pub link: Option<String>,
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
    /// Bytes already here from an earlier, interrupted attempt; it carries on from there.
    pub resume_from: u64,
    /// The connection's 6-digit code; the sender shows the same one.
    pub code: String,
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
    /// Someone used a code this device showed. `Pair`: they are now one of this person's own
    /// devices, and this one theirs. `Once`: their transfer is coming in.
    CodeUsed {
        purpose: Purpose,
        peer: Peer,
    },
    /// Adding a device from its code worked (each is now one of the other's own) or didn't.
    Paired(Result<Peer, String>),
    /// A download from the shared link finished; `count` so far.
    Downloaded {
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
    retry: Option<Retry>,
}

/// What a sent transfer was, so it can be sent again.
#[derive(Clone)]
enum Retry {
    Files(Target, Vec<PathBuf>, Option<Secret>),
    Link(Target, String),
}

struct Inner {
    identity: Identity,
    server_cfg: Arc<rustls::ServerConfig>,
    sink: Box<dyn Sink>,
    settings: Mutex<Settings>,
    default_name: String,
    kind: DeviceKind,
    default_download_dir: PathBuf,
    data_dir: PathBuf,
    port: AtomicU16,
    /// Set when quitting, so requests still waiting are turned away as "closing".
    closing: Arc<AtomicBool>,
    trust: Mutex<TrustStore>,
    history: Mutex<History>,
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
    transfers: Mutex<HashMap<TransferId, Ctl>>,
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

/// What's shared as a link.
#[derive(Clone, Debug)]
pub struct ShareInfo {
    pub url: String,
    pub title: String,
    pub files: usize,
    pub bytes: u64,
    /// Where previews of its photos and videos go, for the page.
    pub previews: crate::share::Previews,
}

/// This device's addresses on the local network, the one the default route uses first.
fn lan_ips() -> Vec<std::net::IpAddr> {
    use std::net::IpAddr;
    let primary = std::net::UdpSocket::bind("0.0.0.0:0").ok().and_then(|s| {
        s.connect("192.0.2.1:9").ok()?;
        Some(s.local_addr().ok()?.ip())
    });
    let mut out: Vec<IpAddr> = primary.into_iter().filter(|ip| !ip.is_unspecified() && !ip.is_loopback()).collect();
    for a in if_addrs::get_if_addrs().unwrap_or_default() {
        let ip = a.ip();
        let usable = match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && !v4.is_link_local() && !v4.is_unspecified(),
            IpAddr::V6(_) => false,
        };
        if usable && !out.contains(&ip) {
            out.push(ip);
        }
    }
    out.truncate(4);
    out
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
        let trust: TrustStore = store::load(&cfg.data_dir.join("trusted.json"));
        let mut history: History = store::load(&cfg.data_dir.join("history.json"));
        if !cfg.settings.keep_history {
            history.entries.clear();
        }
        let partials_path = cfg.data_dir.join("partials.json");
        let mut partials: resume::Store = store::load(&partials_path);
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
            default_name: cfg.default_name,
            kind: cfg.kind,
            default_download_dir: cfg.default_download_dir,
            data_dir: cfg.data_dir,
            port: AtomicU16::new(0),
            closing: Arc::new(AtomicBool::new(false)),
            trust: Mutex::new(trust),
            history: Mutex::new(history),
            partials: Mutex::new(partials),
            reserved: Mutex::new(HashSet::new()),
            seen: Mutex::new(HashMap::new()),
            manual: Mutex::new(HashMap::new()),
            transfers: Mutex::new(HashMap::new()),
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
                    Err(e) => inner.sink.event(Event::ListenFailed(e.to_string())),
                }
            }
            inner.sink.event(Event::Listening { port });
        }
        Err(e) => inner.sink.event(Event::ListenFailed(e.to_string())),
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
        Err(e) => inner.sink.event(Event::ListenFailed(format!("Discovery: {e}"))),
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

    pub fn settings(&self) -> Settings {
        self.inner.settings.lock().unwrap().clone()
    }

    pub fn download_dir(&self) -> PathBuf {
        self.inner.download_dir()
    }

    /// Applies and saves new settings. A new port takes effect at the next start.
    pub fn update_settings(&self, mut s: Settings) {
        s.clamp();
        let old = std::mem::replace(&mut *self.inner.settings.lock().unwrap(), s.clone());
        let _ = store::save(&self.inner.data_dir.join("settings.json"), &s);
        if old.device_name != s.device_name || old.visible != s.visible || old.receive_mode != s.receive_mode {
            self.inner.announce();
        }
        if !s.keep_history && old.keep_history {
            self.clear_history();
        }
    }

    /// Everything worth listing: devices seen now, devices added by address, and trusted ones
    /// (offline ones last).
    pub fn devices(&self) -> Vec<Device> {
        let trust = self.inner.trust.lock().unwrap().clone();
        let mut map: HashMap<DeviceId, Device> = HashMap::new();
        let mut add = |s: &Seen| {
            let t = trust.get(&s.id);
            let d = map.entry(s.id).or_insert_with(|| Device {
                id: s.id,
                name: t.map(|t| t.name.clone()).unwrap_or_else(|| s.name.clone()),
                kind: s.kind,
                addrs: Vec::new(),
                online: true,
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
            add(s);
        }
        for s in self.inner.manual.lock().unwrap().values() {
            add(s);
        }
        for t in &trust.devices {
            map.entry(t.id).or_insert_with(|| Device { id: t.id, name: t.name.clone(), kind: t.kind, addrs: t.last_addr.into_iter().collect(), online: false, trusted: true });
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
    }

    /// Sends files and folders. Returns at once; progress arrives as [`Event::Transfer`].
    pub fn send(&self, to: Target, paths: Vec<PathBuf>) -> TransferId {
        self.send_with(to, paths, None)
    }

    /// Sends to the device whose receive-once code was read: it takes these without asking,
    /// whatever it's set to receive.
    pub fn send_invited(&self, link: &Link, paths: Vec<PathBuf>) -> TransferId {
        self.send_with(Target::Pinned { id: link.id, addrs: link.addrs.clone() }, paths, Some(link.secret))
    }

    fn send_with(&self, to: Target, paths: Vec<PathBuf>, claim: Option<Secret>) -> TransferId {
        let id = self.inner.next_id();
        let (cancel, cancel_rx) = watch::channel(false);
        self.inner.transfers.lock().unwrap().insert(id, Ctl { cancel, decide: None, retry: Some(Retry::Files(to.clone(), paths.clone(), claim)) });
        self.rt.spawn(send_task(self.inner.clone(), id, to, paths, claim, cancel_rx));
        id
    }

    /// Sends a web page for the other device to open. It must be one of this person's own
    /// devices: others turn links down. Progress arrives as [`Event::Transfer`], with
    /// [`TransferInfo::link`] set.
    pub fn send_link(&self, to: Target, url: String) -> TransferId {
        let id = self.inner.next_id();
        let (cancel, cancel_rx) = watch::channel(false);
        self.inner.transfers.lock().unwrap().insert(id, Ctl { cancel, decide: None, retry: Some(Retry::Link(to.clone(), url.clone())) });
        self.rt.spawn(link_task(self.inner.clone(), id, to, url, cancel_rx));
        id
    }

    /// Sends the same thing again after a failure.
    pub fn retry(&self, id: TransferId) -> Option<TransferId> {
        let retry = self.inner.transfers.lock().unwrap().get(&id)?.retry.clone()?;
        Some(match retry {
            Retry::Files(to, paths, claim) => self.send_with(to, paths, claim),
            Retry::Link(to, url) => self.send_link(to, url),
        })
    }

    /// A Zipp code for this device to show (as a QR code), replacing any of the same kind. It
    /// works until the returned time, or until it's used.
    pub fn show_code(&self, purpose: Purpose) -> (Link, Instant) {
        let (secret, expires) = self.inner.tickets.lock().unwrap().issue(purpose);
        let port = self.port();
        let addrs = lan_ips().into_iter().map(|ip| SocketAddr::new(ip, port)).collect();
        (Link { purpose, id: self.id(), secret, addrs, name: self.name() }, expires)
    }

    /// The code is off the screen: nobody can use it now.
    pub fn hide_code(&self, purpose: Purpose) {
        self.inner.tickets.lock().unwrap().withdraw(purpose);
    }

    /// Uses another device's pairing code: each becomes one of the other's own devices. The
    /// answer arrives as [`Event::Paired`].
    pub fn pair(&self, link: Link) {
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            let result = pair_with(&inner, &link).await;
            inner.sink.event(Event::Paired(result));
        });
    }

    /// Shares files as a link any browser on the network can open, in place of anything shared
    /// before. Walks folders, so it can take a moment for big ones.
    pub fn share(&self, paths: &[PathBuf]) -> Result<ShareInfo, String> {
        let s = Arc::new(Share::build(paths, self.name()).map_err(|e| e.to_string())?);
        let ip = lan_ips().into_iter().next().ok_or("This device isn't on a network")?;
        let port = self.port();
        let host = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
        let info =
            ShareInfo { url: format!("http://{host}:{port}/{}", s.token), title: s.title.clone(), files: s.files(), bytes: s.bytes, previews: crate::share::Previews::of(&s) };
        let _guard = self.rt.enter();
        s.prepare();
        *self.inner.share.lock().unwrap() = Some(s);
        Ok(info)
    }

    /// The link stops working. Downloads already under way are cut off.
    pub fn stop_sharing(&self) {
        self.inner.share.lock().unwrap().take();
    }

    /// Accepts or declines an incoming request.
    pub fn respond(&self, id: TransferId, accept: bool) {
        self.answer(id, if accept { Answer::Accept } else { Answer::Decline });
    }

    /// Accepts an incoming request and marks the sender as one of this person's own devices, so
    /// from now on it sends without asking. The person should first check that the sender shows
    /// the same [`IncomingRequest::code`]: that proves nothing sits in between.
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
        self.rt.spawn(async move {
            let result = async {
                let mut c = connect(&inner, &Target::Address(address.clone())).await?;
                let _ = c.out.w.shutdown_ok().await;
                Ok::<_, String>(c.peer.id)
            }
            .await;
            inner.sink.event(Event::Probed { address, result });
        });
    }

    pub fn trusted(&self) -> Vec<TrustedDevice> {
        self.inner.trust.lock().unwrap().devices.clone()
    }

    /// Stops treating a device as one of this person's own. It can still ask to send, like any
    /// other device.
    pub fn forget(&self, id: DeviceId) {
        let removed = self.inner.trust.lock().unwrap().remove(&id);
        if removed {
            self.inner.save_trust();
            self.inner.sink.event(Event::TrustChanged);
            self.inner.sink.event(Event::DevicesChanged);
        }
    }

    pub fn history(&self) -> Vec<HistoryEntry> {
        self.inner.history.lock().unwrap().entries.clone()
    }

    pub fn clear_history(&self) {
        self.inner.history.lock().unwrap().entries.clear();
        let _ = std::fs::remove_file(self.inner.data_dir.join("history.json"));
        self.inner.sink.event(Event::HistoryChanged);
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
        self.save_trust();
        self.sink.event(Event::TrustChanged);
        self.sink.event(Event::DevicesChanged);
    }

    fn save_trust(&self) {
        let t = self.trust.lock().unwrap().clone();
        let _ = store::save(&self.data_dir.join("trusted.json"), &t);
    }

    /// Keeps (or puts back) an interrupted transfer for another attempt.
    fn keep_partial(&self, p: resume::Partial) {
        let gone = {
            let mut s = self.partials.lock().unwrap();
            let gone = s.put(p);
            let _ = store::save(&self.data_dir.join("partials.json"), &*s);
            gone
        };
        gone.iter().for_each(resume::discard);
    }

    /// Notes how much of a running transfer is on disk, so a crash or a flat battery doesn't
    /// lose track of it.
    fn checkpoint_partial(&self, p: &resume::Partial, held: &[u64]) {
        let mut s = self.partials.lock().unwrap();
        if s.checkpoint(p, held, store::now_secs()) {
            let _ = store::save(&self.data_dir.join("partials.json"), &*s);
        }
    }

    /// A transfer finished, or its data was deleted: nothing left to pick up.
    fn forget_partial(&self, p: &resume::Partial) {
        let mut s = self.partials.lock().unwrap();
        if s.remove(p) {
            let _ = store::save(&self.data_dir.join("partials.json"), &*s);
        }
    }

    /// Out-of-date records were taken out: save the store without them.
    fn save_partials(&self) {
        let s = self.partials.lock().unwrap().clone();
        let _ = store::save(&self.data_dir.join("partials.json"), &s);
    }

    fn record(&self, e: HistoryEntry) {
        if !self.settings.lock().unwrap().keep_history {
            return;
        }
        let h = {
            let mut h = self.history.lock().unwrap();
            h.push(e);
            h.clone()
        };
        let _ = store::save(&self.data_dir.join("history.json"), &h);
        self.sink.event(Event::HistoryChanged);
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

    fn finish(&self, id: TransferId) {
        // Keep the entry (for retry) but mark it finished by dropping the cancel receiver side:
        // replacing the sender closes it.
        if let Some(c) = self.transfers.lock().unwrap().get_mut(&id) {
            let (tx, _) = watch::channel(true);
            c.cancel = tx;
            c.decide = None;
        }
    }
}

type TlsStream<S> = tokio_rustls::TlsStream<S>;
type Writer = tokio::io::WriteHalf<TlsStream<TcpStream>>;

/// An authenticated connection after the Hello exchange.
struct Conn {
    peer: Peer,
    addr: SocketAddr,
    code: Option<String>,
    out: Out<Writer>,
    incoming: mpsc::Receiver<io::Result<Frame>>,
}

async fn expect_hello(incoming: &mut mpsc::Receiver<io::Result<Frame>>) -> Result<Hello, String> {
    match timeout(HANDSHAKE, incoming.recv()).await {
        Ok(Some(Ok(Frame::Msg(Msg::Hello(h))))) if h.version == crate::PROTOCOL_VERSION => Ok(h),
        Ok(Some(Ok(Frame::Msg(Msg::Hello(h))))) => Err(format!("The other device uses a different version of Zipp (protocol {})", h.version)),
        Ok(Some(Err(e))) => Err(e.to_string()),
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
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host(with_port).await.map_err(|e| format!("Couldn't find {text}: {e}"))?.collect();
            if addrs.is_empty() {
                return Err(format!("Couldn't find {text}"));
            }
            Ok((addrs, None))
        }
    }
}

/// Connects, does the TLS handshake (pinning the expected ID) and exchanges Hellos.
async fn connect(inner: &Arc<Inner>, to: &Target) -> Result<Conn, String> {
    let (addrs, expect) = resolve(inner, to).await?;
    let cfg = tls::client_config(&inner.identity, expect).map_err(|e| e.to_string())?;
    let connector = tokio_rustls::TlsConnector::from(cfg);
    let mut last = String::from("Couldn't connect");
    for addr in addrs {
        let tcp = match timeout(CONNECT, TcpStream::connect(addr)).await {
            Ok(Ok(t)) => t,
            // The device is there but nothing listens: Zipp isn't running on it, or (on a phone)
            // isn't on screen.
            Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {
                last = format!("Zipp isn't open on the other device ({addr}). A phone receives only while Zipp is on screen.");
                continue;
            }
            Ok(Err(e)) => {
                last = format!("Couldn't connect to {addr}: {e}");
                continue;
            }
            Err(_) => {
                last = format!("{addr} didn't answer");
                continue;
            }
        };
        tune(&tcp);
        let tls = match timeout(HANDSHAKE, connector.connect(tls::server_name(), tcp)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                last = if e.to_string().contains("ApplicationVerificationFailure") {
                    format!("The device at {addr} isn't the one expected. It may be a different device using the same address.")
                } else {
                    format!("Secure connection to {addr} failed: {e}")
                };
                continue;
            }
            Err(_) => {
                last = format!("{addr} didn't complete the secure handshake");
                continue;
            }
        };
        let (_, conn) = tls.get_ref();
        let Some(peer_id) = tls::peer_id(conn) else { continue };
        if peer_id == inner.identity.id {
            last = "That address is this device".into();
            continue;
        }
        let code = tls::pairing_code(&**conn);
        let (mut out, mut incoming) = split(inner, TlsStream::Client(tls));
        out.send(&Msg::Hello(inner.hello())).await.map_err(|e| e.to_string())?;
        let hello = expect_hello(&mut incoming).await?;
        let peer = Peer { id: peer_id, name: hello.name.clone(), kind: hello.kind };
        let reach = SocketAddr::new(addr.ip(), addr.port());
        inner.note_address(&peer, reach);
        if matches!(to, Target::Address(_)) {
            inner.manual.lock().unwrap().insert(peer.id, Seen { id: peer.id, name: peer.name.clone(), kind: peer.kind, addrs: vec![reach] });
            inner.sink.event(Event::DevicesChanged);
        }
        return Ok(Conn { peer, addr: reach, code, out, incoming });
    }
    Err(last)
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
                    let sink = inner.clone();
                    crate::share::serve(tcp, share, move |count| sink.sink.event(Event::Downloaded { count })).await;
                    return;
                }
                Ok(Ok(1)) => {}
                _ => return,
            }
            let conn = async {
                let acceptor = tokio_rustls::TlsAcceptor::from(inner.server_cfg.clone());
                let tls = timeout(HANDSHAKE, acceptor.accept(tcp)).await.ok()?.ok()?;
                let (_, c) = tls.get_ref();
                let peer_id = tls::peer_id(c)?;
                let code = tls::pairing_code(&**c);
                let (mut out, mut incoming) = split(&inner, TlsStream::Server(tls));
                let hello = expect_hello(&mut incoming).await.ok()?;
                out.send(&Msg::Hello(inner.hello())).await.ok()?;
                let peer = Peer { id: peer_id, name: hello.name.clone(), kind: hello.kind };
                Some(Conn { peer, addr: SocketAddr::new(addr.ip(), hello.port), code, out, incoming })
            }
            .await;
            drop(permit);
            if let Some(c) = conn {
                serve(inner, c).await;
            }
        });
    }
}

async fn serve(inner: Arc<Inner>, mut c: Conn) {
    if inner.trust.lock().unwrap().get(&c.peer.id).is_some() {
        inner.note_address(&c.peer, c.addr);
    }
    let first = match timeout(Duration::from_secs(30), c.incoming.recv()).await {
        Ok(Some(Ok(Frame::Msg(m)))) => m,
        _ => return, // a probe, or nothing useful
    };
    match first {
        Msg::Offer(o) => receive(inner, c, o, None).await,
        Msg::Link { url } => receive_link(inner, c, url).await,
        Msg::Claim { purpose, secret } => {
            let purpose = Purpose::from_code(purpose);
            let claimed = match purpose {
                Some(p) => inner.tickets.lock().unwrap().claim(p, &secret, c.peer.id),
                None => Claimed::No,
            };
            match purpose {
                Some(Purpose::Pair) if claimed != Claimed::No => {
                    inner.make_mine(&c.peer, c.addr);
                    if c.out.send(&Msg::PairAccept).await.is_ok() {
                        inner.sink.event(Event::CodeUsed { purpose: Purpose::Pair, peer: c.peer.clone() });
                    }
                    let _ = c.out.w.shutdown_ok().await;
                }
                Some(Purpose::Once) => {
                    let offer = match timeout(Duration::from_secs(30), c.incoming.recv()).await {
                        Ok(Some(Ok(Frame::Msg(Msg::Offer(o))))) => o,
                        _ => return,
                    };
                    if claimed == Claimed::Fresh {
                        inner.sink.event(Event::CodeUsed { purpose: Purpose::Once, peer: c.peer.clone() });
                    }
                    // A code that's expired or used only loses its pass: the offer is asked about
                    // like any other.
                    let pass = (claimed != Claimed::No).then(|| Secret::try_from(secret.as_slice()).ok()).flatten();
                    receive(inner, c, offer, pass).await;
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
async fn pair_with(inner: &Arc<Inner>, link: &Link) -> Result<Peer, String> {
    if link.id == inner.identity.id {
        return Err("That's this device's own code".into());
    }
    let mut c = connect(inner, &Target::Pinned { id: link.id, addrs: link.addrs.clone() }).await?;
    c.out.send(&Msg::Claim { purpose: Purpose::Pair.code(), secret: link.secret.to_vec() }).await.map_err(|e| transfer::connection_lost(&e))?;
    let answer = timeout(HANDSHAKE, c.incoming.recv()).await;
    let _ = c.out.w.shutdown_ok().await;
    match answer {
        Ok(Some(Ok(Frame::Msg(Msg::PairAccept)))) => {
            inner.make_mine(&c.peer, c.addr);
            Ok(c.peer)
        }
        Ok(Some(Ok(Frame::Msg(Msg::PairDecline)))) => Err("That code has expired or was already used. Show a new one and scan it again".into()),
        _ => Err("The other device didn't answer".into()),
    }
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
        skipped: 0,
        code: None,
        link: None,
    }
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
            i.rate = rate;
            i.eta_secs = (rate > 1.0).then(|| (i.total.saturating_sub(i.done) as f64 / rate).ceil() as u64);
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
    let (outcome, ok) = outcome_text(&i.state);
    if let Some(p) = &i.peer {
        inner.record(HistoryEntry {
            when: store::now_secs(),
            direction: i.direction,
            peer_name: p.name.clone(),
            peer: p.id,
            title: i.title.clone(),
            files: i.files,
            bytes: if ok { i.total } else { i.done },
            outcome,
            ok,
            saved_to: i.saved_to.first().and_then(|p| p.parent().map(|d| d.to_path_buf())),
            items: i.saved_to.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).collect(),
            link: i.link.clone(),
        });
    }
    inner.finish(i.id);
    inner.sink.event(Event::Transfer(i));
}

async fn send_task(inner: Arc<Inner>, id: TransferId, to: Target, paths: Vec<PathBuf>, claim: Option<Secret>, mut cancel: watch::Receiver<bool>) {
    let known_peer = match &to {
        Target::Device(d) | Target::Pinned { id: d, .. } => inner.devices_peer(d),
        Target::Address(_) => None,
    };
    let title0 = paths.first().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut i = info(id, Direction::Sent, known_peer, title0, 0, 0, TransferState::Preparing);
    inner.sink.event(Event::Transfer(i.clone()));

    // Walk folders off the async thread.
    let built = tokio::task::spawn_blocking(move || Outgoing::build(&paths)).await;
    let outgoing = match built {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return conclude(&inner, i, TransferState::Failed(format!("Couldn't read what you picked: {e}")), None),
        Err(e) => return conclude(&inner, i, TransferState::Failed(e.to_string()), None),
    };
    i.title = manifest::title(&outgoing.entries);
    (i.photos, i.videos) = media_counts(&outgoing.entries);
    i.files = outgoing.entries.iter().filter(|e| e.kind == crate::proto::EntryKind::File).count() as u64;
    i.total = outgoing.total_bytes();
    i.skipped = outgoing.skipped.len();
    if *cancel.borrow() {
        return conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None);
    }

    let mut retries = 0;
    loop {
        let (why, stats) = match send_attempt(&inner, &mut i, &to, &outgoing, claim, &mut cancel).await {
            Attempt::Over(state, stats) => return conclude(&inner, i, state, stats.as_deref()),
            Attempt::Lost { why, stats } => (why, stats),
        };
        // A first attempt that never got going is just a failure (a wrong address, a device
        // that's off). Once the other side has accepted and data is flowing (`stats` exists
        // from then on), a dead line is worth riding out: Wi-Fi roaming, a router restarting,
        // the other laptop waking up.
        let started = retries > 0 || stats.is_some();
        if !started || retries >= RECONNECT_DELAYS.len() || inner.closing.load(Ordering::Relaxed) {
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
        inner.sink.event(Event::Transfer(i.clone()));
        tokio::select! {
            _ = tokio::time::sleep(RECONNECT_DELAYS[retries]) => {}
            _ = cancel.changed() => return conclude(&inner, i, TransferState::Cancelled { by_peer: false }, None),
        }
        retries += 1;
    }
}

/// How one attempt at a send ended.
enum Attempt {
    /// For good, one way or another.
    Over(TransferState, Option<Arc<Stats>>),
    /// The network let it down; another attempt may get through.
    Lost { why: String, stats: Option<Arc<Stats>> },
}

/// Connects, offers, waits for an answer and sends: one attempt.
async fn send_attempt(inner: &Arc<Inner>, i: &mut TransferInfo, to: &Target, outgoing: &Outgoing, claim: Option<Secret>, cancel: &mut watch::Receiver<bool>) -> Attempt {
    i.state = TransferState::Connecting;
    inner.sink.event(Event::Transfer(i.clone()));
    let mut c = tokio::select! {
        c = connect(inner, to) => match c {
            Ok(c) => c,
            Err(e) => return Attempt::Lost { why: e, stats: None },
        },
        _ = cancel.changed() => return Attempt::Over(TransferState::Cancelled { by_peer: false }, None),
    };
    i.peer = Some(c.peer.clone());
    i.code = c.code.clone();

    let mut transfer = [0u8; 16];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut transfer);
    // The receive-once code read off the other device, first: it lets this in without asking.
    if let Some(secret) = claim
        && let Err(e) = c.out.send(&Msg::Claim { purpose: Purpose::Once.code(), secret: secret.to_vec() }).await
    {
        return Attempt::Lost { why: transfer::connection_lost(&e), stats: None };
    }
    let offer = Offer { transfer, entries: outgoing.entries.clone() };
    if let Err(e) = c.out.send(&Msg::Offer(offer.clone())).await {
        return Attempt::Lost { why: transfer::connection_lost(&e), stats: None };
    }
    i.state = TransferState::Waiting;
    inner.sink.event(Event::Transfer(i.clone()));

    let answer = tokio::select! {
        biased;
        _ = cancel.changed() => {
            let _ = c.out.send(&Msg::Cancel).await;
            return Attempt::Over(TransferState::Cancelled { by_peer: false }, None);
        }
        a = c.incoming.recv() => a,
    };
    let resume = match answer {
        Some(Ok(Frame::Msg(Msg::Accept { resume }))) => resume,
        Some(Ok(Frame::Msg(Msg::Decline(r)))) => return Attempt::Over(TransferState::Declined(r), None),
        Some(Ok(Frame::Msg(Msg::Cancel))) => return Attempt::Over(TransferState::Cancelled { by_peer: true }, None),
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
    i.done = offsets.iter().sum::<u64>().min(i.total);
    inner.sink.event(Event::Transfer(i.clone()));
    let stats = Arc::new(Stats::default());
    stats.bytes.store(offsets.iter().sum(), Ordering::Relaxed);
    let ticker = spawn_ticker(inner.clone(), i.clone(), stats.clone());
    let r = transfer::send_files(&mut c.out, &mut c.incoming, jobs, &stats, inner.pool.clone(), &inner.closing, cancel).await;
    ticker.abort();
    let _ = c.out.w.shutdown_ok().await;
    let moved = stats.bytes.load(Ordering::Relaxed) > 0;
    match r {
        Ok(()) => Attempt::Over(TransferState::Done, Some(stats)),
        Err(f @ Failure::Connection(_)) => Attempt::Lost { why: f.to_string(), stats: Some(stats) },
        // Zipp was closed over there: no use calling back now, but the receiver kept what it got.
        Err(f @ Failure::PeerAborted(crate::proto::AbortReason::Closing, _)) if moved => {
            Attempt::Over(TransferState::Failed(format!("{f}. Retrying picks up where it stopped")), Some(stats))
        }
        Err(f) => Attempt::Over(state_of(f), Some(stats)),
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
        seen.get(id).or_else(|| manual.get(id)).map(|s| Peer { id: s.id, name: s.name.clone(), kind: s.kind })
    }
}

/// Decrements the pending-request count when dropped.
struct PendingSlot<'a>(&'a AtomicUsize);
impl Drop for PendingSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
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

/// `pass`: the secret of a receive-once code this device showed and the sender read, which lets it
/// in without asking.
async fn receive(inner: Arc<Inner>, mut c: Conn, offer: Offer, pass: Option<Secret>) {
    let mode = inner.settings.lock().unwrap().receive_mode;
    let trusted = inner.trust.lock().unwrap().get(&c.peer.id).cloned();
    let decline = |r| Msg::Decline(r);
    if mode == ReceiveMode::Off && pass.is_none() {
        let _ = c.out.send(&decline(DeclineReason::Declined)).await;
        return;
    }
    if mode == ReceiveMode::MineOnly && trusted.is_none() && pass.is_none() {
        let _ = c.out.send(&decline(DeclineReason::NotPaired)).await;
        return;
    }
    let dest = inner.download_dir();
    let id = inner.next_id();
    let mut i = info(id, Direction::Received, Some(c.peer.clone()), manifest::title(&offer.entries), offer.file_count() as u64, offer.total_bytes(), TransferState::Waiting);
    (i.photos, i.videos) = media_counts(&offer.entries);

    // The same files from the same device, interrupted earlier: carry on from what's on disk.
    // The same names with different contents: they changed since, so what's kept is out of date.
    let fingerprint = resume::fingerprint(&c.peer.id, &offer.entries);
    let shape = resume::shape(&c.peer.id, &offer.entries);
    let (kept, outdated) = {
        let mut s = inner.partials.lock().unwrap();
        let kept = s.claim(&c.peer.id, &fingerprint);
        (kept, s.take_outdated(&c.peer.id, &shape))
    };
    // When it was last written to, for picking up again without asking (below).
    let kept_when = kept.as_ref().map(|p| p.when);
    if !outdated.is_empty() {
        inner.save_partials();
    }
    let o = offer.clone();
    let d = dest.clone();
    let inn = inner.clone();
    let plan = tokio::task::spawn_blocking(move || {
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
        std::fs::create_dir_all(&d).map_err(|e| PlanError::Folder(e.to_string()))?;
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
    let record = |held: Vec<u64>, active: bool| resume::Partial {
        peer: c.peer.id,
        fingerprint: fingerprint.clone(),
        shape: shape.clone(),
        plan: (*plan).clone(),
        held,
        when: store::now_secs(),
        active,
    };
    // Hands the kept data back, as it was, when this attempt ends before anything is written.
    let shelve = |inner: &Inner| {
        if resume_from > 0 {
            inner.partials.lock().unwrap().release(&record(held.clone(), false));
        }
    };
    if let Some(free) = crate::fsx::free_space(&dest)
        && free < plan.total_bytes.saturating_sub(resume_from).saturating_add(SPACE_MARGIN)
    {
        shelve(&inner);
        let _ = c.out.send(&decline(DeclineReason::NoSpace)).await;
        return conclude(&inner, i, TransferState::Failed(format!("{} tried to send {}, but there isn't enough free space", c.peer.name, human_bytes(plan.total_bytes))), None);
    }
    i.title = manifest::title_of(&plan.tops.iter().map(|t| t.name.clone()).collect::<Vec<_>>());

    let (cancel_tx, mut cancel) = watch::channel(false);
    let (decide_tx, decide_rx) = oneshot::channel();
    // Accepted without asking: from one of this person's own devices, or carrying on with files
    // this device already said yes to from this same device, interrupted a few minutes ago.
    let resumes_recent = resume_from > 0 && kept_when.is_some_and(|w| store::now_secs() - w <= AUTO_RESUME_SECS);
    let auto = trusted.is_some() || resumes_recent || pass.is_some();
    if !auto && inner.pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING {
        inner.pending.fetch_sub(1, Ordering::Relaxed);
        shelve(&inner);
        let _ = c.out.send(&decline(DeclineReason::Busy)).await;
        return;
    }
    let _slot = (!auto).then(|| PendingSlot(&inner.pending));
    inner.transfers.lock().unwrap().insert(id, Ctl { cancel: cancel_tx, decide: Some(decide_tx), retry: None });
    inner.sink.event(Event::Transfer(i.clone()));

    let accepted = if auto {
        true
    } else {
        // The names things will be saved under: cleaned, and numbered if taken.
        let names = plan.tops.iter().take(5).map(|t| t.name.clone()).collect();
        inner.sink.event(Event::Incoming(IncomingRequest {
            id,
            peer: c.peer.clone(),
            trusted: trusted.is_some(),
            title: i.title.clone(),
            files: plan.file_count as u64,
            bytes: plan.total_bytes,
            resume_from,
            names,
            code: c.code.clone().unwrap_or_default(),
        }));
        let decision = tokio::select! {
            d = decide_rx => d.unwrap_or(Answer::Decline),
            _ = tokio::time::sleep(DECISION) => {
                inner.sink.event(Event::IncomingWithdrawn(id));
                shelve(&inner);
                let _ = c.out.send(&decline(DeclineReason::Timeout)).await;
                return conclude(&inner, i, TransferState::Declined(DeclineReason::Timeout), None);
            }
            m = c.incoming.recv() => {
                // The sender gave up (or broke the protocol) before we answered.
                inner.sink.event(Event::IncomingWithdrawn(id));
                shelve(&inner);
                let by_peer = matches!(m, Some(Ok(Frame::Msg(Msg::Cancel))));
                return conclude(&inner, i, if by_peer { TransferState::Cancelled { by_peer: true } } else { TransferState::Failed("The sender disconnected".into()) }, None);
            }
        };
        if decision == Answer::AcceptMine && c.code.is_some() {
            inner.make_mine(&c.peer, c.addr);
        }
        decision != Answer::Decline
    };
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
    let r = transfer::receive_files(&mut c.out, &mut c.incoming, plan.clone(), offer.entries, stats.clone(), inner.pool.clone(), held.clone(), &mut cancel).await;
    ticker.abort();
    lander.abort();
    checkpoints.abort();
    inner.forget_partial(&running);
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
    use super::human_bytes;

    #[test]
    fn bytes_read_well() {
        assert_eq!(human_bytes(0), "0 bytes");
        assert_eq!(human_bytes(1), "1 byte");
        assert_eq!(human_bytes(1500), "1.50 KB");
        assert_eq!(human_bytes(10_000_000_000), "10.0 GB");
        assert_eq!(human_bytes(123_456_789), "123 MB");
    }
}
