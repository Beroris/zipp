//! Two real engines talking TLS over loopback.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use zipp_core::engine::{Config, Engine, Event, Target, TransferState};
use zipp_core::identity::{DeviceId, Identity};
use zipp_core::proto::{DeclineReason, DeviceKind, Msg};
use zipp_core::store::{Direction, ReceiveMode, Settings};

/// An engine that can be stopped and started again on the same data.
struct Running(Option<Engine>);

impl std::ops::Deref for Running {
    type Target = Engine;
    fn deref(&self) -> &Engine {
        self.0.as_ref().expect("running")
    }
}

struct Node {
    engine: Running,
    events: mpsc::Receiver<Event>,
    downloads: PathBuf,
    root: PathBuf,
    tag: String,
    identity: Identity,
    settings: Settings,
}

fn scratch(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("zipp-e2e-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn start(root: &Path, tag: &str, identity: &Identity, settings: &Settings) -> (Engine, mpsc::Receiver<Event>) {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let cfg = Config {
        identity: identity.clone(),
        settings: Settings { port: 0, ..settings.clone() },
        default_name: format!("Node {tag}"),
        kind: DeviceKind::Desktop,
        default_download_dir: root.join("Downloads"),
        data_dir: root.join("data"),
        discovery: false,
    };
    // Port 0 picks the default port, which a parallel test may hold; that's fine: bind falls
    // back to any free port.
    let engine = Engine::start(cfg, move |e: Event| {
        let _ = tx.lock().unwrap().send(e);
    })
    .unwrap();
    (engine, rx)
}

fn node_with(tag: &str, settings: Settings, identity: Option<Identity>) -> Node {
    let root = scratch(tag);
    let identity = identity.unwrap_or_else(|| Identity::generate().unwrap());
    let (engine, events) = start(&root, tag, &identity, &settings);
    Node { engine: Running(Some(engine)), events, downloads: root.join("Downloads"), root, tag: tag.into(), identity, settings }
}

fn node(tag: &str) -> Node {
    node_with(tag, Settings::default(), None)
}

impl Node {
    /// Quits and starts again on the same data, with `meanwhile` run in between.
    fn restart(&mut self, meanwhile: impl FnOnce(&Path)) {
        self.engine.0.take().unwrap().shutdown();
        meanwhile(&self.root.join("data"));
        let (engine, events) = start(&self.root, &self.tag, &self.identity, &self.settings);
        self.engine.0 = Some(engine);
        self.events = events;
    }

    fn addr(&self) -> Target {
        Target::Address(format!("127.0.0.1:{}", self.engine.port()))
    }

    fn wait<T>(&self, what: &str, mut f: impl FnMut(&Event) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(e) => {
                    if let Some(v) = f(&e) {
                        return v;
                    }
                }
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    fn wait_final(&self, id: u64) -> zipp_core::engine::TransferInfo {
        self.wait("final state", |e| match e {
            Event::Transfer(i) if i.id == id && i.state.is_final() => Some(i.clone()),
            _ => None,
        })
    }

    fn wait_any_final(&self) -> zipp_core::engine::TransferInfo {
        self.wait("final state", |e| match e {
            Event::Transfer(i) if i.state.is_final() => Some(i.clone()),
            _ => None,
        })
    }

    /// Waits for a received transfer other than `earlier` to start without a request, and
    /// returns where it started.
    fn wait_resumed(&self, earlier: u64) -> u64 {
        self.wait("resumed transfer", |e| match e {
            Event::Incoming(_) => panic!("asked again"),
            Event::Transfer(i) if i.id != earlier && i.direction == Direction::Received && i.state == TransferState::Transferring => Some(i.done),
            _ => None,
        })
    }

    fn wait_incoming(&self) -> zipp_core::engine::IncomingRequest {
        self.wait("incoming request", |e| match e {
            Event::Incoming(r) => Some(r.clone()),
            _ => None,
        })
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // Stopped first: a running engine can still write its history into the folder.
        if let Some(e) = self.engine.0.take() {
            e.shutdown();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn write_pattern(path: &Path, len: u64, seed: u64) {
    use std::io::Write;
    let mut f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut x = seed | 1;
    let mut left = len;
    let mut buf = vec![0u8; 1 << 16];
    while left > 0 {
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
        let n = left.min(buf.len() as u64) as usize;
        f.write_all(&buf[..n]).unwrap();
        left -= n as u64;
    }
}

/// Every file and folder under `dir`, relative, with file contents' hashes.
fn tree(dir: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let e = e.unwrap();
            let rel = e.path().strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/");
            if e.file_type().unwrap().is_dir() {
                out.push((rel, None));
                stack.push(e.path());
            } else {
                let bytes = std::fs::read(e.path()).unwrap();
                out.push((rel, Some(ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref().to_vec())));
            }
        }
    }
    out.sort();
    out
}

fn no_partials(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with(".zipp-part"), "partial left behind: {name}");
        }
    }
}

#[test]
fn single_file_arrives_intact() {
    let a = node("single-a");
    let b = node("single-b");
    let src = a.root.join("hello.bin");
    write_pattern(&src, 3_000_001, 7);
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let req = b.wait_incoming();
    assert_eq!(req.title, "hello.bin");
    assert_eq!(req.bytes, 3_000_001);
    assert!(!req.trusted);
    assert_eq!(req.peer.id, a.engine.id(), "receiver sees the sender's real ID");
    b.engine.respond(req.id, true);
    let done = a.wait_final(id);
    assert_eq!(done.state, TransferState::Done, "{done:?}");
    let got = b.wait_any_final();
    assert_eq!(got.state, TransferState::Done);
    assert_eq!(got.saved_to, vec![b.downloads.join("hello.bin")]);
    assert_eq!(std::fs::read(b.downloads.join("hello.bin")).unwrap(), std::fs::read(&src).unwrap());
    no_partials(&b.downloads);
    // History on both sides.
    assert_eq!(a.engine.history()[0].outcome, "Done");
    assert_eq!(b.engine.history()[0].title, "hello.bin");
}

#[test]
fn folders_keep_their_structure() {
    let a = node("tree-a");
    let b = node("tree-b");
    let src = a.root.join("Album 東京 🎉");
    std::fs::create_dir_all(src.join("nested/deeper/deepest")).unwrap();
    std::fs::create_dir_all(src.join("empty folder")).unwrap();
    write_pattern(&src.join("nested/deeper/deepest/big.dat"), 5_000_000, 1);
    write_pattern(&src.join("nested/Résumé.txt"), 1234, 2);
    std::fs::write(src.join("empty.txt"), b"").unwrap();
    for i in 0..50 {
        write_pattern(&src.join(format!("nested/many-{i:03}.bin")), i * 1000, i);
    }
    let loose = a.root.join("loose.txt");
    std::fs::write(&loose, b"loose").unwrap();

    let id = a.engine.send(b.addr(), vec![src.clone(), loose.clone()]);
    let req = b.wait_incoming();
    assert_eq!(req.title, "Album 東京 🎉 and 1 more");
    assert_eq!(req.files, 54);
    b.engine.respond(req.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
    assert_eq!(tree(&b.downloads.join("Album 東京 🎉")), tree(&src));
    assert_eq!(std::fs::read(b.downloads.join("loose.txt")).unwrap(), b"loose");
    no_partials(&b.downloads);
}

#[test]
fn modified_times_are_kept() {
    let a = node("mtime-a");
    let b = node("mtime-b");
    let src = a.root.join("old.txt");
    std::fs::write(&src, b"old").unwrap();
    let when = std::time::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    std::fs::File::options().write(true).open(&src).unwrap().set_modified(when).unwrap();
    let id = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
    let got = std::fs::metadata(b.downloads.join("old.txt")).unwrap().modified().unwrap();
    assert_eq!(got, when);
}

#[test]
fn duplicates_get_numbered_and_nothing_is_overwritten() {
    let a = node("dup-a");
    let b = node("dup-b");
    std::fs::create_dir_all(&b.downloads).unwrap();
    std::fs::write(b.downloads.join("report.pdf"), b"precious").unwrap();
    let src = a.root.join("report.pdf");
    std::fs::write(&src, b"incoming").unwrap();
    for expect in ["report (2).pdf", "report (3).pdf"] {
        let id = a.engine.send(b.addr(), vec![src.clone()]);
        let r = b.wait_incoming();
        b.engine.respond(r.id, true);
        assert_eq!(a.wait_final(id).state, TransferState::Done);
        let got = b.wait_any_final();
        assert_eq!(got.saved_to, vec![b.downloads.join(expect)]);
    }
    assert_eq!(std::fs::read(b.downloads.join("report.pdf")).unwrap(), b"precious");
}

#[test]
fn declining_tells_the_sender() {
    let a = node("decline-a");
    let b = node("decline-b");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"xyz").unwrap();
    let id = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, false);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::Declined));
    assert!(!b.downloads.join("x.txt").exists());
    // History keeps how big it was, not only how much went (none of it).
    let h = &a.engine.history()[0];
    assert_eq!((h.files, h.bytes, h.offered), (1, 0, Some(3)));
}

#[test]
fn an_unusable_download_folder_is_reported_on_both_sides() {
    let a = node("nofolder-a");
    // A folder "inside" a file can never be made, like one on an unplugged drive.
    let blocker = std::env::temp_dir().join(format!("zipp-e2e-blocker-{}", std::process::id()));
    std::fs::write(&blocker, b"not a folder").unwrap();
    let b = node_with("nofolder-b", Settings { download_dir: Some(blocker.join("Downloads")), ..Settings::default() }, None);
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = a.engine.send(b.addr(), vec![src]);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::CantSave));
    let TransferState::Failed(why) = b.wait_any_final().state else { panic!() };
    assert!(why.contains("download folder"), "{why}");
    let _ = std::fs::remove_file(&blocker);
}

#[test]
fn quitting_with_a_request_waiting_is_not_a_decline() {
    let a = node("closing-a");
    let b = node("closing-b");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    // What quitting does first.
    b.engine.cancel_all();
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::Closing));
    let mine = b.wait_final(r.id);
    assert_eq!(mine.state, TransferState::Cancelled { by_peer: false });
}

