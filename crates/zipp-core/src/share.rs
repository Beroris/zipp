//! Sharing as a link, for people without Zipp: a page any browser on the same network can open,
//! with each file to download and, for more than one, all of them as a zip.
//!
//! It's plain HTTP/1.1 on Zipp's own port (a connection is HTTP when its first byte isn't a TLS
//! handshake's), so nothing new has to get through a firewall. The link's path is a random token;
//! anything else, or anything after sharing stops, gets "not found". Nothing is written, only
//! the shared files are read, and one request is answered per connection.
//!
//! The zip is stored, not compressed (photos and videos don't shrink), and its CRCs are worked
//! out ahead of time in the background, so every header is right the first time and the size is
//! known before the first byte: browsers show real progress, and every unzipper reads it. What
//! goes out is checked against them as it goes, so a file edited while it's sent ends the
//! download before the zip's directory, rather than a zip that fails its check being counted.

use crate::manifest::Outgoing;
use crate::names::{Media, media_kind};
use crate::proto::{EntryKind, ROOT};
use std::collections::HashMap;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const HEAD_LIMIT: usize = 8 * 1024;
const HEAD_TIME: Duration = Duration::from_secs(10);
const CHUNK: usize = 256 * 1024;

struct Item {
    /// Its place in what was shared, with `/` between folders.
    name: String,
    path: PathBuf,
    size: u64,
    /// Unix seconds.
    modified: Option<i64>,
    media: Option<Media>,
    /// The version that was shared (length and modified time), so a file edited since is
    /// never served as if it were the one picked.
    version: Option<(u64, std::time::SystemTime)>,
}

impl Item {
    /// Still the version that was shared.
    fn unchanged(&self, meta: Option<&std::fs::Metadata>) -> bool {
        match (self.version, meta.and_then(version_of)) {
            (Some(was), Some(now)) => was == now && now.0 == self.size,
            // No modified time to go by when it was shared: its length, at least.
            (None, _) => meta.is_some_and(|m| m.len() == self.size),
            (Some(_), None) => false,
        }
    }
}

/// Said when a file changed after it was shared.
const CHANGED: &[u8] = b"This file changed after it was shared. Share it again to send the new version.";

pub struct Share {
    pub token: String,
    pub title: String,
    pub bytes: u64,
    /// Links and unreadable files inside folders that weren't shared.
    pub skipped: usize,
    from: String,
    items: Vec<Item>,
    crcs: Mutex<Option<Arc<Vec<Crc>>>>,
    ready: tokio::sync::Notify,
    downloads: AtomicU32,
    /// Small JPEGs of the photos and videos, by item. Whoever shared makes them (the UI knows
    /// how to read photos and videos); the page shows each once it's there.
    previews: Mutex<HashMap<usize, Arc<Vec<u8>>>>,
    previews_done: AtomicBool,
    /// Turns true when sharing stops, waking every request still being answered.
    halt: tokio::sync::watch::Sender<bool>,
}

/// A file's checksum for the zip, and the version of the file it was worked out from: its
/// length and modified time, or `None` if it couldn't be read or changed while being read.
struct Crc {
    value: u32,
    version: Option<(u64, std::time::SystemTime)>,
}

/// The length and modified time of an open file, to tell whether it changed.
fn version_of(meta: &std::fs::Metadata) -> Option<(u64, std::time::SystemTime)> {
    Some((meta.len(), meta.modified().ok()?))
}

