//! The engine as the SwiftUI app sees it: commands go in and events come out, both as JSON text.
//!
//! Nothing here touches iOS, so it builds and is tested on any computer. `main.rs` hands the
//! two ends to the Swift half of the app.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Instant;

use serde_json::{Value, json};
use zipp_core::code::{Link, Purpose};
use zipp_core::engine::{Config, Device, Engine, Event, IncomingRequest, Target, TransferInfo, TransferState, decline_text, human_bytes};
use zipp_core::identity::{DeviceId, Identity};
use zipp_core::proto::{DeclineReason, DeviceKind, clean_link};
use zipp_core::store::{self, Direction, HistoryEntry, ReceiveMode, Settings};

/// Where events go: one JSON object as text, from a thread of the bridge's own.
pub type Emit = Arc<dyn Fn(String) + Send + Sync>;

/// The app's one engine, started by the first `start` command.
pub struct Host {
    /// The app's own container: its settings and Documents are inside.
    home: PathBuf,
    emit: Emit,
    bridge: OnceLock<Arc<Bridge>>,
}

impl Host {
    pub fn new(home: PathBuf, emit: Emit) -> Host {
        Host { home, emit, bridge: OnceLock::new() }
    }

    /// Runs one command and returns its answer: a JSON object, `{"error": "…"}` if it failed.
    pub fn call(&self, text: &str) -> String {
        let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let out = match v["cmd"].as_str().unwrap_or("") {
            "start" => self.start(&v),
            _ => match self.bridge.get() {
                Some(b) => b.run(&v),
                None => Err("Zipp hasn't started".into()),
            },
        };
        out.unwrap_or_else(|e| json!({ "error": e })).to_string()
    }

    fn start(&self, v: &Value) -> Result<Value, String> {
        if let Some(b) = self.bridge.get() {
            return Ok(b.snapshot());
        }
        let name = v["name"].as_str().filter(|n| !n.trim().is_empty()).unwrap_or("iPhone").to_owned();
        let kind = if v["pad"].as_bool().unwrap_or(false) { DeviceKind::Tablet } else { DeviceKind::Phone };
        let discovery = v["discovery"].as_bool().unwrap_or(true);
        let b = Bridge::start(&self.home, name, kind, discovery, self.emit.clone())?;
        let snapshot = b.snapshot();
        let _ = self.bridge.set(b);
        Ok(snapshot)
    }
}

struct Bridge {
    engine: Engine,
    documents: PathBuf,
    emit: Emit,
}

#[cfg(unix)]
fn identity(dir: &Path) -> Result<Identity, String> {
    zipp_core::identity::load_or_create_file(dir).map(|(id, _)| id)
}

/// Only for running the tests on Windows.
#[cfg(not(unix))]
fn identity(_dir: &Path) -> Result<Identity, String> {
    Identity::generate()
}

impl Bridge {
    fn start(home: &Path, name: String, kind: DeviceKind, discovery: bool, emit: Emit) -> Result<Arc<Bridge>, String> {
        let data_dir = home.join("Library/Application Support/Zipp");
        let documents = home.join("Documents");
        let _ = std::fs::create_dir_all(&data_dir);
        let _ = std::fs::create_dir_all(&documents);
        let identity = identity(&data_dir)?;
        let mut settings: Settings = store::load(&data_dir.join("settings.json"));
        settings.clamp();
        // Only the app's own folders can be written here: anything else saved earlier (or
        // copied over from a backup of another device) falls back to Documents.
        if settings.download_dir.as_ref().is_some_and(|d| !d.starts_with(home)) {
            settings.download_dir = None;
        }
        let cfg = Config { identity, settings, default_name: name, kind, default_download_dir: documents.clone(), data_dir, discovery };
        // The engine reports from its own threads, sometimes in the middle of its own work.
        // Events queue here and are turned into JSON on a thread that's free to ask it things.
        let (tx, rx) = mpsc::channel::<Event>();
        let tx = Mutex::new(tx);
        let engine = Engine::start(cfg, move |e: Event| {
            let _ = tx.lock().unwrap().send(e);
        })
        .map_err(|e| e.to_string())?;
        let bridge = Arc::new(Bridge { engine, documents, emit });
        let weak = Arc::downgrade(&bridge);
        let spawned = std::thread::Builder::new().name("zipp-bridge".into()).spawn(move || {
            while let Ok(e) = rx.recv() {
                let Some(b) = weak.upgrade() else { break };
                if let Some(v) = b.event(e) {
                    (b.emit)(v.to_string());
                }
            }
        });
        spawned.map_err(|e| e.to_string())?;
        Ok(bridge)
    }