#[test]
fn sender_can_withdraw_before_an_answer() {
    let a = node("withdraw-a");
    let b = node("withdraw-b");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    a.engine.cancel(id);
    assert_eq!(a.wait_final(id).state, TransferState::Cancelled { by_peer: false });
    b.wait("withdrawn", |e| matches!(e, Event::IncomingWithdrawn(i) if *i == r.id).then_some(()));
}

fn big_transfer_then(cancel_on_receiver: bool) {
    let a = node(if cancel_on_receiver { "rcancel-a" } else { "scancel-a" });
    let b = node(if cancel_on_receiver { "rcancel-b" } else { "scancel-b" });
    let src = a.root.join("big.bin");
    write_pattern(&src, 400 << 20, 3);
    let id = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    // Wait until bytes are flowing, then stop it.
    b.wait("progress", |e| matches!(e, Event::Transfer(i) if i.id == r.id && i.done > 0).then_some(()));
    if cancel_on_receiver {
        b.engine.cancel(r.id);
        assert_eq!(a.wait_final(id).state, TransferState::Cancelled { by_peer: true });
        assert_eq!(b.wait_final(r.id).state, TransferState::Cancelled { by_peer: false });
    } else {
        a.engine.cancel(id);
        assert_eq!(a.wait_final(id).state, TransferState::Cancelled { by_peer: false });
        assert_eq!(b.wait_final(r.id).state, TransferState::Cancelled { by_peer: true });
    }
    no_partials(&b.downloads);
    assert!(!b.downloads.join("big.bin").exists());
    assert_eq!(kept_records(&b), 0, "a cancel isn't kept for later");
}

/// Quitting the app (or Windows shutting down) mid-transfer isn't cancelling: the receiver
/// keeps what arrived, and sending again carries on.
fn big_transfer_then_quit(on_receiver: bool) {
    let a = node(if on_receiver { "rquit-a" } else { "squit-a" });
    let b = node(if on_receiver { "rquit-b" } else { "squit-b" });
    let src = a.root.join("big.bin");
    write_pattern(&src, 400 << 20, 4);
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    b.wait("progress", |e| matches!(e, Event::Transfer(i) if i.id == r.id && i.done > 0).then_some(()));
    if on_receiver {
        b.engine.cancel_all();
        let TransferState::Failed(why) = a.wait_final(id).state else { panic!() };
        assert!(why.contains("closed on the other device"), "{why}");
    } else {
        a.engine.cancel_all();
        a.wait_final(id);
    }
    let TransferState::Failed(why) = b.wait_final(r.id).state else { panic!() };
    assert!(why.contains("kept"), "{why}");
    assert_eq!(partial_names(&b.downloads).len(), 1);
    assert_eq!(kept_records(&b), 1);
    if on_receiver {
        // Started again, the receiver would load the record; this one just checks it was kept.
        return;
    }
    // Sent again a moment later: it carries on, without asking a second time.
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let resumed_at = b.wait_resumed(r.id);
    assert!(resumed_at > 0, "{resumed_at}");
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    assert_eq!(tree(&b.downloads), vec![("big.bin".to_string(), Some(ring::digest::digest(&ring::digest::SHA256, &std::fs::read(&src).unwrap()).as_ref().to_vec()))]);
    assert_eq!(kept_records(&b), 0);
}

#[test]
fn receiver_quitting_keeps_what_arrived() {
    big_transfer_then_quit(true);
}

#[test]
fn sender_quitting_then_sending_again_carries_on() {
    big_transfer_then_quit(false);
}

#[test]
fn receiver_cancel_cleans_up() {
    big_transfer_then(true);
}

#[test]
fn sender_cancel_cleans_up() {
    big_transfer_then(false);
}

fn partial_names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).map(|rd| rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".zipp-part")).collect()).unwrap_or_default()
}

fn kept_records(node: &Node) -> usize {
    let s: zipp_core::resume::Store = zipp_core::store::load(&node.root.join("data").join("partials.json"));
    s.items.len()
}

#[test]
fn sender_vanishing_mid_file_keeps_what_arrived() {
    // A raw client sends part of a file and drops the connection without a word, as a crashed
    // app or a pulled cable would. What arrived stays, under its partial name, for next time.
    let b = node("vanish-b");
    let port = b.engine.port();
    let client = std::thread::spawn(move || raw::vanish_mid_file(port));
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    client.join().unwrap();
    let end = b.wait_final(r.id);
    let TransferState::Failed(why) = &end.state else { panic!("{end:?}") };
    assert!(why.contains("kept"), "{why}");
    assert_eq!(partial_names(&b.downloads).len(), 1);
    assert_eq!(kept_records(&b), 1);
}

#[test]
fn asking_whether_a_send_arrived_never_sends_it_again() {
    let b = node("check-b");
    let port = b.engine.port();
    let sender = Identity::generate().unwrap();
    // Never here: said so at once, without asking anyone or making room for it.
    assert_eq!(raw::check_as(port, &sender, "never.bin", 1 << 20, None, true), Some(Msg::Decline(DeclineReason::NotHere)));
    // Sent longer ago than what arrived is remembered: it can't be said.
    assert_eq!(raw::check_aged(port, &sender, "never.bin", 1 << 20, None, true, 8 * 24 * 60 * 60), Some(Msg::Decline(DeclineReason::Forgotten)));
    assert!(b.events.try_iter().all(|e| !matches!(e, Event::Incoming(_))), "nobody was asked");
    assert!(partial_names(&b.downloads).is_empty());

    // Part of it here: the rest may follow.
    let id = sender.clone();
    let client = std::thread::spawn(move || raw::vanish_after(port, &id, "part.bin", 1 << 20, None, &[7u8; 300_000]));
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    client.join().unwrap();
    assert!(matches!(b.wait_final(r.id).state, TransferState::Failed(_)));
    // Asked without the rest to follow (the files changed since): said, and what's here kept.
    assert_eq!(raw::check_as(port, &sender, "part.bin", 1 << 20, None, false), Some(Msg::Decline(DeclineReason::Partly)));
    assert_eq!(kept_records(&b), 1);
    let answer = raw::check_as(port, &sender, "part.bin", 1 << 20, None, true);
    assert!(matches!(&answer, Some(Msg::Accept { resume }) if resume.len() == 1 && resume[0].0 == 0 && resume[0].1 > 0), "{answer:?}");
    // From another device, the same names are no record of anything.
    assert_eq!(raw::check_as(port, &Identity::generate().unwrap(), "part.bin", 1 << 20, None, true), Some(Msg::Decline(DeclineReason::NotHere)));

    // On record, but gone from the disk (deleted, or put in place as the device stopped): it
    // can't be said, rather than "not here", and nothing is sent again from the start.
    std::thread::sleep(Duration::from_millis(500));
    for name in partial_names(&b.downloads) {
        std::fs::remove_file(b.downloads.join(name)).unwrap();
    }
    assert_eq!(raw::check_as(port, &sender, "part.bin", 1 << 20, None, false), Some(Msg::Decline(DeclineReason::Forgotten)));
    assert_eq!(raw::check_as(port, &sender, "part.bin", 1 << 20, None, true), Some(Msg::Decline(DeclineReason::Forgotten)));
    assert!(b.events.try_iter().all(|e| !matches!(e, Event::Incoming(_))), "nobody was asked");
}

#[test]
fn an_interrupted_transfer_carries_on_where_it_stopped() {
    let sender = Identity::generate().unwrap();
    let b = node("resume-b");
    let src_dir = scratch("resume-src");
    let src = src_dir.join("movie.bin");
    let size: u64 = 3 << 20;
    write_pattern(&src, size, 11);
    let modified = std::fs::metadata(&src).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    let head = std::fs::read(&src).unwrap()[..1 << 20].to_vec();

    // First attempt: the same device gets a megabyte across, then the connection drops.
    let port = b.engine.port();
    let id = sender.clone();
    let client = std::thread::spawn(move || raw::vanish_after(port, &id, "movie.bin", size, Some(modified), &head));
    let r = b.wait_incoming();
    assert_eq!(r.resume_from, 0);
    b.engine.respond(r.id, true);
    client.join().unwrap();
    assert!(matches!(b.wait_final(r.id).state, TransferState::Failed(_)));
    assert_eq!(kept_records(&b), 1);

    // Second attempt, from the real app on that device: it picks up from what's on disk, and
    // since it was accepted a moment ago, without asking again.
    let a = node_with("resume-a", Settings::default(), Some(sender));
    let t = a.engine.send(b.addr(), vec![src.clone()]);
    let resumed_at = b.wait_resumed(r.id);
    assert!(resumed_at > 0 && resumed_at <= 1 << 20, "{resumed_at}");
    let done = a.wait_final(t);
    assert_eq!(done.state, TransferState::Done, "{done:?}");
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    assert_eq!(std::fs::read(b.downloads.join("movie.bin")).unwrap(), std::fs::read(&src).unwrap());
    no_partials(&b.downloads);
    assert_eq!(kept_records(&b), 0);
    let _ = std::fs::remove_dir_all(&src_dir);
}

/// A relay between two engines that cuts its first connection once `cut_after` bytes have gone
/// through it, as Wi-Fi dropping out would, and passes later connections untouched.
fn flaky_relay(to: u16, cut_after: u64) -> u16 {
    relay_that_drops(to, to, cut_after, true)
}

/// The same, with later connections going to `then`; `both`: whether the receiving end is told too, or just hears nothing more, as when
/// the sender walks out of range.
fn relay_that_drops(to: u16, then: u16, cut_after: u64, both: bool) -> u16 {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let mut left_open = Vec::new();
        for (k, client) in listener.incoming().enumerate() {
            let Ok(client) = client else { return };
            let Ok(server) = TcpStream::connect(("127.0.0.1", if k == 0 { to } else { then })) else { return };
            let limit = if k == 0 { cut_after } else { u64::MAX };
            if k == 0 && !both {
                left_open.push(server.try_clone().unwrap());
            }
            let (mut back_from, mut back_to) = (server.try_clone().unwrap(), client.try_clone().unwrap());
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut back_from, &mut back_to);
                let _ = back_to.shutdown(Shutdown::Write);
            });
            std::thread::spawn(move || {
                let (mut c, mut s) = (client, server);
                let mut buf = vec![0u8; 64 << 10];
                let mut moved = 0u64;
                while let Ok(n @ 1..) = c.read(&mut buf) {
                    if s.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    moved += n as u64;
                    if moved >= limit {
                        if !both {
                            // Until the sender has filled the line and is waiting to write more.
                            std::thread::sleep(Duration::from_secs(1));
                        }
                        let _ = c.shutdown(Shutdown::Both);
                        if both {
                            let _ = s.shutdown(Shutdown::Both);
                        }
                        return;
                    }
                }
                let _ = s.shutdown(Shutdown::Write);
            });
        }
    });
    port
}