impl Share {
    /// Walks what was picked (blocking). `from` is this device's name, for the page.
    pub fn build(paths: &[PathBuf], from: String) -> io::Result<Share> {
        let o = Outgoing::build(paths)?;
        let mut names: Vec<String> = Vec::with_capacity(o.entries.len());
        let mut items = Vec::new();
        for (k, e) in o.entries.iter().enumerate() {
            let name = if e.parent == ROOT { e.name.clone() } else { format!("{}/{}", names[e.parent as usize], e.name) };
            if e.kind == EntryKind::File
                && let Some(path) = o.sources[k].clone()
            {
                let version = std::fs::metadata(&path).ok().as_ref().and_then(version_of);
                items.push(Item { media: media_kind(&e.name), name: name.clone(), path, size: e.size, modified: e.modified.map(|ms| ms / 1000), version });
            }
            names.push(name);
        }
        if items.is_empty() {
            return Err(io::Error::other("There are no files in what you picked"));
        }
        let mut token = [0u8; 12];
        let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut token);
        let bytes = items.iter().map(|i| i.size).sum();
        Ok(Share {
            token: crate::base32::encode(&token).to_ascii_lowercase(),
            title: crate::manifest::title(&o.entries),
            bytes,
            skipped: o.skipped.len(),
            from,
            items,
            crcs: Mutex::new(None),
            ready: tokio::sync::Notify::new(),
            downloads: AtomicU32::new(0),
            previews: Mutex::new(HashMap::new()),
            previews_done: AtomicBool::new(false),
            halt: tokio::sync::watch::Sender::new(false),
        })
    }

    /// Ends every request still being answered: a download under way fails in the browser,
    /// even one waiting on a slow connection or for the zip to be ready. Taking the share away
    /// stops new requests; this stops the rest.
    pub fn stop(&self) {
        self.halt.send_replace(true);
    }

    /// The photos and videos, to make previews of: (item, file, which).
    pub fn media(&self) -> Vec<(usize, PathBuf, Media)> {
        self.items.iter().enumerate().filter_map(|(k, i)| i.media.map(|m| (k, i.path.clone(), m))).collect()
    }

    /// A preview for the page: a JPEG a few hundred pixels across.
    pub fn add_preview(&self, item: usize, jpeg: Vec<u8>) {
        if item < self.items.len() {
            self.previews.lock().unwrap().insert(item, Arc::new(jpeg));
        }
    }

    /// No more previews are coming, so the page stops asking for the rest.
    pub fn previews_done(&self) {
        self.previews_done.store(true, Ordering::Relaxed);
    }

    pub fn files(&self) -> usize {
        self.items.len()
    }

    pub fn downloads(&self) -> u32 {
        self.downloads.load(Ordering::Relaxed)
    }

    /// Works out every file's CRC for the zip, off the async thread. A file that can't be read
    /// gets 0 and simply fails its check when unzipped.
    pub fn prepare(self: &Arc<Self>) {
        if self.items.len() < 2 {
            return;
        }
        let me = Arc::downgrade(self);
        let paths: Vec<(PathBuf, Option<(u64, std::time::SystemTime)>)> = self.items.iter().map(|i| (i.path.clone(), i.version)).collect();
        tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(paths.len());
            let mut buf = vec![0u8; CHUNK];
            for (p, shared) in paths {
                // Sharing stopped: no need to finish.
                if me.upgrade().is_none_or(|s| *s.halt.borrow()) {
                    return;
                }
                let mut h = crc32fast::Hasher::new();
                let mut version = None;
                if let Ok(mut f) = std::fs::File::open(&p) {
                    let before = f.metadata().ok().as_ref().and_then(version_of);
                    let mut whole = true;
                    loop {
                        match f.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => h.update(&buf[..n]),
                            Err(_) => {
                                whole = false;
                                break;
                            }
                        }
                    }
                    // Changed while it was read, or since it was shared: the checksum isn't of
                    // the version that was shared.
                    let after = f.metadata().ok().as_ref().and_then(version_of);
                    version = before.filter(|b| whole && after.as_ref() == Some(b) && shared.is_none_or(|s| s == *b));
                }
                out.push(Crc { value: h.finalize(), version });
            }
            if let Some(s) = me.upgrade() {
                *s.crcs.lock().unwrap() = Some(Arc::new(out));
                s.ready.notify_waiters();
            }
        });
    }

    async fn crcs(&self) -> Arc<Vec<Crc>> {
        loop {
            let wait = self.ready.notified();
            if let Some(c) = self.crcs.lock().unwrap().clone() {
                return c;
            }
            wait.await;
        }
    }
}

/// Where previews go for one share, from any thread. Once sharing stops it takes nothing more.
#[derive(Clone)]
pub struct Previews(std::sync::Weak<Share>);

impl Previews {
    pub fn of(share: &Arc<Share>) -> Previews {
        Previews(Arc::downgrade(share))
    }

    /// Still shared, so still worth making previews for.
    pub fn wanted(&self) -> bool {
        self.0.strong_count() > 0
    }

    pub fn media(&self) -> Vec<(usize, PathBuf, Media)> {
        self.0.upgrade().map(|s| s.media()).unwrap_or_default()
    }

    pub fn add(&self, item: usize, jpeg: Vec<u8>) {
        if let Some(s) = self.0.upgrade() {
            s.add_preview(item, jpeg);
        }
    }

    pub fn done(&self) {
        if let Some(s) = self.0.upgrade() {
            s.previews_done();
        }
    }
}

impl std::fmt::Debug for Previews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Previews")
    }
}