    fn snapshot(&self) -> Value {
        json!({ "me": self.me(), "devices": self.devices(), "history": self.history() })
    }

    fn me(&self) -> Value {
        let s = self.engine.settings();
        json!({
            "name": self.engine.name(),
            "id": self.engine.id().short(),
            "receive": receive_word(s.receive_mode),
            "visible": s.visible,
            "keep_history": s.keep_history,
            "documents": text(&self.documents),
            "version": env!("CARGO_PKG_VERSION"),
        })
    }

    fn devices(&self) -> Value {
        self.engine.devices().iter().map(device).collect()
    }

    fn history(&self) -> Value {
        // The engine keeps the newest first.
        self.engine.history().iter().map(|h| self.entry(h)).collect()
    }

    fn entry(&self, h: &HistoryEntry) -> Value {
        json!({
            "when": h.when,
            "incoming": h.direction == Direction::Received,
            "peer": h.peer_name,
            "title": h.title,
            "files": h.files,
            "bytes": h.bytes,
            "size": human_bytes(h.bytes),
            "outcome": h.outcome,
            "ok": h.ok,
            "saved": h.saved_to.as_ref().map(|p| text(&self.locate(p))),
            "items": h.items,
            "link": h.link,
        })
    }

    /// ".../Application/<old id>/Documents/x" from before an update: this install's
    /// Documents/x.
    fn locate(&self, saved: &Path) -> PathBuf {
        if saved.exists() {
            return saved.to_path_buf();
        }
        let parts: Vec<_> = saved.components().collect();
        match parts.iter().position(|c| c.as_os_str() == "Documents") {
            Some(i) => parts[i + 1..].iter().fold(self.documents.clone(), |p, c| p.join(c)),
            None => saved.to_path_buf(),
        }
    }

    fn event(&self, e: Event) -> Option<Value> {
        Some(match e {
            Event::DevicesChanged | Event::TrustChanged => json!({ "e": "devices", "devices": self.devices() }),
            Event::Transfer(t) => json!({ "e": "transfer", "t": transfer(&t) }),
            Event::Incoming(r) => json!({ "e": "incoming", "r": request(&r) }),
            Event::IncomingWithdrawn(id) => json!({ "e": "withdrawn", "id": id }),
            Event::HistoryChanged => json!({ "e": "history", "history": self.history() }),
            Event::Probed { address, result } => match result {
                Ok(id) => json!({ "e": "probed", "address": address, "ok": true, "device": id.to_text() }),
                Err(why) => json!({ "e": "probed", "address": address, "ok": false, "error": why }),
            },
            Event::Listening { port } => json!({ "e": "listening", "port": port }),
            Event::ListenFailed(why) => json!({ "e": "problem", "text": why }),
            Event::DiscoveryFailed(why) => json!({ "e": "problem", "text": format!("Other devices can't find this one: {why}") }),
            Event::NotSaved(text, _) => json!({ "e": "problem", "text": text }),
            Event::CodeUsed { purpose, peer, .. } => json!({ "e": "code_used", "purpose": purpose_word(purpose), "name": peer.name }),
            Event::Paired { result: Ok(peer), .. } => json!({ "e": "paired", "ok": true, "name": peer.name }),
            Event::Paired { result: Err(why), .. } => json!({ "e": "paired", "ok": false, "error": why }),
            Event::Downloaded { .. } => return None,
            Event::Landed { id, paths } => json!({ "e": "landed", "id": id, "paths": paths.iter().map(|p| text(p)).collect::<Vec<_>>() }),
            Event::Placed { id, moves } => {
                json!({ "e": "placed", "id": id, "moves": moves.iter().map(|(from, to)| json!([text(from), text(to)])).collect::<Vec<_>>() })
            }
        })
    }

