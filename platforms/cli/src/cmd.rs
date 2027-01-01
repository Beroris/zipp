//! The commands that use the engine. Each runs against a [`Ctx`]: this terminal, or another
//! terminal's when it runs inside a copy of Zipp that's already going (see [`crate::host`]).

use std::collections::{HashMap, VecDeque};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use zipp_core::code::{Link, PAIR_LIFE, Purpose};
use zipp_core::engine::{Device, Engine, Event, IncomingRequest, Target, TransferId, TransferInfo, TransferState, decline_text, human_bytes};
use zipp_core::proto::DeviceKind;
use zipp_core::store::{Direction, ReceiveMode};

use crate::host::Hub;
use crate::qr;

const TICK: Duration = Duration::from_millis(200);
/// How long to look around the network before saying who's there.
const LOOK: Duration = Duration::from_secs(3);

pub struct Ctx {
    pub engine: Arc<Engine>,
    pub hub: Arc<Hub>,
    pub out: Box<dyn Write + Send>,
    /// Lines typed in reply to a question.
    pub input: Receiver<String>,
    /// Ctrl-C, or the other terminal hung up.
    pub stop: Arc<AtomicBool>,
    /// Output goes to a terminal: progress can redraw its line, and QR codes can be drawn.
    pub tty: bool,
    /// Someone is there to answer questions.
    pub interactive: bool,
    /// Where relative paths start.
    pub cwd: PathBuf,
    /// Running inside a copy of Zipp started by another command.
    pub remote: bool,
}

impl Ctx {
    pub fn local(engine: Arc<Engine>, hub: Arc<Hub>, stop: Arc<AtomicBool>) -> Ctx {
        let tty = std::io::stdout().is_terminal();
        let interactive = forced_interactive() || (tty && std::io::stdin().is_terminal());
        let (tx, input) = mpsc::channel();
        if interactive {
            let _ = std::thread::Builder::new().name("zipp-stdin".into()).spawn(move || {
                let mut line = String::new();
                while std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
                    if tx.send(line.trim_end().to_owned()).is_err() {
                        break;
                    }
                    line.clear();
                }
            });
        }
        Ctx { engine, hub, out: Box::new(std::io::stdout()), input, stop, tty, interactive, cwd: std::env::current_dir().unwrap_or_default(), remote: false }
    }

    fn say(&mut self, s: impl AsRef<str>) {
        let _ = writeln!(self.out, "{}", s.as_ref());
        let _ = self.out.flush();
    }

    /// Text without a line break, for progress that redraws itself.
    fn put(&mut self, s: impl AsRef<str>) {
        let _ = write!(self.out, "{}", s.as_ref());
        let _ = self.out.flush();
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn path(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { self.cwd.join(p) }
    }

    /// Asks a question and waits for a line. None when stopped or nobody can answer.
    fn ask(&mut self, q: &str) -> Option<String> {
        if !self.interactive {
            return None;
        }
        self.put(q);
        loop {
            match self.input.recv_timeout(TICK) {
                Ok(l) => return Some(l.trim().to_owned()),
                Err(RecvTimeoutError::Timeout) if !self.stopped() => {}
                _ => return None,
            }
        }
    }
}

/// Runs one command. Returns the exit code.
pub fn run(args: &[String], ctx: &mut Ctx) -> i32 {
    let Some((cmd, rest)) = args.split_first() else { return 2 };
    match cmd.as_str() {
        "send" => send(rest, ctx),
        "open" => open(rest, ctx),
        "receive" => receive(rest, ctx),
        "devices" => devices(rest, ctx),
        "pair" => pair(rest, ctx),
        "share" => share(rest, ctx),
        "mine" => mine(ctx),
        "forget" => forget(rest, ctx),
        "config" => config(rest, ctx),
        other => {
            ctx.say(format!("zipp: there's no command \"{other}\". See zipp --help."));
            2
        }
    }
}

fn kind_word(k: DeviceKind) -> &'static str {
    match k {
        DeviceKind::Desktop => "computer",
        DeviceKind::Laptop => "laptop",
        DeviceKind::Phone => "phone",
        DeviceKind::Tablet => "tablet",
        DeviceKind::Unknown => "device",
    }
}

fn eta(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs} s left"),
        60..3600 => format!("{} min left", secs.div_ceil(60)),
        _ => format!("{} h {} min left", secs / 3600, (secs % 3600) / 60),
    }
}