/// Answers one HTTP request. `share` is what's being shared now, if anything; `downloaded` is
/// called each time a download finishes.
pub async fn serve(mut tcp: TcpStream, share: Option<Arc<Share>>, downloaded: impl Fn(u32)) {
    let Ok(Some((method, path))) = tokio::time::timeout(HEAD_TIME, read_head(&mut tcp)).await else { return };
    let head = method == "HEAD";
    if method != "GET" && !head {
        let _ = respond(&mut tcp, "405 Method Not Allowed", "text/plain", &[], b"Not allowed").await;
        return;
    }
    let path = path.split(['?', '#']).next().unwrap_or("");
    let mut parts = path.trim_start_matches('/').split('/');
    let token = parts.next().unwrap_or("");
    let rest: Vec<&str> = parts.filter(|p| !p.is_empty()).collect();
    let share = share.filter(|s| !token.is_empty() && crate::code::same(s.token.as_bytes(), token.as_bytes()));
    // Stopped while this request was on its way in: as if it had never been shared.
    let Some(share) = share.filter(|s| !*s.halt.borrow()) else {
        let page = page_gone();
        let _ = respond(&mut tcp, "404 Not Found", "text/html; charset=utf-8", &[], if head { b"" } else { page.as_bytes() }).await;
        return;
    };
    let mut halt = share.halt.subscribe();
    let answer = async {
        match rest.as_slice() {
            [] => {
                let page = page(&share);
                let _ = respond(&mut tcp, "200 OK", "text/html; charset=utf-8", &[("Cache-Control", "no-store".into())], if head { b"" } else { page.as_bytes() }).await;
                false
            }
            ["f", n] => match n.parse::<usize>().ok().and_then(|n| share.items.get(n)) {
                Some(item) => matches!(send_file(&mut tcp, item, head).await, Ok(true)) && !head,
                None => not_found(&mut tcp).await,
            },
            ["all.zip"] if share.items.len() > 1 => matches!(send_zip(&mut tcp, &share, head).await, Ok(true)) && !head,
            ["p", n] => {
                send_preview(&mut tcp, &share, n.parse().unwrap_or(usize::MAX), head).await;
                false
            }
            ["geist.ttf"] => {
                let _ = respond(&mut tcp, "200 OK", "font/ttf", &[("Cache-Control", "private, max-age=86400".into())], if head { b"" } else { FONT }).await;
                false
            }
            // A photo, to look at in the browser rather than download.
            ["v", n] => match n.parse::<usize>().ok().and_then(|n| share.items.get(n)).and_then(|i| viewable(&i.name).map(|kind| (i, kind))) {
                Some((item, kind)) => {
                    let _ = send_inline(&mut tcp, item, kind, head).await;
                    false
                }
                None => not_found(&mut tcp).await,
            },
            _ => not_found(&mut tcp).await,
        }
    };
    let finished = tokio::select! {
        finished = answer => finished,
        // Sharing stopped part-way: the connection just closes, so the browser reports the
        // download as failed rather than saving part of it.
        _ = halt.wait_for(|stopped| *stopped) => return,
    };
    if finished {
        downloaded(share.downloads.fetch_add(1, Ordering::Relaxed) + 1);
    }
    let _ = tcp.shutdown().await;
}

/// The request line's method and path, after reading the whole head.
async fn read_head(tcp: &mut TcpStream) -> Option<(String, String)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        if buf.len() > HEAD_LIMIT {
            return None;
        }
        let n = tcp.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let text = std::str::from_utf8(&buf).ok()?;
    let mut first = text.lines().next()?.split(' ');
    Some((first.next()?.to_owned(), first.next()?.to_owned()))
}

async fn not_found(tcp: &mut TcpStream) -> bool {
    let _ = respond(tcp, "404 Not Found", "text/plain", &[], b"Not found").await;
    false
}

async fn write_head(tcp: &mut TcpStream, status: &str, kind: &str, len: u64, extra: &[(&str, String)]) -> io::Result<()> {
    let mut h =
        format!("HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {len}\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n");
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    tcp.write_all(h.as_bytes()).await
}

async fn respond(tcp: &mut TcpStream, status: &str, kind: &str, extra: &[(&str, String)], body: &[u8]) -> io::Result<()> {
    write_head(tcp, status, kind, body.len() as u64, extra).await?;
    tcp.write_all(body).await
}

/// `attachment` with the name both ways browsers read it.
fn disposition(name: &str) -> String {
    let plain: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    let mut enc = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{enc}")
}