    fn run(&self, v: &Value) -> Result<Value, String> {
        let e = &self.engine;
        let word = |k: &str| v[k].as_str().unwrap_or("");
        let id = || v["id"].as_u64().ok_or("Which transfer?".to_owned());
        let to = || DeviceId::parse(word("to")).map(Target::Device).ok_or("Which device?".to_owned());
        let paths = || -> Result<Vec<PathBuf>, String> {
            let list: Vec<PathBuf> = v["paths"].as_array().map(|a| a.iter().filter_map(|p| p.as_str()).map(PathBuf::from).collect()).unwrap_or_default();
            if list.is_empty() { Err("Nothing to send".into()) } else { Ok(list) }
        };
        let done = json!({});
        Ok(match word("cmd") {
            "snapshot" => self.snapshot(),
            "send" => json!({ "id": e.send(to()?, paths()?) }),
            "send_link" => {
                let url = clean_link(word("url")).ok_or("That isn't a web address")?;
                json!({ "id": e.send_link(to()?, url) })
            }
            "send_once" => {
                let link = Link::parse(word("code")).filter(|l| l.purpose == Purpose::Once).ok_or("That isn't a receive-once code")?;
                json!({ "id": e.send_invited(&link, paths()?) })
            }
            "respond" => {
                e.respond(id()?, v["accept"].as_bool().unwrap_or(false));
                done
            }
            // The request is on screen now.
            "asking" => {
                e.asking(id()?);
                done
            }
            "accept_mine" => {
                e.accept_as_mine(id()?);
                done
            }
            "cancel" => {
                e.cancel(id()?);
                done
            }
            "retry" => json!({ "id": e.retry(id()?) }),
            "show_code" => {
                let (link, until) = e.show_code(purpose(word("purpose"))?);
                json!({ "text": link.to_text(), "secs": until.saturating_duration_since(Instant::now()).as_secs() })
            }
            "hide_code" => {
                e.hide_code(purpose(word("purpose"))?);
                done
            }
            "read" => self.read(word("text")),
            "pair" => {
                let link = Link::parse(word("code")).filter(|l| l.purpose == Purpose::Pair).ok_or("That isn't a code for adding a device")?;
                e.pair(link);
                done
            }
            "forget" => {
                e.forget(DeviceId::parse(word("id")).ok_or("Which device?")?)?;
                done
            }
            "clear_history" => {
                e.clear_history()?;
                done
            }
            "set" => {
                let mut s = e.settings();
                if let Some(name) = v["name"].as_str() {
                    // An empty name goes back to the phone's own.
                    s.device_name = Some(name.trim().to_owned()).filter(|n| !n.is_empty());
                }
                if let Some(mode) = v["receive"].as_str() {
                    s.receive_mode = match mode {
                        "everyone" => ReceiveMode::Everyone,
                        "mine" => ReceiveMode::MineOnly,
                        "off" => ReceiveMode::Off,
                        _ => return Err("Receive from everyone, mine or off".into()),
                    };
                }
                if let Some(on) = v["visible"].as_bool() {
                    s.visible = on;
                }
                if let Some(on) = v["keep_history"].as_bool() {
                    s.keep_history = on;
                }
                e.update_settings(s)?;
                json!({ "me": self.me() })
            }
            "wake" => {
                e.wake();
                e.network_changed();
                done
            }
            "refresh" => {
                e.refresh();
                done
            }
            _ => return Err("Unknown command".into()),
        })
    }