/// For tests: answer questions from piped input as if typed.
pub fn forced_interactive() -> bool {
    std::env::var_os("ZIPP_INTERACTIVE").is_some_and(|v| v == "1")
}

fn took(d: Duration) -> String {
    let s = d.as_secs();
    if d < Duration::from_secs(1) {
        "under a second".into()
    } else if s < 60 {
        format!("{:.1} s", d.as_secs_f64())
    } else {
        format!("{} min {} s", s / 60, s % 60)
    }
}

fn files(n: u64) -> String {
    if n == 1 { "1 file".into() } else { format!("{n} files") }
}

/// Lets discovery look for `wait`, or until `done` says it has what it needs.
fn look_around(ctx: &mut Ctx, wait: Duration, done: impl Fn(&[Device]) -> bool) -> Vec<Device> {
    let (sub, events) = ctx.hub.subscribe();
    ctx.engine.refresh();
    let until = Instant::now() + wait;
    loop {
        let list = ctx.engine.devices();
        if done(&list) || Instant::now() >= until || ctx.stopped() {
            ctx.hub.unsubscribe(sub);
            return list;
        }
        let _ = events.recv_timeout(TICK);
    }
}

fn matches(d: &Device, what: &str) -> bool {
    d.name.eq_ignore_ascii_case(what) || d.given.eq_ignore_ascii_case(what) || d.id.short().eq_ignore_ascii_case(what) || d.id.to_text().eq_ignore_ascii_case(what)
}

fn device_line(d: &Device) -> String {
    let mut s = format!("  {:<28} {:<9}", d.name, kind_word(d.kind));
    s.push_str(if d.trusted { " yours " } else { "       " });
    match (d.online, d.addrs.first()) {
        (true, Some(a)) => s.push_str(&format!(" {a}")),
        (true, None) => {}
        (false, _) => s.push_str(" not seen now"),
    }
    s
}

// ---------------------------------------------------------------------------------------------
// devices

fn devices(args: &[String], ctx: &mut Ctx) -> i32 {
    let wait = match args {
        [] => LOOK,
        [w, n] if w == "--wait" => match n.parse::<u64>() {
            Ok(n) => Duration::from_secs(n.min(120)),
            Err(_) => return usage(ctx, "zipp devices [--wait <seconds>]"),
        },
        _ => return usage(ctx, "zipp devices [--wait <seconds>]"),
    };
    let list = look_around(ctx, wait, |_| false);
    let me = ctx.engine.id();
    let list: Vec<&Device> = list.iter().filter(|d| d.id != me).collect();
    if list.is_empty() {
        ctx.say("No devices nearby. Is Zipp open on them, and are they on this network?");
        return 0;
    }
    for d in list {
        ctx.say(device_line(d));
    }
    0
}

fn usage(ctx: &mut Ctx, u: &str) -> i32 {
    ctx.say(format!("Usage: {u}"));
    2
}

// ---------------------------------------------------------------------------------------------
// send

fn looks_like_address(s: &str) -> bool {
    s.parse::<std::net::IpAddr>().is_ok() || s.parse::<std::net::SocketAddr>().is_ok() || s.contains(':')
}

fn send(args: &[String], ctx: &mut Ctx) -> i32 {
    const USAGE: &str = "zipp send <files or folders>... [--to <device, address or code>]";
    let mut to = None;
    let mut paths = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--to" | "-t" => match it.next() {
                Some(t) => to = Some(t.clone()),
                None => return usage(ctx, USAGE),
            },
            _ => paths.push(ctx.path(a)),
        }
    }
    if paths.is_empty() {
        return usage(ctx, USAGE);
    }
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        ctx.say(format!("There's nothing at {}.", missing.display()));
        return 1;
    }

    let id = match destination(ctx, to.as_deref()) {
        Ok(Dest::To(t)) => ctx.engine.send(t, paths),
        Ok(Dest::Invited(l)) => ctx.engine.send_invited(&l, paths),
        Err(code) => return code,
    };
    follow_send(ctx, id)
}

/// Where to send: a device, an address, or a device whose receive-once code was read.
enum Dest {
    To(Target),
    Invited(Link),
}