fn leaf(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// Ok(true) once the whole file has gone out; Ok(false) when it wasn't there to send.
async fn send_file(tcp: &mut TcpStream, item: &Item, head: bool) -> io::Result<bool> {
    let f = match tokio::fs::File::open(&item.path).await {
        Ok(f) => f,
        Err(_) => return respond(tcp, "410 Gone", "text/plain", &[], b"This file isn't there any more").await.map(|_| false),
    };
    // Edited since: what's sent wouldn't be what was shared.
    if !item.unchanged(f.metadata().await.ok().as_ref()) {
        return respond(tcp, "410 Gone", "text/plain", &[], CHANGED).await.map(|_| false);
    }
    let mut f = f;
    write_head(tcp, "200 OK", "application/octet-stream", item.size, &[("Content-Disposition", disposition(leaf(&item.name)))]).await?;
    if head {
        return Ok(true);
    }
    copy_exact(&mut f, tcp, item, None).await.map(|_| true)
}

/// A photo or video's preview. Not made yet: "try again in a moment", which the page does.
async fn send_preview(tcp: &mut TcpStream, share: &Share, item: usize, head: bool) {
    let jpeg = share.previews.lock().unwrap().get(&item).cloned();
    let _ = match jpeg {
        Some(j) => respond(tcp, "200 OK", "image/jpeg", &[("Cache-Control", "private, max-age=3600".into())], if head { b"" } else { &j }).await,
        None if share.items.get(item).is_some_and(|i| i.media.is_some()) && !share.previews_done.load(Ordering::Relaxed) => {
            respond(tcp, "503 Service Unavailable", "text/plain", &[("Retry-After", "1".into()), ("Cache-Control", "no-store".into())], b"Not ready").await
        }
        None => respond(tcp, "404 Not Found", "text/plain", &[], b"No preview").await,
    };
}

/// The content type of a photo browsers can show by themselves, if it's one. Never anything
/// that can run script, like SVG or HTML.
fn viewable(name: &str) -> Option<&'static str> {
    let ext = leaf(name).rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        // Safari shows these; elsewhere they download.
        "heic" => "image/heic",
        "heif" => "image/heif",
        _ => return None,
    })
}

async fn send_inline(tcp: &mut TcpStream, item: &Item, kind: &str, head: bool) -> io::Result<()> {
    let mut f = match tokio::fs::File::open(&item.path).await {
        Ok(f) => f,
        Err(_) => return respond(tcp, "410 Gone", "text/plain", &[], b"This file isn't there any more").await,
    };
    if !item.unchanged(f.metadata().await.ok().as_ref()) {
        return respond(tcp, "410 Gone", "text/plain", &[], CHANGED).await;
    }
    let shown = disposition(leaf(&item.name)).replacen("attachment", "inline", 1);
    write_head(tcp, "200 OK", kind, item.size, &[("Content-Disposition", shown), ("Cache-Control", "private, max-age=3600".into())]).await?;
    if head {
        return Ok(());
    }
    copy_exact(&mut f, tcp, item, None).await
}

/// Copies `item`, exactly its size, adding it to `crc` if given. A file that shrank since it was
/// shared ends the download early, which the browser reports as failed rather than saving
/// something short; so does one edited while it went (its time changed), before its last part.
async fn copy_exact(f: &mut tokio::fs::File, tcp: &mut TcpStream, item: &Item, mut crc: Option<&mut crc32fast::Hasher>) -> io::Result<()> {
    let mut buf = vec![0u8; CHUNK];
    let mut len = item.size;
    while len > 0 {
        let want = (len as usize).min(CHUNK);
        let n = f.read(&mut buf[..want]).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        if n as u64 == len && !item.unchanged(f.metadata().await.ok().as_ref()) {
            return Err(io::Error::other("a file changed while it was sent"));
        }
        if let Some(h) = crc.as_deref_mut() {
            h.update(&buf[..n]);
        }
        tcp.write_all(&buf[..n]).await?;
        len -= n as u64;
    }
    Ok(())
}