    /// What a scanned, pasted or opened piece of text is.
    fn read(&self, raw: &str) -> Value {
        // A web page from the share sheet, to send to a device that opens it.
        if let Some(url) = zipp_core::code::send_link_target(raw) {
            return json!({ "kind": "link", "url": url, "title": zipp_core::proto::link_title(&url) });
        }
        if let Some(link) = Link::parse(raw) {
            if link.id == self.engine.id() {
                return json!({ "kind": "own" });
            }
            let known = self.engine.devices().into_iter().find(|d| d.id == link.id);
            let name = known.as_ref().map(|d| d.name.clone()).filter(|n| !n.is_empty()).unwrap_or_else(|| link.name.clone());
            return json!({
                "kind": purpose_word(link.purpose),
                "name": if name.is_empty() { "This device".to_owned() } else { name },
                "device": kind_word(known.map(|d| d.kind).unwrap_or(DeviceKind::Unknown)),
                "detail": link.id.short(),
                "code": link.to_text(),
            });
        }
        match clean_link(raw) {
            Some(url) => json!({ "kind": "web", "title": zipp_core::proto::link_title(&url), "url": url }),
            None => json!({ "kind": "none" }),
        }
    }
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn purpose(word: &str) -> Result<Purpose, String> {
    match word {
        "pair" => Ok(Purpose::Pair),
        "once" => Ok(Purpose::Once),
        _ => Err("Which kind of code?".into()),
    }
}

fn purpose_word(p: Purpose) -> &'static str {
    match p {
        Purpose::Pair => "pair",
        Purpose::Once => "once",
    }
}

fn receive_word(m: ReceiveMode) -> &'static str {
    match m {
        ReceiveMode::Everyone => "everyone",
        ReceiveMode::MineOnly => "mine",
        ReceiveMode::Off => "off",
    }
}

fn kind_word(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::Desktop => "desktop",
        DeviceKind::Laptop => "laptop",
        DeviceKind::Phone => "phone",
        DeviceKind::Tablet => "tablet",
        DeviceKind::Unknown => "unknown",
    }
}

fn device(d: &Device) -> Value {
    json!({ "id": d.id.to_text(), "name": d.name, "kind": kind_word(d.kind), "online": d.online, "trusted": d.trusted })
}

fn count(n: u64, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

fn request(r: &IncomingRequest) -> Value {
    json!({
        "id": r.id,
        "peer": r.peer.name,
        "device": kind_word(r.peer.kind),
        "trusted": r.trusted,
        "title": r.title,
        "files": r.files,
        "bytes": r.bytes,
        "size": human_bytes(r.bytes),
        "names": r.names,
        "resumes": r.resume_from > 0,
        "code": r.code,
    })
}

fn state_word(s: &TransferState) -> &'static str {
    match s {
        TransferState::Preparing => "preparing",
        TransferState::Connecting => "connecting",
        TransferState::Waiting => "waiting",
        TransferState::Transferring => "moving",
        TransferState::Reconnecting => "reconnecting",
        TransferState::Done => "done",
        TransferState::Failed(_) => "failed",
        TransferState::Cancelled { .. } => "cancelled",
        TransferState::Declined(_) => "declined",
    }
}

/// "6 s left", "2 min left", "1 h 30 min left".
fn left(secs: u64) -> String {
    match secs {
        0..=59 => format!("{} s left", secs.max(1)),
        60..=3599 => format!("{} min left", secs.div_ceil(60)),
        _ => {
            let (h, m) = (secs / 3600, (secs % 3600).div_ceil(60));
            if m == 0 { format!("{h} h left") } else { format!("{h} h {m} min left") }
        }
    }
}