/// Works out `--to`, looking around the network, or asking when it was left out. Err is the
/// exit code, once the reason has been said.
fn destination(ctx: &mut Ctx, to: Option<&str>) -> Result<Dest, i32> {
    let me = ctx.engine.id();
    Ok(match to {
        Some(code) if code.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("zipp://")) => match Link::parse(code) {
            Some(l) if l.purpose == Purpose::Once => Dest::Invited(l),
            Some(_) => {
                ctx.say("That code is for adding a device. Use it with: zipp pair '<code>'");
                return Err(2);
            }
            None => {
                ctx.say("That isn't a Zipp code.");
                return Err(2);
            }
        },
        Some(a) if looks_like_address(a) => Dest::To(Target::Address(a.to_owned())),
        Some(what) => {
            let list = look_around(ctx, LOOK, |l| l.iter().any(|d| d.online && matches(d, what)));
            let found: Vec<&Device> = list.iter().filter(|d| d.id != me && matches(d, what)).collect();
            match found.as_slice() {
                [d] => Dest::To(Target::Device(d.id)),
                [] if what.contains('.') => Dest::To(Target::Address(what.to_owned())),
                [] => {
                    ctx.say(format!("No device called \"{what}\" is nearby."));
                    nearby_hint(ctx, &list);
                    return Err(1);
                }
                _ => {
                    ctx.say(format!("More than one device is called \"{what}\". Say which by its ID:"));
                    for d in found {
                        ctx.say(format!("  {} {}", d.id.short(), d.name));
                    }
                    return Err(1);
                }
            }
        }
        None => {
            let list = look_around(ctx, LOOK, |_| false);
            let online: Vec<Device> = list.into_iter().filter(|d| d.id != me && d.online).collect();
            if online.is_empty() {
                ctx.say("No devices nearby. Is Zipp open on the other device? You can also name one by address: --to 192.168.1.20");
                return Err(1);
            }
            if !ctx.interactive {
                ctx.say("Say which device with --to <name>. Nearby:");
                for d in &online {
                    ctx.say(device_line(d));
                }
                return Err(2);
            }
            ctx.say("Which device?");
            for (i, d) in online.iter().enumerate() {
                ctx.say(format!("{:>3}. {}", i + 1, device_line(d).trim_start()));
            }
            let pick = loop {
                let Some(a) = ctx.ask("Number: ") else { return Err(130) };
                if let Some(d) = a.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|n| online.get(n)) {
                    break d.id;
                }
            };
            Dest::To(Target::Device(pick))
        }
    })
}

// ---------------------------------------------------------------------------------------------
// open

fn open(args: &[String], ctx: &mut Ctx) -> i32 {
    const USAGE: &str = "zipp open <web address> [--to <device or address>]";
    let mut to = None;
    let mut url = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--to" | "-t" => match it.next() {
                Some(t) => to = Some(t.clone()),
                None => return usage(ctx, USAGE),
            },
            _ if url.is_none() => url = Some(a.clone()),
            _ => return usage(ctx, USAGE),
        }
    }
    let Some(url) = url else { return usage(ctx, USAGE) };
    let Some(url) = zipp_core::proto::clean_link(&url) else {
        ctx.say("That isn't a web address. It starts with http:// or https://");
        return 2;
    };
    let id = match destination(ctx, to.as_deref()) {
        Ok(Dest::To(t)) => ctx.engine.send_link(t, url),
        Ok(Dest::Invited(_)) => {
            ctx.say("A receive-once code is for files. Web pages open only on your own devices: add it with zipp pair.");
            return 2;
        }
        Err(code) => return code,
    };
    follow_send(ctx, id)
}

fn nearby_hint(ctx: &mut Ctx, list: &[Device]) {
    let me = ctx.engine.id();
    let online: Vec<&Device> = list.iter().filter(|d| d.online && d.id != me).collect();
    if online.is_empty() {
        ctx.say("No devices are nearby right now.");
    } else {
        ctx.say("Nearby:");
        for d in online {
            ctx.say(device_line(d));
        }
    }
}

/// Draws one transfer's progress as it changes.
struct Progress {
    last: Option<TransferState>,
    /// Redrawing a line in place: true while a progress line is on screen.
    open: bool,
    /// Where a log (not a terminal) last said how far along it was.
    logged_pct: u64,
    drawn_at: Instant,
    started: Instant,
    /// "Waiting for … to accept", said only if it still waits a moment later: your own
    /// devices accept at once.
    pending: Option<(Instant, String)>,
    /// Whether that line has the code to compare yet.
    coded: bool,
}

impl Progress {
    fn new() -> Progress {
        Progress { last: None, open: false, logged_pct: 0, drawn_at: Instant::now() - Duration::from_secs(1), started: Instant::now(), pending: None, coded: false }
    }