#[test]
fn a_dropped_connection_reconnects_and_carries_on_by_itself() {
    let a = node("flaky-a");
    let b = node("flaky-b");
    let src = a.root.join("film.bin");
    write_pattern(&src, 64 << 20, 9);
    let relay = flaky_relay(b.engine.port(), 16 << 20);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{relay}")), vec![src.clone()]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    // The line goes dead part-way. The sender says so and tries again...
    a.wait("reconnecting", |e| match e {
        Event::Transfer(i) if i.id == id && i.state.is_final() => panic!("ended: {i:?}"),
        Event::Transfer(i) if i.id == id && i.state == TransferState::Reconnecting => Some(()),
        _ => None,
    });
    // ...and the receiver takes it up from where it stopped, without asking again.
    let resumed_at = b.wait_resumed(r.id);
    assert!(resumed_at > 0, "{resumed_at}");
    let done = a.wait_final(id);
    assert_eq!(done.state, TransferState::Done, "{done:?}");
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    assert_eq!(std::fs::read(b.downloads.join("film.bin")).unwrap(), std::fs::read(&src).unwrap());
    no_partials(&b.downloads);
    assert_eq!(kept_records(&b), 0);
}

/// A typed address is whoever answers there, but once somebody accepted, the rest is for them: not
/// for another device that has the address when the line comes back.
#[test]
fn the_rest_goes_only_to_whoever_accepted() {
    let (a, b, c) = (node("rest-a"), node("rest-b"), node("rest-c"));
    let src = a.root.join("film.bin");
    write_pattern(&src, 64 << 20, 9);
    let relay = relay_that_drops(b.engine.port(), c.engine.port(), 16 << 20, true);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{relay}")), vec![src]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    // The line drops, and so does the first try at coming back: it found somebody else.
    for _ in 0..2 {
        let peer = a.wait("reconnecting", |e| match e {
            Event::Transfer(i) if i.id == id && i.state.is_final() => panic!("ended: {i:?}"),
            Event::Transfer(i) if i.id == id && i.state == TransferState::Reconnecting => i.peer.clone(),
            _ => None,
        });
        assert_eq!(peer.id, b.identity.id);
    }
    a.engine.cancel(id);
    a.wait_final(id);
    assert!(!c.events.try_iter().any(|e| matches!(e, Event::Incoming(_))), "the other device was asked");
}

/// The sender knows the line dropped and is back in two seconds; the receiver's old connection
/// just went quiet. It lets go of what it has at once, rather than when it's found dead.
#[test]
fn a_connection_gone_quiet_makes_way_for_the_sender_coming_back() {
    let a = node("quiet-a");
    let b = node("quiet-b");
    let src = a.root.join("film.bin");
    write_pattern(&src, 64 << 20, 9);
    let relay = relay_that_drops(b.engine.port(), b.engine.port(), 16 << 20, false);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{relay}")), vec![src.clone()]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    let dropped = a.wait("reconnecting", |e| match e {
        Event::Transfer(i) if i.id == id && i.state == TransferState::Reconnecting => Some(Instant::now()),
        _ => None,
    });
    let resumed_at = b.wait_resumed(r.id);
    let took = dropped.elapsed();
    assert!(resumed_at > 0 && took < Duration::from_secs(8), "from {resumed_at} after {took:?}");
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    assert_eq!(std::fs::read(b.downloads.join("film.bin")).unwrap(), std::fs::read(&src).unwrap());
    no_partials(&b.downloads);
    assert_eq!(kept_records(&b), 0);
}

/// An address that swallows connections (a VPN that's off, say) comes before the one that works.
#[cfg(target_os = "linux")]
#[test]
fn an_address_that_never_answers_doesnt_hold_up_one_that_does() {
    use std::net::{Ipv4Addr, SocketAddr};
    let hole = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    hole.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
    hole.listen(0).unwrap();
    let dead = hole.local_addr().unwrap().as_socket().unwrap();
    // With its queue full, the system ignores any more.
    let _waiting: Vec<_> = (0..4)
        .map(|_| {
            let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
            s.set_nonblocking(true).unwrap();
            let _ = s.connect(&dead.into());
            s
        })
        .collect();
    let a = node("race-a");
    let b = node("race-b");
    let src = a.root.join("note.txt");
    std::fs::write(&src, b"hello").unwrap();
    let real = SocketAddr::from((Ipv4Addr::LOCALHOST, b.engine.port()));
    let t = Instant::now();
    let id = a.engine.send(Target::Pinned { id: b.engine.id(), addrs: vec![dead, real] }, vec![src]);
    let r = b.wait_incoming();
    assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
}

/// The same for one that takes the connection and then says nothing, as a VPN or proxy can.
#[test]
fn an_address_that_takes_the_call_and_says_nothing_doesnt_hold_up_another() {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    let mute = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let a = node("mute-a");
    let b = node("mute-b");
    let src = a.root.join("note.txt");
    std::fs::write(&src, b"hello").unwrap();
    let real = SocketAddr::from((Ipv4Addr::LOCALHOST, b.engine.port()));
    let t = Instant::now();
    let id = a.engine.send(Target::Pinned { id: b.engine.id(), addrs: vec![mute.local_addr().unwrap(), real] }, vec![src]);
    let r = b.wait_incoming();
    assert!(t.elapsed() < Duration::from_secs(2), "took {:?}", t.elapsed());
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
}

/// With no way through at all, what's said is what an address answered, not that another was
/// silent, though the silence is known last.
#[test]
fn a_real_answer_is_told_over_a_silent_address() {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    let mute = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    // Bound but not listening, so it refuses and nothing else can take the port.
    let closed = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    closed.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
    let shut = closed.local_addr().unwrap().as_socket().unwrap();
    let a = node("told-a");
    let b = node("told-b");
    let src = a.root.join("note.txt");
    std::fs::write(&src, b"hello").unwrap();
    let id = a.engine.send(Target::Pinned { id: b.engine.id(), addrs: vec![mute.local_addr().unwrap(), shut] }, vec![src]);
    let end = a.wait_final(id).state;
    assert!(matches!(&end, TransferState::Failed(why) if why.contains("isn't open")), "{end:?}");
}

/// So is there being no way to an address, known at once.
#[cfg(target_os = "linux")]
#[test]
fn no_way_to_an_address_is_told_over_a_silent_one() {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    let mute = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    // Linux won't open a connection to the broadcast address, so nothing is sent.
    let nowhere = SocketAddr::from((Ipv4Addr::BROADCAST, 9));
    let a = node("nowhere-a");
    let b = node("nowhere-b");
    let src = a.root.join("note.txt");
    std::fs::write(&src, b"hello").unwrap();
    let id = a.engine.send(Target::Pinned { id: b.engine.id(), addrs: vec![mute.local_addr().unwrap(), nowhere] }, vec![src]);
    let end = a.wait_final(id).state;
    assert!(matches!(&end, TransferState::Failed(why) if why.contains("255.255.255.255")), "{end:?}");
}