/// One line saying where a transfer is, in the words the phone shows.
fn status(t: &TransferInfo) -> String {
    let peer = t.peer.as_ref().map(|p| p.name.as_str()).unwrap_or("the other device");
    let sent = t.direction == Direction::Sent;
    match &t.state {
        TransferState::Preparing => "Getting ready".into(),
        TransferState::Connecting => "Connecting".into(),
        TransferState::Waiting if sent => match &t.code {
            Some(code) => format!("Code {code} · waiting for {peer}"),
            None if t.no_code => format!("Ignore any code it shows · update Zipp on {peer}"),
            None if t.link.is_none() => "No code yet · waiting for an answer".into(),
            None => format!("Waiting for {peer}"),
        },
        TransferState::Waiting => "Waiting for you".into(),
        TransferState::Transferring => {
            let mut s = format!("{} of {}", human_bytes(t.done), human_bytes(t.total));
            if t.rate > 1.0 {
                s += &format!(" · {}/s", human_bytes(t.rate as u64));
            }
            s
        }
        TransferState::Reconnecting => "Connection lost · trying again".into(),
        TransferState::Done if t.link.is_some() => {
            if sent {
                format!("Opened on {peer}")
            } else {
                "Opened in your browser".into()
            }
        }
        TransferState::Done => format!("{} · {}", count(t.files, "file", "files"), human_bytes(t.total)),
        TransferState::Failed(why) => why.clone(),
        TransferState::Cancelled { by_peer: true } => format!("Cancelled by {peer}"),
        TransferState::Cancelled { by_peer: false } => "Cancelled".into(),
        TransferState::Declined(DeclineReason::Declined) if sent => format!("{peer} declined"),
        TransferState::Declined(r) => decline_text(*r).into(),
    }
}