    fn line(&mut self, ctx: &mut Ctx, s: String) {
        if self.open {
            ctx.put("\r\x1b[2K");
            self.open = false;
        }
        ctx.say(s);
    }

    /// Says what's been waiting long enough to mention.
    fn tick(&mut self, ctx: &mut Ctx) {
        if self.pending.as_ref().is_some_and(|(at, _)| at.elapsed() >= Duration::from_millis(800))
            && let Some((_, s)) = self.pending.take()
        {
            self.line(ctx, s);
        }
    }

    fn show(&mut self, ctx: &mut Ctx, t: &TransferInfo) {
        if t.state != TransferState::Waiting {
            self.pending = None;
        }
        let peer = t.peer.as_ref().map(|p| p.name.clone()).unwrap_or_else(|| "the other device".into());
        let changed = self.last.as_ref().map(std::mem::discriminant) != Some(std::mem::discriminant(&t.state));
        let sending = t.direction == Direction::Sent;
        match &t.state {
            TransferState::Preparing => {}
            TransferState::Connecting if changed => self.line(ctx, format!("Connecting to {peer}…")),
            // Again when the code comes, which is once the person over there is asked.
            TransferState::Waiting if sending && (changed || t.code.is_some() != self.coded) => {
                self.coded = t.code.is_some();
                let waiting = format!("Waiting for {peer} to accept.");
                let line = match &t.code {
                    Some(c) => format!("Code: {c}. {waiting}"),
                    None if t.no_code => format!("Zipp on {peer} is an older version: ignore any code it shows, and update it before adding this device there. {waiting}"),
                    // Without the other device's name, which could pass for one.
                    None if t.link.is_none() => "No code yet. Waiting for an answer.".to_owned(),
                    None => waiting,
                };
                let since = self.pending.take().map_or_else(Instant::now, |(at, _)| at);
                self.pending = Some((since, line));
            }
            TransferState::Reconnecting if changed => self.line(ctx, "The connection dropped. Reconnecting…".into()),
            TransferState::Transferring => {
                if changed {
                    self.started = Instant::now();
                    let what = format!("{} ({}, {})", t.title, files(t.files), human_bytes(t.total));
                    self.line(ctx, if sending { format!("Sending {what} to {peer}") } else { format!("Receiving {what} from {peer}") });
                }
                let pct = (t.done * 100).checked_div(t.total).unwrap_or(0);
                if ctx.tty {
                    if self.drawn_at.elapsed() >= Duration::from_millis(250) {
                        let rate = if t.rate > 0.0 { format!(" · {}/s", human_bytes(t.rate as u64)) } else { String::new() };
                        let left = t.eta_secs.map(|s| format!(" · {}", eta(s))).unwrap_or_default();
                        ctx.put(format!("\r\x1b[2K  {pct:>3}%  {} of {}{rate}{left}", human_bytes(t.done), human_bytes(t.total)));
                        self.open = true;
                        self.drawn_at = Instant::now();
                    }
                } else if pct >= self.logged_pct + 25 && pct < 100 {
                    self.logged_pct = pct - pct % 25;
                    self.line(ctx, format!("  {}%", self.logged_pct));
                }
            }
            TransferState::Done if changed && t.link.is_some() => {
                let url = t.link.clone().unwrap_or_default();
                if sending {
                    self.line(ctx, format!("Opened {} on {peer}.", t.title));
                } else if crate::sys::can_open_urls() {
                    self.line(ctx, format!("{peer} opened {url} here."));
                } else {
                    self.line(ctx, format!("{peer} sent a web page: {url}"));
                }
            }
            TransferState::Done if changed => {
                let what = format!("{} ({})", files(t.files), human_bytes(t.total));
                let time = took(self.started.elapsed());
                if sending {
                    self.line(ctx, format!("Sent {what} to {peer} in {time}."));
                } else {
                    self.line(ctx, format!("Received {what} from {peer} in {time}."));
                    for p in t.saved_to.iter().take(5) {
                        ctx.say(format!("  {}", p.display()));
                    }
                    if t.saved_to.len() > 5 {
                        ctx.say(format!("  and {} more", t.saved_to.len() - 5));
                    }
                }
            }
            TransferState::Failed(why) if changed => self.line(ctx, format!("{why}.").replace("..", ".")),
            TransferState::Cancelled { by_peer } if changed => self.line(ctx, if *by_peer { format!("{peer} cancelled it.") } else { "Cancelled.".into() }),
            // Received: the question, or turning it down, already said so.
            TransferState::Declined(_) if !sending => {}
            TransferState::Declined(r) if changed => {
                let why = decline_text(*r);
                self.line(ctx, if why == "Declined" { format!("{peer} said no.") } else { format!("{why}.") });
            }
            _ => {}
        }
        if t.skipped > 0 && t.state == TransferState::Done {
            ctx.say(format!("  {} links or unreadable items were left out.", t.skipped));
        }
        self.last = Some(t.state.clone());
    }
}