/// Small files go many at a time and big ones in pieces: any mix of them lands as it was, in
/// the names it had, including the longest a disk takes.
#[test]
fn small_and_big_files_in_any_order_arrive_intact() {
    let a = node("mix-a");
    let b = node("mix-b");
    let dir = a.root.join("Mixed");
    std::fs::create_dir_all(dir.join("inner")).unwrap();
    let sizes = [0, 1, 32 * 1024 - 1, 32 * 1024, 32 * 1024 + 1, 0, 256 * 1024, 256 * 1024 + 1, 5, 700_000, 0, 0];
    for k in 0..240u64 {
        let at = if k % 3 == 0 { dir.join("inner") } else { dir.clone() };
        write_pattern(&at.join(format!("{k:03}.bin")), sizes[k as usize % sizes.len()], k);
    }
    for k in 0..1500u64 {
        std::fs::write(dir.join("inner").join(format!("empty {k}")), b"").unwrap();
    }
    let long = a.root.join(format!("{}.txt", "n".repeat(251)));
    std::fs::write(&long, b"a long name").unwrap();
    let id = a.engine.send(b.addr(), vec![dir.clone(), long.clone()]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    let done = a.wait_final(id);
    assert_eq!(done.state, TransferState::Done, "{done:?}");
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    assert_eq!(tree(&b.downloads.join("Mixed")), tree(&dir));
    assert_eq!(std::fs::read(b.downloads.join(long.file_name().unwrap())).unwrap(), b"a long name");
    no_partials(&b.downloads);
}

#[test]
fn several_files_carry_on_even_when_some_never_started() {
    // The line drops during the first of three files: the other two were never created on
    // the receiver, and that mustn't throw away what did arrive.
    let a = node("multi-a");
    let b = node("multi-b");
    let srcs: Vec<PathBuf> = (0..3u64)
        .map(|k| {
            let p = a.root.join(format!("part {k}.bin"));
            write_pattern(&p, 24 << 20, 20 + k);
            p
        })
        .collect();
    let relay = flaky_relay(b.engine.port(), 12 << 20);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{relay}")), srcs.clone());
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    let resumed_at = b.wait_resumed(r.id);
    assert!(resumed_at > 0, "picked up, not started over");
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    for s in &srcs {
        assert_eq!(std::fs::read(b.downloads.join(s.file_name().unwrap())).unwrap(), std::fs::read(s).unwrap());
    }
    no_partials(&b.downloads);
    assert_eq!(kept_records(&b), 0);
}

#[test]
fn two_transfers_of_the_same_name_at_once_keep_apart() {
    // Two devices send a file called the same thing at the same moment. Neither file exists
    // on disk until its data starts, so the names are kept apart while they're planned.
    let a1 = node("same-a1");
    let a2 = node("same-a2");
    let b = node("same-b");
    let (s1, s2) = (a1.root.join("IMG_0001.jpg"), a2.root.join("IMG_0001.jpg"));
    write_pattern(&s1, 8 << 20, 31);
    write_pattern(&s2, 8 << 20, 32);
    let t1 = a1.engine.send(b.addr(), vec![s1.clone()]);
    let r1 = b.wait_incoming();
    let t2 = a2.engine.send(b.addr(), vec![s2.clone()]);
    let r2 = b.wait_incoming();
    assert_ne!(r1.names, r2.names, "planned under different names");
    b.engine.respond(r1.id, true);
    b.engine.respond(r2.id, true);
    assert_eq!(a1.wait_final(t1).state, TransferState::Done);
    assert_eq!(a2.wait_final(t2).state, TransferState::Done);
    let (n1, n2) = (&r1.names[0], &r2.names[0]);
    assert_eq!(std::fs::read(b.downloads.join(n1)).unwrap(), std::fs::read(&s1).unwrap());
    assert_eq!(std::fs::read(b.downloads.join(n2)).unwrap(), std::fs::read(&s2).unwrap());
    no_partials(&b.downloads);
}

#[test]
fn a_file_changed_since_starts_over_under_its_own_name() {
    let sender = Identity::generate().unwrap();
    let b = node("resume-changed-b");
    let port = b.engine.port();
    let id = sender.clone();
    let client = std::thread::spawn(move || raw::vanish_after(port, &id, "x.bin", 2 << 20, Some(1), &[5u8; 1 << 20]));
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    client.join().unwrap();
    b.wait_final(r.id);
    assert_eq!(partial_names(&b.downloads), vec!["x.bin.zipp-part".to_string()]);

    // The same name, edited since: nothing to pick up, and the old part is out of the way.
    let id = sender.clone();
    let client = std::thread::spawn(move || raw::offer_as(port, &id, "x.bin", 2 << 20, Some(2)));
    let r = b.wait_incoming();
    assert_eq!(r.resume_from, 0);
    assert_eq!(r.title, "x.bin", "not numbered: the stale part was cleared first");
    b.engine.respond(r.id, false);
    client.join().unwrap();
    b.wait_final(r.id);
    assert!(partial_names(&b.downloads).is_empty());
    assert_eq!(kept_records(&b), 0);
}

#[test]
fn declining_a_resumable_transfer_throws_the_rest_away() {
    let sender = Identity::generate().unwrap();
    let mut b = node("resume-decline-b");
    let port = b.engine.port();
    let head = vec![5u8; 1 << 20];
    let id = sender.clone();
    let h = head.clone();
    let client = std::thread::spawn(move || raw::vanish_after(port, &id, "x.bin", 2 << 20, Some(1), &h));
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    client.join().unwrap();
    b.wait_final(r.id);
    assert_eq!(partial_names(&b.downloads).len(), 1);

    // An hour on (and the app restarted), the same files come again: this time it asks.
    b.restart(|data| {
        let path = data.join("partials.json");
        let mut s: zipp_core::resume::Store = zipp_core::store::load(&path);
        s.items.iter_mut().for_each(|p| p.when -= 3600);
        zipp_core::store::save(&path, &s).unwrap();
    });
    let port = b.engine.port();
    let id = sender.clone();
    let client = std::thread::spawn(move || raw::offer_as(port, &id, "x.bin", 2 << 20, Some(1)));
    let r = b.wait_incoming();
    assert!(r.resume_from > 0);
    b.engine.respond(r.id, false);
    assert!(matches!(client.join().unwrap(), Some(Msg::Decline(DeclineReason::Declined))));
    b.wait_final(r.id);
    // The cleanup runs in the background.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !partial_names(&b.downloads).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(partial_names(&b.downloads).is_empty());
    assert_eq!(kept_records(&b), 0);
}

#[test]
fn a_lying_hash_is_caught() {
    let b = node("liar-b");
    let port = b.engine.port();
    let client = std::thread::spawn(move || raw::wrong_hash(port));
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    let answer = client.join().unwrap();
    assert!(matches!(answer, Some(zipp_core::proto::Msg::Abort { reason: zipp_core::proto::AbortReason::IntegrityFailed, .. })), "{answer:?}");
    let end = b.wait_final(r.id);
    assert!(matches!(&end.state, TransferState::Failed(why) if why.contains("intact")), "{end:?}");
    no_partials(&b.downloads);
}

#[test]
fn more_data_than_announced_is_refused() {
    let b = node("overrun-b");
    let port = b.engine.port();
    let client = std::thread::spawn(move || raw::overrun(port));
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    let answer = client.join().unwrap();
    assert!(matches!(answer, Some(zipp_core::proto::Msg::Abort { reason: zipp_core::proto::AbortReason::Protocol, .. })), "{answer:?}");
    b.wait_final(r.id);
    no_partials(&b.downloads);
}

#[test]
fn a_sender_marked_as_mine_sends_without_asking() {
    let a = node("mine-a");
    let b = node("mine-b");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();

    // The first time, B asks, and both screens show the same code while it does.
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let r = b.wait_incoming();
    b.engine.asking(r.id);
    let code = a.wait("the code while waiting", |e| match e {
        Event::Transfer(t) if t.id == id && t.state == TransferState::Waiting => t.code.clone(),
        _ => None,
    });
    assert_eq!(r.code.as_ref(), Some(&code), "both screens show the same code");
    assert_eq!(code.len(), 9);
    assert!(!r.trusted);
    b.engine.asking(r.id);
    b.engine.accept_as_mine(r.id);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
    assert_eq!(b.engine.trusted()[0].id, a.engine.id());
    assert!(a.engine.trusted().is_empty(), "only the receiver decides whose device the sender is");

    // From then on it doesn't ask.
    let id = a.engine.send(Target::Device(b.engine.id()), vec![src.clone()]);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    assert_eq!(b.wait_any_final().state, TransferState::Done);
    assert!(b.downloads.join("x (2).txt").exists());

    // Until it's no longer marked as B's.
    b.engine.forget(a.engine.id()).unwrap();
    let id = a.engine.send(Target::Device(b.engine.id()), vec![src]);
    let r = b.wait_incoming();
    assert!(!r.trusted);
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
    assert!(b.engine.trusted().is_empty());
}

#[test]
fn an_older_sender_gets_no_code_and_cant_be_marked_as_mine() {
    let b = node("old-sender-b");
    let port = b.engine.port();
    let old = Identity::generate().unwrap();
    let client = std::thread::spawn(move || raw::offer_as(port, &old, "x.txt", 1, None));
    let r = b.wait_incoming();
    assert_eq!(r.code, None, "its own code could be faked, so none is shown");
    b.engine.asking(r.id);
    b.engine.accept_as_mine(r.id);
    let answer = client.join().unwrap();
    assert!(matches!(answer, Some(Msg::Accept { .. })), "still accepted this once: {answer:?}");
    b.wait_any_final();
    assert!(b.engine.trusted().is_empty());
}

#[test]
fn an_older_receiver_gets_files_but_no_code_is_shown() {
    let a = node("old-receiver-a");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"hello").unwrap();
    let old = raw::Server::start(zipp_core::ALPN_OLD);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{}", old.port)), vec![src]);
    let got = std::thread::spawn(move || old.take_one_file());
    let i = a.wait("waiting", |e| match e {
        Event::Transfer(t) if t.id == id && t.state == TransferState::Waiting => Some(t.clone()),
        _ => None,
    });
    assert!(i.no_code, "so the window can say to update the other one");
    let end = a.wait_final(id);
    assert_eq!((end.state, end.code), (TransferState::Done, None));
    assert_eq!(got.join().unwrap(), b"hello");
}

/// Both engines talk to someone in the middle, who does everything they can with each: whatever
/// they tell either side is fixed before they know what the other's code will be.
#[test]
fn somebody_in_the_middle_gets_two_different_codes() {
    let a = node("middle-a");
    let b = node("middle-b");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let middle = raw::Server::start(zipp_core::ALPN);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{}", middle.port)), vec![src]);
    let to = b.engine.port();
    let sit = std::thread::spawn(move || middle.pass_on(to));
    let there = b.wait_incoming();
    b.engine.asking(there.id);
    let here = a.wait("the code while waiting", |e| match e {
        Event::Transfer(t) if t.id == id && t.state == TransferState::Waiting => t.code.clone(),
        _ => None,
    });
    assert_ne!(there.code, Some(here));
    // Nor can they write the other side's code where it would be read.
    assert_eq!(there.peer.name, "Bob's PC #### #307");
    b.engine.respond(there.id, false);
    sit.join().unwrap();
    let end = a.wait_final(id);
    assert!(matches!(end.state, TransferState::Declined(_)));
    assert_eq!(end.peer.unwrap().name, "Bob's PC #### #307");
}

#[test]
fn a_number_other_than_the_sealed_one_is_refused() {
    let a = node("seal-a");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let liar = raw::Server::start(zipp_core::ALPN);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{}", liar.port)), vec![src]);
    let lie = std::thread::spawn(move || liar.reveal_another());
    let end = a.wait("the end, with no code shown", |e| match e {
        Event::Transfer(t) if t.id == id => {
            assert_eq!(t.code, None);
            t.state.is_final().then(|| t.clone())
        }
        _ => None,
    });
    assert!(matches!(&end.state, TransferState::Failed(why) if why.contains("didn't add up")), "{end:?}");
    assert_eq!(lie.join().unwrap(), Some(Msg::Cancel), "and nothing was sent");
}

/// A sender learns what makes the code only when the person is being asked about it, not while it
/// waits behind another; one that goes once it has the code keeps its place for a little while.
/// So nobody gets to try thousands unseen.
#[test]
fn each_try_for_a_code_is_seen_and_there_are_few() {
    let b = node("tries-b");
    let port = b.engine.port();
    for _ in 0..4 {
        let mut mallory = raw::Trying::start(port);
        let r = b.wait_incoming();
        assert_eq!(mallory.hears(300), None, "not asked about yet, so nothing is told");
        b.engine.asking(r.id);
        assert!(matches!(mallory.hears(10_000), Some(Msg::Reveal(_))));
        drop(mallory);
        b.wait("withdrawn", |e| matches!(e, Event::IncomingWithdrawn(id) if *id == r.id).then_some(()));
    }
    assert_eq!(raw::Trying::start(port).hears(3_000), Some(Msg::Decline(DeclineReason::Busy)));
    // And without telling its own number first, it's told nothing at all.
    assert_eq!(raw::skip_the_nonce(port), None);
    assert!(!b.events.try_iter().any(|e| matches!(e, Event::Incoming(_))), "nor is anyone asked");
    // The places come back.
    std::thread::sleep(Duration::from_secs(6));
    let mut again = raw::Trying::start(port);
    let r = b.wait_incoming();
    b.engine.asking(r.id);
    assert!(matches!(again.hears(10_000), Some(Msg::Reveal(_))));
}

