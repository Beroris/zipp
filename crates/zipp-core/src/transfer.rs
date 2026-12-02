//! Moving file contents, with bounded memory.
//!
//! Each side runs the disk on its own thread and the network on the async runtime, joined by a
//! channel of at most [`QUEUE`] chunks of [`DATA_CHUNK`] bytes. Buffers go back to a small
//! [`Pool`] once written, so a 10 GB file is streamed through about the same couple of MB as a
//! 10 KB one, with no allocation per chunk.
//!
//! Integrity: the sender hashes each file as it reads it and sends the SHA-256 after the data;
//! the receiver hashes what it writes and compares before keeping the file. TLS already
//! protects the bytes in transit, so this catches what TLS can't: a file changing while it's
//! read, a disk error, a bug.

use crate::manifest::{self, Plan};
use crate::proto::{self, AbortReason, DATA_CHUNK, Entry, EntryKind, Msg};
use crate::wire;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

/// Chunks queued between disk and network, per transfer.
pub const QUEUE: usize = 4;
/// How often the receiver reports what it has written.
const PROGRESS_EVERY: Duration = Duration::from_millis(200);

#[derive(Default)]
pub struct Stats {
    /// Bytes safely written by the receiver (as the receiver reports them, on the sending side).
    pub bytes: AtomicU64,
    pub files: AtomicU64,
    /// Received files that have passed their check, by entry index, not yet reported.
    pub landed: Mutex<Vec<u32>>,
}

/// Reusable data buffers.
#[derive(Default)]
pub struct Pool {
    free: Mutex<Vec<Vec<u8>>>,
}

impl Pool {
    pub fn get(&self) -> Vec<u8> {
        self.free.lock().unwrap().pop().unwrap_or_else(|| Vec::with_capacity(DATA_CHUNK))
    }
    pub fn put(&self, mut buf: Vec<u8>) {
        let mut free = self.free.lock().unwrap();
        if free.len() < QUEUE * 2 + 4 && buf.capacity() <= proto::MAX_DATA as usize {
            buf.clear();
            free.push(buf);
        }
    }
}

pub enum Frame {
    Msg(Msg),
    Data(Vec<u8>),
}

/// Reads frames off the connection on their own task, so the other side's messages (cancel,
/// progress) are seen even while this side is busy writing.
pub fn spawn_reader<R>(mut r: R, pool: Arc<Pool>) -> mpsc::Receiver<io::Result<Frame>>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let (tx, rx) = mpsc::channel(QUEUE);
    tokio::spawn(async move {
        let mut scratch = Vec::new();
        loop {
            let frame = async {
                let (kind, len) = wire::read_header(&mut r).await?;
                let max = proto::max_len(kind);
                if len > max {
                    return Err(wire::WireError::TooLong { kind, len, max }.into());
                }
                if kind == proto::kind::DATA {
                    let mut buf = pool.get();
                    wire::read_payload(&mut r, len, &mut buf).await?;
                    Ok(Frame::Data(buf))
                } else {
                    wire::read_payload(&mut r, len, &mut scratch).await?;
                    Ok(Frame::Msg(Msg::decode(kind, &scratch)?))
                }
            }
            .await;
            let stop = frame.is_err();
            if tx.send(frame).await.is_err() || stop {
                break;
            }
        }
    });
    rx
}