fn follow_send(ctx: &mut Ctx, id: TransferId) -> i32 {
    let (sub, events) = ctx.hub.subscribe();
    let mut p = Progress::new();
    let mut cancelled_at: Option<Instant> = None;
    let code = loop {
        if ctx.stopped() && cancelled_at.is_none() {
            ctx.engine.cancel(id);
            cancelled_at = Some(Instant::now());
        }
        if cancelled_at.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
            break 130;
        }
        match events.recv_timeout(TICK) {
            Err(RecvTimeoutError::Timeout) => p.tick(ctx),
            Ok(Event::Transfer(t)) if t.id == id => {
                p.show(ctx, &t);
                if t.state.is_final() {
                    break if t.state == TransferState::Done { 0 } else { 1 };
                }
            }
            Err(RecvTimeoutError::Disconnected) => break 1,
            _ => {}
        }
    };
    ctx.hub.unsubscribe(sub);
    code
}

// ---------------------------------------------------------------------------------------------
// receive

fn receive(args: &[String], ctx: &mut Ctx) -> i32 {
    if !args.is_empty() {
        return usage(ctx, "zipp receive");
    }
    let s = ctx.engine.settings();
    if s.receive_mode == ReceiveMode::Off {
        ctx.say("Receiving is turned off. Turn it on with: zipp config receive everyone");
        return 1;
    }
    let (sub, events) = ctx.hub.subscribe();
    let asks = ctx.interactive;
    let me = asks.then_some(sub);
    if asks {
        ctx.hub.answer_here(sub);
    }
    let e = ctx.engine.clone();
    if ctx.remote {
        ctx.say("Zipp is already running in the background, so this shows what it receives. Ctrl-C stops watching, not Zipp.");
    }
    ctx.say(format!("Receiving as \"{}\" ({}) on port {}. Files go to {}.", e.name(), e.id().short(), e.port(), e.download_dir().display()));
    match (s.receive_mode, asks) {
        (ReceiveMode::MineOnly, _) => ctx.say("Only your own devices can send. Add one with: zipp pair"),
        (_, true) => ctx.say("Your own devices send without asking; anyone else nearby asks first."),
        (_, false) => ctx.say("Your own devices send without asking. Others are turned down, since nobody's here to answer. Add a device with: zipp pair"),
    }
    if !s.visible {
        ctx.say("This device is hidden, so only devices that know its address can find it.");
    }
    ctx.say("Ctrl-C to stop.");

    let mut waiting: VecDeque<IncomingRequest> = VecDeque::new();
    let mut shown: HashMap<TransferId, Progress> = HashMap::new();
    while !ctx.stopped() {
        // One question at a time, oldest first.
        if let Some(r) = waiting.pop_front() {
            if let Some(answer) = question(ctx, &r, &events, me, &mut waiting, &mut shown) {
                match answer {
                    Answer::Yes => e.respond(r.id, true),
                    Answer::No => e.respond(r.id, false),
                    Answer::Mine => e.accept_as_mine(r.id),
                    Answer::Gone => {}
                }
            } else {
                e.respond(r.id, false);
            }
            continue;
        }
        match events.recv_timeout(TICK) {
            Ok(ev) => on_receive_event(ctx, ev, me, &mut waiting, &mut shown),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    ctx.hub.unsubscribe(sub);
    // Requests nobody will answer now.
    for r in waiting {
        e.respond(r.id, false);
    }
    0
}

fn on_receive_event(ctx: &mut Ctx, ev: Event, me: Option<u64>, waiting: &mut VecDeque<IncomingRequest>, shown: &mut HashMap<TransferId, Progress>) {
    match ev {
        Event::Incoming(r) => match ctx.hub.answerer() {
            Some(a) if Some(a) == me => waiting.push_back(r),
            // Another terminal answers.
            Some(_) => {}
            None => ctx.say(format!("Turned down {} from {}: nobody's here to answer. To let it send, run zipp pair.", r.title, r.peer.name)),
        },
        Event::IncomingWithdrawn(id) => waiting.retain(|r| r.id != id),
        Event::Transfer(t) if t.direction == Direction::Received => {
            // Requests waiting for an answer are shown by the question instead.
            if t.state == TransferState::Waiting {
                return;
            }
            let p = shown.entry(t.id).or_insert_with(Progress::new);
            p.show(ctx, &t);
            if t.state.is_final() {
                shown.remove(&t.id);
            }
        }
        Event::CodeUsed { purpose: Purpose::Pair, peer, .. } => ctx.say(format!("{} is now one of your devices.", peer.name)),
        Event::CodeUsed { purpose: Purpose::Once, peer, .. } => ctx.say(format!("{} used the receive-once code.", peer.name)),
        Event::ListenFailed(why) => ctx.say(format!("Zipp can't receive: {why}")),
        Event::DiscoveryFailed(why) => ctx.say(format!("Other devices can't find this one: {why}")),
        Event::NotSaved(text, _) => ctx.say(text),
        _ => {}
    }
}

enum Answer {
    Yes,
    No,
    Mine,
    /// The sender gave up before an answer.
    Gone,
}

/// Asks about one request. Events that arrive meanwhile are still handled. None if stopped.
fn question(
    ctx: &mut Ctx,
    r: &IncomingRequest,
    events: &Receiver<Event>,
    me: Option<u64>,
    waiting: &mut VecDeque<IncomingRequest>,
    shown: &mut HashMap<TransferId, Progress>,
) -> Option<Answer> {
    let what = if r.names.len() > 1 { format!("{} ({})", r.title, r.names.join(", ")) } else { r.title.clone() };
    ctx.say("");
    ctx.say(format!("{} wants to send {}: {}, {}.", r.peer.name, what, files(r.files), human_bytes(r.bytes)));
    if r.resume_from > 0 {
        ctx.say(format!("It carries on from {} received earlier.", human_bytes(r.resume_from)));
    }
    // It's this one's turn: the sender shows the code from now on.
    ctx.engine.asking(r.id);
    match &r.code {
        Some(code) => ctx.say(format!("If {} is yours and shows the code {code} (all 8 digits), answer \"mine\" and it will send without asking from now on.", r.peer.name)),
        None => ctx.say(format!("Update Zipp on {}: its version has no code to compare, so it can't be added to your devices here. You can still accept this.", r.peer.name)),
    }
    let choices = if r.code.is_some() { "[y]es, [n]o or [m]ine" } else { "[y]es or [n]o" };
    ctx.put(format!("Accept? {choices}: "));
    loop {
        if ctx.stopped() {
            return None;
        }
        match ctx.input.recv_timeout(TICK) {
            Ok(a) => match a.trim().to_ascii_lowercase().as_str() {
                "y" | "yes" => return Some(Answer::Yes),
                "n" | "no" => return Some(Answer::No),
                "m" | "mine" if r.code.is_some() => return Some(Answer::Mine),
                _ => ctx.put(if r.code.is_some() { "Answer y, n or m: " } else { "Answer y or n: " }),
            },
            Err(RecvTimeoutError::Disconnected) => return None,
            Err(RecvTimeoutError::Timeout) => {}
        }
        while let Ok(ev) = events.try_recv() {
            if let Event::IncomingWithdrawn(id) = ev
                && id == r.id
            {
                ctx.say("");
                ctx.say(format!("{} stopped asking.", r.peer.name));
                return Some(Answer::Gone);
            }
            on_receive_event(ctx, ev, me, waiting, shown);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// pair

fn pair(args: &[String], ctx: &mut Ctx) -> i32 {
    let (sub, events) = ctx.hub.subscribe();
    let code = match args {
        [] => show_pair_code(ctx, &events),
        [link] => match Link::parse(link) {
            Some(l) if l.purpose == Purpose::Pair => {
                ctx.say(format!("Adding {}…", if l.name.is_empty() { "the device" } else { &l.name }));
                ctx.engine.pair(l);
                loop {
                    match events.recv_timeout(TICK) {
                        Ok(Event::Paired { result: Ok(p), .. }) => {
                            ctx.say(format!("{} and this device are now each other's own: they send to each other without asking.", p.name));
                            break 0;
                        }
                        Ok(Event::Paired { result: Err(e), .. }) => {
                            ctx.say(format!("Couldn't add it: {e}"));
                            break 1;
                        }
                        Err(RecvTimeoutError::Disconnected) => break 1,
                        _ if ctx.stopped() => break 130,
                        _ => {}
                    }
                }
            }
            Some(_) => {
                ctx.say("That's a receive-once code: send with it instead, with zipp send <files> --to '<code>'");
                2
            }
            None => {
                ctx.say("That isn't a Zipp code. It starts with zipp://");
                2
            }
        },
        _ => usage(ctx, "zipp pair [<code from another device>]"),
    };
    ctx.hub.unsubscribe(sub);
    code
}

fn show_pair_code(ctx: &mut Ctx, events: &Receiver<Event>) -> i32 {
    let (link, expires) = ctx.engine.show_code(Purpose::Pair);
    let text = link.to_text();
    if ctx.tty {
        ctx.say("Scan this with Zipp on your phone (Add a device):");
        ctx.put(qr::draw(&text));
        ctx.say("Or paste this into Zipp on another computer:");
    } else {
        ctx.say("Paste this into Zipp on another device (zipp pair '<code>' on a command line):");
    }
    ctx.say(format!("  {text}"));
    ctx.say(format!("It works once, for {} minutes. Ctrl-C to stop.", PAIR_LIFE.as_secs() / 60));
    let code = loop {
        if ctx.stopped() {
            break 130;
        }
        if Instant::now() >= expires {
            ctx.say("The code ran out. Run zipp pair again for a new one.");
            break 1;
        }
        match events.recv_timeout(TICK) {
            Ok(Event::CodeUsed { purpose: Purpose::Pair, peer, .. }) => {
                ctx.say(format!("Added {}. It and this device now send to each other without asking.", peer.name));
                break 0;
            }
            Err(RecvTimeoutError::Disconnected) => break 1,
            _ => {}
        }
    };
    ctx.engine.hide_code(Purpose::Pair);
    code
}

// ---------------------------------------------------------------------------------------------
// share

fn share(args: &[String], ctx: &mut Ctx) -> i32 {
    if args.is_empty() {
        return usage(ctx, "zipp share <files or folders>...");
    }
    let paths: Vec<PathBuf> = args.iter().map(|a| ctx.path(a)).collect();
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        ctx.say(format!("There's nothing at {}.", missing.display()));
        return 1;
    }
    let (sub, events) = ctx.hub.subscribe();
    let info = match ctx.engine.share(&paths) {
        Ok(i) => i,
        Err(e) => {
            ctx.hub.unsubscribe(sub);
            ctx.say(format!("Couldn't share them: {e}"));
            return 1;
        }
    };
    ctx.say(format!("Sharing {} ({}, {}).", info.title, files(info.files as u64), human_bytes(info.bytes)));
    if ctx.tty {
        ctx.say("Scan this with a phone's camera, or open the link in any browser on this network:");
        ctx.put(qr::draw(&info.url));
    } else {
        ctx.say("Open this in any browser on this network:");
    }
    ctx.say(format!("  {}", info.url));
    ctx.say("Anyone on this network with the link can download them, and it isn't encrypted. Ctrl-C to stop sharing.");
    while !ctx.stopped() {
        match events.recv_timeout(TICK) {
            Ok(Event::Downloaded { count, .. }) => ctx.say(format!("Downloaded {} so far.", if count == 1 { "once".into() } else { format!("{count} times") })),
            Err(RecvTimeoutError::Disconnected) => break,
            _ => {}
        }
    }
    ctx.engine.stop_sharing();
    ctx.hub.unsubscribe(sub);
    ctx.say("Stopped sharing.");
    0
}

// ---------------------------------------------------------------------------------------------
// your own devices

fn mine(ctx: &mut Ctx) -> i32 {
    let list = ctx.engine.trusted();
    if list.is_empty() {
        ctx.say("None yet. Add one with: zipp pair");
        return 0;
    }
    for d in list {
        let at = d.last_addr.map(|a| format!(" last at {a}")).unwrap_or_default();
        ctx.say(format!("  {:<28} {:<9} {}{at}", d.name, kind_word(d.kind), d.id.short()));
    }
    0
}

fn forget(args: &[String], ctx: &mut Ctx) -> i32 {
    let [what] = args else { return usage(ctx, "zipp forget <device name or ID>") };
    let list = ctx.engine.trusted();
    let found: Vec<_> = list.iter().filter(|d| d.name.eq_ignore_ascii_case(what) || d.id.short().eq_ignore_ascii_case(what) || d.id.to_text().eq_ignore_ascii_case(what)).collect();
    match found.as_slice() {
        [d] => {
            if let Err(e) = ctx.engine.forget(d.id) {
                ctx.say(format!("That couldn't be saved ({e}): it will be one of yours again after a restart."));
            }
            ctx.say(format!("{} isn't one of your devices any more. It can still ask to send.", d.name));
            0
        }
        [] => {
            ctx.say(format!("None of your devices is called \"{what}\". See them with: zipp mine"));
            1
        }
        _ => {
            ctx.say(format!("More than one of your devices is called \"{what}\". Say which by its ID:"));
            for d in found {
                ctx.say(format!("  {} {}", d.id.short(), d.name));
            }
            1
        }
    }
}

// ---------------------------------------------------------------------------------------------
// config

const CONFIG_USAGE: &str = "zipp config [name|downloads|receive|visible|history|port [<value>]]";

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn parse_yes_no(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "yes" | "y" | "on" | "true" | "1" => Some(true),
        "no" | "n" | "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn config(args: &[String], ctx: &mut Ctx) -> i32 {
    let e = ctx.engine.clone();
    let mut s = e.settings();
    let mode = |m: ReceiveMode| match m {
        ReceiveMode::Everyone => "everyone",
        ReceiveMode::MineOnly => "mine",
        ReceiveMode::Off => "off",
    };
    match args {
        [] => {
            ctx.say(format!("name       {}", e.name()));
            ctx.say(format!("downloads  {}", e.download_dir().display()));
            ctx.say(format!("receive    {}   (everyone: anyone nearby can ask; mine: only your own devices; off)", mode(s.receive_mode)));
            ctx.say(format!("visible    {}   (shown to devices nearby)", yes_no(s.visible)));
            ctx.say(format!("history    {}", yes_no(s.keep_history)));
            ctx.say(format!("port       {}", if s.port == 0 { format!("{} (default)", e.port()) } else { s.port.to_string() }));
            ctx.say(format!("ID         {}", e.id().to_text()));
            0
        }
        [key] => {
            let v = match key.as_str() {
                "name" => e.name(),
                "downloads" => e.download_dir().display().to_string(),
                "receive" => mode(s.receive_mode).into(),
                "visible" => yes_no(s.visible).into(),
                "history" => yes_no(s.keep_history).into(),
                "port" => e.port().to_string(),
                _ => return usage(ctx, CONFIG_USAGE),
            };
            ctx.say(v);
            0
        }
        [key, value] => {
            let bad = |ctx: &mut Ctx, what: &str| {
                ctx.say(format!("{key} takes {what}."));
                2
            };
            match key.as_str() {
                "name" => s.device_name = (!value.trim().is_empty()).then(|| value.trim().to_owned()),
                "downloads" => {
                    let p = ctx.path(value);
                    if let Err(err) = std::fs::create_dir_all(&p) {
                        ctx.say(format!("Can't use {}: {err}", p.display()));
                        return 1;
                    }
                    s.download_dir = Some(p);
                }
                "receive" => {
                    s.receive_mode = match value.to_ascii_lowercase().as_str() {
                        "everyone" => ReceiveMode::Everyone,
                        "mine" => ReceiveMode::MineOnly,
                        "off" => ReceiveMode::Off,
                        _ => return bad(ctx, "everyone, mine or off"),
                    }
                }
                "visible" => match parse_yes_no(value) {
                    Some(b) => s.visible = b,
                    None => return bad(ctx, "yes or no"),
                },
                "history" => match parse_yes_no(value) {
                    Some(b) => s.keep_history = b,
                    None => return bad(ctx, "yes or no"),
                },
                "port" => match value.parse::<u16>() {
                    Ok(p) => s.port = p,
                    Err(_) => return bad(ctx, "a number from 1 to 65535, or 0 for the default"),
                },
                _ => return usage(ctx, CONFIG_USAGE),
            }
            if let Err(why) = e.update_settings(s) {
                ctx.say(format!("Changed for now, but it couldn't be saved ({why})."));
                return 1;
            }
            ctx.say(if key == "port" { "Saved. The new port is used from the next start." } else { "Saved." });
            0
        }
        _ => usage(ctx, CONFIG_USAGE),
    }
}