/// Ok(true) once the whole zip has gone out; Ok(false) when it was refused (a file changed).
async fn send_zip(tcp: &mut TcpStream, share: &Share, head: bool) -> io::Result<bool> {
    let crcs = share.crcs().await;
    // Anything edited since it was shared: said plainly now, rather than a zip that stops.
    for (k, item) in share.items.iter().enumerate() {
        let meta = tokio::fs::metadata(&item.path).await.ok();
        if !item.unchanged(meta.as_ref()) || crcs.get(k).and_then(|c| c.version).is_none() {
            return respond(tcp, "410 Gone", "text/plain", &[], b"A file changed after it was shared. Share it again to send the new version.").await.map(|_| false);
        }
    }
    let parts = zip_layout(&share.items, &crcs.iter().map(|c| c.value).collect::<Vec<_>>());
    let len: u64 = parts.iter().map(|p| p.len(&share.items)).sum();
    let name = format!("{}.zip", if share.title.is_empty() { "Files" } else { &share.title });
    write_head(tcp, "200 OK", "application/zip", len, &[("Content-Disposition", disposition(&name))]).await?;
    if head {
        return Ok(true);
    }
    for p in parts {
        match p {
            Part::Bytes(b) => tcp.write_all(&b).await?,
            Part::File(k) => {
                let item = &share.items[k];
                let mut f = tokio::fs::File::open(&item.path).await?;
                // Only the very version its checksum was worked out from: anything else would
                // make a zip that fails its check, so the download fails here instead.
                let meta = f.metadata().await.ok();
                let now = meta.as_ref().and_then(version_of);
                let hashed = crcs.get(k).and_then(|c| c.version);
                if now.is_none() || now != hashed || !item.unchanged(meta.as_ref()) {
                    return Err(io::Error::other("a file changed after it was shared"));
                }
                // And only those very bytes: one edited in place as it went (its size and time can
                // look the same) ends the download here, before the zip's directory, so the
                // browser says it failed and it isn't counted as downloaded.
                let mut sent = crc32fast::Hasher::new();
                copy_exact(&mut f, tcp, item, Some(&mut sent)).await?;
                if crcs.get(k).map(|c| c.value) != Some(sent.finalize()) {
                    return Err(io::Error::other("a file changed while it was sent"));
                }
            }
        }
    }
    Ok(true)
}

enum Part {
    Bytes(Vec<u8>),
    File(usize),
}

impl Part {
    fn len(&self, items: &[Item]) -> u64 {
        match self {
            Part::Bytes(b) => b.len() as u64,
            Part::File(k) => items[*k].size,
        }
    }
}

const MAX32: u64 = 0xFFFF_FFFF;

/// A stored zip of `items`, as headers and file contents in order. Zip64 only where it's needed,
/// so small zips stay readable by the oldest tools.
fn zip_layout(items: &[Item], crcs: &[u32]) -> Vec<Part> {
    let mut parts = Vec::with_capacity(items.len() * 2 + 1);
    let mut central = Vec::new();
    let mut offset: u64 = 0;
    for (k, item) in items.iter().enumerate() {
        let name = item.name.as_bytes();
        let big = item.size >= MAX32 || offset >= MAX32;
        let (time, date) = dos_time(item.modified.unwrap_or(0));
        let crc = crcs.get(k).copied().unwrap_or(0);
        let version: u16 = if big { 45 } else { 20 };

        let mut local = Vec::with_capacity(30 + name.len() + 20);
        put32(&mut local, 0x0403_4b50);
        put16(&mut local, version);
        put16(&mut local, 0x0800); // names are UTF-8
        put16(&mut local, 0); // stored
        put16(&mut local, time);
        put16(&mut local, date);
        put32(&mut local, crc);
        let size32 = if item.size >= MAX32 { MAX32 as u32 } else { item.size as u32 };
        let local_big = item.size >= MAX32;
        put32(&mut local, size32);
        put32(&mut local, size32);
        put16(&mut local, name.len() as u16);
        // The modified time in UTC too: DOS times have no time zone, and most unzippers read this.
        let mut stamp = Vec::new();
        if let Some(t) = item.modified.filter(|t| (0..=u32::MAX as i64).contains(t)) {
            put16(&mut stamp, 0x5455);
            put16(&mut stamp, 5);
            stamp.push(1);
            put32(&mut stamp, t as u32);
        }
        put16(&mut local, if local_big { 20 } else { 0 } + stamp.len() as u16);
        local.extend_from_slice(name);
        if local_big {
            put16(&mut local, 1);
            put16(&mut local, 16);
            put64(&mut local, item.size);
            put64(&mut local, item.size);
        }
        local.extend_from_slice(&stamp);
        let header_len = local.len() as u64;
        parts.push(Part::Bytes(local));
        parts.push(Part::File(k));

        let mut extra = Vec::new();
        if item.size >= MAX32 {
            put64(&mut extra, item.size);
            put64(&mut extra, item.size);
        }
        if offset >= MAX32 {
            put64(&mut extra, offset);
        }
        put32(&mut central, 0x0201_4b50);
        put16(&mut central, 45);
        put16(&mut central, version);
        put16(&mut central, 0x0800);
        put16(&mut central, 0);
        put16(&mut central, time);
        put16(&mut central, date);
        put32(&mut central, crc);
        put32(&mut central, size32);
        put32(&mut central, size32);
        put16(&mut central, name.len() as u16);
        put16(&mut central, if extra.is_empty() { 0 } else { extra.len() as u16 + 4 } + stamp.len() as u16);
        put16(&mut central, 0); // comment
        put16(&mut central, 0); // disk
        put16(&mut central, 0); // internal attributes
        put32(&mut central, 0); // external attributes
        put32(&mut central, if offset >= MAX32 { MAX32 as u32 } else { offset as u32 });
        central.extend_from_slice(name);
        if !extra.is_empty() {
            put16(&mut central, 1);
            put16(&mut central, extra.len() as u16);
            central.extend_from_slice(&extra);
        }
        central.extend_from_slice(&stamp);
        offset += header_len + item.size;
    }
    let (cd_start, cd_len, count) = (offset, central.len() as u64, items.len() as u64);
    let mut end = central;
    if count >= 0xFFFF || cd_start >= MAX32 || cd_len >= MAX32 {
        let z64 = cd_start + cd_len;
        put32(&mut end, 0x0606_4b50);
        put64(&mut end, 44);
        put16(&mut end, 45);
        put16(&mut end, 45);
        put32(&mut end, 0);
        put32(&mut end, 0);
        put64(&mut end, count);
        put64(&mut end, count);
        put64(&mut end, cd_len);
        put64(&mut end, cd_start);
        put32(&mut end, 0x0706_4b50);
        put32(&mut end, 0);
        put64(&mut end, z64);
        put32(&mut end, 1);
    }
    put32(&mut end, 0x0605_4b50);
    put16(&mut end, 0);
    put16(&mut end, 0);
    put16(&mut end, count.min(0xFFFF) as u16);
    put16(&mut end, count.min(0xFFFF) as u16);
    put32(&mut end, cd_len.min(MAX32) as u32);
    put32(&mut end, cd_start.min(MAX32) as u32);
    put16(&mut end, 0);
    parts.push(Part::Bytes(end));
    parts
}