/// Nobody can have compared a code the sender was never given.
#[test]
fn mine_without_having_been_asked_is_only_accepted() {
    let b = node("unasked-b");
    let mut sender = raw::Trying::start(b.engine.port());
    let r = b.wait_incoming();
    b.engine.accept_as_mine(r.id);
    assert!(matches!(sender.hears(10_000), Some(Msg::Accept { .. })));
    assert!(b.engine.trusted().is_empty());
}

#[test]
fn a_strangers_own_words_arent_shown_when_it_fails() {
    let a = node("words-a");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let server = raw::Server::start(zipp_core::ALPN);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{}", server.port)), vec![src]);
    let liar = std::thread::spawn(move || server.accept_then_stop("x.txt: waiting for Bob. Code 4829 1307"));
    assert_eq!(a.wait_final(id).state, TransferState::Failed("The other device couldn't save a file".into()));
    liar.join().unwrap();
}

/// What keeps somebody in the middle from picking a number that fits: the sender tells nothing
/// until the other side's is sealed.
#[test]
fn a_sender_says_nothing_before_the_seal() {
    let a = node("early-a");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let server = raw::Server::start(zipp_core::ALPN);
    a.engine.send(Target::Address(format!("127.0.0.1:{}", server.port)), vec![src]);
    assert!(server.hears_nothing_before_sealing());
}

#[test]
fn accepting_once_doesnt_make_it_mine() {
    let a = node("once-a");
    let b = node("once-b");
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
    assert!(b.engine.trusted().is_empty());
    let id = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    b.engine.respond(r.id, false);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::Declined));
    b.wait_any_final();
}

#[test]
fn my_devices_only_refuses_everyone_else() {
    let a = node("mineonly-a");
    let b = node_with("mineonly-b", Settings { receive_mode: ReceiveMode::MineOnly, ..Default::default() }, None);
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::NotPaired));

    // Open to everyone for a moment to mark A as B's own, then back.
    let mut s = b.engine.settings();
    s.receive_mode = ReceiveMode::Everyone;
    b.engine.update_settings(s.clone()).unwrap();
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let r = b.wait_incoming();
    b.engine.asking(r.id);
    b.engine.accept_as_mine(r.id);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
    s.receive_mode = ReceiveMode::MineOnly;
    b.engine.update_settings(s).unwrap();
    let id = a.engine.send(Target::Device(b.engine.id()), vec![src]);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    b.wait_any_final();
}

#[test]
fn an_impostor_fails_the_pin() {
    // A trusts some device X at B's address. B isn't X, so the handshake must fail before any
    // offer is sent.
    let b = node("imp-b");
    let a_root = scratch("imp-a-data");
    let x = Identity::generate().unwrap().id;
    let trusted = serde_json::json!({ "devices": [{ "id": x, "name": "My laptop", "kind": "Laptop", "last_addr": format!("127.0.0.1:{}", b.engine.port()) }] });
    let a_identity = Identity::generate().unwrap();
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    std::fs::create_dir_all(a_root.join("data")).unwrap();
    std::fs::write(a_root.join("data/trusted.json"), serde_json::to_vec(&trusted).unwrap()).unwrap();
    let a = Engine::start(
        Config {
            identity: a_identity,
            settings: Settings::default(),
            default_name: "A".into(),
            kind: DeviceKind::Desktop,
            default_download_dir: a_root.join("dl"),
            data_dir: a_root.join("data"),
            discovery: false,
        },
        move |e: Event| {
            let _ = tx.lock().unwrap().send(e);
        },
    )
    .unwrap();
    let src = a_root.join("secret.txt");
    std::fs::write(&src, b"secret").unwrap();
    let id = a.send(Target::Device(x), vec![src]);
    let end = loop {
        match rx.recv_timeout(Duration::from_secs(30)).unwrap() {
            Event::Transfer(i) if i.id == id && i.state.is_final() => break i,
            _ => {}
        }
    };
    match end.state {
        TransferState::Failed(why) => assert!(why.contains("isn't the one expected"), "{why}"),
        other => panic!("{other:?}"),
    }
    // B never saw a request.
    assert!(b.events.try_iter().all(|e| !matches!(e, Event::Incoming(_))));
    drop(a);
    let _ = std::fs::remove_dir_all(&a_root);
}

/// A hand-built client that skips the engine, to send what a real one never would.
mod raw {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use zipp_core::proto::{Entry, EntryKind, Hello, Msg, Offer, ROOT};
    use zipp_core::wire;

    /// What a client speaking only `alpn` offers. The plain tests here are all an older Zipp
    /// ([`zipp_core::ALPN_OLD`]), so they go straight from the Hellos to what they want.
    fn config(id: &Identity, alpn: &[u8]) -> std::sync::Arc<rustls::ClientConfig> {
        let mut cfg = (*zipp_core::tls::client_config(id, None).unwrap()).clone();
        cfg.alpn_protocols = vec![alpn.to_vec()];
        std::sync::Arc::new(cfg)
    }

