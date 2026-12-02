//! Running Zipp, or reaching the copy that already runs.
//!
//! One process at a time owns a settings folder: it holds `zipp.lock` and runs the engine. It also
//! listens on a loopback port named, with a secret, in `control.json` (readable only by this
//! user), so later commands, `zipp send` from another SSH session while the service receives,
//! run inside it instead of starting a second copy of the same device.
//!
//! On that connection each side sends JSON lines. The client starts with a [`Hello`], then sends
//! what's typed as `{"in": …}`; the owner sends what the command prints as `{"out": …}` and ends
//! with `{"exit": code}`. The client hanging up stops the command, like Ctrl-C would.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use zipp_core::engine::{Config, Engine, Event};
use zipp_core::store::{self, Settings};

use crate::cmd::{self, Ctx};
use crate::sys;

const CONTROL: &str = "control.json";

/// Fans the engine's events out to every command running in this process.
#[derive(Default)]
pub struct Hub {
    subs: Mutex<Vec<(u64, Sender<Event>)>>,
    /// Commands that can ask the person about incoming requests, newest last. The newest asks.
    answerers: Mutex<Vec<u64>>,
    next: AtomicU64,
}

impl Hub {
    pub fn subscribe(&self) -> (u64, Receiver<Event>) {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        self.subs.lock().unwrap().push((id, tx));
        (id, rx)
    }

    pub fn unsubscribe(&self, id: u64) {
        self.subs.lock().unwrap().retain(|(s, _)| *s != id);
        self.answerers.lock().unwrap().retain(|s| *s != id);
    }

    fn publish(&self, e: Event) {
        self.subs.lock().unwrap().retain(|(_, tx)| tx.send(e.clone()).is_ok());
    }

    pub fn answer_here(&self, id: u64) {
        self.answerers.lock().unwrap().push(id);
    }

    /// The command that asks about requests now, if any.
    pub fn answerer(&self) -> Option<u64> {
        self.answerers.lock().unwrap().last().copied()
    }
}

#[derive(Serialize, Deserialize)]
struct Control {
    port: u16,
    token: String,
    pid: u32,
}

#[derive(Serialize, Deserialize)]
struct Hello {
    token: String,
    args: Vec<String>,
    cwd: PathBuf,
    tty: bool,
    interactive: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Frame {
    #[serde(skip_serializing_if = "Option::is_none")]
    out: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "in")]
    input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit: Option<i32>,
}

/// Runs a command that needs the engine: in this process if no other copy runs, otherwise in
/// the copy that does. Returns the exit code.
pub fn run(args: Vec<String>) -> i32 {
    let dir = sys::data_dir();
    let lock = match std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("zipp.lock")) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Zipp can't use its settings folder {}: {e}", dir.display());
            return 1;
        }
    };
    match lock.try_lock() {
        Ok(()) => own(args, &dir, lock),
        Err(std::fs::TryLockError::WouldBlock) => remote(args, &dir),
        Err(std::fs::TryLockError::Error(e)) => {
            eprintln!("Zipp can't use its settings folder {}: {e}", dir.display());
            1
        }
    }
}