fn transfer(t: &TransferInfo) -> Value {
    let progress = if t.state == TransferState::Done {
        1.0
    } else if t.total == 0 {
        0.0
    } else {
        (t.done as f64 / t.total as f64).clamp(0.0, 1.0)
    };
    let moving = t.state == TransferState::Transferring;
    json!({
        "id": t.id,
        "incoming": t.direction == Direction::Received,
        "peer": t.peer.as_ref().map(|p| p.name.clone()),
        "title": t.title,
        "files": t.files,
        "photos": t.photos,
        "videos": t.videos,
        "total": t.total,
        "done": t.done,
        "progress": progress,
        "state": state_word(&t.state),
        "over": t.state.is_final(),
        "status": status(t),
        "moved": format!("{} of {}", human_bytes(t.done), human_bytes(t.total)),
        "left": t.eta_secs.filter(|_| moving).map(left).unwrap_or_default(),
        "code": t.code,
        "link": t.link,
        "saved": t.saved_to.iter().map(|p| text(p)).collect::<Vec<_>>(),
        "skipped": t.skipped,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Node {
        host: Host,
        events: mpsc::Receiver<Value>,
        home: PathBuf,
    }

    fn node(tag: &str) -> Node {
        let home = std::env::temp_dir().join(format!("zipp-bridge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let emit: Emit = Arc::new(move |s: String| {
            let _ = tx.lock().unwrap().send(serde_json::from_str(&s).unwrap());
        });
        let host = Host::new(home.clone(), emit);
        let started = call(&host, json!({ "cmd": "start", "name": format!("Phone {tag}"), "pad": false, "discovery": false }));
        assert_eq!(started["me"]["name"], format!("Phone {tag}"), "{started}");
        Node { host, events: rx, home }
    }

    fn call(host: &Host, v: Value) -> Value {
        serde_json::from_str(&host.call(&v.to_string())).unwrap()
    }

    impl Node {
        fn call(&self, v: Value) -> Value {
            call(&self.host, v)
        }

        /// The next event that `want` picks, within a few seconds.
        fn wait<T>(&self, what: &str, want: impl Fn(&Value) -> Option<T>) -> T {
            let until = Instant::now() + Duration::from_secs(20);
            loop {
                let left = until.saturating_duration_since(Instant::now());
                let v = self.events.recv_timeout(left).unwrap_or_else(|_| panic!("no {what} in time"));
                if let Some(t) = want(&v) {
                    return t;
                }
            }
        }
    }

    #[test]
    fn commands_before_start_say_so() {
        let host = Host::new(std::env::temp_dir(), Arc::new(|_| {}));
        assert_eq!(call(&host, json!({ "cmd": "snapshot" }))["error"], "Zipp hasn't started");
    }

    #[test]
    fn reads_what_text_is() {
        let a = node("read");
        let code = a.call(json!({ "cmd": "show_code", "purpose": "pair" }));
        assert!(code["text"].as_str().unwrap().starts_with("zipp://add?"), "{code}");
        assert!(code["secs"].as_u64().unwrap() > 60);
        assert_eq!(a.call(json!({ "cmd": "read", "text": code["text"] }))["kind"], "own");
        let page = a.call(json!({ "cmd": "read", "text": "zipp://send?u=https%3A%2F%2Fexample.com%2Fhello" }));
        assert_eq!(page["kind"], "link");
        assert_eq!(page["url"], "https://example.com/hello");
        assert_eq!(a.call(json!({ "cmd": "read", "text": " https://example.com/a " }))["kind"], "web");
        assert_eq!(a.call(json!({ "cmd": "read", "text": "hello there" }))["kind"], "none");
        let me = a.call(json!({ "cmd": "set", "name": "Renamed", "receive": "mine" }));
        assert_eq!(me["me"]["name"], "Renamed");
        assert_eq!(me["me"]["receive"], "mine");
        assert_eq!(a.call(json!({ "cmd": "set", "name": "" }))["me"]["name"], "Phone read");
    }

    /// Two phones pair with a code, then one sends the other a file and a web page.
    #[test]
    fn pairs_and_sends() {
        let a = node("a");
        let b = node("b");
        // Nothing announces itself in tests, so the code gets B's loopback address.
        let port = b.wait("port", |v| (v["e"] == "listening").then(|| v["port"].as_u64().unwrap()));
        let shown = b.call(json!({ "cmd": "show_code", "purpose": "pair" }));
        let mut link = Link::parse(shown["text"].as_str().unwrap()).unwrap();
        link.addrs = vec![format!("127.0.0.1:{port}").parse().unwrap()];
        let read = a.call(json!({ "cmd": "read", "text": link.to_text() }));
        assert_eq!(read["kind"], "pair", "{read}");
        assert_eq!(read["name"], "Phone b");
        assert_eq!(a.call(json!({ "cmd": "pair", "code": read["code"] })), json!({}));
        let paired = a.wait("pairing", |v| (v["e"] == "paired").then(|| v.clone()));
        assert_eq!(paired["ok"], true, "{paired}");
        assert_eq!(paired["name"], "Phone b");
        assert_eq!(b.wait("the code being used", |v| (v["e"] == "code_used").then(|| v["name"].clone())), "Phone a");

        let devices = a.call(json!({ "cmd": "snapshot" }))["devices"].clone();
        let b_id = devices.as_array().unwrap().iter().find(|d| d["name"] == "Phone b").expect("B is one of A's devices")["id"].clone();
        assert_eq!(devices[0]["trusted"], true);

        let file = a.home.join("hello.txt");
        std::fs::write(&file, b"hello from a").unwrap();
        let sent = a.call(json!({ "cmd": "send", "to": b_id, "paths": [file.to_string_lossy()] }));
        assert!(sent["id"].is_u64(), "{sent}");
        let arrived = b.wait("the file", |v| (v["e"] == "transfer" && v["t"]["state"] == "done").then(|| v["t"].clone()));
        assert_eq!(arrived["incoming"], true);
        assert_eq!(arrived["peer"], "Phone a");
        assert_eq!(arrived["status"], "1 file · 12 bytes");
        let saved = PathBuf::from(arrived["saved"][0].as_str().unwrap());
        assert_eq!(std::fs::read(&saved).unwrap(), b"hello from a");
        assert!(saved.starts_with(b.home.join("Documents")), "{saved:?}");

        let page = a.call(json!({ "cmd": "send_link", "to": b_id, "url": "https://example.com/hello" }));
        assert!(page["id"].is_u64(), "{page}");
        let opened = b.wait("the page", |v| (v["e"] == "transfer" && v["t"]["state"] == "done" && !v["t"]["link"].is_null()).then(|| v["t"].clone()));
        assert_eq!(opened["link"], "https://example.com/hello");
        assert_eq!(opened["status"], "Opened in your browser");
        let history = b.call(json!({ "cmd": "snapshot" }))["history"].clone();
        assert_eq!(history[0]["link"], "https://example.com/hello", "{history}");
        assert_eq!(history[1]["title"], "hello.txt");
    }
}