    pub fn offer(port: u16, entries: Vec<Entry>) -> Option<Msg> {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let id = Identity::generate().unwrap();
            let cfg = config(&id, zipp_core::ALPN_OLD);
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let mut tls = tokio_rustls::TlsConnector::from(cfg).connect(zipp_core::tls::server_name(), tcp).await.unwrap();
            let mut buf = Vec::new();
            for m in [
                Msg::Hello(Hello { version: zipp_core::PROTOCOL_VERSION, name: "Mallory".into(), kind: DeviceKind::Laptop, port: 1 }),
                Msg::Offer(Offer { transfer: [0; 16], entries }),
            ] {
                buf.clear();
                m.encode(&mut buf);
                wire::write_frame(&mut tls, m.kind(), &buf).await.unwrap();
            }
            tls.flush().await.unwrap();
            let mut answers = Vec::new();
            for _ in 0..2 {
                let Ok(Ok((kind, len))) = tokio::time::timeout(Duration::from_secs(10), wire::read_header(&mut tls)).await else { break };
                let mut p = Vec::new();
                wire::read_payload(&mut tls, len, &mut p).await.ok()?;
                answers.push(Msg::decode(kind, &p).ok()?);
            }
            // [Hello, answer]
            answers.into_iter().nth(1)
        })
    }

    type Tls = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

    async fn send(tls: &mut (impl tokio::io::AsyncWrite + Unpin), m: &Msg) {
        let mut buf = Vec::new();
        m.encode(&mut buf);
        wire::write_frame(tls, m.kind(), &buf).await.unwrap();
        tls.flush().await.unwrap();
    }

    async fn recv(tls: &mut (impl tokio::io::AsyncRead + Unpin)) -> Option<Msg> {
        let (kind, len) = tokio::time::timeout(Duration::from_secs(20), wire::read_header(tls)).await.ok()?.ok()?;
        let mut p = Vec::new();
        wire::read_payload(tls, len, &mut p).await.ok()?;
        Msg::decode(kind, &p).ok()
    }

    /// Connects as `id`, says hello and offers one file; returns the answer.
    async fn offered(port: u16, id: &Identity, name: &str, size: u64, modified: Option<i64>) -> (Tls, Option<Msg>) {
        let cfg = config(id, zipp_core::ALPN_OLD);
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(cfg).connect(zipp_core::tls::server_name(), tcp).await.unwrap();
        send(&mut tls, &Msg::Hello(Hello { version: zipp_core::PROTOCOL_VERSION, name: "Raw".into(), kind: DeviceKind::Laptop, port: 1 })).await;
        assert!(matches!(recv(&mut tls).await, Some(Msg::Hello(_))));
        let entry = Entry { parent: ROOT, name: name.into(), kind: EntryKind::File, size, modified };
        send(&mut tls, &Msg::Offer(Offer { transfer: [1; 16], entries: vec![entry] })).await;
        let answer = recv(&mut tls).await;
        (tls, answer)
    }

    /// Connects, says hello, offers one 1 MB file and waits for Accept.
    async fn accepted(port: u16) -> Tls {
        let (tls, answer) = offered(port, &Identity::generate().unwrap(), "file.bin", 1 << 20, None).await;
        assert!(matches!(answer, Some(Msg::Accept { .. })));
        tls
    }

    /// Offers a file as `id` and returns the answer.
    pub fn offer_as(port: u16, id: &Identity, name: &str, size: u64, modified: Option<i64>) -> Option<Msg> {
        run(async { offered(port, id, name, size, modified).await.1 })
    }

    /// Asks, as `id`, only whether one file sent as [`offered`] sends it got there, and whether
    /// the rest may follow; returns the answer.
    pub fn check_as(port: u16, id: &Identity, name: &str, size: u64, modified: Option<i64>, rest: bool) -> Option<Msg> {
        check_aged(port, id, name, size, modified, rest, 60)
    }

    /// The same, about one sent `age` seconds ago.
    pub fn check_aged(port: u16, id: &Identity, name: &str, size: u64, modified: Option<i64>, rest: bool, age: u64) -> Option<Msg> {
        run(async {
            let cfg = config(id, zipp_core::ALPN_OLD);
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let mut tls = tokio_rustls::TlsConnector::from(cfg).connect(zipp_core::tls::server_name(), tcp).await.unwrap();
            send(&mut tls, &Msg::Hello(Hello { version: zipp_core::PROTOCOL_VERSION, name: "Raw".into(), kind: DeviceKind::Laptop, port: 1 })).await;
            assert!(matches!(recv(&mut tls).await, Some(Msg::Hello(_))));
            let entry = Entry { parent: ROOT, name: name.into(), kind: EntryKind::File, size, modified };
            send(&mut tls, &Msg::Check { offer: Offer { transfer: [1; 16], entries: vec![entry] }, rest, age }).await;
            recv(&mut tls).await
        })
    }

    /// Offers a file as `id`, sends `head` from its start and drops the connection.
    pub fn vanish_after(port: u16, id: &Identity, name: &str, size: u64, modified: Option<i64>, head: &[u8]) {
        run(async {
            let (mut tls, answer) = offered(port, id, name, size, modified).await;
            assert!(matches!(answer, Some(Msg::Accept { .. })), "{answer:?}");
            send(&mut tls, &Msg::FileStart { index: 0, offset: 0 }).await;
            for chunk in head.chunks(256 << 10) {
                data(&mut tls, chunk).await;
            }
            tls.flush().await.unwrap();
            // Give the receiver a moment to write it before the line goes dead.
            tokio::time::sleep(Duration::from_millis(300)).await;
            let (tcp, _) = tls.into_inner();
            drop(tcp);
        })
    }

    /// Connects as a new device speaking the newest protocol, says hello and hears the seal.
    async fn dial(port: u16) -> Tls {
        let cfg = config(&Identity::generate().unwrap(), zipp_core::ALPN);
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(cfg).connect(zipp_core::tls::server_name(), tcp).await.unwrap();
        send(&mut tls, &hello()).await;
        assert!(matches!(recv(&mut tls).await, Some(Msg::Hello(_))));
        assert!(matches!(recv(&mut tls).await, Some(Msg::Seal(_))));
        tls
    }

    fn hello() -> Msg {
        Msg::Hello(Hello { version: zipp_core::PROTOCOL_VERSION, name: "Bob's PC 4829 1307".into(), kind: DeviceKind::Laptop, port: 1 })
    }

    fn one_file() -> Msg {
        Msg::Offer(Offer { transfer: [2; 16], entries: vec![Entry { parent: ROOT, name: "x.txt".into(), kind: EntryKind::File, size: 1, modified: None }] })
    }

    /// A new device that has told its number and offered one file, and is still there.
    pub struct Trying(tokio::runtime::Runtime, Tls);

    impl Trying {
        pub fn start(port: u16) -> Trying {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let tls = rt.block_on(async {
                let mut tls = dial(port).await;
                send(&mut tls, &Msg::Nonce([9; 32])).await;
                send(&mut tls, &one_file()).await;
                tls
            });
            Trying(rt, tls)
        }

        /// What it's told within that many milliseconds, if anything.
        pub fn hears(&mut self, ms: u64) -> Option<Msg> {
            let Trying(rt, tls) = self;
            rt.block_on(async { tokio::time::timeout(Duration::from_millis(ms), recv(tls)).await.ok().flatten() })
        }
    }

    /// Offers without telling its number: what it's told within a moment.
    pub fn skip_the_nonce(port: u16) -> Option<Msg> {
        run(async {
            let mut tls = dial(port).await;
            send(&mut tls, &one_file()).await;
            tokio::time::timeout(Duration::from_secs(2), recv(&mut tls)).await.ok().flatten()
        })
    }

    /// A device that isn't the engine, for one connection.
    pub struct Server {
        pub port: u16,
        id: DeviceId,
        rt: tokio::runtime::Runtime,
        listener: tokio::net::TcpListener,
        cfg: std::sync::Arc<rustls::ServerConfig>,
    }

    impl Server {
        pub fn start(alpn: &[u8]) -> Server {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let listener = rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0))).unwrap();
            let identity = Identity::generate().unwrap();
            let mut cfg = (*zipp_core::tls::server_config(&identity).unwrap()).clone();
            cfg.alpn_protocols = vec![alpn.to_vec()];
            Server { port: listener.local_addr().unwrap().port(), id: identity.id, rt, listener, cfg: std::sync::Arc::new(cfg) }
        }

        /// Up to the other side's hello, and this one's.
        async fn greet(&self) -> ServerTls {
            let (tcp, _) = self.listener.accept().await.unwrap();
            let mut tls = tokio_rustls::TlsAcceptor::from(self.cfg.clone()).accept(tcp).await.unwrap();
            assert!(matches!(recv(&mut tls).await, Some(Msg::Hello(_))));
            send(&mut tls, &hello()).await;
            tls
        }

        /// Accepts one file as version 1.1 does, and returns what was in it.
        pub fn take_one_file(self) -> Vec<u8> {
            self.rt.block_on(async {
                let mut tls = self.greet().await;
                assert!(matches!(recv(&mut tls).await, Some(Msg::Offer(_))), "an older Zipp knows nothing that could come before it");
                send(&mut tls, &Msg::Accept { resume: vec![] }).await;
                let mut got = Vec::new();
                loop {
                    let (kind, len) = wire::read_header(&mut tls).await.unwrap();
                    let mut p = Vec::new();
                    wire::read_payload(&mut tls, len, &mut p).await.unwrap();
                    match kind {
                        zipp_core::proto::kind::DATA => got.extend(p),
                        zipp_core::proto::kind::DONE => break,
                        _ => {}
                    }
                }
                send(&mut tls, &Msg::Complete).await;
                let _ = tls.shutdown().await;
                got
            })
        }

        /// Stands between a sender and the receiver at `to`: as the receiver to one and the
        /// sender to the other, with the same numbers on both sides where it has the choice.
        pub fn pass_on(self, to: u16) {
            self.rt.block_on(async {
                let mut from = self.greet().await;
                // Its seal is over its own session with the sender, and it can only repeat one
                // number: the real receiver's isn't known yet.
                let seal = self.session(&from).seal(&[7; 32]);
                send(&mut from, &Msg::Seal(seal)).await;
                let Some(Msg::Nonce(theirs)) = recv(&mut from).await else { panic!("no nonce") };
                let Some(offer @ Msg::Offer(_)) = recv(&mut from).await else { panic!("no offer") };
                let mut on = dial(to).await;
                send(&mut on, &Msg::Nonce(theirs)).await;
                send(&mut on, &offer).await;
                assert!(matches!(recv(&mut on).await, Some(Msg::Reveal(_))));
                send(&mut from, &Msg::Reveal([7; 32])).await;
                let answer = recv(&mut on).await.unwrap();
                send(&mut from, &answer).await;
                let _ = from.shutdown().await;
            })
        }

        /// Accepts a file, then says it stopped, in those words.
        pub fn accept_then_stop(self, detail: &str) {
            self.rt.block_on(async {
                let mut tls = self.greet().await;
                let seal = self.session(&tls).seal(&[7; 32]);
                send(&mut tls, &Msg::Seal(seal)).await;
                assert!(matches!(recv(&mut tls).await, Some(Msg::Nonce(_))));
                assert!(matches!(recv(&mut tls).await, Some(Msg::Offer(_))));
                send(&mut tls, &Msg::Accept { resume: vec![] }).await;
                send(&mut tls, &Msg::Abort { reason: zipp_core::proto::AbortReason::WriteFailed, detail: detail.into() }).await;
                // Until the sender has read that and closes.
                let mut rest = Vec::new();
                let _ = tokio::time::timeout(Duration::from_secs(3), tls.read_to_end(&mut rest)).await;
            })
        }

        /// Says hello, holds its seal back for a moment, then gives it: whether the sender waited.
        pub fn hears_nothing_before_sealing(self) -> bool {
            self.rt.block_on(async {
                let mut tls = self.greet().await;
                let quiet = tokio::time::timeout(Duration::from_millis(700), recv(&mut tls)).await.is_err();
                let seal = self.session(&tls).seal(&[7; 32]);
                send(&mut tls, &Msg::Seal(seal)).await;
                quiet && matches!(recv(&mut tls).await, Some(Msg::Nonce(_)))
            })
        }

        /// Seals one number and reveals another; returns what the sender says to that.
        pub fn reveal_another(self) -> Option<Msg> {
            self.rt.block_on(async {
                let mut tls = self.greet().await;
                let seal = self.session(&tls).seal(&[7; 32]);
                send(&mut tls, &Msg::Seal(seal)).await;
                assert!(matches!(recv(&mut tls).await, Some(Msg::Nonce(_))));
                assert!(matches!(recv(&mut tls).await, Some(Msg::Offer(_))));
                send(&mut tls, &Msg::Reveal([8; 32])).await;
                recv(&mut tls).await
            })
        }

        fn session(&self, tls: &ServerTls) -> zipp_core::pairing::Session {
            let conn = tls.get_ref().1;
            zipp_core::pairing::Session { channel: zipp_core::tls::channel(&**conn).unwrap(), sender: zipp_core::tls::peer_id(conn).unwrap(), receiver: self.id }
        }
    }

    type ServerTls = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;

    fn run<T>(f: impl std::future::Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(f)
    }

    async fn data(tls: &mut Tls, bytes: &[u8]) {
        wire::write_frame(tls, zipp_core::proto::kind::DATA, bytes).await.unwrap();
    }

    /// Returns the receiver's last message (skipping progress reports).
    async fn last_word(tls: &mut Tls) -> Option<Msg> {
        loop {
            match recv(tls).await? {
                Msg::Progress { .. } => continue,
                m => return Some(m),
            }
        }
    }

    pub fn vanish_mid_file(port: u16) {
        run(async {
            let mut tls = accepted(port).await;
            send(&mut tls, &Msg::FileStart { index: 0, offset: 0 }).await;
            data(&mut tls, &[7u8; 300_000]).await;
            tls.flush().await.unwrap();
            // Drop the TCP connection without TLS close_notify.
            let (tcp, _) = tls.into_inner();
            drop(tcp);
        })
    }

    pub fn wrong_hash(port: u16) -> Option<Msg> {
        run(async {
            let mut tls = accepted(port).await;
            send(&mut tls, &Msg::FileStart { index: 0, offset: 0 }).await;
            data(&mut tls, &vec![1u8; 1 << 20]).await;
            send(&mut tls, &Msg::FileEnd { sha256: [0; 32] }).await;
            send(&mut tls, &Msg::Done).await;
            last_word(&mut tls).await
        })
    }

    pub fn overrun(port: u16) -> Option<Msg> {
        run(async {
            let mut tls = accepted(port).await;
            send(&mut tls, &Msg::FileStart { index: 0, offset: 0 }).await;
            data(&mut tls, &vec![1u8; (1 << 20) - 10]).await;
            data(&mut tls, &[1u8; 20]).await;
            tls.flush().await.unwrap();
            last_word(&mut tls).await
        })
    }

    pub fn e(parent: u32, name: &str, dir: bool) -> Entry {
        Entry { parent, name: name.into(), kind: if dir { EntryKind::Dir } else { EntryKind::File }, size: 1, modified: None }
    }
    pub const R: u32 = ROOT;
}