fn put16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_le_bytes());
}
fn put64(v: &mut Vec<u8>, x: u64) {
    v.extend_from_slice(&x.to_le_bytes());
}

/// MS-DOS time and date fields (UTC; zips have no time zone).
fn dos_time(unix: i64) -> (u16, u16) {
    let unix = unix.max(315_532_800); // 1980, the earliest DOS date
    let days = unix.div_euclid(86_400);
    let secs = unix.rem_euclid(86_400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    let y = (y - 1980).clamp(0, 127);
    let time = (((secs / 3600) << 11) | ((secs % 3600 / 60) << 5) | ((secs % 60) / 2)) as u16;
    let date = ((y << 9) | (m << 5) | d) as u16;
    (time, date)
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// The page's type, the same as the app's. Served from here too: the page works with no internet.
const FONT: &[u8] = include_bytes!("../../../assets/fonts/GeistVariable.ttf");

/// The app's look (see the UI's theme.slint): pure greys, hairlines, small radii, and the orange
/// for the one main action.
const STYLE: &str = r#"
:root{color-scheme:light dark;--bg:#f3f3f3;--card:#fff;--well:#efefef;--text:#1a1a1a;--dim:#5f5f5f;--line:rgba(0,0,0,.06);--edge:rgba(0,0,0,.09);--hover:rgba(0,0,0,.04);--press:rgba(0,0,0,.07);--pri:#ea580c;--on:#160c04}
@media (prefers-color-scheme:dark){:root{--bg:#0c0c0c;--card:#181818;--well:#242424;--text:#ededed;--dim:#a3a3a3;--line:rgba(255,255,255,.06);--edge:rgba(255,255,255,.09);--hover:rgba(255,255,255,.05);--press:rgba(255,255,255,.09);--pri:#f97316}}
*{box-sizing:border-box;-webkit-tap-highlight-color:transparent}
body{margin:0;background:var(--bg);color:var(--text);font:15px/1.45 Geist,system-ui,-apple-system,"Segoe UI",sans-serif;-webkit-text-size-adjust:100%;-webkit-font-smoothing:antialiased}
main{max-width:560px;margin:0 auto;padding:max(36px,env(safe-area-inset-top)) 20px 40px}
a{color:inherit;text-decoration:none}
a:focus-visible{outline:2px solid var(--text);outline-offset:2px}
.brand{display:flex;align-items:center;gap:8px;font-size:14px;font-weight:600;margin-bottom:32px}
.brand svg{width:20px;height:20px}
h1{font-weight:600;font-size:24px;line-height:1.25;letter-spacing:-.5px;margin:0 0 6px;overflow-wrap:anywhere;text-wrap:balance}
.sub{color:var(--dim);margin:0 0 24px;font-variant-numeric:tabular-nums}
.hero{display:block;position:relative;border:1px solid var(--edge);border-radius:12px;overflow:hidden;margin:0 0 12px;background:var(--well);aspect-ratio:4/3;color:var(--dim)}
.hero svg{position:absolute;left:50%;top:50%;width:36px;height:36px;margin:-18px 0 0 -18px}
.hero img{position:absolute;inset:0;width:100%;height:100%;object-fit:cover}
img[data-p]{opacity:0;transition:opacity .2s}
img[data-p].on,.on+.play{opacity:1}
.card{background:var(--card);border:1px solid var(--edge);border-radius:12px;overflow:hidden}
.row{display:flex;align-items:center;border-top:1px solid var(--line)}
.row:first-child{border-top:0}
.row>.thumb{margin-left:12px}
.rest{display:flex;align-items:center;gap:12px;flex:1;min-width:0;min-height:64px;padding:10px 12px;transition:background .11s}
.rest:focus-visible{outline-offset:-3px;border-radius:12px}
.thumb{position:relative;flex:none;width:44px;height:44px;border-radius:7px;overflow:hidden;background:var(--well);display:grid;place-items:center;color:var(--dim);font-size:11px;font-weight:600;letter-spacing:.2px}
.thumb svg{width:20px;height:20px}
.thumb img{position:absolute;inset:0;width:100%;height:100%;object-fit:cover}
.play{opacity:0;transition:opacity .2s;position:absolute;right:3px;bottom:3px;width:17px;height:17px;border-radius:50%;background:rgba(0,0,0,.6);display:grid;place-items:center}
.play:after{content:'';margin-left:2px;border-left:6px solid #fff;border-top:4px solid transparent;border-bottom:4px solid transparent}
.what{flex:1;min-width:0}
.name{display:-webkit-box;-webkit-box-orient:vertical;-webkit-line-clamp:2;overflow:hidden;overflow-wrap:anywhere;font-weight:500;line-height:1.35}
.size{display:block;color:var(--dim);font-size:13px;font-variant-numeric:tabular-nums}
.more{padding:14px 16px;color:var(--dim);font-size:13px}
.get{flex:none;border:1px solid var(--edge);border-radius:7px;padding:6px 12px;font-size:13px;font-weight:500;white-space:nowrap}
.all{display:block;margin-top:14px;background:var(--pri);color:var(--on);text-align:center;border-radius:7px;padding:13px;font-weight:600;transition:filter .11s}
.all:active{filter:brightness(.92)}
.foot{color:var(--dim);font-size:13px;margin:24px 0 0}
@media (hover:hover){.rest:hover{background:var(--hover)}.all:hover{filter:brightness(1.06)}}
.rest:active{background:var(--press)}
@media (prefers-reduced-motion:reduce){*{transition:none!important}}
"#;

/// The icon's mark, without its tile.
const MARK: &str = r##"<svg viewBox="216 292 592 440" aria-hidden="true"><g stroke-width="112" stroke-linecap="round" stroke="#f97316" fill="#f97316"><g stroke="none"><circle cx="296" cy="412" r="30"/><circle cx="400" cy="412" r="44"/></g><path d="M524 412h180"/></g><g stroke-width="112" stroke-linecap="round" stroke="currentColor" fill="currentColor"><path d="M320 612h180"/><g stroke="none"><circle cx="624" cy="612" r="44"/><circle cx="728" cy="612" r="30"/></g></g></svg>"##;

// Previews are made while the page is open: one that isn't ready yet is asked for again, and
// each shows once it has loaded (one that never comes leaves the icon beneath it).
const SCRIPT: &str = r#"document.querySelectorAll('img[data-p]').forEach(function(i){var n=0;i.onload=function(){i.classList.add('on')};i.onerror=function(){if(++n>20){i.remove();return}setTimeout(function(){i.src=i.dataset.p+'?'+n},1500)};i.src=i.dataset.p})"#;

const PHOTO_ICON: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="3"/><circle cx="9" cy="10" r="1.8"/><path d="M21 16l-5-5-8 9"/></svg>"#;
const VIDEO_ICON: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="5" width="13" height="14" rx="3"/><path d="M16 10l5-3v10l-5-3"/></svg>"#;

/// The square on a row's left: the preview of a photo or video (a tap shows a photo full size),
/// or the file's extension.
fn thumb(t: &str, k: usize, item: &Item) -> String {
    let Some(media) = item.media else {
        let ext = leaf(&item.name).rsplit_once('.').map(|(_, e)| e.to_ascii_uppercase()).filter(|e| !e.is_empty() && e.len() <= 4).unwrap_or_default();
        return format!(r#"<span class="thumb">{}</span>"#, esc(&ext));
    };
    let (icon, play) = match media {
        Media::Photo => (PHOTO_ICON, ""),
        Media::Video => (VIDEO_ICON, r#"<span class="play"></span>"#),
    };
    let img = format!(r#"{icon}<img data-p="/{t}/p/{k}" loading="lazy" alt="">{play}"#);
    if viewable(&item.name).is_some() {
        format!(r#"<a class="thumb" href="/{t}/v/{k}" aria-label="Show {n}">{img}</a>"#, n = esc(leaf(&item.name)))
    } else {
        format!(r#"<span class="thumb">{img}</span>"#)
    }
}

fn page(s: &Share) -> String {
    let t = &s.token;
    let mut rows = String::new();
    for (k, item) in s.items.iter().enumerate().take(500) {
        rows.push_str(&format!(
            r#"<div class="row">{thumb}<a class="rest" href="/{t}/f/{k}" download><span class="what"><span class="name">{n}</span><span class="size">{z}</span></span>{get}</a></div>"#,
            thumb = thumb(t, k, item),
            n = esc(&item.name),
            z = crate::engine::human_bytes(item.size),
            // With just the one, the button under it says so.
            get = if s.items.len() > 1 { r#"<span class="get">Download</span>"# } else { "" }
        ));
    }
    if s.items.len() > 500 {
        rows.push_str(&format!(r#"<div class="row"><span class="more">and {} more, in the zip</span></div>"#, s.items.len() - 500));
    }
    // One photo or video: a big preview of it first.
    let hero = match s.items.as_slice() {
        [item] if item.media.is_some() => {
            let icon = if item.media == Some(Media::Video) { VIDEO_ICON } else { PHOTO_ICON };
            let img = format!(r#"{icon}<img data-p="/{t}/p/0" alt="">"#);
            if viewable(&item.name).is_some() { format!(r#"<a class="hero" href="/{t}/v/0">{img}</a>"#) } else { format!(r#"<div class="hero">{img}</div>"#) }
        }
        _ => String::new(),
    };
    let all = if s.items.len() > 1 {
        format!(r#"<a class="all" href="/{t}/all.zip" download>Download all ({})</a>"#, crate::engine::human_bytes(s.bytes))
    } else {
        format!(r#"<a class="all" href="/{t}/f/0" download>Download</a>"#)
    };
    let what = if s.items.len() == 1 { esc(&s.title) } else { format!("{} files", s.items.len()) };
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="robots" content="noindex"><title>{from} is sharing {what}</title><style>@font-face{{font-family:Geist;src:url(/{t}/geist.ttf);font-weight:100 900;font-display:swap}}{STYLE}</style></head><body><main><div class="brand">{MARK}Zipp</div><h1>{from} is sharing {what} with you</h1><p class="sub">{sum}</p>{hero}<div class="card">{rows}</div>{all}<p class="foot">This page comes straight from {from} over your local network. It stops working when they stop sharing.</p></main><script>{SCRIPT}</script></body></html>"#,
        from = esc(&s.from),
        sum = esc(&format!("{} {} · {}", s.items.len(), if s.items.len() == 1 { "file" } else { "files" }, crate::engine::human_bytes(s.bytes))),
    )
}

fn page_gone() -> String {
    format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Not shared any more</title><style>{STYLE}</style></head><body><main><div class="brand">{MARK}Zipp</div><h1>This link isn't sharing anything</h1><p class="sub">Whoever shared it has stopped, or the link isn't complete. Ask them to share again.</p></main></body></html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_dates() {
        // 2024-03-05 14:30:20 UTC
        let (t, d) = dos_time(1_709_649_020);
        assert_eq!(d >> 9, 44);
        assert_eq!((d >> 5) & 15, 3);
        assert_eq!(d & 31, 5);
        assert_eq!(t >> 11, 14);
        assert_eq!((t >> 5) & 63, 30);
        assert_eq!((t & 31) * 2, 20);
    }

    #[test]
    fn zip_lengths_add_up() {
        let items = vec![
            Item { name: "a.txt".into(), path: PathBuf::new(), size: 5, modified: None, media: None, version: None },
            Item { name: "Photos/b.jpg".into(), path: PathBuf::new(), size: 7, modified: Some(1_700_000_000), media: Some(Media::Photo), version: None },
        ];
        let parts = zip_layout(&items, &[1, 2]);
        let total: u64 = parts.iter().map(|p| p.len(&items)).sum();
        // Two local headers, the data, two central entries and the end record.
        assert_eq!(total, (30 + 5) + 5 + (30 + 12 + 9) + 7 + (46 + 5) + (46 + 12 + 9) + 22);
    }
}