/// The writing half of a connection.
pub struct Out<W> {
    pub w: W,
    scratch: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> Out<W> {
    pub fn new(w: W) -> Self {
        Out { w, scratch: Vec::with_capacity(256) }
    }
    pub async fn msg(&mut self, m: &Msg) -> io::Result<()> {
        self.scratch.clear();
        m.encode(&mut self.scratch);
        wire::write_frame(&mut self.w, m.kind(), &self.scratch).await
    }
    pub async fn send(&mut self, m: &Msg) -> io::Result<()> {
        self.msg(m).await?;
        self.w.flush().await
    }
    async fn data(&mut self, bytes: &[u8]) -> io::Result<()> {
        wire::write_frame(&mut self.w, proto::kind::DATA, bytes).await
    }
}

#[derive(Debug)]
pub enum Failure {
    Cancelled {
        by_peer: bool,
    },
    /// The other side stopped the transfer, saying why.
    PeerAborted(AbortReason, String),
    /// This side stopped it.
    Local(AbortReason, String),
    /// The connection broke.
    Connection(io::Error),
    /// The peer broke the protocol.
    Protocol(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Cancelled { by_peer: true } => f.write_str("Cancelled by the other device"),
            Failure::Cancelled { by_peer: false } => f.write_str("Cancelled"),
            Failure::PeerAborted(r, d) | Failure::Local(r, d) => {
                let what = match r {
                    AbortReason::DiskFull => "Not enough space on the receiving device",
                    AbortReason::WriteFailed => "Couldn't save the file",
                    AbortReason::ReadFailed => "Couldn't read the file",
                    AbortReason::IntegrityFailed => "A file didn't arrive intact",
                    AbortReason::Protocol => "The other device sent something unexpected",
                    AbortReason::Other => "The transfer stopped",
                    AbortReason::Closing => "Zipp was closed on the other device",
                };
                if d.is_empty() { f.write_str(what) } else { write!(f, "{what}: {d}") }
            }
            Failure::Connection(e) => f.write_str(&connection_lost(e)),
            Failure::Protocol(d) => write!(f, "The other device sent something unexpected ({d})"),
        }
    }
}

/// A dropped connection, in words. The usual ways a line goes dead (the other device left the
/// network, slept or crashed) all mean the same to a person, so the OS's wording is kept only
/// for anything unusual.
pub fn connection_lost(e: &io::Error) -> String {
    use io::ErrorKind::*;
    match e.kind() {
        TimedOut => "The connection timed out".into(),
        ConnectionReset | ConnectionAborted | UnexpectedEof | BrokenPipe | NotConnected => "Connection lost".into(),
        _ => format!("Connection lost ({e})"),
    }
}

/// What to tell the other side when this one stops: cancelling, or just closing (after which
/// the transfer can carry on another time).
fn stop_msg(quitting: bool) -> Msg {
    if quitting { Msg::Abort { reason: AbortReason::Closing, detail: String::new() } } else { Msg::Cancel }
}

fn peer_message(m: Msg) -> Failure {
    match m {
        Msg::Cancel => Failure::Cancelled { by_peer: true },
        Msg::Abort { reason, detail } => Failure::PeerAborted(reason, detail),
        other => Failure::Protocol(format!("unexpected message {}", other.kind())),
    }
}

/// After a write fails, the reason is often already waiting in the reader (the peer said
/// "cancel" and hung up). Prefer that over a bare "connection reset".
async fn explain(incoming: &mut mpsc::Receiver<io::Result<Frame>>, e: io::Error) -> Failure {
    let deadline = tokio::time::sleep(Duration::from_millis(300));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return Failure::Connection(e),
            f = incoming.recv() => match f {
                Some(Ok(Frame::Msg(m @ (Msg::Cancel | Msg::Abort { .. })))) => return peer_message(m),
                Some(Ok(_)) => continue,
                _ => return Failure::Connection(e),
            }
        }
    }
}

async fn cancelled(cancel: &mut watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            // The controller is gone; never resolves.
            std::future::pending::<()>().await;
        }
    }
}

pub struct FileJob {
    pub index: u32,
    pub path: PathBuf,
    pub size: u64,
    pub offset: u64,
}

enum ReadEvt {
    Start { index: u32, offset: u64 },
    Chunk(Vec<u8>),
    End([u8; 32]),
    Failed(String),
}

fn open_for_reading(path: &PathBuf) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_SEQUENTIAL_SCAN: lets the cache manager read ahead aggressively and drop
        // pages behind us, so a big transfer doesn't push everything else out of the cache.
        o.custom_flags(0x0800_0000);
        // Let other programs keep reading and writing the file while it's being sent.
        o.share_mode(0x1 | 0x2 | 0x4);
    }
    o.open(path)
}