fn own(args: Vec<String>, dir: &Path, _lock: std::fs::File) -> i32 {
    let identity = match sys::identity(dir) {
        Ok(i) => i,
        Err(e) => {
            eprintln!("Zipp couldn't load this device's key: {e}");
            return 1;
        }
    };
    let mut settings: Settings = store::load(&dir.join("settings.json"));
    settings.clamp();
    // Only the commands that list or reach other devices look for them.
    let discovery = !matches!(args.first().map(String::as_str), Some("config" | "mine" | "forget"));
    let cfg = Config {
        identity,
        settings,
        default_name: sys::computer_name(),
        kind: sys::device_kind(),
        default_download_dir: sys::downloads_dir(),
        data_dir: dir.to_path_buf(),
        discovery,
    };
    let hub = Arc::new(Hub::default());
    let h = hub.clone();
    let engine = match Engine::start(cfg, move |e| h.publish(e)) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            eprintln!("Zipp couldn't start: {e}");
            return 1;
        }
    };
    let (watch_id, watch) = hub.subscribe();
    turn_down_unanswered(Arc::downgrade(&engine), hub.clone(), watch_id, watch);
    let sessions = Arc::new(AtomicUsize::new(0));
    let control = serve(dir, Arc::downgrade(&engine), hub.clone(), sessions.clone());

    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let _ = ctrlc::set_handler(move || {
        if s.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
    });
    let mut ctx = Ctx::local(engine.clone(), hub.clone(), stop.clone());
    let code = cmd::run(&args, &mut ctx);
    drop(ctx);

    // Other commands running inside this one (a send from another terminal) finish first.
    if sessions.load(Ordering::SeqCst) > 0 && !stop.load(Ordering::SeqCst) {
        println!("Waiting for other zipp commands using this one to finish (Ctrl-C to stop them)…");
        while sessions.load(Ordering::SeqCst) > 0 && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    if control.is_some() {
        let _ = std::fs::remove_file(dir.join(CONTROL));
    }
    // Cancels anything still running, telling the other devices, and leaves the network. A
    // command from another terminal cut off by Ctrl-C lets go of the engine a moment later.
    let mut engine = engine;
    for _ in 0..20 {
        match Arc::try_unwrap(engine) {
            Ok(e) => {
                e.shutdown();
                return code;
            }
            Err(e) => engine = e,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    engine.cancel_all();
    std::thread::sleep(Duration::from_millis(300));
    code
}

/// With nobody to ask, a request from a device that isn't one of yours is turned down at once,
/// rather than left waiting two minutes for an answer that can't come. Also opens the web pages
/// your own devices send.
fn turn_down_unanswered(engine: Weak<Engine>, hub: Arc<Hub>, id: u64, events: Receiver<Event>) {
    let _ = std::thread::Builder::new().name("zipp-requests".into()).spawn(move || {
        for e in events {
            match e {
                Event::Incoming(r) if hub.answerer().is_none() => {
                    let Some(engine) = engine.upgrade() else { break };
                    engine.respond(r.id, false);
                }
                // A web page from one of your own devices: opened once, here, whichever
                // commands are watching.
                Event::Transfer(t) if t.direction == zipp_core::store::Direction::Received && t.state == zipp_core::engine::TransferState::Done => {
                    if let Some(url) = &t.link {
                        sys::open_url(url);
                    }
                }
                _ => {}
            }
        }
        hub.unsubscribe(id);
    });
}

fn token() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    // ring is already here for TLS; its generator reads the OS's.
    ring::rand::SystemRandom::new().fill(&mut b).expect("the OS's random numbers");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Listens for other zipp commands. None if the port or the file couldn't be set up; then
/// those commands say Zipp is busy.
fn serve(dir: &Path, engine: Weak<Engine>, hub: Arc<Hub>, sessions: Arc<AtomicUsize>) -> Option<()> {
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
    let c = Control { port: l.local_addr().ok()?.port(), token: token(), pid: std::process::id() };
    write_private(&dir.join(CONTROL), serde_json::to_string(&c).ok()?.as_bytes()).ok()?;
    let token = c.token;
    std::thread::Builder::new()
        .name("zipp-control".into())
        .spawn(move || {
            for s in l.incoming().flatten() {
                let (engine, hub, sessions, token) = (engine.clone(), hub.clone(), sessions.clone(), token.clone());
                let _ = std::thread::Builder::new().name("zipp-session".into()).spawn(move || session(s, &token, engine, hub, sessions));
            }
        })
        .ok()?;
    Some(())
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let _ = std::fs::remove_file(path);
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(bytes)
}

/// Writes what a command prints to the client, as `{"out": …}` lines.
struct ToClient {
    s: TcpStream,
    stop: Arc<AtomicBool>,
}

impl Write for ToClient {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let f = Frame { out: Some(String::from_utf8_lossy(buf).into_owned()), ..Frame::default() };
        let mut line = serde_json::to_string(&f).map_err(std::io::Error::other)?;
        line.push('\n');
        if let Err(e) = self.s.write_all(line.as_bytes()) {
            self.stop.store(true, Ordering::SeqCst);
            return Err(e);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.s.flush()
    }
}

fn session(s: TcpStream, token: &str, engine: Weak<Engine>, hub: Arc<Hub>, sessions: Arc<AtomicUsize>) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(read) = s.try_clone() else { return };
    let mut r = BufReader::new(read);
    let mut first = String::new();
    if r.by_ref().take(64 << 10).read_line(&mut first).is_err() {
        return;
    }
    let Ok(hello) = serde_json::from_str::<Hello>(&first) else { return };
    // Equal lengths are public; only the contents matter.
    if hello.token.len() != token.len() || !hello.token.bytes().zip(token.bytes()).fold(true, |ok, (a, b)| ok & (a == b)) {
        return;
    }
    let _ = s.set_read_timeout(None);
    // Zipp is on its way out.
    let Some(engine) = engine.upgrade() else { return };
    sessions.fetch_add(1, Ordering::SeqCst);
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, input) = mpsc::channel();
    let st = stop.clone();
    // What's typed, until the client hangs up (which stops the command).
    let _ = std::thread::Builder::new().name("zipp-session-in".into()).spawn(move || {
        let mut line = String::new();
        loop {
            line.clear();
            match r.read_line(&mut line) {
                Ok(n) if n > 0 => {
                    if let Ok(Frame { input: Some(t), .. }) = serde_json::from_str::<Frame>(&line)
                        && tx.send(t).is_err()
                    {
                        break;
                    }
                }
                _ => break,
            }
        }
        st.store(true, Ordering::SeqCst);
    });
    let Ok(w) = s.try_clone() else {
        sessions.fetch_sub(1, Ordering::SeqCst);
        return;
    };
    let out = ToClient { s: w, stop: stop.clone() };
    let mut ctx = Ctx { engine, hub, out: Box::new(out), input, stop, tty: hello.tty, interactive: hello.interactive, cwd: hello.cwd, remote: true };
    let code = cmd::run(&hello.args, &mut ctx);
    drop(ctx);
    let mut end = serde_json::to_string(&Frame { exit: Some(code), ..Frame::default() }).unwrap_or_default();
    end.push('\n');
    let mut s = s;
    let _ = s.write_all(end.as_bytes());
    let _ = s.shutdown(std::net::Shutdown::Both);
    sessions.fetch_sub(1, Ordering::SeqCst);
}