#[test]
fn hostile_offers_are_declined_without_asking() {
    let b = node("hostile-b");
    let port = b.engine.port();
    use raw::{R, e};
    let cases = vec![vec![e(R, "..", true)], vec![e(R, ".", false)], vec![e(R, "", false)], vec![e(5, "orphan", false)], vec![e(R, "file", false), e(0, "under-a-file", false)]];
    for entries in cases {
        let answer = raw::offer(port, entries.clone());
        assert_eq!(answer, Some(zipp_core::proto::Msg::Decline(DeclineReason::Invalid)), "{entries:?}");
    }
    // A name with separators is repaired, not refused, and lands inside Downloads.
    let answer = raw::offer(port, vec![e(R, "..\\..\\Windows\\evil.dll", false)]);
    assert!(answer.is_none(), "the receiver is waiting for a person to answer");
    let r = b.wait_incoming();
    assert_eq!(r.names, vec![".._.._Windows_evil.dll"]);
    assert!(b.events.try_iter().all(|e| !matches!(e, Event::Incoming(_))), "invalid offers never reached the user");
    let _ = DeviceId([0; 32]);
}

/// Throughput on loopback. Not part of the normal run: `cargo test --release -- --ignored`.
#[test]
#[ignore]
fn throughput_2gb() {
    // ZIPP_BENCH_GIB=8 for a run long enough to include checkpoints.
    let gib: u64 = std::env::var("ZIPP_BENCH_GIB").ok().and_then(|v| v.parse().ok()).unwrap_or(2);
    let a = node("speed-a");
    let b = node("speed-b");
    let src = a.root.join("big.bin");
    write_pattern(&src, gib << 30, 11);
    let t0 = Instant::now();
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let r = b.wait_incoming();
    let t1 = Instant::now();
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    let secs = t1.elapsed().as_secs_f64();
    println!("{gib} GiB in {secs:.2} s = {:.0} MB/s (request took {:?})", (gib << 30) as f64 / secs / 1e6, t1 - t0);
}

#[test]
#[ignore = "a benchmark: cargo test --release -- --ignored many_small_files --nocapture"]
fn many_small_files() {
    let a = node("small-a");
    let b = node("small-b");
    let dir = a.root.join("Photos");
    std::fs::create_dir_all(&dir).unwrap();
    let n = 5000;
    for k in 0..n {
        write_pattern(&dir.join(format!("IMG_{k:05}.jpg")), 4096 + (k % 7) * 1000, k);
    }
    let t0 = Instant::now();
    let id = a.engine.send(b.addr(), vec![dir.clone()]);
    let r = b.wait_incoming();
    let t1 = Instant::now();
    b.engine.respond(r.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    let secs = t1.elapsed().as_secs_f64();
    println!("{n} small files in {secs:.2} s = {:.0} files/s (walking and the request took {:?})", n as f64 / secs, t1 - t0);
    assert_eq!(tree(&b.downloads.join("Photos")).len(), n as usize);
}

/// A code `shower` shows, pointed at it over loopback.
fn code(shower: &Node, purpose: zipp_core::code::Purpose) -> zipp_core::code::Link {
    let (mut link, _) = shower.engine.show_code(purpose);
    link.addrs = vec![format!("127.0.0.1:{}", shower.engine.port()).parse().unwrap()];
    // Back through text, as a QR code would carry it.
    zipp_core::code::Link::parse(&link.to_text()).expect("reads back")
}

#[test]
fn scanning_a_code_makes_each_one_the_others() {
    use zipp_core::code::Purpose;
    let a = node("pair-a");
    let b = node("pair-b");
    let link = code(&b, Purpose::Pair);
    a.engine.pair(link.clone());
    let peer = a.wait("paired", |e| match e {
        Event::Paired { result: r, .. } => Some(r.clone()),
        _ => None,
    });
    assert_eq!(peer.expect("paired").id, b.engine.id());
    let used = b.wait("code used", |e| match e {
        Event::CodeUsed { purpose, peer, .. } => Some((*purpose, peer.id)),
        _ => None,
    });
    assert_eq!(used, (Purpose::Pair, a.engine.id()));
    assert!(a.engine.trusted().iter().any(|t| t.id == b.engine.id()));
    assert!(b.engine.trusted().iter().any(|t| t.id == a.engine.id()));

    // Spent: the device that used it hears the same yes again for a while (as if its first
    // answer had been lost), and any other device is turned away.
    a.engine.pair(link.clone());
    let again = a.wait("paired again", |e| match e {
        Event::Paired { result: r, .. } => Some(r.clone()),
        _ => None,
    });
    assert_eq!(again.expect("the same yes").id, b.engine.id());
    let c = node("pair-c");
    c.engine.pair(link);
    let other = c.wait("paired by another", |e| match e {
        Event::Paired { result: r, .. } => Some(r.clone()),
        _ => None,
    });
    assert!(other.is_err());
    assert!(!b.engine.trusted().iter().any(|t| t.id == c.engine.id()));

    // Each now sends to the other without asking.
    let src = b.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = b.engine.send(Target::Device(a.engine.id()), vec![src]);
    assert_eq!(b.wait_final(id).state, TransferState::Done);
}

#[test]
fn a_wrong_or_hidden_code_pairs_nothing() {
    use zipp_core::code::Purpose;
    let a = node("pairno-a");
    let b = node("pairno-b");
    let mut link = code(&b, Purpose::Pair);
    link.secret[0] ^= 1;
    a.engine.pair(link.clone());
    assert!(a.wait("paired", |e| if let Event::Paired { result: r, .. } = e { Some(r.clone()) } else { None }).is_err());
    link.secret[0] ^= 1;
    b.engine.hide_code(Purpose::Pair);
    a.engine.pair(link);
    assert!(a.wait("paired", |e| if let Event::Paired { result: r, .. } = e { Some(r.clone()) } else { None }).is_err());
    assert!(a.engine.trusted().is_empty() && b.engine.trusted().is_empty());
}

#[test]
fn a_receive_once_code_lets_one_transfer_in_without_asking() {
    use zipp_core::code::Purpose;
    let a = node("oncecode-a");
    // Even a device that takes nothing from strangers.
    let b = node_with("oncecode-b", Settings { receive_mode: ReceiveMode::MineOnly, ..Default::default() }, None);
    let link = code(&b, Purpose::Once);
    let src = a.root.join("photo.jpg");
    write_pattern(&src, 200_000, 3);
    let id = a.engine.send_invited(&link, vec![src.clone()]);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    let got = b.wait("received", |e| match e {
        Event::Incoming(_) => panic!("asked"),
        Event::Transfer(i) if i.state.is_final() => Some(i.clone()),
        _ => None,
    });
    assert_eq!(got.state, TransferState::Done);
    assert_eq!(std::fs::read(b.downloads.join("photo.jpg")).unwrap(), std::fs::read(&src).unwrap());
    assert!(b.engine.trusted().is_empty(), "receiving once doesn't make it mine");

    // Used up: the same code again is refused like any stranger.
    let id = a.engine.send_invited(&link, vec![src]);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::NotPaired));
}

#[test]
fn receiving_from_nobody_means_nobody_even_with_a_code() {
    use zipp_core::code::Purpose;
    let a = node("nobody-a");
    let b = node("nobody-b");
    let src = a.root.join("photo.jpg");
    write_pattern(&src, 10_000, 4);
    // A code on show when receiving is turned off stops working there and then.
    let link = code(&b, Purpose::Once);
    let mut s = b.engine.settings();
    s.receive_mode = ReceiveMode::Off;
    b.engine.change_settings(s);
    let id = a.engine.send_invited(&link, vec![src.clone()]);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::Declined));
    // And one shown while it's off lets nothing in either.
    let link = code(&b, Purpose::Once);
    let id = a.engine.send_invited(&link, vec![src]);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::Declined));
    assert!(!b.downloads.join("photo.jpg").exists());
}

#[test]
fn turning_receiving_off_turns_down_a_request_still_waiting() {
    let a = node("narrow-a");
    let b = node("narrow-b");
    let src = a.root.join("notes.txt");
    std::fs::write(&src, b"notes").unwrap();
    let id = a.engine.send(b.addr(), vec![src]);
    b.wait_incoming();
    let mut s = b.engine.settings();
    s.receive_mode = ReceiveMode::Off;
    b.engine.change_settings(s);
    assert_eq!(a.wait_final(id).state, TransferState::Declined(DeclineReason::Declined));
    assert!(!b.downloads.join("notes.txt").exists());
}

/// A plain HTTP GET over loopback: status line and body.
fn http_get(port: u16, path: &str) -> (String, Vec<u8>) {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(s, "GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut all = Vec::new();
    s.read_to_end(&mut all).unwrap();
    let split = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&all[..split]).into_owned();
    (head, all[split + 4..].to_vec())
}