fn read_full(f: &mut std::fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn read_files(jobs: Vec<FileJob>, tx: mpsc::Sender<ReadEvt>, pool: Arc<Pool>) {
    for job in jobs {
        let fail = |msg: String| {
            let _ = tx.blocking_send(ReadEvt::Failed(msg));
        };
        let name = job.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut f = match open_for_reading(&job.path) {
            Ok(f) => f,
            Err(e) => return fail(format!("{name}: {e}")),
        };
        if tx.blocking_send(ReadEvt::Start { index: job.index, offset: job.offset }).is_err() {
            return;
        }
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        // Resuming: hash the part the receiver already holds, from our copy. The receiver
        // checked its part the same way, so the final hashes still cover the whole file.
        let mut skip = job.offset;
        let mut scratch = pool.get();
        while skip > 0 {
            let want = skip.min(DATA_CHUNK as u64) as usize;
            scratch.resize(want, 0);
            match read_full(&mut f, &mut scratch) {
                Ok(n) if n == want => hash.update(&scratch),
                Ok(_) => return fail(format!("{name} got shorter while it was being sent")),
                Err(e) => return fail(format!("{name}: {e}")),
            }
            skip -= want as u64;
        }
        pool.put(scratch);
        let mut left = job.size - job.offset;
        while left > 0 {
            let want = left.min(DATA_CHUNK as u64) as usize;
            let mut buf = pool.get();
            buf.resize(want, 0);
            match read_full(&mut f, &mut buf) {
                Ok(n) if n == want => {}
                Ok(_) => return fail(format!("{name} got shorter while it was being sent")),
                Err(e) => return fail(format!("{name}: {e}")),
            }
            hash.update(&buf);
            left -= want as u64;
            if tx.blocking_send(ReadEvt::Chunk(buf)).is_err() {
                return;
            }
        }
        let mut sha = [0u8; 32];
        sha.copy_from_slice(hash.finish().as_ref());
        if tx.blocking_send(ReadEvt::End(sha)).is_err() {
            return;
        }
    }
}

/// Streams `jobs` (in entry order) and waits until the receiver confirms it has everything.
pub async fn send_files<W: AsyncWrite + Unpin>(
    out: &mut Out<W>,
    incoming: &mut mpsc::Receiver<io::Result<Frame>>,
    jobs: Vec<FileJob>,
    stats: &Stats,
    pool: Arc<Pool>,
    quitting: &AtomicBool,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), Failure> {
    let (tx, mut disk) = mpsc::channel(QUEUE);
    let p = pool.clone();
    let reader = std::thread::Builder::new().name("zipp-read".into()).spawn(move || read_files(jobs, tx, p)).map_err(|e| Failure::Local(AbortReason::Other, e.to_string()))?;

    let result: Result<(), Failure> = async {
        loop {
            tokio::select! {
                biased;
                _ = cancelled(cancel) => {
                    let _ = out.send(&stop_msg(quitting.load(Ordering::Relaxed))).await;
                    return Err(Failure::Cancelled { by_peer: false });
                }
                f = incoming.recv() => match f {
                    Some(Ok(Frame::Msg(Msg::Progress { bytes }))) => stats.bytes.store(bytes, Ordering::Relaxed),
                    Some(Ok(Frame::Msg(m))) => return Err(peer_message(m)),
                    Some(Ok(Frame::Data(_))) => return Err(Failure::Protocol("data from the receiver".into())),
                    Some(Err(e)) => return Err(Failure::Connection(e)),
                    None => return Err(Failure::Connection(io::ErrorKind::UnexpectedEof.into())),
                },
                evt = disk.recv() => {
                    let r = match evt {
                        Some(ReadEvt::Start { index, offset }) => out.msg(&Msg::FileStart { index, offset }).await,
                        Some(ReadEvt::Chunk(buf)) => {
                            let r = out.data(&buf).await;
                            pool.put(buf);
                            r
                        }
                        Some(ReadEvt::End(sha256)) => {
                            stats.files.fetch_add(1, Ordering::Relaxed);
                            out.msg(&Msg::FileEnd { sha256 }).await
                        }
                        Some(ReadEvt::Failed(why)) => {
                            let _ = out.send(&Msg::Abort { reason: AbortReason::ReadFailed, detail: why.clone() }).await;
                            return Err(Failure::Local(AbortReason::ReadFailed, why));
                        }
                        None => break,
                    };
                    if let Err(e) = r {
                        return Err(explain(incoming, e).await);
                    }
                }
            }
        }
        if let Err(e) = out.send(&Msg::Done).await {
            return Err(explain(incoming, e).await);
        }
        // The receiver verifies and moves everything into place, then says Complete.
        loop {
            tokio::select! {
                biased;
                _ = cancelled(cancel) => {
                    let _ = out.send(&stop_msg(quitting.load(Ordering::Relaxed))).await;
                    return Err(Failure::Cancelled { by_peer: false });
                }
                f = incoming.recv() => match f {
                    Some(Ok(Frame::Msg(Msg::Progress { bytes }))) => stats.bytes.store(bytes, Ordering::Relaxed),
                    Some(Ok(Frame::Msg(Msg::Complete))) => return Ok(()),
                    Some(Ok(Frame::Msg(m))) => return Err(peer_message(m)),
                    Some(Ok(Frame::Data(_))) => return Err(Failure::Protocol("data from the receiver".into())),
                    Some(Err(e)) => return Err(Failure::Connection(e)),
                    None => return Err(Failure::Connection(io::ErrorKind::UnexpectedEof.into())),
                },
            }
        }
    }
    .await;
    // Closing the channel stops the reader at its next chunk.
    drop(disk);
    let _ = tokio::task::spawn_blocking(move || reader.join()).await;
    result
}

enum WriteCmd {
    /// A file begins; `u64` is where (bytes already on disk from an earlier attempt).
    Start(u32, u64),
    Chunk(Vec<u8>),
    End([u8; 32]),
}

/// Bytes on disk for each entry of a transfer being received, kept up to date by the disk
/// thread, so an interrupted transfer knows where to pick up.
pub struct Held {
    bytes: Vec<AtomicU64>,
    /// Set when the app is quitting: its cancel isn't the person giving up on the files.
    quitting: Arc<AtomicBool>,
}

impl Held {
    pub fn new(initial: &[u64], quitting: Arc<AtomicBool>) -> Held {
        Held { bytes: initial.iter().map(|&n| AtomicU64::new(n)).collect(), quitting }
    }
    pub fn snapshot(&self) -> Vec<u64> {
        self.bytes.iter().map(|n| n.load(Ordering::Relaxed)).collect()
    }
    pub fn total(&self) -> u64 {
        self.bytes.iter().map(|n| n.load(Ordering::Relaxed)).sum()
    }
    fn set(&self, index: usize, n: u64) {
        if let Some(h) = self.bytes.get(index) {
            h.store(n, Ordering::Relaxed);
        }
    }
}

/// Whether a failed receive leaves its partial data for a later attempt: when the connection
/// simply dropped, or this app is quitting (Windows shutting down, say), and there's something
/// worth keeping. Cancelling, a failed check or a full disk start over.
pub fn keeps_partials(f: &Failure, held: &Held) -> bool {
    let interrupted = match f {
        Failure::Connection(_) | Failure::PeerAborted(AbortReason::Closing, _) => true,
        Failure::Cancelled { by_peer: false } => held.quitting.load(Ordering::Relaxed),
        _ => false,
    };
    interrupted && held.total() > 0
}

/// Reads the first `len` bytes of a partial file to rebuild its hash.
fn hash_prefix(f: &mut std::fs::File, len: u64, hash: &mut ring::digest::Context, pool: &Pool) -> io::Result<()> {
    let mut buf = pool.get();
    let mut left = len;
    while left > 0 {
        let want = left.min(DATA_CHUNK as u64) as usize;
        buf.resize(want, 0);
        if read_full(f, &mut buf)? != want {
            pool.put(buf);
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the part kept from last time is shorter than expected"));
        }
        hash.update(&buf);
        left -= want as u64;
    }
    pool.put(buf);
    Ok(())
}

fn classify(e: &io::Error) -> AbortReason {
    // ERROR_DISK_FULL (112) and ERROR_HANDLE_DISK_FULL (39) on Windows; ENOSPC (28) and
    // EDQUOT on Unix.
    if e.kind() == io::ErrorKind::StorageFull || e.kind() == io::ErrorKind::QuotaExceeded || matches!(e.raw_os_error(), Some(112 | 39)) {
        AbortReason::DiskFull
    } else {
        AbortReason::WriteFailed
    }
}

type WriteResult = Result<(), (AbortReason, String)>;

/// `resuming`: the partial items are left over from an earlier attempt of this same transfer,
/// so folders and files that already exist are this transfer's own.
fn write_files(paths: Vec<PathBuf>, entries: Vec<Entry>, mut rx: mpsc::Receiver<WriteCmd>, stats: Arc<Stats>, pool: Arc<Pool>, held: Arc<Held>, resuming: bool) -> WriteResult {
    let err = |e: io::Error, p: &PathBuf| (classify(&e), format!("{}: {e}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    // Folders first. create_dir (not create_dir_all) fails if anything is already there, so
    // this transfer only ever writes inside folders it made itself.
    for (i, e) in entries.iter().enumerate() {
        if e.kind == EntryKind::Dir {
            match std::fs::create_dir(&paths[i]) {
                Ok(()) => {}
                Err(x) if resuming && x.kind() == io::ErrorKind::AlreadyExists && paths[i].symlink_metadata().is_ok_and(|m| m.is_dir()) => {}
                Err(x) => return Err(err(x, &paths[i])),
            }
        }
    }
    struct Current {
        index: usize,
        file: std::fs::File,
        hash: ring::digest::Context,
        written: u64,
    }
    let mut cur: Option<Current> = None;
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            WriteCmd::Start(index, offset) => {
                let index = index as usize;
                let path = &paths[index];
                let size = entries[index].size;
                let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
                let file = if offset > 0 {
                    // Carry on from an earlier attempt: hash what's there, then append.
                    use std::io::Seek;
                    let mut f = std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(|x| err(x, path))?;
                    hash_prefix(&mut f, offset, &mut hash, &pool).map_err(|x| (AbortReason::IntegrityFailed, x.to_string()))?;
                    f.seek(io::SeekFrom::Start(offset)).map_err(|x| err(x, path))?;
                    f
                } else if resuming {
                    // Started last time but nothing kept: begin again, in our own partial item.
                    std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path).map_err(|x| err(x, path))?
                } else {
                    // create_new: never open, and so never write through, something already there.
                    std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|x| err(x, path))?
                };
                if size > 1 << 20 && offset == 0 {
                    // Reserve the space now: a full disk is reported at the start, not 9 GB in.
                    file.set_len(size).map_err(|x| err(x, path))?;
                }
                cur = Some(Current { index, file, hash, written: offset });
            }
            WriteCmd::Chunk(buf) => {
                let c = cur.as_mut().ok_or((AbortReason::Protocol, "data outside a file".to_owned()))?;
                c.file.write_all(&buf).map_err(|x| err(x, &paths[c.index]))?;
                c.hash.update(&buf);
                c.written += buf.len() as u64;
                held.set(c.index, c.written);
                stats.bytes.fetch_add(buf.len() as u64, Ordering::Relaxed);
                pool.put(buf);
            }
            WriteCmd::End(sha) => {
                let c = cur.take().ok_or((AbortReason::Protocol, "end outside a file".to_owned()))?;
                let path = &paths[c.index];
                if c.hash.finish().as_ref() != sha {
                    return Err((AbortReason::IntegrityFailed, path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
                }
                if c.written != entries[c.index].size {
                    // Can't happen: the network side counts bytes too.
                    return Err((AbortReason::Protocol, "file size mismatch".to_owned()));
                }
                if let Some(ms) = entries[c.index].modified
                    && ms >= 0
                {
                    let _ = c.file.set_modified(std::time::UNIX_EPOCH + Duration::from_millis(ms as u64));
                }
                drop(c.file);
                stats.files.fetch_add(1, Ordering::Relaxed);
                stats.landed.lock().unwrap().push(c.index as u32);
            }
        }
    }
    match cur {
        // Channel closed in the middle of a file: the transfer was stopped.
        Some(_) => Err((AbortReason::Other, "stopped".to_owned())),
        None => Ok(()),
    }
}

/// Deletes every partial item of a plan. Only paths this transfer created are touched.
pub fn remove_partials(plan: &Plan) {
    for top in &plan.tops {
        let r = if top.is_dir { std::fs::remove_dir_all(&top.partial) } else { std::fs::remove_file(&top.partial) };
        let _ = r;
    }
}

/// Receives the files of an accepted offer into `plan`, verifies them and moves them into
/// place. Returns where each top-level item ended up.
///
/// `held` starts at what an earlier attempt left on disk (all zeros for a fresh transfer) and
/// is where each file must start. On failure the partial files are removed, unless
/// [`keeps_partials`] says they're worth keeping for another attempt.
#[allow(clippy::too_many_arguments)]
pub async fn receive_files<W: AsyncWrite + Unpin>(
    out: &mut Out<W>,
    incoming: &mut mpsc::Receiver<io::Result<Frame>>,
    plan: Arc<Plan>,
    entries: Vec<Entry>,
    stats: Arc<Stats>,
    pool: Arc<Pool>,
    held: Arc<Held>,
    cancel: &mut watch::Receiver<bool>,
) -> Result<Vec<PathBuf>, Failure> {
    let files: Vec<u32> = entries.iter().enumerate().filter(|(_, e)| e.kind == EntryKind::File).map(|(i, _)| i as u32).collect();
    let sizes: Vec<u64> = entries.iter().map(|e| e.size).collect();
    let starts = held.snapshot();
    let resuming = starts.iter().any(|&n| n > 0);
    let (wtx, wrx) = mpsc::channel(QUEUE);
    let (done_tx, done_rx) = oneshot::channel::<WriteResult>();
    {
        let (paths, stats, pool, held) = (plan.paths.clone(), stats.clone(), pool.clone(), held.clone());
        std::thread::Builder::new()
            .name("zipp-write".into())
            .spawn(move || {
                let r = write_files(paths, entries, wrx, stats, pool, held, resuming);
                let _ = done_tx.send(r);
            })
            .map_err(|e| Failure::Local(AbortReason::Other, e.to_string()))?;
    }

    let mut wtx = Some(wtx);
    let mut done_rx = Some(done_rx);
    // Hands a command to the disk thread; if the thread has stopped, returns its error.
    async fn hand(wtx: &mut Option<mpsc::Sender<WriteCmd>>, done_rx: &mut Option<oneshot::Receiver<WriteResult>>, cmd: WriteCmd) -> Result<(), Failure> {
        let tx = wtx.as_ref().expect("writer open");
        if tx.send(cmd).await.is_ok() {
            return Ok(());
        }
        *wtx = None;
        Err(match done_rx.take().expect("writer result").await {
            Ok(Err((reason, detail))) => Failure::Local(reason, detail),
            _ => Failure::Local(AbortReason::Other, "the disk writer stopped".into()),
        })
    }

    let mut next = 0usize; // position in `files`
    let mut in_file: Option<u64> = None; // bytes still expected for the current file
    let mut last_progress = Instant::now();
    let result: Result<(), Failure> = async {
        loop {
            let frame = tokio::select! {
                biased;
                _ = cancelled(cancel) => {
                    let _ = out.send(&stop_msg(held.quitting.load(Ordering::Relaxed))).await;
                    return Err(Failure::Cancelled { by_peer: false });
                }
                f = incoming.recv() => f,
            };
            match frame {
                Some(Ok(Frame::Msg(Msg::FileStart { index, offset }))) => {
                    // Every file starts exactly where this side said it would: 0, or what it
                    // already holds.
                    if in_file.is_some() || files.get(next) != Some(&index) || offset != starts[index as usize] {
                        return Err(Failure::Protocol(format!("unexpected file {index}")));
                    }
                    in_file = Some(sizes[index as usize] - offset);
                    hand(&mut wtx, &mut done_rx, WriteCmd::Start(index, offset)).await?;
                }
                Some(Ok(Frame::Data(buf))) => {
                    let left = in_file.ok_or_else(|| Failure::Protocol("data outside a file".into()))?;
                    let n = buf.len() as u64;
                    if n > left || n == 0 {
                        return Err(Failure::Protocol("more data than the file's size".into()));
                    }
                    in_file = Some(left - n);
                    hand(&mut wtx, &mut done_rx, WriteCmd::Chunk(buf)).await?;
                }
                Some(Ok(Frame::Msg(Msg::FileEnd { sha256 }))) => {
                    if in_file != Some(0) {
                        return Err(Failure::Protocol("file ended early".into()));
                    }
                    in_file = None;
                    next += 1;
                    hand(&mut wtx, &mut done_rx, WriteCmd::End(sha256)).await?;
                }
                Some(Ok(Frame::Msg(Msg::Done))) => {
                    if in_file.is_some() || next != files.len() {
                        return Err(Failure::Protocol("finished before every file arrived".into()));
                    }
                    return Ok(());
                }
                Some(Ok(Frame::Msg(m))) => return Err(peer_message(m)),
                Some(Err(e)) => return Err(Failure::Connection(e)),
                None => return Err(Failure::Connection(io::ErrorKind::UnexpectedEof.into())),
            }
            if last_progress.elapsed() >= PROGRESS_EVERY {
                last_progress = Instant::now();
                let bytes = stats.bytes.load(Ordering::Relaxed);
                if let Err(e) = out.send(&Msg::Progress { bytes }).await {
                    return Err(Failure::Connection(e));
                }
            }
        }
    }
    .await;

    // Let the disk thread finish (or stop), then act on what it says.
    drop(wtx.take());
    let written = match done_rx.take() {
        Some(rx) => rx.await.unwrap_or(Err((AbortReason::Other, "the disk writer stopped".into()))),
        None => Err((AbortReason::Other, String::new())),
    };
    let failure = match (result, written) {
        (Ok(()), Ok(())) => {
            let p = plan.clone();
            let moved = tokio::task::spawn_blocking(move || p.tops.iter().map(|t| manifest::finish_top(t, &p.dest)).collect::<io::Result<Vec<_>>>())
                .await
                .unwrap_or_else(|e| Err(io::Error::other(e.to_string())));
            match moved {
                Ok(paths) => {
                    let bytes = stats.bytes.load(Ordering::Relaxed);
                    let _ = out.msg(&Msg::Progress { bytes }).await;
                    let _ = out.send(&Msg::Complete).await;
                    return Ok(paths);
                }
                Err(e) => Failure::Local(AbortReason::WriteFailed, e.to_string()),
            }
        }
        // Everything arrived but the disk thread failed on the last file (a hash mismatch, say).
        (Ok(()), Err((reason, detail))) => Failure::Local(reason, detail),
        // The network side's failure already carries the disk thread's reason when it had one.
        (Err(f), _) => f,
    };
    let tell = match &failure {
        Failure::Local(reason, detail) => Some(Msg::Abort { reason: *reason, detail: detail.clone() }),
        Failure::Protocol(detail) => Some(Msg::Abort { reason: AbortReason::Protocol, detail: detail.clone() }),
        _ => None,
    };
    if let Some(m) = tell {
        let _ = out.send(&m).await;
    }
    if !keeps_partials(&failure, &held) {
        let p = plan.clone();
        let _ = tokio::task::spawn_blocking(move || remove_partials(&p)).await;
    }
    Err(failure)
}