/// Runs the command in the copy that already runs.
fn remote(args: Vec<String>, dir: &Path) -> i32 {
    // It may be starting up and not have written the file yet.
    let mut control = None;
    for _ in 0..20 {
        if let Some(c) = std::fs::read(dir.join(CONTROL)).ok().and_then(|b| serde_json::from_slice::<Control>(&b).ok()) {
            control = Some(c);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let Some(c) = control else {
        eprintln!("Zipp is already open in a window. Send from there, or close it to use the command line.");
        return 1;
    };
    let Ok(mut s) = TcpStream::connect((Ipv4Addr::LOCALHOST, c.port)) else {
        eprintln!("Zipp is already running (process {}) but isn't answering. If it's stuck, stop it and try again.", c.pid);
        return 1;
    };
    use std::io::IsTerminal;
    let hello = Hello {
        token: c.token,
        args,
        cwd: std::env::current_dir().unwrap_or_default(),
        tty: std::io::stdout().is_terminal(),
        interactive: crate::cmd::forced_interactive() || (std::io::stdin().is_terminal() && std::io::stdout().is_terminal()),
    };
    let mut first = serde_json::to_string(&hello).unwrap_or_default();
    first.push('\n');
    if s.write_all(first.as_bytes()).is_err() {
        eprintln!("Zipp is already running but isn't answering.");
        return 1;
    }
    // Ctrl-C: hang up, which stops the command over there.
    let _ = ctrlc::set_handler(|| std::process::exit(130));
    if let Ok(mut w) = s.try_clone() {
        let _ = std::thread::Builder::new().name("zipp-stdin".into()).spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                let mut f = serde_json::to_string(&Frame { input: Some(line), ..Frame::default() }).unwrap_or_default();
                f.push('\n');
                if w.write_all(f.as_bytes()).is_err() {
                    break;
                }
            }
        });
    }
    let mut stdout = std::io::stdout();
    for line in BufReader::new(s).lines().map_while(Result::ok) {
        let Ok(f) = serde_json::from_str::<Frame>(&line) else { continue };
        if let Some(t) = f.out {
            let _ = stdout.write_all(t.as_bytes());
            let _ = stdout.flush();
        }
        if let Some(code) = f.exit {
            return code;
        }
    }
    eprintln!("Zipp stopped before the command finished.");
    1
}