#[test]
fn a_shared_link_serves_its_files_and_a_zip() {
    let a = node("share-a");
    let dir = a.root.join("Trip");
    std::fs::create_dir_all(dir.join("Day 1")).unwrap();
    write_pattern(&dir.join("Day 1").join("one.jpg"), 300_000, 1);
    std::fs::write(dir.join("notes é.txt"), b"hello").unwrap();
    let info = a.engine.share(std::slice::from_ref(&dir)).unwrap();
    assert_eq!(info.files, 2);
    let token = info.url.rsplit('/').next().unwrap().to_owned();
    let port = a.engine.port();

    let (head, page) = http_get(port, &format!("/{token}"));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let page = String::from_utf8(page).unwrap();
    assert!(page.contains("Node share-a is sharing 2 files"), "{page}");
    assert!(page.contains("notes é.txt"));

    // Its type comes from here as well, since the page works with no internet.
    assert!(page.contains(&format!("/{token}/geist.ttf")));
    let (head, font) = http_get(port, &format!("/{token}/geist.ttf"));
    assert!(head.contains("Content-Type: font/ttf") && font.starts_with(&[0, 1, 0, 0]), "{head}");
    let (head, body) = http_get(port, &format!("/{token}/f/0"));
    assert!(head.contains("Content-Disposition: attachment"), "{head}");
    let files = [("Trip/Day 1/one.jpg", std::fs::read(dir.join("Day 1").join("one.jpg")).unwrap()), ("Trip/notes é.txt", b"hello".to_vec())];
    assert!(files.iter().any(|(_, d)| *d == body));

    let (head, zip) = http_get(port, &format!("/{token}/all.zip"));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(head.contains(&format!("Content-Length: {}", zip.len())));
    assert_eq!(&zip[..4], b"PK\x03\x04");
    assert_eq!(&zip[zip.len() - 22..zip.len() - 18], b"PK\x05\x06");
    // The first file stored as it is, with the right CRC beside it.
    let crc = u32::from_le_bytes(zip[14..18].try_into().unwrap());
    let name_len = u16::from_le_bytes(zip[26..28].try_into().unwrap()) as usize;
    let name = std::str::from_utf8(&zip[30..30 + name_len]).unwrap();
    let one = &files.iter().find(|(n, _)| *n == name).expect("a shared name").1;
    assert_eq!(crc, crc32(one));
    let extra_len = u16::from_le_bytes(zip[28..30].try_into().unwrap()) as usize;
    let at = 30 + name_len + extra_len;
    assert_eq!(&zip[at..at + one.len()], &one[..]);

    let n = a.wait("downloads", |e| match e {
        Event::Downloaded { count, .. } if *count >= 2 => Some(*count),
        _ => None,
    });
    assert_eq!(n, 2);

    // A wrong token, or after stopping: nothing.
    assert!(http_get(port, "/nottheright/f/0").0.starts_with("HTTP/1.1 404"));
    a.engine.stop_sharing();
    assert!(http_get(port, &format!("/{token}/f/0")).0.starts_with("HTTP/1.1 404"));
    // And Zipp itself still works on the same port.
    let b = node("share-b");
    let src = b.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let id = b.engine.send(a.addr(), vec![src]);
    a.engine.respond(a.wait_incoming().id, true);
    assert_eq!(b.wait_final(id).state, TransferState::Done);
}

#[test]
fn a_shared_link_shows_previews_of_photos() {
    let a = node("preview-a");
    let photo = a.root.join("beach.jpg");
    write_pattern(&photo, 50_000, 7);
    let notes = a.root.join("notes.txt");
    std::fs::write(&notes, b"hello").unwrap();
    let info = a.engine.share(&[photo.clone(), notes]).unwrap();
    let token = info.url.rsplit('/').next().unwrap().to_owned();
    let port = a.engine.port();
    let media = info.previews.media();
    assert_eq!(media.len(), 1, "only the photo gets a preview");
    let (k, path, _) = media[0].clone();
    assert_eq!(path, photo);
    let other = 1 - k;

    let page = String::from_utf8(http_get(port, &format!("/{token}")).1).unwrap();
    assert!(page.contains(&format!(r#"data-p="/{token}/p/{k}""#)), "{page}");
    assert!(page.contains(&format!(r#"href="/{token}/v/{k}""#)), "a photo opens in the browser");
    assert!(!page.contains(&format!("/{token}/p/{other}")), "a text file has no preview");

    // Not made yet: try again shortly. Made: there.
    assert!(http_get(port, &format!("/{token}/p/{k}")).0.starts_with("HTTP/1.1 503"));
    info.previews.add(k, b"\xff\xd8not really a jpeg".to_vec());
    let (head, body) = http_get(port, &format!("/{token}/p/{k}"));
    assert!(head.starts_with("HTTP/1.1 200") && head.contains("Content-Type: image/jpeg"), "{head}");
    assert_eq!(body, b"\xff\xd8not really a jpeg");

    // The photo itself, to look at rather than download.
    let (head, body) = http_get(port, &format!("/{token}/v/{k}"));
    assert!(head.contains("Content-Type: image/jpeg") && head.contains("Content-Disposition: inline"), "{head}");
    assert_eq!(body, std::fs::read(&photo).unwrap());
    // Anything else isn't shown inline, and has no preview to wait for.
    assert!(http_get(port, &format!("/{token}/v/{other}")).0.starts_with("HTTP/1.1 404"));
    assert!(http_get(port, &format!("/{token}/p/{other}")).0.starts_with("HTTP/1.1 404"));
    a.engine.stop_sharing();
    // The last request may still be closing.
    let until = Instant::now() + Duration::from_secs(5);
    while info.previews.wanted() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!info.previews.wanted(), "nothing to make previews for once sharing stops");
}

#[test]
fn stopping_a_share_cuts_off_downloads_under_way() {
    use std::io::{Read, Write};
    let a = node("share-stop");
    let big = a.root.join("big.bin");
    // Far more than the connection's buffers hold, so the download is still going when sharing
    // stops.
    let size: u64 = 48 << 20;
    write_pattern(&big, size, 5);
    let info = a.engine.share(std::slice::from_ref(&big)).unwrap();
    let token = info.url.rsplit('/').next().unwrap().to_owned();
    let mut s = std::net::TcpStream::connect(("127.0.0.1", a.engine.port())).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(30))).unwrap();
    write!(s, "GET /{token}/f/0 HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
    let mut first = vec![0u8; 64 * 1024];
    s.read_exact(&mut first).unwrap();
    a.engine.stop_sharing();
    let mut rest = Vec::new();
    // Ended by the other side, either closed or reset.
    let _ = s.read_to_end(&mut rest);
    assert!(((first.len() + rest.len()) as u64) < size, "the download carried on after sharing stopped");
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

#[test]
fn listening_afresh_keeps_the_port_and_still_receives() {
    // What a phone does on coming back from the background, when iOS has taken its sockets.
    let a = node("wake-a");
    let b = node("wake-b");
    let port = b.engine.port();
    b.engine.wake();
    let again = b.wait("listening again", |e| match e {
        Event::Listening { port } => Some(*port),
        _ => None,
    });
    assert_eq!(again, port);
    let src = a.root.join("after.bin");
    write_pattern(&src, 200_000, 3);
    let id = a.engine.send(b.addr(), vec![src.clone()]);
    let req = b.wait_incoming();
    b.engine.respond(req.id, true);
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    assert_eq!(std::fs::read(b.downloads.join("after.bin")).unwrap(), std::fs::read(&src).unwrap());
}

#[test]
fn nobody_listening_says_to_open_zipp() {
    let a = node("closed-a");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let src = a.root.join("x.bin");
    write_pattern(&src, 10, 1);
    let id = a.engine.send(Target::Address(format!("127.0.0.1:{port}")), vec![src]);
    let TransferState::Failed(why) = a.wait_final(id).state else { panic!() };
    assert!(why.contains("isn't open on the other device"), "{why}");
}

#[test]
fn each_file_is_reported_as_it_lands_and_where_it_ends_up() {
    let a = node("landed-a");
    let b = node("landed-b");
    let dir = a.root.join("Trip");
    std::fs::create_dir_all(dir.join("Day 2")).unwrap();
    write_pattern(&dir.join("one.jpg"), 300_000, 1);
    write_pattern(&dir.join("Day 2").join("two.jpg"), 200_000, 2);
    let loose = a.root.join("three.png");
    write_pattern(&loose, 1000, 3);
    let id = a.engine.send(b.addr(), vec![dir, loose]);
    let req = b.wait_incoming();
    b.engine.respond(req.id, true);
    let mut landed: Vec<std::path::PathBuf> = Vec::new();
    let moves = b.wait("placed", |e| match e {
        Event::Landed { paths, .. } => {
            landed.extend(paths.iter().cloned());
            None
        }
        Event::Placed { moves, .. } => Some(moves.clone()),
        _ => None,
    });
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    assert_eq!(landed.len(), 3, "{landed:?}");
    let mut names: Vec<String> = landed
        .iter()
        .map(|p| zipp_core::engine::moved(p, &moves))
        .inspect(|p| assert!(p.is_file(), "{} is there", p.display()))
        .map(|p| p.strip_prefix(&b.downloads).unwrap().to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/"))
        .collect();
    names.sort();
    assert_eq!(names, ["Trip/Day 2/two.jpg", "Trip/one.jpg", "three.png"]);
}

#[test]
fn a_link_opens_only_from_your_own_device() {
    let a = node("link-a");
    let b = node("link-b");
    let url = "https://example.com/some/page?x=1".to_owned();

    // A stranger's link is turned down without asking, and nothing opens.
    let id = a.engine.send_link(b.addr(), url.clone());
    let t = a.wait_final(id);
    assert_eq!(t.state, TransferState::Failed(zipp_core::proto::LINK_NOT_MINE.into()));
    assert_eq!(t.link.as_deref(), Some(url.as_str()));

    // Mark A as B's own, by a file B accepts as "mine".
    let src = a.root.join("x.txt");
    std::fs::write(&src, b"x").unwrap();
    let fid = a.engine.send(b.addr(), vec![src]);
    let r = b.wait_incoming();
    b.engine.asking(r.id);
    b.engine.accept_as_mine(r.id);
    assert_eq!(a.wait_final(fid).state, TransferState::Done);
    b.wait_any_final();

    // Now it arrives done, ready to open, and both keep it in their history.
    let id = a.engine.send_link(Target::Device(b.engine.id()), url.clone());
    assert_eq!(a.wait_final(id).state, TransferState::Done);
    let got = b.wait("the link", |e| match e {
        Event::Transfer(t) if t.direction == Direction::Received && t.link.is_some() && t.state.is_final() => Some(t.clone()),
        _ => None,
    });
    assert_eq!(got.state, TransferState::Done);
    assert_eq!(got.link.as_deref(), Some(url.as_str()));
    assert_eq!(got.title, "example.com/some/page");
    assert!(b.engine.history().iter().any(|h| h.link.as_deref() == Some(url.as_str())));
    assert!(a.engine.history().iter().any(|h| h.link.as_deref() == Some(url.as_str())));

    // Nothing but a web address is sent at all.
    let id = a.engine.send_link(Target::Device(b.engine.id()), "file:///etc/passwd".into());
    assert!(matches!(a.wait_final(id).state, TransferState::Failed(_)));
}
